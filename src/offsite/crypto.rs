//! Streaming authenticated chunk encryption for offsite backups (`.ashb` v1).
//!
//! Wire format (`.ashb` version 1, all multi-byte integers big-endian):
//! - Header (68 bytes, authenticated as AAD on every chunk):
//!   - `[0..4]`   magic: `b"ASHB"`
//!   - `[4]`      version: `1`
//!   - `[5]`      cipher/KDF suite: `2` (Argon2id v1.3, 64 MiB, 4 lanes + AES-256-GCM)
//!   - `[6..8]`   header length in bytes: `68` (`u16`)
//!   - `[8..12]`  Argon2id pass count (`u32`, 3)
//!   - `[12..16]` plaintext chunk size in bytes (`u32`, `4_096..=1_048_576`)
//!   - `[16..24]` total plaintext length in bytes (`u64`)
//!   - `[24..56]` random per-file salt (32 bytes)
//!   - `[56..68]` random per-file base nonce (12 bytes)
//! - Body: `chunk_count` consecutive AES-256-GCM chunks (ciphertext + 16-byte tag),
//!   where `chunk_count = 1` for an empty file (`plain_len == 0`) and
//!   `plain_len.div_ceil(chunk_size)` otherwise.
//!   - Chunk `i` uses nonce `base_nonce` with its trailing 8 bytes XORed with `i` (big-endian).
//!   - Chunk `i` uses AAD `header (68 B) || chunk_index (u64 BE) || is_final (u8) || plain_chunk_len (u32 BE)`.

use ring::{aead, rand};
use std::io::{self, ErrorKind, Read, Write};
use std::num::NonZeroU32;
use zeroize::Zeroize;

const MAGIC: [u8; 4] = *b"ASHB";
const VERSION_V1: u8 = 1;
const SUITE_ARGON2ID_AES256GCM: u8 = 2;

const KEY_LEN: usize = 32;
const SALT_LEN: usize = 32;
const NONCE_LEN: usize = aead::NONCE_LEN;
const TAG_LEN: usize = 16;

const HEADER_LEN: usize = 4 + 1 + 1 + 2 + 4 + 4 + 8 + SALT_LEN + NONCE_LEN;
const AAD_LEN: usize = HEADER_LEN + 8 + 1 + 4;

// RFC 9106, section 4, second recommended profile. Never trust file-supplied resource limits.
const DEFAULT_ITERATIONS: u32 = 3;
const MIN_ITERATIONS: u32 = DEFAULT_ITERATIONS;
const MAX_ITERATIONS: u32 = DEFAULT_ITERATIONS;

const DEFAULT_CHUNK_SIZE: u32 = 64 * 1024;
const MIN_CHUNK_SIZE: u32 = 4 * 1024;
const MAX_CHUNK_SIZE: u32 = 1024 * 1024;

// Stays within NIST SP 800-38D's 2^32-invocation bound per AES-GCM key (~256 TiB at 64 KiB chunks).
const MAX_CHUNKS: u64 = u32::MAX as u64;

const _: () = {
    assert!(NONCE_LEN == 12);
    assert!(HEADER_LEN == 68);
    assert!(AAD_LEN == 81);
    assert!(DEFAULT_ITERATIONS >= MIN_ITERATIONS);
    assert!(DEFAULT_ITERATIONS <= MAX_ITERATIONS);
    assert!(MIN_CHUNK_SIZE <= DEFAULT_CHUNK_SIZE);
    assert!(DEFAULT_CHUNK_SIZE <= MAX_CHUNK_SIZE);
};

struct SecretKey([u8; KEY_LEN]);

impl Drop for SecretKey {
    fn drop(&mut self) {
        zeroize(&mut self.0);
    }
}

struct ScratchBuf(Vec<u8>);

impl Drop for ScratchBuf {
    fn drop(&mut self) {
        zeroize(&mut self.0);
    }
}

fn zeroize(bytes: &mut [u8]) {
    bytes.zeroize();
}

struct Header {
    iterations: NonZeroU32,
    chunk_size: u32,
    plain_len: u64,
    salt: [u8; SALT_LEN],
    base_nonce: [u8; NONCE_LEN],
}

impl Header {
    fn encode(&self) -> [u8; HEADER_LEN] {
        let mut raw = [0u8; HEADER_LEN];
        raw[0..4].copy_from_slice(&MAGIC);
        raw[4] = VERSION_V1;
        raw[5] = SUITE_ARGON2ID_AES256GCM;
        raw[6..8].copy_from_slice(&(HEADER_LEN as u16).to_be_bytes());
        raw[8..12].copy_from_slice(&self.iterations.get().to_be_bytes());
        raw[12..16].copy_from_slice(&self.chunk_size.to_be_bytes());
        raw[16..24].copy_from_slice(&self.plain_len.to_be_bytes());
        raw[24..56].copy_from_slice(&self.salt);
        raw[56..68].copy_from_slice(&self.base_nonce);
        raw
    }

