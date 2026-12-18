use super::ModMarks;

/// The most a mod list file may hold. A list of thousands of mods is a few hundred KB, so anything
/// larger isn't one, and reading it all would only use up memory.
const MOD_LIST_MAX_BYTES: u64 = 8 * 1024 * 1024;
const MOD_LIST_MAX_MODS: usize = 20_000;

/// Reads and parses a mod list file, or None when it isn't one or is too large to be.
pub(crate) fn read_mod_list_file(path: &std::path::Path) -> Option<(Vec<(u64, String)>, ModMarks)> {
    use std::io::Read;
    let mut text = String::new();
    // One byte over the limit tells a file that fits from one that was cut short.
    std::fs::File::open(path)
        .ok()?
        .take(MOD_LIST_MAX_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MOD_LIST_MAX_BYTES {
        return None;
    }
    let text = text.trim_start_matches('\u{feff}');
    if is_mod_table(path, text) {
        let rows = csv_table(text)?;
        let list = parse_csv_table(&rows).filter(|list| list.len() <= MOD_LIST_MAX_MODS)?;
        let marks = mod_table_marks(&rows)?;
        return Some((list, marks));
    }
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("csv")) {
        let list = parse_mod_list(path, text).filter(|list| list.len() <= MOD_LIST_MAX_MODS)?;
        return Some((list, ModMarks::default()));
    }
    let items: Vec<serde_json::Value> = serde_json::from_str(text).ok()?;
    let list = parse_json_items(&items).filter(|list| list.len() <= MOD_LIST_MAX_MODS)?;
    let marks = saved_marks(&items);
    Some((list, marks))
}

/// What a saved list adds to a mod that is off, passive or in dev mode.
pub(crate) const MARKS: [&str; 3] = ["Off", "Passive", "DevMode"];

fn json_mod_id(item: &serde_json::Value) -> Option<u64> {
    let id = item.get("Id").or_else(|| item.get("id"))?;
    id.as_u64().filter(|id| *id > 0).or_else(|| positive_mod_id(id.as_str()?))
}

fn saved_marks(list: &[serde_json::Value]) -> ModMarks {
    let marked = |mark: &str| list.iter().filter(|item| item[mark] == true).filter_map(json_mod_id).collect();
    let [off, passive, dev] = MARKS.map(marked);
    ModMarks { off, passive, dev }
}

fn is_mod_table(file: &std::path::Path, text: &str) -> bool {
    file.extension().is_some_and(|e| e.eq_ignore_ascii_case("csv"))
        && text.lines().next().is_some_and(|line| line.to_ascii_lowercase().contains("mod id"))
}

/// Which mods the exported table says are off, passive or in dev mode. None when a mark in it isn't True or
/// False, as a mod that was off must never be turned on by a guess.
fn mod_table_marks(rows: &[Vec<String>]) -> Option<ModMarks> {
    let header = rows.first()?;
    let column = |name: &str| header.iter().position(|cell| cell.trim().eq_ignore_ascii_case(name));
    let id = column("Mod ID")?;
    let (enabled, passive, dev) = (column("Enabled"), column("Passive"), column("Dev Mode"));
    let mut marks = ModMarks::default();
    for row in rows.iter().skip(1) {
        let mark = |at: Option<usize>, unset: bool| match at.map_or("", |at| row.get(at).map_or("", |cell| cell.trim())) {
            "" => Some(unset),
            text if text.eq_ignore_ascii_case("true") => Some(true),
            text if text.eq_ignore_ascii_case("false") => Some(false),
            _ => None,
        };
        let id = positive_mod_id(row.get(id)?)?;
        for (set, marked) in [
            (&mut marks.off, !mark(enabled, true)?),
            (&mut marks.passive, mark(passive, false)?),
            (&mut marks.dev, mark(dev, false)?),
        ] {
            if marked {
                set.insert(id);
            }
        }
    }
    Some(marks)
}

