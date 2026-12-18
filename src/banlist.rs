//! The game's ban file. Each line starts with a player's ID and is written as `id,id,0`.
use std::io;
use std::path::Path;

/// What an ID that isn't one is told.
pub const ID_HELP: &str = "A player ID has 32 characters, digits 0 to 9 and letters a to f";

/// A player ID is 32 hex digits.
pub fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit())
}

/// The IDs in a ban file, in lower case and without repeats. Other lines are left out.
pub fn parse(text: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in text.lines() {
        let id = line.split(',').next().unwrap_or("").trim().to_lowercase();
        if valid_id(&id) && seen.insert(id.clone()) {
            ids.push(id);
        }
    }
    ids
}

/// Adds a ban, leaving every other line as the game wrote it. A new file gets Windows line
/// endings, using the game's line format.
pub fn added(text: &str, id: &str) -> String {
    let end = if text.contains('\n') && !text.contains("\r\n") {
        "\n"
    } else {
        "\r\n"
    };
    let mut out = text.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(end);
    }
    out + &format!("{id},{id},0{end}")
}

/// Removes a ban, leaving every other line, and its line ending, as the game wrote it.
pub fn removed(text: &str, id: &str) -> String {
    let others = text
        .split_inclusive('\n')
        .filter(|line| !line.split(',').next().unwrap_or("").trim().eq_ignore_ascii_case(id));
    others.collect()
}

pub fn read(path: &Path) -> io::Result<Vec<String>> {
    Ok(parse(&crate::ini::read_text(path)?))
}

/// `theirs` with the lines of `ours` for players who aren't on it, for any list whose lines start with an ID. None when it has them all.
pub(crate) fn merged(theirs: &[u8], ours: &[u8]) -> io::Result<Option<Vec<u8>>> {
    let mut text = crate::ini::decode_checked(theirs)?;
    let mut known: std::collections::HashSet<String> = parse(&text).into_iter().collect();
    let before = known.len();
    let end = if text.contains('\n') && !text.contains("\r\n") {
        "\n"
    } else {
        "\r\n"
    };
    for line in crate::ini::decode_checked(ours)?.lines() {
        let id = line.split(',').next().unwrap_or("").trim().to_lowercase();
        if !valid_id(&id) || !known.insert(id) {
            continue;
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push_str(end);
        }
        text.push_str(line.trim());
        text.push_str(end);
    }
    Ok((known.len() > before).then(|| crate::ini::encode_like(theirs, &text)))
}

pub(crate) fn changed(bytes: &[u8], id: &str, banned: bool) -> io::Result<Option<Vec<u8>>> {
    let text = crate::ini::decode_checked(bytes)?;
    if banned == parse(&text).iter().any(|known| known.eq_ignore_ascii_case(id)) {
        return Ok(None);
    }
    let updated = if banned { added(&text, id) } else { removed(&text, id) };
    Ok(Some(crate::ini::encode_like(bytes, &updated)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "000e11a3b2c4d5e6f708192a3b4c5d6e";

    #[test]
    fn cached_cfg26_a_long_list_reads_as_a_scan_for_repeats_would() {
        let scan = |text: &str| {
            let mut ids: Vec<String> = Vec::new();
            for line in text.lines() {
                let id = line.split(',').next().unwrap_or("").trim().to_lowercase();
                if valid_id(&id) && !ids.contains(&id) {
                    ids.push(id);
                }
            }
            ids
        };
        // Every other ID again later, in the other case, with lines that aren't IDs between.
        let text: String = (0..3000u32)
            .map(|n| {
                if n % 3 == 2 {
                    format!("{:032X},x,0\r\nnot an id\r\n", n / 2)
                } else {
                    format!("{n:032x}\r\n")
                }
            })
            .collect();
        let ids = parse(&text);
        assert_eq!(ids, scan(&text));
        assert!(ids.len() > 1000 && ids.len() < 3000);
    }

    #[test]
    fn reads_the_games_format_and_plain_ids() {
        let text = format!("{ID},{ID},0\n{}\nnot an id\n\n{ID}\n", "ABCDEF0123456789ABCDEF0123456789");
        assert_eq!(parse(&text), [ID.to_string(), "abcdef0123456789abcdef0123456789".to_string()]);
    }

    #[test]
    fn edits_leave_other_lines_alone() {
        let text = "# a note\nabc,extra,7";
        let banned = added(text, ID);
        assert_eq!(banned, format!("# a note\nabc,extra,7\n{ID},{ID},0\n"));
        assert_eq!(parse(&banned), [ID.to_string()]);
        assert_eq!(removed(&banned, &ID.to_uppercase()), "# a note\nabc,extra,7\n");
    }

    #[test]
    fn windows_line_endings_survive_edits() {
        let text = format!("abc,x,1\r\n{ID},{ID},0\r\nlast,y,2");
        assert_eq!(removed(&text, ID), "abc,x,1\r\nlast,y,2");
        assert_eq!(added("abc,x,1\r\n", ID), format!("abc,x,1\r\n{ID},{ID},0\r\n"));
        assert_eq!(parse(&text), [ID.to_string()]);
    }

    #[test]
    fn a_new_ban_file_uses_windows_line_endings() {
        assert_eq!(added("", ID), format!("{ID},{ID},0\r\n"));
        assert_eq!(added("abc,x,1", ID), format!("abc,x,1\r\n{ID},{ID},0\r\n"));
    }

    #[test]
    fn refuses_a_lossy_ban_rewrite_and_preserves_a_valid_wide_file() {
        let bad = [b'#', b' ', 0xE9, b'\n'];
        assert_eq!(changed(&bad, ID, true).unwrap_err().kind(), io::ErrorKind::InvalidData);
        let text = "# légacy\r\nabc,extra,7\r\n";
        let original = crate::ini::encode_like(&[0xFE, 0xFF], text);
        let updated = changed(&original, ID, true).unwrap().unwrap();
        assert!(updated.starts_with(&original));
        assert_eq!(changed(&updated, ID, false).unwrap().unwrap(), original);
    }

    #[test]
    fn merged_deduplicates_case_insensitively_and_preserves_order() {
        let theirs = format!("{ID},{ID},0\r\n");
        let second = "abcdef0123456789abcdef0123456789";
        let ours = format!(
            "{},{},0\r\nnot an id\r\n{second},{second},0\r\n{second}\r\n",
            ID.to_uppercase(),
            ID.to_uppercase()
        );
        let out = merged(theirs.as_bytes(), ours.as_bytes()).unwrap().unwrap();
        let out_text = String::from_utf8(out).unwrap();
        assert_eq!(out_text, format!("{ID},{ID},0\r\n{second},{second},0\r\n"));
        assert_eq!(merged(out_text.as_bytes(), ours.as_bytes()).unwrap(), None);
    }
}