    fn decode(raw: &[u8; HEADER_LEN], min_iterations: u32) -> io::Result<Self> {
        if !raw.starts_with(&MAGIC) {
            return Err(io::Error::new(ErrorKind::InvalidData, "unrecognized encrypted backup format"));
        }
        if raw[4] != VERSION_V1 {
            return Err(io::Error::new(ErrorKind::InvalidData, "unsupported encrypted backup version"));
        }
        if raw[5] != SUITE_ARGON2ID_AES256GCM {
            return Err(io::Error::new(ErrorKind::InvalidData, "unsupported encrypted backup cipher suite"));
        }
        let header_len = u16::from_be_bytes([raw[6], raw[7]]);
        if usize::from(header_len) != HEADER_LEN {
            return Err(io::Error::new(ErrorKind::InvalidData, "invalid encrypted backup header length"));
        }
        let iterations_raw = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
        if !(min_iterations..=MAX_ITERATIONS).contains(&iterations_raw) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "unsupported encrypted backup KDF iteration count",
            ));
        }
        let iterations = NonZeroU32::new(iterations_raw)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "invalid encrypted backup KDF iteration count"))?;
        let chunk_size = u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]);
        if !(MIN_CHUNK_SIZE..=MAX_CHUNK_SIZE).contains(&chunk_size) {
            return Err(io::Error::new(ErrorKind::InvalidData, "unsupported encrypted backup chunk size"));
        }
        let plain_len = u64::from_be_bytes([raw[16], raw[17], raw[18], raw[19], raw[20], raw[21], raw[22], raw[23]]);
        encrypted_size_with_chunk_size(plain_len, chunk_size)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid encrypted backup plaintext length"))?;

        let mut salt = [0u8; SALT_LEN];
        salt.copy_from_slice(&raw[24..56]);
        let mut base_nonce = [0u8; NONCE_LEN];
        base_nonce.copy_from_slice(&raw[56..68]);

        Ok(Self {
            iterations,
            chunk_size,
            plain_len,
            salt,
            base_nonce,
        })
    }
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    rand::generate(&rand::SystemRandom::new())
        .map(rand::Random::expose)
        .map_err(|_| io::Error::other("system random generator failed"))
}

fn derive_key(password: &str, salt: &[u8; SALT_LEN], iterations: NonZeroU32) -> io::Result<aead::LessSafeKey> {
    let mut raw = SecretKey([0u8; KEY_LEN]);
    let memory = if cfg!(test) && iterations.get() < MIN_ITERATIONS {
        64
    } else {
        65536
    };
    let params = argon2::Params::new(memory, iterations.get(), 4, Some(KEY_LEN)).map_err(|_| io::Error::other("Invalid key parameters"))?;
    argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut raw.0)
        .map_err(|_| io::Error::other("Key derivation failed"))?;
    let unbound =
        aead::UnboundKey::new(&aead::AES_256_GCM, &raw.0).map_err(|_| io::Error::other("could not initialize AES-256-GCM key"))?;
    Ok(aead::LessSafeKey::new(unbound))
}

fn chunk_count_for(plain: u64, chunk_size: u32) -> io::Result<u64> {
    if !(MIN_CHUNK_SIZE..=MAX_CHUNK_SIZE).contains(&chunk_size) {
        return Err(io::Error::new(ErrorKind::InvalidInput, "unsupported encryption chunk size"));
    }
    let count = if plain == 0 { 1 } else { plain.div_ceil(u64::from(chunk_size)) };
    if count > MAX_CHUNKS {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "plaintext length exceeds maximum supported chunks",
        ));
    }
    Ok(count)
}

fn encrypted_size_with_chunk_size(plain: u64, chunk_size: u32) -> io::Result<u64> {
    let chunks = chunk_count_for(plain, chunk_size)?;
    let tags = chunks
        .checked_mul(TAG_LEN as u64)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "encrypted size overflow"))?;
    (HEADER_LEN as u64)
        .checked_add(plain)
        .and_then(|total| total.checked_add(tags))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "encrypted size overflow"))
}

