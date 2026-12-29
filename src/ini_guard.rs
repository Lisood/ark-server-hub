//! Durable intent for a raw edit made while the server owns its INI files.
use crate::{
    config::{self, Server},
    host::sha256_hex,
    ini, secure,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
struct Intent {
    version: u8,
    generation: String,
    endpoint: String,
    path: PathBuf,
    base: Option<String>,
    digest: Option<String>,
    encoding: String,
    desired: String,
}

const MAX_GUARD_META: usize = 64 * 1024;
// A 64 MiB UTF-16 file can expand up to 1.5x when decoded to UTF-8.
const MAX_GUARD_BASE: usize = (ini::MAX_LOCAL_BYTES as usize) + (ini::MAX_LOCAL_BYTES as usize) / 2;
const MAX_GUARD_PLAIN: usize = 4 + MAX_GUARD_META + MAX_GUARD_BASE;

fn pack_compressed_intent(intent: &Intent, base: &str) -> io::Result<Vec<u8>> {
    let meta = serde_json::to_vec(intent)?;
    if meta.len() > MAX_GUARD_META {
        return Err(io::Error::other("Guard metadata exceeds size limit"));
    }
    let meta_len = u32::try_from(meta.len()).map_err(|_| io::Error::other("Guard metadata exceeds size limit"))?;
    let mut plain = Vec::with_capacity(4 + meta.len() + base.len());
    plain.extend_from_slice(&meta_len.to_le_bytes());
    plain.extend_from_slice(&meta);
    plain.extend_from_slice(base.as_bytes());
    Ok(plain)
}

fn unpack_compressed_intent(plain: &[u8]) -> Option<Intent> {
    let (header, rest) = plain.split_first_chunk::<4>()?;
    let meta_len = u32::from_le_bytes(*header) as usize;
    if meta_len > MAX_GUARD_META || meta_len > rest.len() {
        return None;
    }
    let (meta, base_bytes) = rest.split_at(meta_len);
    if base_bytes.len() > MAX_GUARD_BASE {
        return None;
    }
    let mut intent: Intent = serde_json::from_slice(meta).ok()?;
    if intent.version != 2 || intent.base.is_some() {
        return None;
    }
    intent.base = Some(String::from_utf8(base_bytes.to_vec()).ok()?);
    Some(intent)
}

fn unseal_intent(endpoint: &str, sealed: &str) -> Option<Intent> {
    if sealed.starts_with(secure::ZIP_PREFIX) {
        let plain = secure::unseal_zip_at(Some(endpoint), "ini_guard_zip", sealed, MAX_GUARD_PLAIN)?;
        return unpack_compressed_intent(&plain);
    }
    let text = secure::unseal_at(Some(endpoint), "ini_guard", sealed)?;
    let intent: Intent = serde_json::from_str(&text).ok()?;
    (intent.version == 1).then_some(intent)
}

pub(crate) const CONFLICT: &str = "The file changed after you edited it, so the edit that waits for the next start can't be added to it. Remove that edit under See waiting changes, then make it again.";

fn conflict() -> io::Error {
    io::Error::other(CONFLICT)
}

/// The settings file whose waiting edit can't be added to what is on disk now, when that is what `error` says.
pub(crate) fn conflicting(s: &Server, error: &io::Error) -> Option<&'static str> {
    let ours = |error: &io::Error| error.get_ref().is_some_and(|inner| inner.to_string() == CONFLICT);
    if !ours(error) {
        return None;
    }
    crate::settings_file::FILES
        .into_iter()
        .find(|file| prepare(s, file).is_err_and(|error| ours(&error)))
}

