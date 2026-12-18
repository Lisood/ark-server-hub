//! Reads the game version out of the server program, so it shows even while the server is stopped.
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// The two calls that fetch the version sit this many bytes before the code that prints it.
const CALLS_LENGTH: usize = 18;
const GETTER_HOPS: usize = 4;
/// How much of the program is held at a time.
const CHUNK: usize = 4 * 1024 * 1024;
/// The headers and section table sit inside this much of the start of the file.
const HEADER_BYTES: usize = 64 * 1024;
const LEA_LENGTH: usize = 7;
const HIGHEST_VERSION: i32 = 100_000;
const EXECUTABLE: u32 = 0x2000_0000;

struct Section {
    address: usize,
    offset: usize,
    size: usize,
    executable: bool,
}

fn u16_at(data: &[u8], at: usize) -> Option<usize> {
    Some(usize::from(u16::from_le_bytes(data.get(at..at.checked_add(2)?)?.try_into().ok()?)))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn i32_at(data: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes(data.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

/// Something that can hand over parts of a program, so the whole file is never held at once.
trait Source {
    fn size(&self) -> usize;
    /// Up to `length` bytes from `at`, fewer near the end.
    fn piece(&mut self, at: usize, length: usize) -> io::Result<Vec<u8>>;
}

struct Disk {
    file: File,
    size: usize,
}

impl Source for Disk {
    fn size(&self) -> usize {
        self.size
    }

    fn piece(&mut self, at: usize, length: usize) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; length.min(self.size.saturating_sub(at))];
        if !bytes.is_empty() {
            self.file.seek(SeekFrom::Start(at as u64))?;
            self.file.read_exact(&mut bytes)?;
        }
        Ok(bytes)
    }
}

fn sections(data: &[u8]) -> Option<Vec<Section>> {
    let header = u32_at(data, 0x3c)? as usize;
    if data.get(header..header.checked_add(4)?)? != b"PE\0\0" {
        return None;
    }
    let table = header.checked_add(24)?.checked_add(u16_at(data, header.checked_add(20)?)?)?;
    (0..u16_at(data, header.checked_add(6)?)?)
        .map(|i| {
            let entry = table.checked_add(i.checked_mul(40)?)?;
            Some(Section {
                address: u32_at(data, entry.checked_add(12)?)? as usize,
                size: u32_at(data, entry.checked_add(16)?)? as usize,
                offset: u32_at(data, entry.checked_add(20)?)? as usize,
                executable: u32_at(data, entry.checked_add(36)?)? & EXECUTABLE != 0,
            })
        })
        .collect()
}

fn address_of(sections: &[Section], offset: usize) -> Option<usize> {
    let section = sections
        .iter()
        .find(|s| (s.offset..s.offset.saturating_add(s.size)).contains(&offset))?;
    section.address.checked_add(offset - section.offset)
}

fn offset_of(sections: &[Section], address: usize) -> Option<usize> {
    let section = sections
        .iter()
        .find(|s| (s.address..s.address.saturating_add(s.size)).contains(&address))?;
    section.offset.checked_add(address - section.address)
}

/// `address` plus a signed jump, or nothing if that leaves the file.
fn jump(address: usize, distance: i32) -> Option<usize> {
    address.checked_add_signed(distance as isize)
}

/// Follows short jumps to a function that only returns a fixed number.
fn fixed_value(source: &mut impl Source, sections: &[Section], mut address: usize) -> io::Result<Option<i32>> {
    for _ in 0..GETTER_HOPS {
        let Some(offset) = offset_of(sections, address) else {
            return Ok(None);
        };
        let code = source.piece(offset, 6)?;
        let next = match code.as_slice() {
            [0xE9, ..] => i32_at(&code, 1).and_then(|distance| jump(address.checked_add(5)?, distance)),
            [0xEB, d, ..] => address.checked_add(2).and_then(|next| jump(next, i32::from(*d as i8))),
            [0xB8, _, _, _, _, 0xC3] => return Ok(i32_at(&code, 1)),
            _ => return Ok(None),
        };
        let Some(next) = next else { return Ok(None) };
        address = next;
    }
    Ok(None)
}

fn call_targets(calls: &[u8], address: usize) -> Option<(usize, usize)> {
    if calls.len() != CALLS_LENGTH {
        return None;
    }
    let shape =
        calls[0] == 0xE8 && calls[5..7] == [0x8B, 0xD8] && calls[7] == 0xE8 && calls[12..18] == [0x44, 0x8B, 0xCB, 0x44, 0x8B, 0xC0];
    if !shape {
        return None;
    }
    let first = address.checked_sub(CALLS_LENGTH)?;
    Some((jump(first + 5, i32_at(calls, 1)?)?, jump(first + 12, i32_at(calls, 8)?)?))
}

/// Reads `major.minor` from the two calls just before the print at `offset`.
fn version_before(source: &mut impl Source, sections: &[Section], offset: usize, address: usize) -> io::Result<Option<String>> {
    let Some(start) = offset.checked_sub(CALLS_LENGTH) else {
        return Ok(None);
    };
    let calls = source.piece(start, CALLS_LENGTH)?;
    let Some((minor, major)) = call_targets(&calls, address) else {
        return Ok(None);
    };
    let Some(minor) = fixed_value(source, sections, minor)? else {
        return Ok(None);
    };
    let Some(major) = fixed_value(source, sections, major)? else {
        return Ok(None);
    };
    let valid = 0..=HIGHEST_VERSION;
    Ok((valid.contains(&major) && valid.contains(&minor)).then(|| format!("{major}.{minor}")))
}

/// Where the version text sits in memory once the program is loaded.
fn marker_places(source: &mut impl Source, sections: &[Section], marker: &[u8], chunk: usize) -> io::Result<Vec<usize>> {
    let mut places = Vec::new();
    for start in (0..source.size()).step_by(chunk) {
        // Each piece runs on a little, so text across a join is still seen, and only once.
        let data = source.piece(start, chunk + marker.len() - 1)?;
        let hits = data
            .windows(marker.len())
            .enumerate()
            .filter(|(at, window)| *at < chunk && *window == marker);
        places.extend(hits.filter_map(|(at, _)| address_of(sections, start + at)));
    }
    Ok(places)
}

fn scan(source: &mut impl Source, chunk: usize) -> io::Result<Option<String>> {
    let Some(sections) = sections(&source.piece(0, HEADER_BYTES)?) else {
        return Ok(None);
    };
    let marker: Vec<u8> = "ARK Version: %i.%i".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let places = marker_places(source, &sections, &marker, chunk)?;
    if places.is_empty() {
        return Ok(None);
    }
    let file_size = source.size();
    for section in sections.iter().filter(|s| s.executable) {
        let bounded = section.size.min(file_size.saturating_sub(section.offset));
        for start in (0..bounded).step_by(chunk) {
            let code = source.piece(section.offset + start, (chunk + LEA_LENGTH - 1).min(bounded - start))?;
            for at in 0..code.len().saturating_sub(LEA_LENGTH - 1).min(chunk) {
                // `lea rdx, [text]`, the code handing the version text to the print.
                if code[at..at + 3] != [0x48, 0x8D, 0x15] {
                    continue;
                }
                let Some(address) = section.address.checked_add(start + at) else {
                    continue;
                };
                let target = address
                    .checked_add(LEA_LENGTH)
                    .and_then(|next| i32_at(&code, at + 3).and_then(|distance| jump(next, distance)));
                if target.is_some_and(|t| places.contains(&t)) {
                    if let Some(version) = version_before(source, &sections, section.offset + start + at, address)? {
                        return Ok(Some(version));
                    }
                }
            }
        }
    }
    Ok(None)
}

/// The file is large, so call this away from the window's thread.
pub fn of_file(path: &Path) -> std::io::Result<Option<String>> {
    let file = File::open(path)?;
    let size = file.metadata()?.len() as usize;
    scan(&mut Disk { file, size }, CHUNK)
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Source for &[u8] {
        fn size(&self) -> usize {
            self.len()
        }

        fn piece(&mut self, at: usize, length: usize) -> io::Result<Vec<u8>> {
            let rest = self.get(at..).unwrap_or_default();
            Ok(rest[..length.min(rest.len())].to_vec())
        }
    }

    fn read(mut data: &[u8]) -> Option<String> {
        scan(&mut data, CHUNK).unwrap()
    }

    #[test]
    fn nothing_is_missed_where_two_pieces_meet() {
        let data = sample();
        for chunk in [40, 64, 100, 257, 1024] {
            assert_eq!(
                scan(&mut data.as_slice(), chunk).unwrap().as_deref(),
                Some("57.12"),
                "pieces of {chunk} bytes"
            );
        }
    }

    const CODE: usize = 0x400;
    const TEXT: usize = 0x800;
    const ADDRESS_GAP: usize = 0x1000 - CODE;

    fn put(data: &mut [u8], at: usize, bytes: &[u8]) {
        data[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn section(data: &mut [u8], entry: usize, start: usize, size: usize, flags: u32) {
        put(data, entry + 12, &((start + ADDRESS_GAP) as u32).to_le_bytes());
        put(data, entry + 16, &(size as u32).to_le_bytes());
        put(data, entry + 20, &(start as u32).to_le_bytes());
        put(data, entry + 36, &flags.to_le_bytes());
    }

    /// A tiny program laid out like the real one, with version 57.12.
    fn sample() -> Vec<u8> {
        let mut data = vec![0; 0xA00];
        put(&mut data, 0x3c, &0x80u32.to_le_bytes());
        put(&mut data, 0x80, b"PE\0\0");
        put(&mut data, 0x86, &2u16.to_le_bytes());
        section(&mut data, 0x98, CODE, 0x400, EXECUTABLE);
        section(&mut data, 0xC0, TEXT, 0x200, 0);
        let marker: Vec<u8> = "ARK Version: %i.%i".encode_utf16().flat_map(u16::to_le_bytes).collect();
        put(&mut data, TEXT, &marker);
        // The getters: one direct, one reached through a jump.
        let (minor, major, hop) = (CODE, CODE + 8, CODE + 16);
        put(&mut data, minor, &[0xB8, 12, 0, 0, 0, 0xC3]);
        put(&mut data, major, &[0xB8, 57, 0, 0, 0, 0xC3]);
        put(&mut data, hop, &[0xE9]);
        put(&mut data, hop + 1, &((major as i32) - (hop as i32 + 5)).to_le_bytes());
        let calls = CODE + 0x40;
        put(&mut data, calls, &[0xE8]);
        put(&mut data, calls + 1, &((minor as i32) - (calls as i32 + 5)).to_le_bytes());
        put(&mut data, calls + 5, &[0x8B, 0xD8, 0xE8]);
        put(&mut data, calls + 8, &((hop as i32) - (calls as i32 + 12)).to_le_bytes());
        put(&mut data, calls + 12, &[0x44, 0x8B, 0xCB, 0x44, 0x8B, 0xC0]);
        let lea = calls + CALLS_LENGTH;
        put(&mut data, lea, &[0x48, 0x8D, 0x15]);
        put(&mut data, lea + 3, &((TEXT as i32) - (lea as i32 + 7)).to_le_bytes());
        data
    }

    #[test]
    fn finds_the_version_in_a_program() {
        assert_eq!(read(&sample()).as_deref(), Some("57.12"));
    }

    #[test]
    fn other_files_give_no_version_and_never_crash() {
        assert_eq!(read(b""), None);
        assert_eq!(read(&[0xFF; 300]), None);
        let mut broken = sample();
        broken.truncate(CODE + 0x50);
        assert_eq!(read(&broken), None);
        let mut wrong_calls = sample();
        wrong_calls[CODE + 0x40] = 0x90;
        assert_eq!(read(&wrong_calls), None);
    }

    #[test]
    fn a_silly_version_is_refused() {
        let mut data = sample();
        put(&mut data, CODE + 9, &(HIGHEST_VERSION + 1).to_le_bytes());
        assert_eq!(read(&data), None);
    }

    #[test]
    fn io_errors_are_not_mistaken_for_a_scan_with_no_signature() {
        struct Failing<'a>(&'a [u8], usize);
        impl Source for Failing<'_> {
            fn size(&self) -> usize {
                self.0.len()
            }
            fn piece(&mut self, at: usize, len: usize) -> io::Result<Vec<u8>> {
                if self.1 == 0 {
                    return Err(io::Error::other("synthetic disk error"));
                }
                self.1 -= 1;
                self.0.piece(at, len)
            }
        }
        let data = sample();
        // Header, marker, executable range, call sites, and the version getters.
        for fail_after in 0..6 {
            assert_eq!(
                scan(&mut Failing(&data, fail_after), CHUNK).unwrap_err().to_string(),
                "synthetic disk error"
            );
        }
        assert_eq!(scan(&mut Failing(&data, usize::MAX), CHUNK).unwrap().as_deref(), Some("57.12"));
        assert!(scan(&mut Failing(b"not a PE", usize::MAX), CHUNK).unwrap().is_none());
    }

    #[test]
    fn crafted_oversized_sections_and_missing_marker_do_not_scan_past_eof() {
        struct Counting<'a>(&'a [u8], usize);
        impl Source for Counting<'_> {
            fn size(&self) -> usize {
                self.0.len()
            }
            fn piece(&mut self, at: usize, len: usize) -> io::Result<Vec<u8>> {
                self.1 += 1;
                self.0.piece(at, len)
            }
        }
        // Oversized executable section claiming 4 GiB inside a small PE with the marker still present.
        let mut crafted = sample();
        put(&mut crafted, 0x98 + 16, &u32::MAX.to_le_bytes());
        let mut src = Counting(&crafted, 0);
        assert_eq!(scan(&mut src, 1024).unwrap().as_deref(), Some("57.12"));
        assert!(src.1 < 20, "bounded to file size, got {} reads", src.1);

        // Missing marker skips scanning the executable section altogether.
        let mut no_marker = sample();
        put(&mut no_marker, TEXT, b"NOPE");
        let mut src = Counting(&no_marker, 0);
        assert_eq!(scan(&mut src, 1024).unwrap(), None);
        assert_eq!(src.1, 1 + no_marker.len().div_ceil(1024));
    }

    /// Needs a real install, so it only runs when asked for.
    #[test]
    #[ignore]
    fn reads_a_real_server_program() {
        let path = std::env::var("HUB_SERVER_EXE").unwrap();
        let version = of_file(Path::new(&path)).unwrap();
        println!("version: {version:?}");
        assert!(version.is_some());
    }
}
