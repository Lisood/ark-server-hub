//! Edits ARK ini files in place, keeping every line it does not touch.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::{fs, io};

/// Local settings can be much larger than a remote tool's one MiB message.
pub(crate) const MAX_LOCAL_BYTES: u64 = 64 << 20;

pub(crate) fn open_regular(path: &Path) -> io::Result<fs::File> {
    open_checked(path, false)
}

/// Keep other Windows handles from changing the archive between verification and use.
pub(crate) fn open_for_verification(path: &Path) -> io::Result<fs::File> {
    open_checked(path, true)
}

fn open_checked(path: &Path, _pin: bool) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // OPEN_REPARSE_POINT
        if _pin {
            options.share_mode(1); // FILE_SHARE_READ
        }
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other("Cannot use a file link"));
        }
    }
    if !meta.is_file() {
        return Err(io::Error::other("Expected a regular file"));
    }
    Ok(file)
}

pub(crate) fn bounded_bytes(file: impl io::Read) -> io::Result<Vec<u8>> {
    use io::Read;
    let mut bytes = Vec::new();
    file.take(MAX_LOCAL_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_LOCAL_BYTES {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(bytes)
}

pub(crate) fn read_local(path: &Path) -> io::Result<Vec<u8>> {
    bounded_bytes(open_regular(path)?)
}

/// Text from bytes in the encodings the game and Windows tools write.
pub fn decode(bytes: &[u8]) -> String {
    let wide = |rest: &[u8], read: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = rest.chunks_exact(2).map(|pair| read([pair[0], pair[1]])).collect();
        String::from_utf16_lossy(&units)
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return wide(rest, u16::from_le_bytes);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return wide(rest, u16::from_be_bytes);
    }
    String::from_utf8_lossy(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)).into_owned()
}

/// A rewrite must not discard bytes from an encoding we can't interpret.
pub(crate) fn encoding(bytes: &[u8]) -> &'static str {
    match bytes {
        [0xff, 0xfe, ..] => "UTF-16 LE",
        [0xfe, 0xff, ..] => "UTF-16 BE",
        [0xef, 0xbb, 0xbf, ..] => "UTF-8 BOM",
        _ => "UTF-8",
    }
}

pub(crate) fn decode_checked(bytes: &[u8]) -> io::Result<String> {
    let invalid = || {
        io::Error::new(io::ErrorKind::InvalidData, "The text encoding cannot be read without losing characters; the file was not changed. Convert it to UTF-8 in a text editor first.")
    };
    let wide = |rest: &[u8], read: fn([u8; 2]) -> u16| {
        if !rest.len().is_multiple_of(2) {
            return Err(invalid());
        }
        let units: Vec<_> = rest.chunks_exact(2).map(|pair| read([pair[0], pair[1]])).collect();
        String::from_utf16(&units).map_err(|_| invalid())
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return wide(rest, u16::from_le_bytes);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return wide(rest, u16::from_be_bytes);
    }
    std::str::from_utf8(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes))
        .map(str::to_owned)
        .map_err(|_| invalid())
}

/// As `decode_checked`, but text with no encoding mark that isn't UTF-8 is read as Windows-1252, which
/// older editors save in and which has a letter for every byte.
pub(crate) fn decode_ansi(bytes: &[u8]) -> io::Result<String> {
    decode_checked(bytes).or_else(|error| {
        if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) || bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            return Err(error);
        }
        Ok(ansi(bytes))
    })
}

const ANSI_HIGH: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–',
    '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
];

fn ansi(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| {
            if (0x80..0xa0).contains(byte) {
                ANSI_HIGH[usize::from(*byte) - 0x80]
            } else {
                char::from(*byte)
            }
        })
        .collect()
}

/// Shown as a file's encoding when only an explicit, reviewed conversion can make it editable.
pub(crate) const LEGACY: &str = "Not UTF-8";

/// Unmarked text that isn't UTF-8 and has no NUL: the only bytes a Windows-1252 conversion is offered for.
pub(crate) fn is_legacy(bytes: &[u8]) -> bool {
    encoding(bytes) == "UTF-8" && std::str::from_utf8(bytes).is_err() && !bytes.contains(&0)
}

/// A line a Windows-1252 reading had to interpret, for the person converting to check.
pub(crate) struct LegacyLine {
    pub(crate) line: usize,
    pub(crate) text: String,
    /// Holds a byte Windows-1252 gives no character.
    pub(crate) undefined: bool,
    /// Its bytes are also valid UTF-8, so part of the file may already be UTF-8 and would be garbled.
    pub(crate) utf8: bool,
}

/// What reading the whole file as Windows-1252 gives. Nothing is written.
pub(crate) struct Legacy {
    pub(crate) text: String,
    /// How many lines hold a byte outside ASCII.
    pub(crate) count: usize,
    pub(crate) undefined: usize,
    pub(crate) utf8: usize,
    /// The first `LEGACY_LINES` of them.
    pub(crate) lines: Vec<LegacyLine>,
}

pub(crate) const LEGACY_LINES: usize = 200;

pub(crate) fn legacy_preview(bytes: &[u8]) -> Option<Legacy> {
    if !is_legacy(bytes) {
        return None;
    }
    let mut found = Legacy {
        text: ansi(bytes),
        count: 0,
        undefined: 0,
        utf8: 0,
        lines: Vec::new(),
    };
    for (at, row) in bytes.split(|byte| *byte == b'\n').enumerate() {
        if row.is_ascii() {
            continue;
        }
        let undefined = row.iter().any(|byte| matches!(byte, 0x81 | 0x8d | 0x8f | 0x90 | 0x9d));
        let utf8 = std::str::from_utf8(row).is_ok();
        found.count += 1;
        found.undefined += usize::from(undefined);
        found.utf8 += usize::from(utf8);
        if found.lines.len() < LEGACY_LINES {
            found.lines.push(LegacyLine {
                line: at + 1,
                text: ansi(row).trim_end_matches('\r').chars().take(240).collect(),
                undefined,
                utf8,
            });
        }
    }
    Some(found)
}

/// Keep the encoding (including its BOM) after an edit to successfully decoded text.
pub(crate) fn encode_like(original: &[u8], text: &str) -> Vec<u8> {
    for (bom, encode) in [
        ([0xFF, 0xFE], u16::to_le_bytes as fn(u16) -> [u8; 2]),
        ([0xFE, 0xFF], u16::to_be_bytes),
    ] {
        if original.starts_with(&bom) {
            return bom.into_iter().chain(text.encode_utf16().flat_map(encode)).collect();
        }
    }
    let mut bytes = Vec::new();
    if original.starts_with(&[0xEF, 0xBB, 0xBF]) {
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    bytes.extend_from_slice(text.as_bytes());
    bytes
}

/// Gives `out`, written with plain line breaks, the line breaks `original` used, so an edit to a
/// Windows-style file doesn't rewrite every line.
fn keep_endings(original: &str, out: String) -> String {
    if original.contains("\r\n") {
        out.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        out
    }
}

/// Treat CRLF as a single line ending and a lone CR as an assignment boundary.
/// Keep the original bytes for single-key edits, redaction and portable backups.
pub(crate) fn rows(mut text: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let end = text
            .find(['\r', '\n'])
            .map_or(text.len(), |i| i + 1 + usize::from(text[i..].starts_with("\r\n")));
        let (row, rest) = text.split_at(end);
        text = rest;
        Some(row)
    })
}

fn lines_of(text: &str) -> impl Iterator<Item = &str> {
    rows(text).map(|row| row.trim_end_matches(['\r', '\n']))
}

/// The two files the game rewrites on its own, in the order they're locked.
pub const LOCKED_FILES: [&str; 2] = ["Game.ini", "GameUserSettings.ini"];

fn set_readonly(path: &Path, on: bool) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_file() || crate::paths::is_reparse(&meta) {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(file) = open_regular(path) else {
            return;
        };
        let Ok(opened) = file.metadata() else {
            return;
        };
        let mut permissions = opened.permissions();
        if permissions.readonly() != on {
            let mode = permissions.mode();
            permissions.set_mode(if on { mode & !0o222 } else { mode | 0o200 });
            if let Err(error) = file.set_permissions(permissions) {
                let action = if on { "locked" } else { "unlocked" };
                crate::engine::write_app_log("app", &format!("{} couldn't be {action}: {error}", path.display()));
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut permissions = meta.permissions();
        if permissions.readonly() != on {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = permissions.mode();
                permissions.set_mode(if on { mode & !0o222 } else { mode | 0o200 });
            }
            #[cfg(not(unix))]
            permissions.set_readonly(on);
            if let Err(error) = fs::set_permissions(path, permissions) {
                let action = if on { "locked" } else { "unlocked" };
                crate::engine::write_app_log("app", &format!("{} couldn't be {action}: {error}", path.display()));
            }
        }
    }
}

/// Locks or unlocks both ini files in `dir` so the running game can't overwrite them.
/// A missing file or a refusal is skipped, as the lock is only a safeguard.
pub fn set_locked(dir: &Path, locked: bool) {
    if crate::paths::reject_reparse_root(dir).is_err() {
        return;
    }
    for name in LOCKED_FILES {
        let file = dir.join(name);
        if crate::paths::ensure_inside(&file, dir).is_ok() && crate::paths::reject_reparse_beneath(&file, dir).is_ok() {
            set_readonly(&file, locked);
        }
    }
}