pub(crate) fn read(s: &Server, file: &str) -> io::Result<Option<Vec<u8>>> {
    if config::WaitingIni::parse(file).is_none() {
        return Err(conflict());
    }
    let path = s.ini_dir().join(file);
    crate::paths::ensure_inside(&path, Path::new(&s.folder))?;
    crate::paths::reject_reparse_beneath(&path, Path::new(&s.folder))?;
    match ini::read_local(&path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(crate) fn history(s: &Server, file: &str) -> Result<Vec<(String, String)>, String> {
    if config::WaitingIni::parse(file).is_none() {
        return Err("Unknown settings file".into());
    }
    let dir = config::data_dir()
        .join("IniHistory")
        .join(sha256_hex(s.endpoint.as_bytes()))
        .join(file);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.to_string()),
    };
    let mut entries: Vec<_> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "sealed"))
        .collect();
    entries.sort_by_cached_key(|e| std::cmp::Reverse(e.metadata().and_then(|m| m.modified()).ok()));
    let mut remaining = 24 << 20;
    let mut result = vec![];
    for entry in entries.iter().take(20) {
        let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        let Ok(sealed) = ini::read_local(&entry.path()) else { continue };
        let Ok(encoded) = std::str::from_utf8(&sealed) else { continue };
        let Some(plain) = secure::unseal_at(Some(&s.endpoint), "ini_history", encoded) else {
            continue;
        };
        let Ok((name, encoding, text)) = serde_json::from_str::<(String, String, String)>(&plain) else {
            continue;
        };
        if name != file {
            continue;
        }
        if text.len() > remaining {
            if result.is_empty() {
                return Err("The latest file exceeds the 24 MiB history preview limit".into());
            }
            break;
        }
        remaining -= text.len();
        let age = modified.elapsed().unwrap_or_default().as_secs();
        let when = if age < 60 {
            format!("{age}s")
        } else if age < 3600 {
            format!("{}m", age / 60)
        } else if age < 86400 {
            format!("{}h", age / 3600)
        } else {
            format!("{}d", age / 86400)
        };
        result.push((format!("{when} ago · {encoding} · {} bytes", text.len()), text));
    }
    if result.is_empty() && !entries.is_empty() {
        return Err("No saved revisions could be unlocked for this file.".into());
    }
    Ok(result)
}

pub(crate) fn keep_revision(s: &Server, file: &str, bytes: &[u8]) -> io::Result<()> {
    let dir = config::data_dir()
        .join("IniHistory")
        .join(sha256_hex(s.endpoint.as_bytes()))
        .join(file);
    std::fs::create_dir_all(&dir)?;
    let text = ini::decode_checked(bytes)?;
    let sealed = secure::seal_at(
        Some(&s.endpoint),
        "ini_history",
        &serde_json::to_string(&(file, ini::encoding(bytes), text))?,
    )
    .ok_or_else(|| io::Error::other("Could not protect a safety copy of the INI file"))?;
    let path = dir.join(format!("{}.sealed", config::new_id()));
    config::atomic_write(&path, sealed.as_bytes())?;
    let mut files: Vec<_> = std::fs::read_dir(&dir)?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "sealed"))
        .collect();
    files.sort_by_cached_key(|e| std::cmp::Reverse(e.metadata().and_then(|m| m.modified()).ok()));
    for old in files.into_iter().skip(20) {
        let _ = std::fs::remove_file(old.path());
    }
    Ok(())
}

