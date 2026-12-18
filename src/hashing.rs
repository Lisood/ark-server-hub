//! SHA-256 while copying, for downloads checked against a published hash.
use crate::secure::to_hex;
use std::io::{self, Read, Write};

pub(crate) fn to_base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let bits = chunk.iter().fold(0u32, |all, byte| all << 8 | u32::from(*byte)) << (8 * (3 - chunk.len()));
        for position in 0..4 {
            let letter = LETTERS[(bits >> (18 - 6 * position)) as usize & 63] as char;
            out.push(if position <= chunk.len() { letter } else { '=' });
        }
    }
    out
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) enum CopyError {
    Read(io::Error, u64),
    Write(io::Error),
}

pub(crate) fn copy_hashed(
    from: &mut dyn Read,
    to: &mut impl Write,
    max: u64,
    mut progress: impl FnMut(u64),
) -> Result<(String, u64), CopyError> {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0u8; 1 << 16];
    let mut total = 0u64;
    loop {
        let read = from.read(&mut buffer).map_err(|error| CopyError::Read(error, total))?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > max {
            break;
        }
        to.write_all(&buffer[..read]).map_err(CopyError::Write)?;
        context.update(&buffer[..read]);
        progress(total);
    }
    Ok((to_hex(context.finish().as_ref()), total))
}

/// The SHA-256 of everything left to read, and how many bytes that was.
pub(crate) fn sha256_of(reader: &mut impl Read) -> io::Result<(String, u64)> {
    copy_hashed(reader, &mut io::sink(), u64::MAX, |_| {}).map_err(|error| match error {
        CopyError::Read(error, _) | CopyError::Write(error) => error,
    })
}