/// Runs a write to `path` that a read-only file would refuse, and puts the lock back after.
pub fn unlocked<T>(path: &Path, write: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let was_locked = fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !crate::paths::is_reparse(&m) && m.permissions().readonly());
    if was_locked {
        set_readonly(path, false);
    }
    let result = write();
    if was_locked {
        set_readonly(path, true);
    }
    result
}

/// Replaces a file like `atomic_write`, writing through a lock if the file has one.
/// Refuses to write over an ANSI file with text that `decode` had to damage, as the characters it
/// couldn't read would be saved as U+FFFD and lost.
/// A file linked to others becomes this server's own copy, with a line in the log: writing through the link would
/// put this server's passwords and ports into the others.
pub fn write_unlocked(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_unlocked_with(path, bytes, || crate::config::atomic_write(path, bytes))
}

pub(crate) fn write_unlocked_with(path: &Path, bytes: &[u8], publish: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let linked = crate::paths::is_linked_file(path).unwrap_or(false);
    let damaged = std::str::from_utf8(bytes).is_ok_and(|text| text.contains('\u{FFFD}'));
    if damaged
        && read_local(path).is_ok_and(|old| {
            !old.starts_with(&[0xFF, 0xFE])
                && !old.starts_with(&[0xFE, 0xFF])
                && std::str::from_utf8(old.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&old)).is_err()
        })
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} isn't saved as UTF-8 and has characters that can't be kept, so it wasn't changed. Save it as UTF-8 in a text editor first.", path.file_name().map_or_else(|| "The file".into(), |n| n.to_string_lossy()))));
    }
    unlocked(path, publish)?;
    if linked {
        crate::engine::write_app_log(
            "app",
            &format!(
                "{} was a link shared with another file and is now a copy of its own. The other file is as it was.",
                path.display()
            ),
        );
    }
    Ok(())
}

/// Drops every `key` line except one holding `value`, as a stale copy can override the right one. Only
/// `section`, [SessionSettings] and the lines before any section are looked at: another section, such as a
/// mod's, has its own. The last in `section` is kept, or failing that the last of those. Returns the text
/// and how many lines went.
pub fn keep_one(text: &str, section: &str, key: &str, value: &str) -> (String, usize) {
    let is_key = |line: &str| line.split_once('=').is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case(key));
    let lines: Vec<&str> = lines_of(text).collect();
    let mut current = "";
    // Each such line that counts, and whether it's in `section`.
    let mut found: Vec<(usize, bool)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let tidy = line.trim();
        if tidy.starts_with('[') && tidy.ends_with(']') {
            current = tidy[1..tidy.len() - 1].trim();
        } else if is_key(line)
            && (current.is_empty() || current.eq_ignore_ascii_case(section) || current.eq_ignore_ascii_case("SessionSettings"))
        {
            found.push((i, current.eq_ignore_ascii_case(section)));
        }
    }
    let holds_value = |i: usize| lines[i].split_once('=').is_some_and(|(_, held)| held.trim() == value);
    let keep = found
        .iter()
        .rev()
        .find(|(i, own)| *own && holds_value(*i))
        .or_else(|| found.iter().rev().find(|(i, _)| holds_value(*i)))
        .map(|(i, _)| *i);
    let stray: HashSet<usize> = found.iter().map(|(i, _)| *i).filter(|i| Some(*i) != keep).collect();
    if stray.is_empty() {
        return (text.to_string(), 0);
    }
    let kept = lines
        .iter()
        .enumerate()
        .filter(|(i, _)| !stray.contains(i))
        .map(|(_, line)| format!("{line}\n"));
    (keep_endings(text, kept.collect()), stray.len())
}

#[derive(Default)]
pub(crate) struct Assignments<'a> {
    pub(crate) repeated: bool,
    // Operator, trimmed value, and display line. Unreal list operators act on the same key.
    pub(crate) values: Vec<(&'a str, &'a str, &'a str)>,
}

pub(crate) fn assignments<'a>(text: &'a str, repeatable: &[String]) -> BTreeMap<(String, String), Assignments<'a>> {
    let mut found = BTreeMap::<_, Assignments<'_>>::new();
    let mut section = String::new();
    for line in lines_of(text).map(str::trim) {
        if line.starts_with('[') && line.ends_with(']') {
            section = section_of(line).trim().to_ascii_lowercase();
            continue;
        }
        let Some((key, value)) = line.split_once('=').filter(|_| !line.starts_with([';', '#'])) else {
            continue;
        };
        let key = key.trim();
        let (operator, name) = if key.starts_with(['+', '-', '.', '!']) {
            key.split_at(1)
        } else {
            ("", key)
        };
        if name.is_empty() {
            continue;
        }
        let entry = found.entry((section.clone(), name.to_ascii_lowercase())).or_default();
        entry.repeated |= is_list_entry(key, value)
            || REPEATABLE.iter().any(|r| r.eq_ignore_ascii_case(name))
            || repeatable.iter().any(|r| r.eq_ignore_ascii_case(name));
        entry.values.push((operator, value.trim(), line));
    }
    found
}

/// Effective changes per section: the last scalar value, or the ordered, duplicate-preserving
/// sequence of repeated assignments. Secrets stay out of the console and log.
pub fn changed_lines(old: &str, new: &str, repeatable: &[String]) -> Vec<String> {
    let before = assignments(old, repeatable);
    let after = assignments(new, repeatable);
    let keys: std::collections::BTreeSet<_> = before.keys().chain(after.keys()).collect();
    let (mut removed, mut added) = (Vec::new(), Vec::new());
    let same = |a: &(&str, &str, &str), b: &(&str, &str, &str)| (a.0, a.1) == (b.0, b.1);
    for key in keys {
        let (old, new) = (before.get(key), after.get(key));
        let repeated = old.is_some_and(|e| e.repeated) || new.is_some_and(|e| e.repeated);
        let (mut old, mut new) = (
            old.map_or(&[][..], |e| e.values.as_slice()),
            new.map_or(&[][..], |e| e.values.as_slice()),
        );
        if !repeated {
            old = &old[old.len().saturating_sub(1)..];
            new = &new[new.len().saturating_sub(1)..];
        }
        let prefix = old.iter().zip(new).take_while(|(a, b)| same(a, b)).count();
        (old, new) = (&old[prefix..], &new[prefix..]);
        let suffix = old.iter().rev().zip(new.iter().rev()).take_while(|(a, b)| same(a, b)).count();
        removed.extend(
            old[..old.len() - suffix]
                .iter()
                .map(|(_, _, line)| format!("- {}", hide_secret(line))),
        );
        added.extend(
            new[..new.len() - suffix]
                .iter()
                .map(|(_, _, line)| format!("+ {}", hide_secret(line))),
        );
    }
    removed.extend(added);
    removed
}

/// Checks the whole line, as a secret can sit inside a value. Hiding too much does no harm here.
fn hide_secret(line: &str) -> String {
    let lower = line.to_lowercase();
    // A link can carry its credential in its path, as a webhook's does.
    if !["pass", "pwd", "token", "secret", "key", "auth", "webhook", "://"]
        .iter()
        .any(|word| lower.contains(word))
    {
        return line.to_string();
    }
    line.split_once('=')
        .map_or_else(|| "(hidden line)".to_string(), |(key, _)| format!("{key}=(hidden)"))
}

/// Settings in user-facing change messages never print secret keys' values or token-bearing URLs.
pub(crate) fn hidden_setting(key: &str, value: &str) -> bool {
    let line = format!("{key}={value}");
    hide_secret(&line) != line
}