pub(crate) fn capture(s: &Server, file: &str, text: &str, bytes: Option<&[u8]>) -> io::Result<String> {
    let original = bytes.unwrap_or_default();
    if text.contains('\0')
        || text.len() as u64 > ini::MAX_LOCAL_BYTES
        || ini::encode_like(original, text).len() as u64 > ini::MAX_LOCAL_BYTES
    {
        return Err(io::Error::other("Invalid or oversized settings file"));
    }
    let base = bytes.map(ini::decode_checked).transpose()?;
    let generation = config::new_id();
    let endpoint = s.endpoint.clone();
    let path = s.ini_dir().join(file);
    let digest = bytes.map(sha256_hex);
    let encoding: String = ini::encoding(original).into();
    let desired = sha256_hex(text.as_bytes());
    if let Some(base_text) = base.as_deref().filter(|b| b.len() > secure::COMPRESS_THRESHOLD) {
        let meta = Intent {
            version: 2,
            generation: generation.clone(),
            endpoint: endpoint.clone(),
            path: path.clone(),
            base: None,
            digest: digest.clone(),
            encoding: encoding.clone(),
            desired: desired.clone(),
        };
        let plain = pack_compressed_intent(&meta, base_text)?;
        let max_compressed = plain.len().saturating_sub(1);
        if let Some(compressed) = secure::compress_bytes(&plain, max_compressed) {
            return secure::seal_zip_at(Some(&s.endpoint), "ini_guard_zip", &compressed)
                .ok_or_else(|| io::Error::other("Could not protect the original settings. Nothing was queued."));
        }
    }
    let intent = Intent {
        version: 1,
        generation,
        endpoint,
        path,
        base,
        digest,
        encoding,
        desired,
    };
    secure::seal_at(Some(&s.endpoint), "ini_guard", &serde_json::to_string(&intent)?)
        .ok_or_else(|| io::Error::other("Could not protect the original settings. Nothing was queued."))
}

struct Scalar<'a> {
    key: (String, String),
    value: &'a str,
    span: std::ops::Range<usize>,
}
fn scalars(text: &str) -> impl Iterator<Item = Scalar<'_>> {
    let mut section = String::new();
    let mut offset = 0;
    text.split_inclusive('\n').filter_map(move |line| {
        let at = offset;
        offset += line.len();
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            section = trimmed
                .strip_suffix(']')
                .unwrap_or("")
                .trim_start_matches('[')
                .trim()
                .to_ascii_lowercase();
            return None;
        }
        let (key, value) = line.split_once('=')?;
        let value = value.trim_end_matches(['\r', '\n']);
        let start = at + key.len() + 1 + value.len() - value.trim_start().len();
        let value = value.trim();
        let key = key.trim().to_ascii_lowercase();
        if section.is_empty() || key.is_empty() || key.starts_with([';', '#']) {
            return None;
        }
        Some(Scalar {
            key: (section.clone(), key),
            value,
            span: start..start + value.len(),
        })
    })
}

/// `text` without the lines of the keys in `gone`, every other byte kept. A key with a second line is a conflict.
fn without(text: &str, gone: &HashSet<(String, String)>) -> io::Result<String> {
    let mut left = String::with_capacity(text.len());
    let mut done = 0;
    let mut seen = HashSet::new();
    for line in scalars(text).filter(|line| gone.contains(&line.key)) {
        if !seen.insert(line.key) {
            return Err(conflict());
        }
        left.push_str(&text[done..text[..line.span.start].rfind('\n').map_or(0, |at| at + 1)]);
        done = text[line.span.end..].find('\n').map_or(text.len(), |at| line.span.end + at + 1);
    }
    left.push_str(&text[done..]);
    Ok(left)
}

/// Whether `mine`, made from `base`, can still be added once the game has changed other lines of the file.
pub(crate) fn follows(base: &str, mine: &str) -> bool {
    rebase(base, mine, &format!("{base}\n;")).is_ok()
}