fn chunk_plain_len(plain_len: u64, chunk_size: u32, chunk_index: u64, is_final: bool) -> io::Result<usize> {
    if plain_len == 0 {
        return Ok(0);
    }
    let len_u64 = if is_final {
        let offset = chunk_index
            .checked_mul(u64::from(chunk_size))
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "chunk offset overflow"))?;
        plain_len
            .checked_sub(offset)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "chunk length underflow"))?
    } else {
        u64::from(chunk_size)
    };
    if len_u64 == 0 || len_u64 > u64::from(chunk_size) {
        return Err(io::Error::new(ErrorKind::InvalidData, "invalid chunk length"));
    }
    usize::try_from(len_u64).map_err(|_| io::Error::new(ErrorKind::InvalidData, "chunk exceeds address space"))
}

fn chunk_nonce(base_nonce: &[u8; NONCE_LEN], chunk_index: u64) -> [u8; NONCE_LEN] {
    let mut nonce = *base_nonce;
    let counter = u64::from_be_bytes([nonce[4], nonce[5], nonce[6], nonce[7], nonce[8], nonce[9], nonce[10], nonce[11]]);
    nonce[4..12].copy_from_slice(&(counter ^ chunk_index).to_be_bytes());
    nonce
}

fn chunk_aad(header: &[u8; HEADER_LEN], chunk_index: u64, is_final: bool, plain_chunk_len: u32) -> [u8; AAD_LEN] {
    let mut aad = [0u8; AAD_LEN];
    aad[0..HEADER_LEN].copy_from_slice(header);
    aad[HEADER_LEN..HEADER_LEN + 8].copy_from_slice(&chunk_index.to_be_bytes());
    aad[HEADER_LEN + 8] = u8::from(is_final);
    aad[HEADER_LEN + 9..AAD_LEN].copy_from_slice(&plain_chunk_len.to_be_bytes());
    aad
}

fn ensure_eof(reader: &mut dyn Read, message: &'static str) -> io::Result<()> {
    let mut probe = [0u8; 1];
    loop {
        match reader.read(&mut probe) {
            Ok(0) => return Ok(()),
            Ok(_) => return Err(io::Error::new(ErrorKind::InvalidData, message)),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

struct EncryptReader<'a> {
    source: &'a mut dyn Read,
    key: aead::LessSafeKey,
    header: [u8; HEADER_LEN],
    base_nonce: [u8; NONCE_LEN],
    plain_len: u64,
    chunk_size: u32,
    chunk_count: u64,
    next_chunk: u64,
    out: ScratchBuf,
    out_pos: usize,
    failed: bool,
}

impl EncryptReader<'_> {
    fn fill_next_chunk(&mut self) -> io::Result<bool> {
        if self.next_chunk >= self.chunk_count {
            return Ok(false);
        }
        let chunk_index = self.next_chunk;
        let is_final = chunk_index + 1 == self.chunk_count;
        let expected_plain_len = chunk_plain_len(self.plain_len, self.chunk_size, chunk_index, is_final)?;
        let expected_plain_u32 =
            u32::try_from(expected_plain_len).map_err(|_| io::Error::new(ErrorKind::InvalidInput, "chunk length exceeds u32"))?;

        zeroize(&mut self.out.0);
        self.out.0.clear();
        self.out.0.resize(expected_plain_len, 0);
        if expected_plain_len > 0 {
            self.source.read_exact(&mut self.out.0)?;
        }
        if is_final {
            ensure_eof(self.source, "source length exceeded declared plaintext size")?;
        }

        let nonce = chunk_nonce(&self.base_nonce, chunk_index);
        let aad = chunk_aad(&self.header, chunk_index, is_final, expected_plain_u32);
        self.key
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(aad.as_slice()),
                &mut self.out.0,
            )
            .map_err(|_| io::Error::other("AES-256-GCM chunk encryption failed"))?;

        self.next_chunk += 1;
        self.out_pos = 0;
        Ok(true)
    }
}

impl Read for EncryptReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.failed {
            return Err(io::Error::other("encryption stream already failed"));
        }
        if self.out_pos >= self.out.0.len() {
            match self.fill_next_chunk() {
                Ok(true) => {}
                Ok(false) => return Ok(0),
                Err(err) => {
                    self.failed = true;
                    zeroize(&mut self.out.0);
                    self.out.0.clear();
                    self.out_pos = 0;
                    return Err(err);
                }
            }
        }
        let remaining = &self.out.0[self.out_pos..];
        let to_copy = buf.len().min(remaining.len());
        buf[..to_copy].copy_from_slice(&remaining[..to_copy]);
        self.out_pos += to_copy;
        Ok(to_copy)
    }
}