/// Reads a text file. A missing file is empty, but any other failure is an error, so callers
/// can't mistake a file they failed to read for an empty one and write over it.
pub fn read_text(path: &Path) -> io::Result<String> {
    match read_local(path) {
        Ok(bytes) => Ok(decode(&bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    }
}

/// Reads a file the user chose, which must be there: unlike `read_text`, a missing file is an error, so a source
/// that vanished can't be taken for an empty one and written over a real file.
pub fn read_existing(path: &Path) -> io::Result<String> {
    read_local(path).map(|bytes| decode(&bytes))
}

fn section_of(line: &str) -> &str {
    line.trim_matches(|c| c == '[' || c == ']')
}

/// The trimmed lines inside every matching section, excluding headers.
pub(crate) fn in_section<'a>(text: &'a str, section: &'a str) -> impl Iterator<Item = &'a str> {
    let mut inside = false;
    lines_of(text).map(str::trim).filter(move |line| {
        if line.starts_with('[') {
            inside = section_of(line).eq_ignore_ascii_case(section);
            return false;
        }
        inside
    })
}

/// Value of `key` inside `[section]`, compared case-insensitively.
pub fn get(text: &str, section: &str, key: &str) -> Option<String> {
    // The game uses the last copy of a key.
    in_section(text, section)
        .filter_map(|line| line.split_once('='))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case(key))
        .last()
        .map(|(_, value)| value.trim().to_string())
}

/// Sets `key` in `[section]`, adding the line or the section when missing.
/// When the section or key repeats, the last copy is changed, as that is the one `get` and the
/// game read. A line break in `value` would start a new setting, so it becomes a space.
pub fn set(text: &str, section: &str, key: &str, value: &str) -> String {
    let value = value.replace(['\r', '\n'], " ");
    place(text, section, Some(key), &[format!("{key}={value}")])
}

/// Puts `new` in `[section]`: over the last line of `key` when there is one, otherwise after the
/// section's last setting, adding the section when missing.
fn place(text: &str, section: &str, key: Option<&str>, new: &[String]) -> String {
    let mut lines: Vec<&str> = rows(text).collect();
    let mut inside = false;
    let mut first_done = false;
    let mut end = None;
    let mut existing = None;
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.starts_with('[') {
            first_done |= inside;
            inside = section_of(t).eq_ignore_ascii_case(section);
            if inside && !first_done {
                end = Some(i + 1);
            }
        } else if inside {
            if let (Some(key), Some((k, _))) = (key, t.split_once('=')) {
                if k.trim().eq_ignore_ascii_case(key) {
                    existing = Some(i);
                }
            }
            if !t.is_empty() && !first_done {
                end = Some(i + 1);
            }
        }
    }
    if let (Some(i), [line]) = (existing, new) {
        let old = lines[i];
        let ending = if old.ends_with("\r\n") {
            "\r\n"
        } else if old.ends_with('\n') {
            "\n"
        } else if old.ends_with('\r') {
            "\r"
        } else {
            ""
        };
        let replacement = format!("{line}{ending}");
        lines[i] = &replacement;
        return lines.concat();
    }
    let ending = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let at = end.unwrap_or(lines.len());
    let mut out = lines[..at].concat();
    if !out.is_empty() && !out.ends_with(['\r', '\n']) {
        out.push_str(ending);
    }
    if end.is_none() {
        if lines.last().is_some_and(|l| !l.trim().is_empty()) {
            out.push_str(ending);
        }
        out.push_str(&format!("[{section}]{ending}"));
    }
    for line in new {
        out.push_str(line);
        out.push_str(ending);
    }
    out.extend(lines[at..].iter().copied());
    out
}

/// One setting of a file, as offered for copying to other servers: all its lines in `section`.
/// A `list` setting repeats by design, so a copy adds its lines rather than replacing them.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub section: String,
    pub key: String,
    pub lines: Vec<String>,
    pub list: bool,
}

/// The settings in a file, in order of first appearance. A key that repeats in a section is one
/// entry. Comments, the `[Beacon]` section and `ManagedKeys` are left out, as those belong to
/// another tool.
#[cfg(test)]
pub fn entries(text: &str) -> Vec<Entry> {
    let built_in: Vec<String> = REPEATABLE.iter().map(|s| (*s).to_string()).collect();
    entries_with(text, &built_in)
}

/// As `entries`, with `repeatable` as the keys that repeat by name, which the user can change under App settings.
pub fn entries_with(text: &str, repeatable: &[String]) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    let mut section = String::new();
    for line in lines_of(text).map(str::trim) {
        if line.starts_with('[') {
            section = section_of(line).to_string();
            continue;
        }
        let Some((key, value)) = line
            .split_once('=')
            .filter(|_| !line.starts_with([';', '#']) && !section.is_empty())
        else {
            continue;
        };
        let key = key.trim();
        if section.eq_ignore_ascii_case("Beacon") || key.eq_ignore_ascii_case("ManagedKeys") {
            continue;
        }
        let list = is_list_entry(key, value) || repeatable.iter().any(|r| r.eq_ignore_ascii_case(key));
        match out
            .iter_mut()
            .find(|e| e.section.eq_ignore_ascii_case(&section) && e.key.eq_ignore_ascii_case(key))
        {
            Some(e) => {
                e.list |= list;
                e.lines.push(line.to_string());
            }
            None => out.push(Entry {
                section: section.clone(),
                key: key.to_string(),
                lines: vec![line.to_string()],
                list,
            }),
        }
    }
    out
}

/// Writes just the picked settings into `target`, leaving every other line alone. A plain setting
/// takes the source's last value, replacing the target's or being added. A list setting adds the
/// lines the target's section lacks and keeps the ones it has, except an ordered one, whose lines
/// replace the target's, as the place of each line is what gives it meaning.
pub fn copy_into(target: &str, picked: &[Entry]) -> String {
    let mut text = target.to_string();
    for e in picked {
        if e.list && ORDERED_LISTS.iter().any(|k| k.eq_ignore_ascii_case(&e.key)) {
            text = replace_all(&text, &e.section, &e.key, &e.lines);
        } else if e.list {
            let have: HashSet<&str> = in_section(&text, &e.section).collect();
            // Repeats within the source stay, as engram points per level repeat the same value.
            let missing: Vec<String> = e.lines.iter().filter(|l| !have.contains(l.as_str())).cloned().collect();
            if !missing.is_empty() {
                text = place(&text, &e.section, None, &missing);
            }
        } else if let Some((_, value)) = e.lines.last().and_then(|l| l.split_once('=')) {
            text = set(&text, &e.section, &e.key, value.trim());
        }
    }
    text
}

fn key_starts(line: &str, prefix: &str) -> bool {
    line.split_once('=').is_some_and(|(key, _)| {
        key.trim()
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    })
}

/// Every `key=value` line in `section` whose key starts with `prefix`, in file order.
pub fn pairs(text: &str, section: &str, prefix: &str) -> Vec<(String, String)> {
    in_section(text, section)
        .filter(|line| key_starts(line, prefix))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
        .collect()
}

/// Swaps every line in `section` whose key starts with `prefix` for `new`, which goes after the
/// section's last setting. Every other line stays as it is.
pub fn replace_all(text: &str, section: &str, prefix: &str, new: &[String]) -> String {
    let mut inside = false;
    let kept: Vec<&str> = lines_of(text)
        .filter(|line| {
            let tidy = line.trim();
            if tidy.starts_with('[') {
                inside = section_of(tidy).eq_ignore_ascii_case(section);
            }
            !(inside && key_starts(tidy, prefix))
        })
        .collect();
    if new.is_empty() && kept.len() == lines_of(text).count() {
        return text.to_string();
    }
    let rest = if kept.is_empty() { String::new() } else { kept.join("\n") + "\n" };
    let out = if new.is_empty() { rest } else { place(&rest, section, None, new) };
    keep_endings(text, out)
}

/// Takes every line of `key` out of `[section]`, matching the name exactly and ignoring case, so
/// the game uses its own default again.
/// Other sections, comments and the rest of the file stay. Returns the text and how many lines went.
pub fn remove_key(text: &str, section: &str, key: &str) -> (String, usize) {
    remove_matching_values(text, section, key, |_| true)
}

pub(crate) fn remove_matching_values(text: &str, section: &str, key: &str, matches: impl Fn(&str) -> bool) -> (String, usize) {
    let mut inside = false;
    let mut removed = 0;
    let left = rows(text)
        .filter(|row| {
            let tidy = row.trim();
            if tidy.starts_with('[') {
                inside = section_of(tidy).eq_ignore_ascii_case(section);
                return true;
            }
            let hit = inside
                && tidy
                    .split_once('=')
                    .is_some_and(|(name, value)| name.trim().eq_ignore_ascii_case(key) && matches(value.trim()));
            removed += usize::from(hit);
            !hit
        })
        .collect();
    (left, removed)
}

/// How many lines of `key` `[section]` holds, the number `remove_key` would take out, counted
/// without building the new text so it is cheap enough to ask on every frame.
pub fn count_key(text: &str, section: &str, key: &str) -> usize {
    in_section(text, section)
        .filter(|line| line.split_once('=').is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case(key)))
        .count()
}

/// What adding a setting did to the file.
#[derive(Debug, PartialEq)]
pub enum Added {
    New,
    /// The setting was there with another value, which this replaced.
    Replaced(String),
    /// The file already held exactly this.
    Unchanged,
}

/// Why a section, name and value can't be written as a setting, in words for the person typing them.
pub fn check_new(section: &str, key: &str, value: &str) -> Result<(), &'static str> {
    let (section, key, value) = (section.trim(), key.trim(), value.trim());
    let broken = |text: &str| text.contains(['\r', '\n']);
    if section.is_empty() {
        return Err("Type the section name, the part in square brackets.");
    }
    if section.contains(['[', ']', '=']) || broken(section) {
        return Err("The section name is written without brackets, equals signs or line breaks.");
    }
    if key.is_empty() {
        return Err("Type the setting name.");
    }
    if key.contains('=') || key.contains(char::is_whitespace) || key.starts_with([';', '[']) {
        return Err("A setting name has no spaces or equals sign and doesn't start with a semicolon.");
    }
    if value.is_empty() {
        return Err("Type a value for the setting.");
    }
    if broken(value) {
        return Err("The value has to fit on one line.");
    }
    Ok(())
}

/// The section names in a file, in order of first appearance and without repeats. `[Beacon]` is
/// left out, as it belongs to another tool.
pub fn sections(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in lines_of(text).map(str::trim).filter(|l| l.starts_with('[') && l.ends_with(']')) {
        let name = section_of(line);
        if !name.trim().is_empty() && !name.eq_ignore_ascii_case("Beacon") && !out.iter().any(|s| s.eq_ignore_ascii_case(name)) {
            out.push(name.to_string());
        }
    }
    out
}