fn parse_csv_table(rows: &[Vec<String>]) -> Option<Vec<(u64, String)>> {
    let header = rows.first()?;
    let column = |name: &str| header.iter().position(|cell| cell.trim().eq_ignore_ascii_case(name));
    let id = column("Mod ID")?;
    let name = column("Mod Name");
    rows.iter()
        .skip(1)
        .map(|row| {
            if row.len() != header.len() {
                return None;
            }
            let id = positive_mod_id(&row[id])?;
            let name = name.map_or_else(String::new, |at| row[at].clone());
            Some((id, name))
        })
        .collect()
}

fn parse_json_items(list: &[serde_json::Value]) -> Option<Vec<(u64, String)>> {
    list.iter()
        .map(|item| {
            let id = json_mod_id(item)?;
            let name = item
                .get("Name")
                .or_else(|| item.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or_default();
            Some((id, name.to_string()))
        })
        .collect()
}

/// Reads an exported CSV table, a legacy CSV ID list, or a JSON list of IDs and names.
pub(crate) fn parse_mod_list(file: &std::path::Path, text: &str) -> Option<Vec<(u64, String)>> {
    let text = text.trim_start_matches('\u{feff}');
    if file.extension().is_some_and(|e| e.eq_ignore_ascii_case("csv")) {
        if text.lines().next().is_some_and(|line| line.to_ascii_lowercase().contains("mod id")) {
            let rows = csv_table(text)?;
            return parse_csv_table(&rows);
        }
        let ids = text.split([',', '\r', '\n']).map(str::trim).filter(|id| !id.is_empty());
        return ids
            .enumerate()
            .map(|(i, id)| Some((positive_mod_id(id)?, format!("Imported Mod {i}"))))
            .collect();
    }
    let list: Vec<serde_json::Value> = serde_json::from_str(text).ok()?;
    parse_json_items(&list)
}

fn positive_mod_id(text: &str) -> Option<u64> {
    text.trim().parse().ok().filter(|id| *id > 0)
}

/// A quoted cell may contain commas, doubled quotes and line breaks. Outside quotes accept both
/// LF and CRLF, and reject malformed rows rather than importing a shifted ID column.
fn csv_table(text: &str) -> Option<Vec<Vec<String>>> {
    let (mut rows, mut row, mut cell) = (Vec::new(), Vec::new(), String::new());
    let (mut quoted, mut closed, mut started) = (false, false, false);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if quoted {
            if ch != '"' {
                cell.push(ch);
            } else if chars.next_if_eq(&'"').is_some() {
                cell.push('"');
            } else {
                quoted = false;
                closed = true;
            }
            continue;
        }
        match ch {
            '"' if !started => {
                quoted = true;
                started = true;
            }
            ',' | '\n' | '\r' => {
                row.push(std::mem::take(&mut cell));
                if row.len() > 128 {
                    return None;
                }
                (closed, started) = (false, false);
                if ch != ',' {
                    if ch == '\r' {
                        chars.next_if_eq(&'\n');
                    }
                    if row.len() != 1 || !row[0].is_empty() {
                        rows.push(std::mem::take(&mut row));
                    } else {
                        row.clear();
                    }
                    if rows.len() > MOD_LIST_MAX_MODS + 1 {
                        return None;
                    }
                }
            }
            _ if closed || ch == '"' => return None,
            _ => {
                cell.push(ch);
                started = true;
            }
        }
    }
    if quoted {
        return None;
    }
    if started || !row.is_empty() {
        row.push(cell);
        if row.len() > 128 {
            return None;
        }
        rows.push(row);
    }
    Some(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_mod_marks_keep_numeric_and_lowercase_ids() {
        let dir = crate::paths::TestDir::new("mod-list-marks");
        std::fs::create_dir_all(&*dir).unwrap();
        let file = dir.join("mods.json");
        std::fs::write(
            &file,
            r#"[
                {"Id": 101, "Name": "Numeric", "Off": true, "Passive": true},
                {"id": "202", "name": "Lower", "DevMode": true},
                {"Id": "303", "Name": "String", "Off": true}
            ]"#,
        )
        .unwrap();
        let (list, marks) = read_mod_list_file(&file).unwrap();
        assert_eq!(list.len(), 3);
        assert!(marks.off.contains(&101) && marks.off.contains(&303));
        assert!(marks.passive.contains(&101));
        assert!(marks.dev.contains(&202));
    }
}