fn encrypt_with<'a>(
    source: &'a mut dyn Read,
    plain: u64,
    password: &str,
    iterations: NonZeroU32,
    chunk_size: u32,
) -> io::Result<EncryptReader<'a>> {
    if password.is_empty() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "encryption password must not be empty"));
    }
    if iterations.get() > MAX_ITERATIONS {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "KDF iteration count exceeds supported maximum",
        ));
    }
    encrypted_size_with_chunk_size(plain, chunk_size)?;
    let chunk_count = chunk_count_for(plain, chunk_size)?;

    let salt: [u8; SALT_LEN] = random()?;
    let base_nonce: [u8; NONCE_LEN] = random()?;
    let header_struct = Header {
        iterations,
        chunk_size,
        plain_len: plain,
        salt,
        base_nonce,
    };
    let header = header_struct.encode();
    let key = derive_key(password, &salt, iterations)?;

    let chunk_cap = usize::try_from(plain.min(u64::from(chunk_size)))
        .ok()
        .and_then(|n| n.checked_add(TAG_LEN))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "chunk buffer size overflow"))?;
    let mut out = Vec::with_capacity(chunk_cap.max(HEADER_LEN));
    out.extend_from_slice(&header);

    Ok(EncryptReader {
        source,
        key,
        header,
        base_nonce,
        plain_len: plain,
        chunk_size,
        chunk_count,
        next_chunk: 0,
        out: ScratchBuf(out),
        out_pos: 0,
        failed: false,
    })
}

fn decrypt_with(source: &mut dyn Read, output: &mut dyn Write, password: &str, min_iterations: u32) -> io::Result<()> {
    if password.is_empty() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "decryption password must not be empty"));
    }

    let mut raw_header = [0u8; HEADER_LEN];
    source.read_exact(&mut raw_header)?;
    let header = Header::decode(&raw_header, min_iterations)?;
    let chunk_count = chunk_count_for(header.plain_len, header.chunk_size)
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid encrypted backup chunk count"))?;

    let key = derive_key(password, &header.salt, header.iterations)?;

    let buf_cap = usize::try_from(header.plain_len.min(u64::from(header.chunk_size)))
        .ok()
        .and_then(|n| n.checked_add(TAG_LEN))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "chunk buffer size overflow"))?;
    let mut buf = ScratchBuf(Vec::with_capacity(buf_cap));

    for chunk_index in 0..chunk_count {
        let is_final = chunk_index + 1 == chunk_count;
        let expected_plain_len = chunk_plain_len(header.plain_len, header.chunk_size, chunk_index, is_final)?;
        let expected_plain_u32 =
            u32::try_from(expected_plain_len).map_err(|_| io::Error::new(ErrorKind::InvalidData, "chunk length exceeds u32"))?;
        let expected_cipher_len = expected_plain_len
            .checked_add(TAG_LEN)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "chunk ciphertext size overflow"))?;

        buf.0.resize(expected_cipher_len, 0);
        source.read_exact(&mut buf.0)?;

        let nonce = chunk_nonce(&header.base_nonce, chunk_index);
        let aad = chunk_aad(&raw_header, chunk_index, is_final, expected_plain_u32);
        let plain = key
            .open_in_place(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(aad.as_slice()),
                &mut buf.0,
            )
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "encrypted backup authentication failed"))?;
        if plain.len() != expected_plain_len {
            return Err(io::Error::new(ErrorKind::InvalidData, "decrypted chunk length mismatch"));
        }
        if !plain.is_empty() {
            output.write_all(plain)?;
        }
        zeroize(&mut buf.0);
    }

    ensure_eof(source, "unexpected trailing data after encrypted backup")?;
    output.flush()
}

/// Records that the destination failed, so a full disk is never reported as a wrong password.
pub(super) struct Sink<W>(pub(super) W, pub(super) bool);

impl<W: Write> Write for Sink<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let result = self.0.write(buf);
        self.1 |= matches!(&result, Err(e) if e.kind() != ErrorKind::Interrupted);
        result
    }
    fn flush(&mut self) -> io::Result<()> {
        let result = self.0.flush();
        self.1 |= result.is_err();
        result
    }
}

/// Exact byte length produced by [`encrypt`] for a plaintext stream of `plain` bytes.
pub(super) fn encrypted_size(plain: u64) -> io::Result<u64> {
    encrypted_size_with_chunk_size(plain, DEFAULT_CHUNK_SIZE)
}

/// Stream-encrypt `plain` bytes from `source` into the versioned `.ashb` format.
///
/// The returned reader yields exactly `encrypted_size(plain)` bytes on success, or fails if
/// `source` ends before `plain` bytes or yields extra bytes past `plain`.
pub(super) fn encrypt<'a>(source: &'a mut dyn Read, plain: u64, password: &str) -> io::Result<impl Read + 'a> {
    let iterations = NonZeroU32::new(DEFAULT_ITERATIONS).expect("non-zero default KDF iterations");
    encrypt_with(source, plain, password, iterations, DEFAULT_CHUNK_SIZE)
}