/// Whether a line of this name and value is one of a list, so a new one goes beside the others
/// instead of replacing them.
pub fn repeats(key: &str, value: &str) -> bool {
    is_list_entry(key, value) || REPEATABLE.iter().any(|r| r.eq_ignore_ascii_case(key))
}

/// Adds a setting the app doesn't list from a pasted line.
/// A plain setting replaces the file's copy. A list line, such as an override in brackets, is added
/// beside the others unless the file already has that exact line. Run `check_new` first.
pub fn add_setting(text: &str, section: &str, key: &str, value: &str) -> (String, Added) {
    let (section, key, value) = (section.trim(), key.trim(), value.trim());
    if repeats(key, value) {
        let line = format!("{key}={value}");
        let held = in_section(text, section).any(|l| {
            l.eq_ignore_ascii_case(&line)
                || l.split_once('=')
                    .is_some_and(|(k, v)| k.trim().eq_ignore_ascii_case(key) && v.trim().eq_ignore_ascii_case(value))
        });
        return if held {
            (text.to_string(), Added::Unchanged)
        } else {
            (place(text, section, None, &[line]), Added::New)
        };
    }
    match get(text, section, key) {
        Some(old) if old == value => (text.to_string(), Added::Unchanged),
        Some(old) => (set(text, section, key, value), Added::Replaced(old)),
        None => (set(text, section, key, value), Added::New),
    }
}

/// What a settings file holds after a reset: Game.ini keeps its section header, and an empty
/// GameUserSettings.ini is filled with a new server's starting settings at the next start.
pub fn fresh_text(file: &str) -> &'static str {
    if file.eq_ignore_ascii_case("Game.ini") {
        "[/script/shootergame.shootergamemode]\n"
    } else {
        ""
    }
}

/// Resets both settings files to what a new server starts with.
/// A backup of the files that exist is zipped into `folder` first, and nothing is written if that
/// fails, so a file whose partner is missing is still kept. Returns the backup, or `None` when
/// neither file existed so there was nothing to keep.
/// `before_write` can keep waiting edits beside the safety ZIP. The caller prunes only after
/// its own commit, so failures don't delete prior backups or their waiting edits.
pub(crate) fn reset_all_with(
    dir: &Path,
    folder: &Path,
    before_write: impl FnOnce(Option<&Path>) -> io::Result<()>,
) -> io::Result<Option<std::path::PathBuf>> {
    let files = [
        ("GameUserSettings.ini", dir.join("GameUserSettings.ini")),
        ("Game.ini", dir.join("Game.ini")),
    ];
    let present: Vec<_> = files.iter().filter(|(_, path)| path.is_file()).cloned().collect();
    let backup = if present.is_empty() {
        None
    } else {
        crate::backup::create_settings(&present, folder, usize::MAX)?
    };
    before_write(backup.as_deref())?;
    fs::create_dir_all(dir)?;
    for (name, path) in &files {
        write_unlocked(path, fresh_text(name).as_bytes())?;
    }
    Ok(backup)
}

/// Ends the error of `rollback_on_error` that couldn't put everything back.
pub(crate) const CHECK_BACKUP: &str = "; check the safety backup";