// Disjoint scalar changes and single lines taken out. Any other structural edit or repeated key requires review.
fn rebase(base: &str, mine: &str, disk: &str) -> io::Result<String> {
    if base == disk || mine == disk {
        return Ok(mine.into());
    }
    if base == mine {
        return Ok(disk.into());
    }
    if [base, mine, disk]
        .into_iter()
        .any(|v| v.split('\n').any(|l| l.trim_end_matches('\r').contains('\r')))
    {
        return Err(conflict());
    }
    // A line taken out has no value left to disagree about, so what the game wrote there meanwhile goes too.
    let kept: HashSet<_> = scalars(mine).map(|line| line.key).collect();
    let mut gone = HashSet::new();
    for line in scalars(base).filter(|line| !kept.contains(&line.key)) {
        if ini::repeats(&line.key.1, line.value) {
            return Err(conflict());
        }
        gone.insert(line.key);
    }
    let (base, disk) = (&*without(base, &gone)?, &*without(disk, &gone)?);
    let mut changes = HashMap::new();
    let (mut a, mut b) = (0, 0);
    let mut right = scalars(mine);
    for old in scalars(base) {
        let new = right.next().ok_or_else(conflict)?;
        if old.key != new.key || base[a..old.span.start] != mine[b..new.span.start] {
            return Err(conflict());
        }
        a = old.span.end;
        b = new.span.end;
        if old.value == new.value {
            continue;
        }
        if !old.key.1.bytes().all(|v| v.is_ascii_alphanumeric() || v == b'_')
            || ini::repeats(&old.key.1, old.value)
            || ini::hidden_setting(&old.key.1, old.value)
            || [old.value, new.value].iter().any(|v| v.contains([';', '#', '(', ')', '"']))
            || changes.insert(old.key, (old.value, new.value)).is_some()
        {
            return Err(conflict());
        }
    }
    if right.next().is_some() || base[a..] != mine[b..] {
        return Err(conflict());
    }
    if scalars(base).filter(|s| changes.contains_key(&s.key)).count() != changes.len() {
        return Err(conflict());
    }
    let mut output = String::with_capacity(disk.len());
    let mut done = 0;
    let mut seen = HashSet::new();
    for now in scalars(disk) {
        let Some(&(old, new)) = changes.get(&now.key) else { continue };
        if !seen.insert(now.key) || (now.value != old && now.value != new) {
            return Err(conflict());
        }
        output.push_str(&disk[done..now.span.start]);
        output.push_str(new);
        done = now.span.end;
    }
    if seen.len() != changes.len() {
        return Err(conflict());
    }
    output.push_str(&disk[done..]);
    Ok(output)
}

pub(crate) struct Prepared {
    pub text: String,
    pub original: [u8; 3],
    pub revision: Option<String>,
    receipt: PathBuf,
    generation: String,
}
impl Prepared {
    pub fn record(&self, output: &str) -> io::Result<()> {
        let bytes = ini::encode_like(&self.original, output);
        if bytes.len() as u64 > ini::MAX_LOCAL_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        std::fs::create_dir_all(self.receipt.parent().unwrap())?;
        let sealed = secure::seal_at(Some(&self.generation), "ini_receipt", &sha256_hex(&bytes))
            .ok_or_else(|| io::Error::other("Could not protect the INI save receipt. The edits are still waiting."))?;
        config::atomic_write(&self.receipt, sealed.as_bytes())
    }
}
// Keep crash recovery available until the queue acknowledgement is durable.
pub(crate) fn forget_receipts(s: &Server) {
    for sealed in s.ini_guards.values() {
        if let Some(intent) = unseal_intent(&s.endpoint, sealed) {
            let _ = std::fs::remove_file(
                config::data_dir()
                    .join("IniReceipts")
                    .join(sha256_hex(intent.generation.as_bytes())),
            );
        }
    }
}

/// Read the guarded view only if it belongs to the same disk revision as the caller's snapshot.
pub(crate) fn guarded_text(s: &Server, file: &str, disk: Option<&[u8]>) -> io::Result<Option<String>> {
    let Some(prepared) = prepare(s, file)? else { return Ok(None) };
    if prepared.revision != disk.map(sha256_hex) {
        return Err(conflict());
    }
    let kind = config::WaitingIni::parse(file).ok_or_else(conflict)?;
    Ok(Some(crate::launch::waiting_entries(prepared.text, kind, &s.pending_ini)))
}