/// Authenticate and stream-decrypt a `.ashb` payload from `source` into `output`.
pub(super) fn decrypt(source: &mut dyn Read, output: &mut dyn Write, password: &str) -> io::Result<()> {
    decrypt_with(source, output, password, MIN_ITERATIONS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const FAST_ITERATIONS: u32 = 1;
    const SMALL_CHUNK: u32 = MIN_CHUNK_SIZE;

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i.wrapping_mul(31).wrapping_add(17) ^ (i >> 8)) as u8).collect()
    }

    fn encrypt_fast(plain: &[u8], password: &str) -> Vec<u8> {
        let iterations = NonZeroU32::new(FAST_ITERATIONS).unwrap();
        let mut cursor = Cursor::new(plain);
        let mut reader = encrypt_with(&mut cursor, plain.len() as u64, password, iterations, SMALL_CHUNK).unwrap();
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(
            out.len() as u64,
            encrypted_size_with_chunk_size(plain.len() as u64, SMALL_CHUNK).unwrap()
        );
        out
    }

    fn decrypt_fast(cipher: &[u8], password: &str) -> io::Result<Vec<u8>> {
        let mut cursor = Cursor::new(cipher);
        let mut out = Vec::new();
        decrypt_with(&mut cursor, &mut out, password, FAST_ITERATIONS)?;
        Ok(out)
    }

    struct ChoppyReader<'a> {
        data: &'a [u8],
        pos: usize,
        max_step: usize,
        calls: usize,
    }

    impl Read for ChoppyReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.calls += 1;
            if self.calls.is_multiple_of(3) {
                return Err(io::Error::new(ErrorKind::Interrupted, "simulated EINTR"));
            }
            if self.pos >= self.data.len() || buf.is_empty() {
                return Ok(0);
            }
            let n = buf.len().min(self.max_step).min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    fn read_in_steps(mut reader: impl Read, step: usize) -> io::Result<Vec<u8>> {
        assert_eq!(reader.read(&mut [])?, 0);
        let mut out = Vec::new();
        let mut buf = vec![0u8; step];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        Ok(out)
    }

    #[test]
    fn constants_match_ring_aes_256_gcm() {
        assert_eq!(KEY_LEN, aead::AES_256_GCM.key_len());
        assert_eq!(TAG_LEN, aead::AES_256_GCM.tag_len());
    }

    #[test]
    fn encrypted_size_matches_chunk_boundaries_and_rejects_overflow() {
        let chunk = u64::from(DEFAULT_CHUNK_SIZE);
        let header = HEADER_LEN as u64;
        let tag = TAG_LEN as u64;

        assert_eq!(encrypted_size(0).unwrap(), header + tag);
        assert_eq!(encrypted_size(1).unwrap(), header + 1 + tag);
        assert_eq!(encrypted_size(chunk - 1).unwrap(), header + chunk - 1 + tag);
        assert_eq!(encrypted_size(chunk).unwrap(), header + chunk + tag);
        assert_eq!(encrypted_size(chunk + 1).unwrap(), header + chunk + 1 + 2 * tag);
        assert_eq!(encrypted_size(2 * chunk).unwrap(), header + 2 * chunk + 2 * tag);
        assert_eq!(encrypted_size(2 * chunk + 1).unwrap(), header + 2 * chunk + 1 + 3 * tag);

        let max_plain = MAX_CHUNKS * chunk;
        assert_eq!(encrypted_size(max_plain).unwrap(), header + max_plain + MAX_CHUNKS * tag);
        assert_eq!(encrypted_size(max_plain + 1).unwrap_err().kind(), ErrorKind::InvalidInput);
        assert_eq!(encrypted_size(u64::MAX).unwrap_err().kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn roundtrip_empty_and_chunk_boundaries_with_default_kdf() {
        let chunk = DEFAULT_CHUNK_SIZE as usize;
        let password = "correct-horse-battery-staple";
        for len in [0, 1, chunk - 1, chunk, chunk + 1, 2 * chunk, 2 * chunk + 17] {
            let plain = pattern(len);
            let expected_len = encrypted_size(len as u64).unwrap();

            let mut src = Cursor::new(&plain);
            let reader = encrypt(&mut src, len as u64, password).unwrap();
            let cipher = read_in_steps(reader, 137).unwrap();

            assert_eq!(cipher.len() as u64, expected_len, "plain len={len}");
            assert_eq!(&cipher[0..4], &MAGIC);
            assert_eq!(cipher[4], VERSION_V1);
            assert_eq!(cipher[5], SUITE_ARGON2ID_AES256GCM);
            assert_eq!(u16::from_be_bytes([cipher[6], cipher[7]]), HEADER_LEN as u16);
            assert_eq!(
                u32::from_be_bytes([cipher[8], cipher[9], cipher[10], cipher[11]]),
                DEFAULT_ITERATIONS
            );
            assert_eq!(
                u32::from_be_bytes([cipher[12], cipher[13], cipher[14], cipher[15]]),
                DEFAULT_CHUNK_SIZE
            );
            assert_eq!(
                u64::from_be_bytes([cipher[16], cipher[17], cipher[18], cipher[19], cipher[20], cipher[21], cipher[22], cipher[23],]),
                len as u64
            );

            let mut decrypted = Vec::new();
            decrypt(&mut Cursor::new(&cipher), &mut decrypted, password).unwrap();
            assert_eq!(decrypted, plain, "plain len={len}");
        }
    }

    #[test]
    fn fresh_salt_and_nonce_produce_distinct_ciphertexts() {
        let plain = b"identical backup payload";
        let password = "same-password";

        let mut c1 = Vec::new();
        encrypt(&mut Cursor::new(plain), plain.len() as u64, password)
            .unwrap()
            .read_to_end(&mut c1)
            .unwrap();
        let mut c2 = Vec::new();
        encrypt(&mut Cursor::new(plain), plain.len() as u64, password)
            .unwrap()
            .read_to_end(&mut c2)
            .unwrap();

        assert_ne!(&c1[24..56], &c2[24..56], "salt must be random per file");
        assert_ne!(&c1[56..68], &c2[56..68], "base nonce must be random per file");
        assert_ne!(c1, c2);

        for cipher in [&c1, &c2] {
            let mut out = Vec::new();
            decrypt(&mut Cursor::new(cipher), &mut out, password).unwrap();
            assert_eq!(out, plain);
        }
    }

    #[test]
    fn wrong_and_empty_passwords_fail() {
        let plain = b"world backup contents";
        let mut cipher = Vec::new();
        encrypt(&mut Cursor::new(plain), plain.len() as u64, "good-passphrase")
            .unwrap()
            .read_to_end(&mut cipher)
            .unwrap();

        let mut out = Vec::new();
        let err = decrypt(&mut Cursor::new(&cipher), &mut out, "wrong-passphrase").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(out.is_empty());

        let err = encrypt(&mut Cursor::new(plain), plain.len() as u64, "")
            .err()
            .expect("empty password must fail");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);

        let err = decrypt(&mut Cursor::new(&cipher), &mut out, "").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn header_tamper_is_detected_for_every_byte_including_empty_file() {
        let password = "header-test-password";

        // Multi-chunk file: every header byte flip fails validation or chunk-0 authentication.
        let multi = encrypt_fast(&pattern(SMALL_CHUNK as usize + 123), password);
        for pos in 0..HEADER_LEN {
            let mut tampered = multi.clone();
            tampered[pos] ^= 0x01;
            let err = decrypt_fast(&tampered, password).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidData, "tampered multi-chunk header byte {pos}");
        }

        // Empty file: every header byte flip fails (increasing plain_len may hit UnexpectedEof
        // before chunk 0 fills, while extending the body to match still fails authentication).
        let empty = encrypt_fast(&[], password);
        for pos in 0..HEADER_LEN {
            let mut tampered = empty.clone();
            tampered[pos] ^= 0x01;
            let err = decrypt_fast(&tampered, password).unwrap_err();
            assert!(
                matches!(err.kind(), ErrorKind::InvalidData | ErrorKind::UnexpectedEof),
                "tampered empty-file header byte {pos}: {err:?}"
            );
        }
        let mut forged_empty_len = empty;
        forged_empty_len[23] ^= 0x01; // plain_len: 0 -> 1
        forged_empty_len.push(0x00); // pad body to 1 + TAG_LEN so read_exact succeeds
        assert_eq!(
            decrypt_fast(&forged_empty_len, password).unwrap_err().kind(),
            ErrorKind::InvalidData
        );

        // Changing iterations to another in-range value must still fail header AAD check.
        let mut tampered_iter = multi.clone();
        tampered_iter[8..12].copy_from_slice(&(FAST_ITERATIONS + 1).to_be_bytes());
        assert_eq!(decrypt_fast(&tampered_iter, password).unwrap_err().kind(), ErrorKind::InvalidData);

        // Dropping chunk 1 and rewriting plain_len to 1 chunk must fail header AAD & is_final checks.
        let mut forged_len = multi[..HEADER_LEN + SMALL_CHUNK as usize + TAG_LEN].to_vec();
        forged_len[16..24].copy_from_slice(&u64::from(SMALL_CHUNK).to_be_bytes());
        assert_eq!(decrypt_fast(&forged_len, password).unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn ciphertext_tag_and_chunk_reordering_tamper_are_rejected() {
        let password = "chunk-tamper-password";
        let chunk = SMALL_CHUNK as usize;
        let full_ct = chunk + TAG_LEN;
        let plain = pattern(2 * chunk + 500);
        let cipher = encrypt_fast(&plain, password);

        // Flip bytes in chunk 0, chunk 1, final chunk, and their tags.
        let offsets = [
            HEADER_LEN,
            HEADER_LEN + chunk / 2,
            HEADER_LEN + full_ct - 1,
            HEADER_LEN + full_ct,
            HEADER_LEN + 2 * full_ct - 1,
            HEADER_LEN + 2 * full_ct,
            cipher.len() - 1,
        ];
        for pos in offsets {
            let mut tampered = cipher.clone();
            tampered[pos] ^= 0x80;
            assert_eq!(
                decrypt_fast(&tampered, password).unwrap_err().kind(),
                ErrorKind::InvalidData,
                "tampered body byte {pos}"
            );
        }

        // Swap chunk 0 and chunk 1 (both full-sized chunks).
        let mut swapped = cipher.clone();
        let c0 = cipher[HEADER_LEN..HEADER_LEN + full_ct].to_vec();
        let c1 = cipher[HEADER_LEN + full_ct..HEADER_LEN + 2 * full_ct].to_vec();
        swapped[HEADER_LEN..HEADER_LEN + full_ct].copy_from_slice(&c1);
        swapped[HEADER_LEN + full_ct..HEADER_LEN + 2 * full_ct].copy_from_slice(&c0);
        assert_eq!(decrypt_fast(&swapped, password).unwrap_err().kind(), ErrorKind::InvalidData);

        // Duplicate chunk 0 over chunk 1.
        let mut duplicated = cipher.clone();
        duplicated[HEADER_LEN + full_ct..HEADER_LEN + 2 * full_ct].copy_from_slice(&c0);
        assert_eq!(decrypt_fast(&duplicated, password).unwrap_err().kind(), ErrorKind::InvalidData);

        // Splice chunk 1 from a different file encrypted with the same password.
        let other = encrypt_fast(&plain, password);
        let mut spliced = cipher.clone();
        spliced[HEADER_LEN + full_ct..HEADER_LEN + 2 * full_ct].copy_from_slice(&other[HEADER_LEN + full_ct..HEADER_LEN + 2 * full_ct]);
        assert_eq!(decrypt_fast(&spliced, password).unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn truncation_and_trailing_bytes_are_rejected_including_empty_file() {
        let password = "framing-test-password";
        let chunk = SMALL_CHUNK as usize;

        for plain in [Vec::new(), pattern(2 * chunk + 100)] {
            let cipher = encrypt_fast(&plain, password);
            let mut cuts = vec![0, HEADER_LEN - 1, HEADER_LEN, HEADER_LEN + 1, cipher.len() - 1];
            if !plain.is_empty() {
                cuts.push(HEADER_LEN + chunk + TAG_LEN);
            }
            for cut in cuts {
                let err = decrypt_fast(&cipher[..cut], password).unwrap_err();
                assert_eq!(err.kind(), ErrorKind::UnexpectedEof, "cut={cut} plain_len={}", plain.len());
            }

            for extra in [&[0u8][..], &[0xAA; 64][..]] {
                let mut trailing = cipher.clone();
                trailing.extend_from_slice(extra);
                let err = decrypt_fast(&trailing, password).unwrap_err();
                assert_eq!(
                    err.kind(),
                    ErrorKind::InvalidData,
                    "trailing len={} plain_len={}",
                    extra.len(),
                    plain.len()
                );
            }
        }
    }

    #[test]
    fn decrypt_rejects_downgraded_iterations_and_untrusted_header_bounds() {
        let password = "policy-password";

        // Reduced pass counts must be rejected by public decrypt().
        let low_iter = NonZeroU32::new(MIN_ITERATIONS - 1).unwrap();
        let mut low_cipher = Vec::new();
        encrypt_with(&mut Cursor::new(b"hello"), 5, password, low_iter, DEFAULT_CHUNK_SIZE)
            .unwrap()
            .read_to_end(&mut low_cipher)
            .unwrap();
        let mut out = Vec::new();
        assert_eq!(
            decrypt(&mut Cursor::new(&low_cipher), &mut out, password).unwrap_err().kind(),
            ErrorKind::InvalidData
        );

        let base_header = Header {
            iterations: NonZeroU32::new(DEFAULT_ITERATIONS).unwrap(),
            chunk_size: DEFAULT_CHUNK_SIZE,
            plain_len: 16,
            salt: [0x11; SALT_LEN],
            base_nonce: [0x22; NONCE_LEN],
        }
        .encode();

        let bad_headers = [
            {
                let mut h = base_header;
                h[0..4].copy_from_slice(b"NOPE");
                h
            },
            {
                let mut h = base_header;
                h[4] = VERSION_V1 + 1;
                h
            },
            {
                let mut h = base_header;
                h[5] = SUITE_ARGON2ID_AES256GCM + 1;
                h
            },
            {
                let mut h = base_header;
                h[6..8].copy_from_slice(&((HEADER_LEN - 1) as u16).to_be_bytes());
                h
            },
            {
                let mut h = base_header;
                h[6..8].copy_from_slice(&((HEADER_LEN + 1) as u16).to_be_bytes());
                h
            },
            {
                let mut h = base_header;
                h[8..12].copy_from_slice(&0u32.to_be_bytes());
                h
            },
            {
                let mut h = base_header;
                h[8..12].copy_from_slice(&(MAX_ITERATIONS + 1).to_be_bytes());
                h
            },
            {
                let mut h = base_header;
                h[12..16].copy_from_slice(&0u32.to_be_bytes());
                h
            },
            {
                let mut h = base_header;
                h[12..16].copy_from_slice(&(MIN_CHUNK_SIZE - 1).to_be_bytes());
                h
            },
            {
                let mut h = base_header;
                h[12..16].copy_from_slice(&(MAX_CHUNK_SIZE + 1).to_be_bytes());
                h
            },
            {
                let mut h = base_header;
                h[12..16].copy_from_slice(&u32::MAX.to_be_bytes());
                h
            },
            {
                let mut h = base_header;
                h[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
                h
            },
        ];

        for bad in bad_headers {
            let mut sink = Vec::new();
            assert_eq!(
                decrypt(&mut Cursor::new(bad), &mut sink, password).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
            assert!(sink.is_empty());
        }
    }

    #[test]
    fn encrypt_rejects_source_length_mismatch() {
        let password = "length-mismatch-password";
        let iterations = NonZeroU32::new(FAST_ITERATIONS).unwrap();

        // Source shorter than declared plaintext length.
        let short_data = vec![0x42u8; 10];
        let mut cursor = Cursor::new(&short_data);
        let mut reader = encrypt_with(&mut cursor, 20, password, iterations, SMALL_CHUNK).unwrap();
        let mut sink = Vec::new();
        assert_eq!(reader.read_to_end(&mut sink).unwrap_err().kind(), ErrorKind::UnexpectedEof);
        assert!(reader.read(&mut [0u8; 8]).is_err());

        // Source longer than declared plaintext length (non-empty and empty cases).
        for (declared, actual) in [(0u64, 1usize), (10u64, 20usize)] {
            let long_data = vec![0x42u8; actual];
            let mut cursor = Cursor::new(&long_data);
            let mut reader = encrypt_with(&mut cursor, declared, password, iterations, SMALL_CHUNK).unwrap();
            let mut sink = Vec::new();
            assert_eq!(reader.read_to_end(&mut sink).unwrap_err().kind(), ErrorKind::InvalidData);
            assert!(reader.read(&mut [0u8; 8]).is_err());
        }
    }

    #[test]
    fn streaming_handles_choppy_reads_and_eintr() {
        let password = "choppy-stream-password";
        let iterations = NonZeroU32::new(FAST_ITERATIONS).unwrap();
        let plain = pattern(SMALL_CHUNK as usize * 2 + 37);

        let mut choppy_src = ChoppyReader {
            data: &plain,
            pos: 0,
            max_step: 7,
            calls: 0,
        };
        let reader = encrypt_with(&mut choppy_src, plain.len() as u64, password, iterations, SMALL_CHUNK).unwrap();
        let cipher = read_in_steps(reader, 5).unwrap();
        assert_eq!(
            cipher.len() as u64,
            encrypted_size_with_chunk_size(plain.len() as u64, SMALL_CHUNK).unwrap()
        );

        let mut choppy_cipher = ChoppyReader {
            data: &cipher,
            pos: 0,
            max_step: 11,
            calls: 0,
        };
        let mut decrypted = Vec::new();
        decrypt_with(&mut choppy_cipher, &mut decrypted, password, FAST_ITERATIONS).unwrap();
        assert_eq!(decrypted, plain);
    }
}