/// Undo a partial replacement (including files that did not exist) if its write or queue commit
/// fails. Reading the originals is mandatory; an unreadable one must never be treated as absent.
pub(crate) fn rollback_on_error<T>(dir: &Path, files: &[&str], replace: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let read = |path: &Path| match read_local(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    };
    let before = files
        .iter()
        .map(|name| {
            let path = dir.join(name);
            let bytes = read(&path)?;
            Ok((path, bytes))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let error = match replace() {
        Ok(result) => return Ok(result),
        Err(error) => error,
    };
    let mut failed = false;
    for (path, bytes) in before {
        let back = match (read(&path), bytes) {
            (Ok(now), original) if now == original => Ok(()),
            (_, Some(original)) => unlocked(&path, || crate::config::atomic_write(&path, &original)),
            (_, None) => unlocked(&path, || fs::remove_file(&path)),
        };
        failed |= back.is_err();
    }
    if failed {
        Err(io::Error::other(format!(
            "{error}. Not every original settings file could be put back{CHECK_BACKUP}"
        )))
    } else {
        Err(error)
    }
}

/// Settings that are meant to repeat, so they never count as duplicates.
pub const REPEATABLE: [&str; 5] = [
    "LastJoinedSessionPerCategory",
    "Customconfig",
    "NPCReplacements",
    "ConfigOverrideItemMaxQuantity",
    "ConfigAddNPCSpawnEntriesContainer",
];

/// Game.ini settings that repeat with plain values: one line per player level, item or creature.
const PLAIN_LISTS: [&str; 5] = [
    "OverridePlayerLevelEngramPoints",
    "ExcludeItemIndices",
    "PreventDinoTameClassNames",
    "PreventTransferForClassNames",
    "PreventBreedingForClassNames",
];

/// Lists in `PLAIN_LISTS` where a line's place counts: engram points are one line per player level, in
/// order, so a copy mustn't skip a repeated value or leave the target's old lines mixed in.
const ORDERED_LISTS: [&str; 1] = ["OverridePlayerLevelEngramPoints"];

/// Explicit list marks, known plain lists, and structured values such as crafting costs can repeat.
/// Keep the conservative fallback for unfamiliar bracketed keys, but a known ARK stat index is a
/// scalar slot, not another item to append.
fn is_list_entry(name: &str, value: &str) -> bool {
    name.starts_with(['+', '-', '.', '!'])
        || (!indexed_stat(name)
            && (name.contains('[') || value.trim_start().starts_with('(') || PLAIN_LISTS.iter().any(|k| k.eq_ignore_ascii_case(name))))
}

fn indexed_stat(name: &str) -> bool {
    name.strip_suffix(']')
        .and_then(|name| name.rsplit_once('['))
        .is_some_and(|(base, index)| {
            !index.is_empty()
                && index.bytes().all(|b| b.is_ascii_digit())
                && [
                    "PlayerBaseStatMultipliers",
                    "PerLevelStatsMultiplier_Player",
                    "ItemStatClamps",
                    "MutagenLevelBoost",
                    "MutagenLevelBoost_Bred",
                ]
                .into_iter()
                .chain(crate::catalog::DINO_STAT_KEYS)
                .any(|known| known.eq_ignore_ascii_case(base))
        })
}

/// Removes repeated keys within a section, keeping the last one, which is what the game uses.
#[cfg(test)]
pub fn remove_duplicates(text: &str, repeatable: &[String]) -> (String, usize) {
    let lines: Vec<&str> = lines_of(text).collect();
    let mut seen = std::collections::HashSet::new();
    let mut keep = vec![true; lines.len()];
    let mut removed = 0;
    // Each line's section, found in one pass rather than by searching upwards from every line.
    let mut section = std::rc::Rc::<str>::from("");
    let owners: Vec<std::rc::Rc<str>> = lines
        .iter()
        .map(|l| {
            if l.trim().starts_with('[') {
                section = section_of(l.trim()).to_lowercase().into();
            }
            section.clone()
        })
        .collect();
    for (i, line) in lines.iter().enumerate().rev() {
        let t = line.trim();
        // The original also excludes comments when checking for duplicate settings.
        let Some((key, value)) = t.split_once('=').filter(|_| !t.starts_with(['[', ';'])) else {
            continue;
        };
        let name = key.trim();
        if repeatable.iter().any(|r| r.eq_ignore_ascii_case(name)) || is_list_entry(name, value) {
            continue;
        }
        if !seen.insert((owners[i].clone(), name.to_lowercase())) {
            keep[i] = false;
            removed += 1;
        }
    }
    if removed == 0 {
        return (text.to_string(), 0);
    }
    let kept: Vec<&str> = lines.iter().zip(&keep).filter(|(_, k)| **k).map(|(l, _)| *l).collect();
    (keep_endings(text, kept.join("\n") + "\n"), removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset_all(dir: &Path, folder: &Path, keep: usize) -> io::Result<Option<std::path::PathBuf>> {
        let safety = reset_all_with(dir, folder, |_| Ok(()))?;
        if let Some(safety) = safety.as_deref() {
            crate::backup::prune_settings_keeping(folder, keep, Some(safety));
        }
        Ok(safety)
    }

    #[test]
    fn mixed_line_endings_keep_passwords_separate_from_ordinary_settings() {
        let ini = "[ServerSettings]\r\nDay=1\rServerPassword=local\nSpeed=2\r";
        assert_eq!(get(ini, "ServerSettings", "Day").as_deref(), Some("1"));
        let edited = set(ini, "ServerSettings", "Day", "3");
        assert_eq!(edited, ini.replace("Day=1", "Day=3"));
        let (removed, count) = remove_key(&edited, "ServerSettings", "Day");
        assert_eq!(count, 1);
        assert_eq!(get(&removed, "ServerSettings", "ServerPassword").as_deref(), Some("local"));
        assert_eq!(get(&removed, "ServerSettings", "Speed").as_deref(), Some("2"));
    }

    #[test]
    fn replacing_lines_keeps_windows_line_endings() {
        let text = "[/script/shootergame.shootergamemode]\r\nNPCReplacements=(FromClassName=\"A\",ToClassName=\"B\")\r\nOther=1\r\n";
        let out = replace_all(
            text,
            "/script/shootergame.shootergamemode",
            "NPCReplacements",
            &["NPCReplacements=(FromClassName=\"C\",ToClassName=\"\")".into()],
        );
        assert!(out.contains("ToClassName=\"\")\r\n") && out.contains("Other=1\r\n"));
        assert_eq!(out.matches('\n').count(), out.matches("\r\n").count());
    }

    #[test]
    fn stray_copies_of_a_key_are_removed_only_where_the_game_reads_them() {
        let text = "RCONPort=1\nX=1\n[ServerSettings]\nRCONPort=27020\n[sessionsettings]\nrconport=27020\nRCONPort=9\n";
        let (tidied, removed) = keep_one(text, "ServerSettings", "RCONPort", "27020");
        assert_eq!(
            tidied, "X=1\n[ServerSettings]\nRCONPort=27020\n[sessionsettings]\n",
            "the line in its own section stays"
        );
        assert_eq!(removed, 3);
        let elsewhere = "[SessionSettings]\nRCONPort=27020\nRCONPort=1\n";
        assert_eq!(
            keep_one(elsewhere, "ServerSettings", "RCONPort", "27020").0,
            "[SessionSettings]\nRCONPort=27020\n"
        );
        // A mod's own section keeps its own setting of that name, whatever it holds.
        let plugin = "[ServerSettings]\nRCONPort=1\nRCONPort=27020\n[MyPlugin]\nRCONPort=9\n[Other]\nRCONPort=27020\n";
        assert_eq!(
            keep_one(plugin, "ServerSettings", "RCONPort", "27020"),
            (
                "[ServerSettings]\nRCONPort=27020\n[MyPlugin]\nRCONPort=9\n[Other]\nRCONPort=27020\n".to_string(),
                1
            )
        );
        let clean = "[A]\r\nRCONPort=27020\r\n";
        assert_eq!(
            keep_one(clean, "ServerSettings", "RCONPort", "27020"),
            (clean.to_string(), 0),
            "a clean file is left exactly as it was"
        );
    }

    #[test]
    fn reports_real_changes_and_hides_secrets() {
        let old = "[A]\nRate=1\nServerAdminPassword=old\n\nSame=1\n";
        let new = "[A]\nRate=2\n\n\nServerAdminPassword=new\nSame=1\n";
        let changes = changed_lines(old, new, &[]);
        assert_eq!(
            changes,
            [
                "- Rate=1",
                "- ServerAdminPassword=(hidden)",
                "+ Rate=2",
                "+ ServerAdminPassword=(hidden)"
            ]
        );
        assert!(
            changed_lines("A=1\nB=2\n", "\nB=2\nA=1\n\n", &[]).is_empty(),
            "blank and moved lines aren't changes"
        );
        assert_eq!(hide_secret("Url=\"https://x?token=abc\""), "Url=(hidden)");
        assert_eq!(hide_secret("api_key=abc"), "api_key=(hidden)");
        assert_eq!(hide_secret("[token abc]"), "(hidden line)");
        // A webhook link is a credential whatever its key is called.
        assert_eq!(hide_secret("ChatLink=https://discord.com/api/webhooks/1/abc"), "ChatLink=(hidden)");
        assert_eq!(hide_secret("DiscordWebhook=1/abc"), "DiscordWebhook=(hidden)");
        assert!(hidden_setting("ChatLink", "https://discord.com/api/webhooks/1/abc") && !hidden_setting("Rate", "2"));
    }

    #[test]
    fn files_decode_and_the_last_copy_of_a_key_wins() {
        assert_eq!(decode(&[0xEF, 0xBB, 0xBF, b'[', b'a', b']']), "[a]");
        assert_eq!(decode(&[0xFF, 0xFE, b'[', 0, b']', 0]), "[]");
        assert_eq!(decode(&[0xFE, 0xFF, 0, b'[', 0, b']']), "[]");
        assert_eq!(decode(&[b'a', 0xE9]), "a\u{FFFD}");
        let text = "[S]\nK=1\nK=2\n";
        assert_eq!(get(text, "S", "K").as_deref(), Some("2"));
        assert_eq!(set(text, "S", "K", "3"), "[S]\nK=1\nK=3\n");
        assert_eq!(read_text(Path::new("no-such-file.ini")).unwrap(), "");
    }

    #[test]
    fn replaces_only_inside_the_section() {
        let out = set("[A]\nX=1\n[B]\nX=2\n", "B", "X", "9");
        assert_eq!(get(&out, "A", "X").as_deref(), Some("1"));
        assert_eq!(get(&out, "B", "X").as_deref(), Some("9"));
    }

    #[test]
    fn duplicates_keep_the_last_value_and_spare_repeatable_keys() {
        let repeatable: Vec<String> = REPEATABLE.iter().map(|s| (*s).to_string()).collect();
        let (out, removed) = remove_duplicates("[A]\nX=1\nX=2\nCustomconfig=a\nCustomconfig=b\n[B]\nX=3\n", &repeatable);
        assert_eq!(removed, 1);
        assert_eq!(get(&out, "A", "X").as_deref(), Some("2"));
        assert_eq!(get(&out, "B", "X").as_deref(), Some("3"));
        assert_eq!(out.matches("Customconfig").count(), 2);
        // With nothing to remove, the text is left exactly as it was.
        for text in ["", "[A]\nX=1", "[A]\r\nX=1\nY=2"] {
            assert_eq!(remove_duplicates(text, &repeatable), (text.to_string(), 0));
        }
    }

    #[test]
    fn adds_missing_key_and_section() {
        let out = set("[A]\nX=1\n", "A", "Y", "2");
        assert_eq!(get(&out, "A", "Y").as_deref(), Some("2"));
        let out = set(&out, "C", "Z", "3");
        assert_eq!(get(&out, "C", "Z").as_deref(), Some("3"));
    }

    #[test]
    fn list_entries_are_never_duplicates() {
        let text = "[/script/shootergame.shootergamemode]\n+X=1\n+X=2\nConfigOverrideItemCraftingCosts=(ItemClassString=\"A\")\nConfigOverrideItemCraftingCosts=(ItemClassString=\"B\")\nY=1\nY=2\n;Note=a\n;Note=b\n";
        let (out, removed) = remove_duplicates(text, &[]);
        assert_eq!(removed, 1, "only the plain setting repeats");
        assert_eq!(out.matches("+X=").count(), 2);
        assert_eq!(out.matches("ConfigOverrideItemCraftingCosts").count(), 2);
        let levels = "[/script/shootergame.shootergamemode]\nOverridePlayerLevelEngramPoints=8\nOverridePlayerLevelEngramPoints=8\noverrideplayerlevelengrampoints=10\n";
        assert_eq!(
            remove_duplicates(levels, &[]),
            (levels.to_string(), 0),
            "one line per level, so none are repeats"
        );
        let copied = copy_into("", &entries(levels));
        assert_eq!(
            copied.matches("=8").count(),
            2,
            "every level is copied, also ones with the same points"
        );
    }

    #[test]
    fn a_repeated_section_changes_the_copy_the_game_reads() {
        let out = set("[A]\nX=1\n[B]\nZ=0\n[A]\nX=2\n", "A", "X", "9");
        assert_eq!(get(&out, "A", "X").as_deref(), Some("9"));
        assert!(out.contains("X=1"), "the earlier copy is left alone");
        let out = set("[A]\nX=1\n[A]\nY=2\n", "A", "Z", "3");
        assert!(out.starts_with("[A]\nX=1\nZ=3\n"), "a new key goes in the first copy");
    }

    #[test]
    fn a_line_break_cannot_add_a_setting() {
        let out = set("[A]\n", "A", "Message", "hi\nServerPassword=x");
        assert_eq!(get(&out, "A", "ServerPassword"), None);
    }

    #[test]
    fn picked_settings_are_the_only_lines_written() {
        let source = "[A]\nRate=2\nRate=3\nUnused=1\n[Beacon]\nX=1\n[G]\n+Add=(a)\n+Add=(b)\nManagedKeys=z\n;Note=1\n";
        let all = entries(source);
        let keys: Vec<&str> = all.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["Rate", "Unused", "+Add"], "beacon, managed keys and comments are left out");
        assert_eq!(all[0].lines.len(), 2);
        assert!(all[2].list && !all[0].list);
        let target = "[A]\nRate=1\nKeep=1\n[G]\n+Add=(a)\n";
        let out = copy_into(target, &[all[0].clone(), all[2].clone()]);
        assert_eq!(
            out, "[A]\nRate=3\nKeep=1\n[G]\n+Add=(a)\n+Add=(b)\n",
            "the last value wins, held lines stay and Unused is not copied"
        );
        assert_eq!(copy_into(&out, &[all[2].clone()]), out, "copying again adds nothing");
        assert_eq!(
            copy_into("", &[all[0].clone()]),
            "[A]\nRate=3\n",
            "a missing section and key are added"
        );
        assert_eq!(
            copy_into("[B]\nRate=1\n", &[all[0].clone()]),
            "[B]\nRate=1\n\n[A]\nRate=3\n",
            "other sections are untouched"
        );
    }

    #[test]
    fn indexed_scalars_replace_the_effective_value_for_the_exact_index() {
        let source = "[A]\nPerLevelStatsMultiplier_Player[7]=2\n";
        let target = "[A]\nPerLevelStatsMultiplier_Player[7]=2\nPerLevelStatsMultiplier_Player[8]=8\n[B]\nPerLevelStatsMultiplier_Player[7]=5\n[A]\nperlevelstatsmultiplier_player[7]=3\n";
        let picked = entries(source);
        assert!(!picked[0].list);
        let copied = copy_into(target, &picked);
        let value = |text: &str, section, key| get(text, section, key).unwrap();
        assert_eq!(value(&copied, "A", "PerLevelStatsMultiplier_Player[7]"), "2");
        assert_eq!(value(&copied, "A", "PerLevelStatsMultiplier_Player[8]"), "8");
        assert_eq!(value(&copied, "B", "PerLevelStatsMultiplier_Player[7]"), "5");
        let (deduplicated, removed) = remove_duplicates(target, &[]);
        assert_eq!(removed, 1);
        assert_eq!(value(&deduplicated, "A", "PerLevelStatsMultiplier_Player[7]"), "3");
    }

    #[test]
    fn indexed_stat_families_are_scalar_but_explicit_and_unknown_lists_still_repeat() {
        assert!(!repeats("playerbasestatmultipliers[0]", "1"));
        assert!(!repeats("PerLevelStatsMultiplier_Player[7]", "1"));
        for base in crate::catalog::DINO_STAT_KEYS {
            assert!(!repeats(&format!("{base}[11]"), "1"));
        }
        // The game's documentation indexes these other families the same way.
        for base in ["ItemStatClamps", "MutagenLevelBoost", "mutagenlevelboost_bred"] {
            assert!(!repeats(&format!("{base}[1]"), "19800"), "{base}");
        }
        let clamps = "[A]\nItemStatClamps[1]=19800\nItemStatClamps[1]=5000\n";
        assert_eq!(
            get(
                &copy_into(clamps, &entries("[A]\nItemStatClamps[1]=19800\n")),
                "A",
                "ItemStatClamps[1]"
            )
            .as_deref(),
            Some("19800")
        );
        assert_eq!(remove_duplicates(clamps, &[]), ("[A]\nItemStatClamps[1]=5000\n".to_string(), 1));
        assert!(
            repeats("+PerLevelStatsMultiplier_Player[7]", "1"),
            "an explicit list operator still wins"
        );
        assert!(repeats("OverridePlayerLevelEngramPoints", "1"));
        assert!(repeats("ConfigOverrideItemCraftingCosts", "(ItemClassString=\"A\")"));
        let text = "[A]\nModSlot[1]=1\nModSlot[1]=2\n";
        assert_eq!(remove_duplicates(text, &[]), (text.to_string(), 0));
        let target = "[A]\nModSlot[1]=3\n";
        assert_eq!(
            copy_into(target, &entries("[A]\nModSlot[1]=2\n")),
            format!("{target}ModSlot[1]=2\n")
        );
        assert_eq!(add_setting(target, "A", "ModSlot[1]", "2").1, Added::New);
        assert!(!changed_lines(text, "[A]\nModSlot[1]=2\n", &[]).is_empty());
    }

    #[test]
    fn configured_repeatable_keys_still_override_scalar_detection() {
        let name = "PerLevelStatsMultiplier_Player[7]";
        let text = format!("[A]\n{name}=1\n{name}=2\n");
        let custom = vec![name.to_ascii_lowercase()];
        let target = format!("[A]\n{name}=2\n");
        let picked = entries_with(&format!("[A]\n{name}=1\n"), &custom);
        assert!(picked[0].list);
        assert_eq!(copy_into(&target, &picked), format!("{target}{name}=1\n"));
        assert_eq!(remove_duplicates(&text, &custom), (text.clone(), 0));
        assert!(changed_lines(&text, &target, &[]).is_empty());
        assert_eq!(changed_lines(&text, &target, &custom), [format!("- {name}=1")]);
    }

    #[test]
    fn effective_ini_changes_track_assignment_order_and_list_multiplicity() {
        assert_eq!(changed_lines("[A]\nX=1\nX=2\n", "[a]\nx = 2\nx=1\n", &[]), ["- X=2", "+ x=1"]);
        assert!(
            changed_lines("[A]\nX=1\nX=2\n", "[a]\nx = 2\n", &[]).is_empty(),
            "shadowed assignments don't count"
        );
        assert!(
            !changed_lines("[A]\nX=1\n[B]\n", "[A]\n[B]\nX=1\n", &[]).is_empty(),
            "moving between sections changes the setting"
        );
        let repeatable = vec!["Example".into()];
        let before = "[A]\nExample=7\nExample=7\nExample=9\n";
        assert_eq!(changed_lines(before, "[A]\nExample=7\nExample=9\n", &repeatable), ["- Example=7"]);
        assert!(!changed_lines(before, "[A]\nExample=7\nExample=9\nExample=7\n", &repeatable).is_empty());
        assert!(!changed_lines("[A]\n+Array=x\n-Array=x\n", "[A]\n-Array=x\n+Array=x\n", &[]).is_empty());
    }

    #[test]
    fn removing_a_key_takes_only_that_key_in_that_section() {
        let text = "[A]\nRate=1\nRateExtra=5\n;Rate=9\nRate=2\n[B]\nRate=3\n";
        let (out, gone) = remove_key(text, "a", "rate");
        assert_eq!((out.as_str(), gone), ("[A]\nRateExtra=5\n;Rate=9\n[B]\nRate=3\n", 2));
        assert_eq!(remove_key(text, "A", "Missing"), (text.to_string(), 0));
        let mixed = "[A]\r\nFirst=1\n; note\r\nRate=2\r\nOther=3\rLast=4";
        assert_eq!(remove_key(mixed, "A", "Rate"), (mixed.replace("Rate=2\r\n", ""), 1));
        assert_eq!(remove_key(mixed, "A", "Last").0, mixed.replace("Last=4", ""));
        assert_eq!(
            remove_key("[A]\r\nRate=1\r\nOther=2\r\n", "A", "Rate"),
            ("[A]\r\nOther=2\r\n".to_string(), 1),
            "line endings stay"
        );
        assert_eq!(get(&out, "A", "Rate"), None, "the game falls back to its own value");
    }

    #[test]
    fn a_new_setting_is_checked_and_added_in_the_right_place() {
        assert!(check_new("ServerSettings", "MyKey", "1").is_ok());
        assert!(check_new(" ", "MyKey", "1").is_err());
        assert!(check_new("[A]", "MyKey", "1").is_err());
        assert!(check_new("A", "My Key", "1").is_err());
        assert!(check_new("A", "My=Key", "1").is_err());
        assert!(check_new("A", ";Key", "1").is_err());
        assert!(check_new("A", "Key", "  ").is_err());
        assert!(
            check_new("A", "Key", "1\n[B]\nX=2").is_err(),
            "a line break can't smuggle in another setting"
        );
        let (out, how) = add_setting("[A]\nRate=1\n[B]\nX=1\n", "A", " Extra ", " 7 ");
        assert_eq!((out.as_str(), how), ("[A]\nRate=1\nExtra=7\n[B]\nX=1\n", Added::New));
        let (out, how) = add_setting(&out, "A", "extra", "8");
        assert_eq!((get(&out, "A", "Extra").as_deref(), how), (Some("8"), Added::Replaced("7".into())));
        assert_eq!(add_setting(&out, "A", "Extra", "8").1, Added::Unchanged);
        let (out, _) = add_setting("[A]\nRate=1\n", "New", "Key", "1");
        assert_eq!(out, "[A]\nRate=1\n\n[New]\nKey=1\n", "a new section is made");
    }

    #[test]
    fn edits_keep_windows_line_endings_and_other_lines() {
        let crlf = "[A]\r\nX=1\r\n;note\r\n[B]\r\nY=2\r\n";
        for out in [
            set(crlf, "A", "X", "5"),
            set(crlf, "A", "New", "5"),
            add_setting(crlf, "B", "+List", "(a)").0,
            add_setting(crlf, "C", "Z", "1").0,
            copy_into(
                crlf,
                &[Entry {
                    section: "A".into(),
                    key: "N".into(),
                    lines: vec!["N=1".into()],
                    list: false,
                }],
            ),
            remove_duplicates("[A]\r\nX=1\r\nX=2\r\n", &[]).0,
            keep_one("[A]\r\nP=1\r\nP=2\r\n[B]\r\nQ=1\r\n", "A", "P", "2").0,
        ] {
            assert_eq!(out.matches('\n').count(), out.matches("\r\n").count(), "{out:?}");
        }
        assert_eq!(set(crlf, "A", "X", "5"), "[A]\r\nX=5\r\n;note\r\n[B]\r\nY=2\r\n");
        assert_eq!(set("[A]\nX=1\n", "A", "X", "5"), "[A]\nX=5\n", "a plain file stays plain");
    }

    #[test]
    fn counting_a_key_matches_what_removing_it_takes() {
        let text = "[A]\nRate=1\n ; Rate=3\nrate = 2\n[B]\nRate=3\n";
        assert_eq!(count_key(text, "a", "RATE"), remove_key(text, "A", "Rate").1);
        assert_eq!(count_key(text, "A", "Rate"), 2);
        assert_eq!(count_key(text, "A", "Nope"), 0);
    }

    #[test]
    fn a_list_line_with_other_spacing_is_still_the_same_line() {
        let text = "[G]\nConfigOverrideItemMaxQuantity = (ItemClassString=\"A_C\")\n";
        assert_eq!(
            add_setting(text, "G", "ConfigOverrideItemMaxQuantity", "(ItemClassString=\"A_C\")").1,
            Added::Unchanged
        );
    }

    #[test]
    fn sections_are_listed_once_in_order() {
        let text = "[B]\nA=1\n[a]\n[Beacon]\nX=1\n[b]\n[ ]\n";
        assert_eq!(sections(text), ["B", "a"], "a blank name is not a section to pick");
        assert!(repeats("NPCReplacements", "x") && repeats("+Key", "1") && repeats("Key[1]", "1") && !repeats("Rate", "1"));
    }

    #[test]
    fn a_list_line_is_added_beside_the_others() {
        let line = "ConfigOverrideItemMaxQuantity=(ItemClassString=\"A_C\",Quantity=(MaxItemQuantity=5,bIgnoreMultiplier=False))";
        let text = format!("[G]\nOther=1\n{line}\n");
        assert_eq!(
            add_setting(
                &text,
                "G",
                "ConfigOverrideItemMaxQuantity",
                &line["ConfigOverrideItemMaxQuantity=".len()..]
            )
            .1,
            Added::Unchanged
        );
        let (out, how) = add_setting(&text, "G", "ConfigOverrideItemMaxQuantity", "(ItemClassString=\"B_C\")");
        assert_eq!(how, Added::New);
        assert_eq!(out.matches("ConfigOverrideItemMaxQuantity=").count(), 2, "the first line is kept");
    }

    #[test]
    fn copying_engram_points_keeps_every_level_in_order() {
        let section = "/script/shootergame.shootergamemode";
        let source = format!("[{section}]\nOverridePlayerLevelEngramPoints=1\nOverridePlayerLevelEngramPoints=2\nOverridePlayerLevelEngramPoints=1\nOverridePlayerLevelEngramPoints=3\n");
        let target = format!("[{section}]\nOverridePlayerLevelEngramPoints=1\nOverridePlayerLevelEngramPoints=9\nOther=5\n");
        let picked: Vec<Entry> = entries(&source)
            .into_iter()
            .filter(|e| e.key == "OverridePlayerLevelEngramPoints")
            .collect();
        let out = copy_into(&target, &picked);
        let levels: Vec<&str> = out.lines().filter(|l| l.starts_with("OverridePlayerLevelEngramPoints=")).collect();
        assert_eq!(
            levels,
            [
                "OverridePlayerLevelEngramPoints=1",
                "OverridePlayerLevelEngramPoints=2",
                "OverridePlayerLevelEngramPoints=1",
                "OverridePlayerLevelEngramPoints=3"
            ]
        );
        assert!(out.contains("Other=5"));
    }

    #[test]
    fn a_custom_repeatable_key_copies_every_plain_line() {
        let source = "[S]\nMyKey=1\nMyKey=2\nMyKey=3\n";
        let one_value = |entries: &[Entry]| copy_into("", entries).matches("MyKey=").count();
        let custom = vec!["mykey".to_string()];
        let picked = entries_with(source, &custom);
        assert!(picked[0].list, "the configured key repeats by name");
        assert_eq!(one_value(&picked), 3, "every line, not just the last");
        // Without it in the set, plain values are one setting and the last wins, as before.
        assert_eq!(one_value(&entries_with(source, &[])), 1);
        assert_eq!(one_value(&entries(source)), 1);
        // A built-in name still repeats with the stock set.
        assert!(entries("[S]\nNPCReplacements=a\nNPCReplacements=b\n")[0].list);
    }

    #[test]
    fn a_chosen_file_that_is_gone_is_an_error_not_an_empty_text() {
        let dir = crate::paths::scratch("iniExisting");
        let file = dir.join("Game.ini");
        assert_eq!(read_text(&file).unwrap(), "", "an optional server file may be missing");
        assert_eq!(read_existing(&file).unwrap_err().kind(), io::ErrorKind::NotFound);
        fs::write(&file, "[A]\nB=1\n").unwrap();
        assert_eq!(read_existing(&file).unwrap(), "[A]\nB=1\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resetting_backs_up_both_files_first_then_empties_them() {
        let root = std::env::temp_dir().join(format!("hub-iniReset-{}", std::process::id()));
        let (dir, folder) = (root.join("cfg"), root.join("backups"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Game.ini"), "[x]\nA=1\n").unwrap();
        fs::write(dir.join("GameUserSettings.ini"), "[ServerSettings]\nB=2\n").unwrap();
        set_locked(&dir, true);
        let blocked = root.join("not-a-folder");
        fs::write(&blocked, "file").unwrap();
        assert!(reset_all(&dir, &blocked.join("inside"), 5).is_err());
        assert_eq!(
            fs::read_to_string(dir.join("Game.ini")).unwrap(),
            "[x]\nA=1\n",
            "a failed backup leaves the files alone"
        );
        let made = reset_all(&dir, &folder, 5).unwrap().expect("a backup is made");
        assert!(made.is_file());
        assert_eq!(read_text(&dir.join("Game.ini")).unwrap(), fresh_text("Game.ini"));
        assert_eq!(read_text(&dir.join("GameUserSettings.ini")).unwrap(), "");
        assert!(
            fs::metadata(dir.join("Game.ini")).unwrap().permissions().readonly(),
            "the lock is put back"
        );
        set_locked(&dir, false);
        // A file whose partner is missing is still backed up before it is reset.
        fs::remove_file(dir.join("Game.ini")).unwrap();
        fs::write(dir.join("GameUserSettings.ini"), "[ServerSettings]\nC=3\n").unwrap();
        let single = reset_all(&dir, &folder, 5).unwrap().expect("the surviving file is backed up");
        assert_eq!(crate::backup::entries(&single).unwrap(), ["GameUserSettings.ini"]);
        assert!(dir.join("Game.ini").is_file());
        // Nothing to back up when neither exists, and the reset still goes ahead.
        fs::remove_file(dir.join("Game.ini")).unwrap();
        fs::remove_file(dir.join("GameUserSettings.ini")).unwrap();
        assert_eq!(reset_all(&dir, &folder, 5).unwrap(), None);
        assert!(dir.join("Game.ini").is_file());
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn writes_go_through_a_lock_and_leave_it_on() {
        let dir = std::env::temp_dir().join(format!("hub-iniLock-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Game.ini");
        fs::write(&file, "old").unwrap();
        set_locked(&dir, true);
        assert!(fs::metadata(&file).unwrap().permissions().readonly());
        assert!(fs::write(&file, "direct").is_err(), "the lock stops an ordinary write");
        write_unlocked(&file, b"new").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "new");
        assert!(fs::metadata(&file).unwrap().permissions().readonly(), "still locked afterwards");
        set_locked(&dir, false);
        assert!(!fs::metadata(&file).unwrap().permissions().readonly());
        write_unlocked(&file, b"again").unwrap();
        assert!(
            !fs::metadata(&file).unwrap().permissions().readonly(),
            "an unlocked file stays unlocked"
        );
        assert!(!dir.join("GameUserSettings.ini").exists(), "a missing file is skipped, not created");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_ansi_file_is_not_overwritten_with_damaged_text() {
        let dir = std::env::temp_dir().join(format!("hub-iniAnsi-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("GameUserSettings.ini");
        let ansi = b"[a]\nName=Caf\xE9\n";
        fs::write(&file, ansi).unwrap();
        let damaged = decode(ansi);
        assert!(write_unlocked(&file, damaged.as_bytes()).is_err());
        assert_eq!(fs::read(&file).unwrap(), ansi, "the file is left as it was");
        write_unlocked(&file, b"[a]\nName=Cafe\n").unwrap();
        fs::write(&file, "[a]\nName=Caf\u{E9}\n").unwrap();
        write_unlocked(&file, "[a]\nName=Caf\u{E9}\u{FFFD}\n".as_bytes()).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A Windows-style file with a repeated plain key, `+`/`-` list lines, a plain list, a comment and a section
    /// the app knows nothing about. Every writer below is run over it and its whole output compared.
    const GOLDEN_FILE: &str = "[ServerSettings]\r\nServerAdminPassword=fixture-admin\r\nXPMultiplier=1\r\nXPMultiplier=2\r\nRCONPort=27020\r\n; kept comment\r\n\r\n[/script/shootergame.shootergamemode]\r\nConfigOverrideItemMaxQuantity=(ItemClassString=\"A\",Quantity=(MaxItemQuantity=1))\r\nConfigOverrideItemMaxQuantity=(ItemClassString=\"B\",Quantity=(MaxItemQuantity=2))\r\n+OverrideNamedEngramEntries=(EngramClassName=\"E1\")\r\n-OverrideNamedEngramEntries=(EngramClassName=\"E2\")\r\n+OverrideNamedEngramEntries=(EngramClassName=\"E1\")\r\nOverridePlayerLevelEngramPoints=10\r\nOverridePlayerLevelEngramPoints=20\r\n\r\n[Unknown.Section]\r\nWeird=Thing\r\nWeird=Thing2\r\n";
    const GOLDEN_GAME: &str = "/script/shootergame.shootergamemode";

    /// What each writer makes of `GOLDEN_FILE` (and of its line-feed twin), by name.
    fn golden_ini_outputs() -> Vec<(&'static str, String)> {
        let lf = GOLDEN_FILE.replace("\r\n", "\n");
        let mut out: Vec<(&'static str, String)> = vec![
            (
                "set_replaces_the_last_copy",
                set(GOLDEN_FILE, "ServerSettings", "XPMultiplier", "3"),
            ),
            (
                "set_adds_after_the_last_setting_of_the_section",
                set(GOLDEN_FILE, "ServerSettings", "NewKey", "1"),
            ),
            ("set_adds_a_missing_section_at_the_end", set(GOLDEN_FILE, "Brand.New", "K", "v")),
            (
                "set_on_line_feeds_stays_line_feeds",
                set(&lf, "ServerSettings", "XPMultiplier", "3"),
            ),
            (
                "keep_one_drops_stray_copies",
                keep_one(GOLDEN_FILE, "ServerSettings", "XPMultiplier", "2").0,
            ),
            (
                "remove_key_takes_every_line_of_it",
                remove_key(GOLDEN_FILE, "Unknown.Section", "Weird").0,
            ),
            (
                "remove_duplicates_keeps_the_last_and_every_list_line",
                remove_duplicates(GOLDEN_FILE, &[]).0,
            ),
            (
                "remove_duplicates_with_a_repeatable_key",
                remove_duplicates(GOLDEN_FILE, &["Weird".to_string()]).0,
            ),
            (
                "replace_all_swaps_a_list_and_puts_it_last",
                replace_all(
                    GOLDEN_FILE,
                    GOLDEN_GAME,
                    "OverridePlayerLevelEngramPoints",
                    &[
                        "OverridePlayerLevelEngramPoints=5".into(),
                        "OverridePlayerLevelEngramPoints=6".into(),
                    ],
                ),
            ),
            (
                "replace_all_with_nothing_removes_them",
                replace_all(GOLDEN_FILE, GOLDEN_GAME, "+OverrideNamedEngramEntries", &[]),
            ),
            (
                "add_setting_list_line_goes_beside_the_others",
                add_setting(GOLDEN_FILE, GOLDEN_GAME, "+OverrideNamedEngramEntries", "(EngramClassName=\"E3\")").0,
            ),
            (
                "add_setting_plain_replaces",
                add_setting(GOLDEN_FILE, "ServerSettings", "RCONPort", "27021").0,
            ),
        ];
        let source = "[ServerSettings]\nXPMultiplier=9\nFromSource=1\n[/script/shootergame.shootergamemode]\n+OverrideNamedEngramEntries=(EngramClassName=\"E1\")\n+OverrideNamedEngramEntries=(EngramClassName=\"E9\")\nOverridePlayerLevelEngramPoints=1\nOverridePlayerLevelEngramPoints=2\nOverridePlayerLevelEngramPoints=2\n";
        out.push(("copy_into_plain_list_and_ordered_list", copy_into(GOLDEN_FILE, &entries(source))));
        // What the app writes into GameUserSettings.ini at each start (`launch::with_own_values`): its own name, ports,
        // passwords, message and live-settings links go in, a stray second password goes out, everything else stays.
        let ours = crate::config::Server {
            session_name: "Fixture Session".into(),
            rcon_password: "fixture-admin".into(),
            server_password: "fixture-join".into(),
            motd: "Hello\r\nWorld".into(),
            dynamic_enabled: true,
            manage_admins: true,
            ..crate::config::Server::default()
        };
        let theirs = "[ServerSettings]\r\nServerAdminPassword=theirs\r\nServerPassword=theirs\r\nServerPassword=theirs2\r\nXPMultiplier=2\r\n\r\n[Other]\r\nKeep=1\r\n";
        out.push((
            "launch_own_values_into_game_user_settings",
            crate::launch::with_own_values(theirs.to_string(), &ours, 0, 8765),
        ));
        out.push((
            "changed_lines_hides_secrets",
            changed_lines(
                GOLDEN_FILE,
                &set(GOLDEN_FILE, "ServerSettings", "ServerAdminPassword", "other"),
                &[],
            )
            .join("|"),
        ));
        out
    }

    /// Generated from the code at wave 0 and read by eye. A diff here is a change to what the app writes into a
    /// server's settings files, so it gets its own commit with the reason.
    /// One line per case, `name`, a tab, then the whole output written as Rust escapes (`\r`, `\n`, `\"`), so a
    /// stray line ending or space shows in a diff.
    const GOLDEN_INI: &str = include_str!("golden/ini_rewrites.txt");

    #[test]
    fn golden_ini_rewrites_are_pinned_byte_for_byte() {
        let actual = golden_ini_outputs();
        let golden: Vec<&str> = GOLDEN_INI.lines().collect();
        assert_eq!(actual.len(), golden.len());
        for ((name, text), line) in actual.iter().zip(golden) {
            assert_eq!(format!("{name}\t{text:?}"), line, "{name}");
        }
    }

    #[test]
    fn settings_page_round_trips_013_ini_bytes() {
        use crate::settings_file::{read_files, write_files, FILES};

        let root = crate::paths::own_dir("ini-013-round-trip");
        let server = crate::config::Server {
            folder: root.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let file = FILES[1];
        let path = server.ini_dir().join(file);
        fs::create_dir_all(server.ini_dir()).unwrap();
        let lf = GOLDEN_FILE.replace("\r\n", "\n");
        let mixed = GOLDEN_FILE.replacen("; kept comment\r\n", "; kept comment\n", 1);
        let no_final_newline = lf.trim_end_matches('\n');
        for (bom, text) in [
            (&[][..], GOLDEN_FILE),
            (&[][..], lf.as_str()),
            (&[0xEF, 0xBB, 0xBF][..], mixed.as_str()),
            (&[0xFF, 0xFE][..], GOLDEN_FILE),
            (&[0xFE, 0xFF][..], no_final_newline),
        ] {
            let old = encode_like(bom, text);
            fs::write(&path, &old).unwrap();
            let read = read_files(&server);
            let edited = set(&read.texts[1].1, "ServerSettings", "XPMultiplier", "3");
            let result = write_files(&server, &[(file, edited)], Some(read.revisions));
            assert_eq!(result.wrote, [false, true], "{:?}", result.error);
            let expected = encode_like(bom, &text.replacen("XPMultiplier=2", "XPMultiplier=3", 1));
            assert_eq!(fs::read(&path).unwrap(), expected, "BOM {bom:?}");
        }
    }

    #[test]
    fn golden_ini_keeps_the_files_own_encoding_in_bytes() {
        let text = "[S]\r\nName=caf\u{E9}\r\n";
        assert_eq!(encode_like(b"[S]", text), text.as_bytes());
        assert_eq!(
            encode_like(&[0xEF, 0xBB, 0xBF, b'['], text),
            [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat()
        );
        assert_eq!(
            encode_like(&[0xFF, 0xFE, b'[', 0], "[S]\n"),
            [0xFF, 0xFE, b'[', 0, b'S', 0, b']', 0, b'\n', 0]
        );
        assert_eq!(
            encode_like(&[0xFE, 0xFF, 0, b'['], "[S]\n"),
            [0xFE, 0xFF, 0, b'[', 0, b'S', 0, b']', 0, b'\n']
        );
    }

    #[test]
    fn a_settings_file_linked_to_others_is_saved_as_its_own_copy_and_leaves_them_alone() {
        let dir = crate::paths::scratch("cfg03");
        let (master, linked) = (dir.join("master.ini"), dir.join("Game.ini"));
        fs::write(&master, "[A]\nX=1\n").unwrap();
        fs::hard_link(&master, &linked).unwrap();
        assert!(crate::paths::is_linked_file(&linked).unwrap());
        write_unlocked(&linked, b"[A]\nX=2\n").unwrap();
        assert_eq!(fs::read(&linked).unwrap(), b"[A]\nX=2\n");
        assert_eq!(
            fs::read(&master).unwrap(),
            b"[A]\nX=1\n",
            "the other file is never written through the link"
        );
        assert!(!crate::paths::is_linked_file(&linked).unwrap(), "so it's said once");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replace_all_on_empty_input_does_not_add_spurious_leading_newline() {
        assert_eq!(replace_all("", "Sec", "Key", &["Key=new".to_string()]), "[Sec]\nKey=new\n");
    }

    #[test]
    fn set_locked_skips_reparse_directory_without_modifying_outside_files() {
        let dir = crate::paths::scratch("ini-lock-reparse");
        let (outside, link) = (dir.join("outside"), dir.join("link"));
        fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("Game.ini");
        fs::write(&victim, "[A]\nX=1\n").unwrap();
        #[cfg(windows)]
        let linked = crate::paths::junction(&link, &outside);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link).is_ok();
        if !linked {
            let _ = fs::remove_dir_all(dir);
            return;
        }
        set_locked(&link, true);
        assert!(
            !fs::metadata(&victim).unwrap().permissions().readonly(),
            "set_locked must not follow a redirected directory to lock outside files"
        );
        let _ = fs::remove_dir_all(dir);
    }
}