pub(crate) fn prepare(s: &Server, file: &str) -> io::Result<Option<Prepared>> {
    let Some(sealed) = s.ini_guards.get(file) else { return Ok(None) };
    let guard = unseal_intent(&s.endpoint, sealed).ok_or_else(conflict)?;
    let mine = &s.pending_files.iter().rfind(|r| r[0] == file).ok_or_else(conflict)?[1];
    if !matches!(guard.version, 1 | 2)
        || guard.endpoint != s.endpoint
        || guard.path != s.ini_dir().join(file)
        || guard.desired != sha256_hex(mine.as_bytes())
    {
        return Err(conflict());
    }
    let bytes = read(s, file)?;
    let revision = bytes.as_deref().map(sha256_hex);
    let data = bytes.as_deref().unwrap_or_default();
    let receipt = config::data_dir().join("IniReceipts").join(sha256_hex(guard.generation.as_bytes()));
    let text = if revision == guard.digest {
        mine.clone()
    } else if revision.is_some()
        && std::fs::metadata(&receipt).is_ok_and(|m| m.len() < 4096)
        && std::fs::read_to_string(&receipt)
            .ok()
            .and_then(|sealed| secure::unseal_at(Some(&guard.generation), "ini_receipt", &sealed))
            == revision
    {
        ini::decode_checked(data)?
    } else if bytes.is_some() && guard.encoding == ini::encoding(data) {
        rebase(guard.base.as_deref().ok_or_else(conflict)?, mine, &ini::decode_checked(data)?)?
    } else {
        return Err(conflict());
    };
    Ok(Some(Prepared {
        text,
        original: std::array::from_fn(|i| data.get(i).copied().unwrap_or_default()),
        revision,
        receipt,
        generation: guard.generation,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shutdown_merge_is_conservative() {
        let base = "[S]\r\nRate=2\r\nOther=1";
        let mine = base.replace("Rate=2", "Rate=4");
        let disk = "; new\n[S]\n  Rate = 2 \r\nOther=8";
        assert_eq!(rebase(base, &mine, disk).unwrap(), disk.replace("= 2", "= 4"));
        for changed in ["[S]\nRate=9", "[S]\nRate=2\nRate=2", "[S]\nOther=2", "[Else]\nRate=2"] {
            assert!(rebase(base, &mine, changed).is_err());
        }
        assert!(rebase(base, &format!("{mine}\n; comment"), disk).is_err());
        let unicode = "[S]\nRate=\u{2003}2\nOther=9";
        assert_eq!(rebase(base, &mine, unicode).unwrap(), unicode.replace('2', "4"));
    }
    #[test]
    fn a_line_taken_out_stays_out_whatever_the_game_wrote_back() {
        let base = "[S]\r\nRate=2\r\nOther=1\r\nList=(a)\r\nStat[0]=1\r\nLast=1";
        let mine = base.replace("Rate=2\r\n", "");
        for disk in [
            "[S]\nOther=8\r\nRate=2\nNew=1",
            "[S]\nRate=9\nOther=8",
            "; new\n[S]\n  rate = 2 \r\n\r\n[T]\nRate=5\n",
            "[S]\nOther=8",
        ] {
            let left: String = disk
                .split_inclusive('\n')
                .scan(false, |other, line| {
                    *other |= line.starts_with("[T]");
                    Some(if !*other && line.trim_start().to_ascii_lowercase().starts_with("rate") {
                        ""
                    } else {
                        line
                    })
                })
                .collect();
            assert_eq!(rebase(base, &mine, disk).unwrap(), left, "{disk}");
        }
        // Two lines and a changed value together, the last line of the file among them.
        let more = mine.replace("Other=1", "Other=4").replace("Last=1", "");
        assert_eq!(rebase(base, &more, "[S]\nLast=7\nOther=1\nRate=3\n").unwrap(), "[S]\nOther=4\n");
        assert!(rebase(base, &more, "[S]\nLast=7\nOther=6\nRate=3\n").is_err());
        // A line that repeats, or a list, still has to be looked at.
        assert!(rebase(base, &mine, "[S]\nRate=2\nRate=2").is_err());
        assert!(rebase("[S]\nRate=1\nRate=2\nOther=1", "[S]\nOther=1", "[S]\nOther=2").is_err());
        assert!(rebase(base, &base.replace("List=(a)\r\n", ""), "[S]\nList=(a)\n").is_err());
        assert!(rebase(base, &mine.replace("Last", "; note\r\nLast"), "[S]\nRate=2\n").is_err());
    }
    /// One line of a made-up settings file, in the pieces an edit works on.
    #[derive(Clone)]
    enum Line {
        Section(&'static str),
        /// What comes before the value, the value, and the blanks after it.
        Setting(&'static str, String, String, &'static str),
        Other(&'static str),
    }
    type File = Vec<(Line, &'static str)>;
    type Id = (&'static str, &'static str);

    /// The same numbers for the same seed, on every PC.
    struct Dice(u64);
    impl Dice {
        fn roll(&mut self, sides: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 11) % sides as u64) as usize
        }
        fn pick<T: Copy>(&mut self, from: &[T]) -> T {
            from[self.roll(from.len())]
        }
        fn line_end(&mut self) -> &'static str {
            self.pick(&["\r\n", "\r\n", "\n"])
        }
        fn setting(&mut self, key: &'static str) -> Line {
            let written = if self.roll(9) == 0 { key.to_ascii_lowercase() } else { key.into() };
            let value = if key == "List" { "(A=1,B=2)" } else { self.pick(&VALUES) };
            let [before, left, right, after] = [0; 4].map(|_| self.pick(&["", "", "", " ", "\t"]));
            Line::Setting(key, format!("{before}{written}{left}={right}"), value.into(), after)
        }
        fn file(&mut self) -> File {
            let mut file = File::new();
            for section in &SECTIONS[..1 + self.roll(3)] {
                file.push((Line::Section(section), self.line_end()));
                for key in ["Rate", "Other", "bFlag", "Stat[0]", "List"] {
                    for _ in 0..self.pick(&[0, 0, 0, 1, 1, 1, 1, 2]) {
                        file.push((self.setting(key), self.line_end()));
                    }
                    if self.roll(12) == 0 {
                        let other = self.pick(&["; note", "#x=1", "", ";Rate=7", "junk"]);
                        file.push((Line::Other(other), self.line_end()));
                    }
                }
            }
            if self.roll(4) == 0 {
                file.last_mut().unwrap().1 = "";
            }
            file
        }
        /// What the game or another program may do to the file meanwhile.
        fn change(&mut self, file: &mut File) {
            let at = self.roll(file.len());
            match self.roll(6) {
                0 | 1 => {
                    if let Line::Setting("Rate" | "Other" | "bFlag", _, value, _) = &mut file[at].0 {
                        *value = self.pick(&VALUES).into();
                    }
                }
                2 if file.len() > 1 => drop(file.remove(at)),
                3 => file.insert(at, (self.setting("GameNote"), "\r\n")),
                4 => file.insert(at, file[at].clone()),
                _ => {
                    // The sections in another order.
                    let next = file.iter().skip(1).position(|(line, _)| matches!(line, Line::Section(_)));
                    file.rotate_left(next.map_or(0, |at| at + 1));
                }
            }
        }
    }
    const SECTIONS: [&str; 3] = ["ServerSettings", "/Script/Foo.Bar", "Else"];
    const VALUES: [&str; 6] = ["1", "2", "2.500000", "True", "False", "two words"];

    fn text_of(file: &File) -> String {
        let mut text = String::new();
        for (line, end) in file {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            match line {
                Line::Section(name) => text.push_str(&format!("[{name}]")),
                Line::Setting(_, before, value, after) => text.push_str(&format!("{before}{value}{after}")),
                Line::Other(other) => text.push_str(other),
            }
            text.push_str(end);
        }
        text
    }
    /// The setting each line holds, if any.
    fn ids(file: &File) -> Vec<Option<Id>> {
        let mut section = None;
        let id = |(line, _): &(Line, _)| match line {
            Line::Section(name) => {
                section = Some(*name);
                None
            }
            Line::Setting(key, ..) => Some((section?, *key)),
            Line::Other(_) => None,
        };
        file.iter().map(id).collect()
    }
    fn values(file: &File, id: Id) -> Vec<&str> {
        let held = file.iter().zip(ids(file)).filter(|(_, found)| *found == Some(id));
        held.filter_map(|((line, _), _)| match line {
            Line::Setting(_, _, value, _) => Some(value.as_str()),
            _ => None,
        })
        .collect()
    }
    /// `file` with each edit made to it: another value, or None for a line taken out.
    fn edited(file: &File, edits: &HashMap<Id, Option<&str>>) -> File {
        let mut left = File::new();
        for ((line, end), id) in file.iter().zip(ids(file)) {
            let mut line = line.clone();
            match (id.and_then(|id| edits.get(&id)), &mut line) {
                (Some(None), _) => continue,
                (Some(Some(new)), Line::Setting(_, _, value, _)) => *value = (*new).into(),
                _ => {}
            }
            left.push((line, *end));
        }
        left
    }

    #[test]
    fn a_merge_of_any_two_edits_is_exact_or_refused() {
        let mut merged = 0;
        for seed in 1..=5_000u64 {
            let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let base = dice.file();
            let known: Vec<Id> = ids(&base).into_iter().flatten().collect();
            let mut edits = HashMap::new();
            for _ in 0..dice.roll(4).min(known.len()) {
                let new = if dice.roll(2) == 0 { None } else { Some(dice.pick(&VALUES)) };
                edits.insert(dice.pick(&known), new);
            }
            let mut mine = edited(&base, &edits);
            let added = dice.roll(8) == 0;
            if added {
                mine.insert(1, (Line::Other("; mine"), "\r\n"));
            }
            let mut disk = base.clone();
            for _ in 0..dice.roll(5) {
                dice.change(&mut disk);
            }

            let [base_text, mine_text, disk_text] = [&base, &mine, &disk].map(text_of);
            let result = rebase(&base_text, &mine_text, &disk_text);
            let what = format!("seed {seed}\nbase {base_text:?}\nmine {mine_text:?}\ndisk {disk_text:?}\nmerged {result:?}");
            if base_text == disk_text || mine_text == disk_text {
                assert_eq!(result.unwrap(), mine_text, "{what}");
                continue;
            }
            let Ok(text) = result else { continue };
            merged += 1;
            assert!(!added || base_text == mine_text, "an added line was lost\n{what}");
            // Typing what is there already changes nothing, so what the disk has stays.
            edits.retain(|id, new| new.is_none_or(|new| values(&base, *id).iter().any(|was| *was != new)));
            for (&id, new) in &edits {
                let (was, now) = (values(&base, id), values(&disk, id));
                assert!(
                    was.len() == 1 && now.len() < 2 && id.1 != "List",
                    "{id:?} is not one plain line\n{what}"
                );
                if let Some(new) = new {
                    assert!(now == was || now == [*new], "{id:?} has another value on disk\n{what}");
                }
            }
            assert_eq!(text, text_of(&edited(&disk, &edits)), "{what}");
        }
        // Refusing is always safe, so a merge that refused everything would get this far.
        assert!(merged > 1_000, "only {merged} were merged");
    }
    #[cfg(windows)]
    #[test]
    fn guarded_batch_preflights_both_files_and_replays_utf16_without_losing_shutdown_changes() {
        let root = crate::paths::TestDir::new("guarded-waiting");
        let mut s = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: config::new_id(),
            ..Server::default()
        };
        std::fs::create_dir_all(s.ini_dir()).unwrap();
        let encode = |text: &str| ini::encode_like(&[0xff, 0xfe], text);
        for file in ["Game.ini", "GameUserSettings.ini"] {
            let base = encode("[S]\r\nRate=1\r\nOther=2");
            let mine = "[S]\r\nRate=4\r\nOther=2";
            std::fs::write(s.ini_dir().join(file), &base).unwrap();
            s.queue_file(file, mine.into(), true);
            let guard = capture(&s, file, mine, Some(&base)).unwrap();
            s.ini_guards.insert(file.into(), guard);
        }
        let game = s.ini_dir().join("Game.ini");
        let user = s.ini_dir().join("GameUserSettings.ini");
        let shutdown = encode("[S]\r\nRate=1\r\nOther=8");
        std::fs::write(&game, &shutdown).unwrap();
        std::fs::write(&user, encode("[S]\r\nRate=9\r\nOther=2")).unwrap();
        assert!(crate::launch::apply_waiting(&s).is_err());
        assert_eq!(std::fs::read(&game).unwrap(), shutdown);
        std::fs::write(&user, &shutdown).unwrap();
        for _ in 0..2 {
            assert_eq!(crate::launch::apply_waiting(&s).unwrap(), 2);
            assert_eq!(std::fs::read(&game).unwrap(), encode("[S]\r\nRate=4\r\nOther=8"));
            assert!(ini::decode_checked(&std::fs::read(&user).unwrap()).unwrap().contains("Rate=4"));
        }
        #[cfg(feature = "desktop")]
        assert!(history(&s, "Game.ini").unwrap().iter().any(|(_, text)| text.contains("Rate=1")));
    }
    #[test]
    fn identical_newer_edit_survives_acknowledgement() {
        let mut s = Server::default();
        s.queue_file("Game.ini", "[S]".into(), true);
        s.ini_guards.insert("Game.ini".into(), "old".into());
        let old = s.clone();
        s.ini_guards.insert("Game.ini".into(), "new".into());
        s.acknowledge_files(&old);
        assert_eq!(s.pending_files, old.pending_files);
        let note = s.take_queued(&["Game.ini"]);
        assert!(s.ini_guards.is_empty());
        s.put_queued_back(note);
        assert_eq!(s.ini_guards["Game.ini"], "new");
    }

    #[test]
    fn large_guard_uses_compressed_v2_envelope_and_rebases_cleanly() {
        let root = crate::paths::TestDir::new("guarded-compressed");
        let mut s = Server {
            folder: root.to_string_lossy().into_owned(),
            endpoint: config::new_id(),
            ..Server::default()
        };
        std::fs::create_dir_all(s.ini_dir()).unwrap();
        let small_guard = capture(&s, "Game.ini", "[S]\r\nRate=2\r\n", Some(b"[S]\r\nRate=1\r\n")).unwrap();
        assert!(!small_guard.starts_with(secure::ZIP_PREFIX));

        let mut base = String::from("[S]\r\nRate=1\r\nOther=2\r\n");
        for i in 0..2500 {
            use std::fmt::Write as _;
            let _ = write!(base, "PaddingKey{i:04}=RepeatingValueForCompressionTest\r\n");
        }
        assert!(base.len() > secure::COMPRESS_THRESHOLD);
        let mine = base.replacen("Rate=1", "Rate=4", 1);
        let path = s.ini_dir().join("Game.ini");
        std::fs::write(&path, &base).unwrap();
        let guard = capture(&s, "Game.ini", &mine, Some(base.as_bytes())).unwrap();
        assert!(guard.starts_with(secure::ZIP_PREFIX));
        assert!(guard.len() < base.len());
        assert!(
            secure::unseal_at(Some(&s.endpoint), "ini_guard", &guard).is_none(),
            "older v1 readers must fail closed on compressed guards"
        );
        s.queue_file("Game.ini", mine.clone(), true);
        s.ini_guards.insert("Game.ini".into(), guard);

        let direct = prepare(&s, "Game.ini").unwrap().unwrap();
        assert_eq!(direct.text, mine);
        direct.record(&direct.text).unwrap();
        assert!(direct.receipt.exists());
        forget_receipts(&s);
        assert!(!direct.receipt.exists());

        let shutdown = base.replacen("Other=2", "Other=8", 1);
        std::fs::write(&path, &shutdown).unwrap();
        let rebased = prepare(&s, "Game.ini").unwrap().unwrap();
        assert_eq!(rebased.text, shutdown.replacen("Rate=1", "Rate=4", 1));
    }
}
