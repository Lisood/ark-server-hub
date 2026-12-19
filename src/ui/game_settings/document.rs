//! Lossless source index. A patch always points into an exact revision of the source.
//! Never rebuild a file from parsed keys. They are not unique in Unreal settings.
use super::*;
use std::ops::Range;

pub(super) struct Line {
    pub bytes: Range<usize>,
    pub character: usize,
    pub header: Option<usize>,
    pub key: Range<usize>,
    pub value: Range<usize>,
    pub setting: Option<&'static Setting>,
    pub occurrence: usize,
    pub issue: Option<&'static str>,
    pub changed: bool,
}

#[derive(Default)]
pub(super) struct Document {
    pub lines: Vec<Line>,
    pub problems: Vec<usize>,
    pub duplicates: Vec<Vec<usize>>,
    pub endings: &'static str,
    pub hunks: Vec<Hunk>,
    pub large: bool,
}

pub(super) struct Hunk {
    pub old: Range<usize>,
    pub new: Range<usize>,
    pub line: usize,
}

pub(super) fn sensitive(row: &str) -> bool {
    crate::backup::credential_line(row)
        || row
            .split_once('=')
            .is_some_and(|(key, value)| crate::settings_file::is_secret(key.trim(), value.trim()))
}

fn inside(text: &str, part: &str) -> Range<usize> {
    let start = part.as_ptr() as usize - text.as_ptr() as usize;
    start..start + part.len()
}

/// Inline comments must follow whitespace and be outside strings and tuples.
/// A URL fragment or a semicolon in a quoted value belongs to the value.
fn span(raw: &str) -> (&str, bool) {
    let trimmed = raw.trim_start();
    // Keep the whitespace introducing a comment outside an empty value's edit range.
    // A marker immediately after '=' can itself be part of a value.
    if trimmed.len() < raw.len() && trimmed.starts_with([';', '#']) {
        return (&raw[..0], true);
    }
    let raw = trimmed;
    let (mut quote, mut escaped, mut space, mut depth) = (false, false, false, 0_i32);
    for (i, c) in raw.char_indices() {
        if escaped {
            escaped = false;
        } else if quote && c == '\\' {
            escaped = true;
        } else if c == '"' {
            quote = !quote;
        } else if !quote {
            match c {
                ';' | '#' if space && depth == 0 => return (raw[..i].trim_end(), true),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth < 0 {
                        return (raw, false);
                    }
                }
                _ => {}
            }
        }
        space = c.is_whitespace();
    }
    (raw.trim_end(), !quote && depth == 0)
}

/// Keep whitespace after '=' until span can distinguish an empty commented value
/// from a literal marker. Semicolons between Valguero names belong to the value.
pub(super) fn fields<'a>(text: &'a str, section: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
    ini::in_section(text, section)
        .filter_map(|line| line.split_once('='))
        .map(|(key, raw)| (key.trim(), raw))
}

pub(super) fn field_value(raw: &str) -> String {
    if raw.contains([';', '#']) { span(raw).0 } else { raw.trim() }.to_owned()
}

pub(super) fn stored_value(text: &str, setting: &Setting) -> Option<String> {
    fields(text, setting.section)
        .filter(|(key, _)| key.eq_ignore_ascii_case(setting.key))
        .last()
        .map(|(_, raw)| field_value(raw))
}

pub(super) fn valid(setting: &Setting, value: &str) -> bool {
    use catalog::Domain;
    if value.contains(['\r', '\n', '\0']) {
        return false;
    }
    match setting.domain {
        Domain::Count | Domain::CountOrMinusOne => {
            let min = if setting.domain == Domain::Count { 0 } else { -1 };
            return value.trim().parse::<i32>().is_ok_and(|n| n >= min);
        }
        Domain::Scale | Domain::Positive | Domain::Ammo | Domain::Fraction => {
            return value.trim().parse::<f32>().is_ok_and(|n| {
                n.is_finite()
                    && match setting.domain {
                        Domain::Positive => n > 0.,
                        Domain::Fraction => (0.0..=1.0).contains(&n),
                        Domain::Ammo => n == -1. || n >= 0.,
                        _ => n >= 0.,
                    }
            });
        }
        Domain::Clock => {
            let mut parts = value.split(':');
            return [24, 60, 60].into_iter().all(|max| {
                parts.next().is_some_and(|part| {
                    part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit()) && part.parse::<u8>().is_ok_and(|v| v < max)
                })
            }) && parts.next().is_none();
        }
        Domain::Names => {
            let names = value.strip_suffix(';').unwrap_or(value);
            return names.split(';').all(|name| {
                !name.is_empty() && !name.contains(['=', '[', ']', '#', '"']) && !name.chars().any(|c| c.is_whitespace() || c.is_control())
            });
        }
        Domain::Standard => {}
    }
    match setting.kind {
        Kind::Bool => known_switch(value).is_some(),
        Kind::Text => true,
        kind => number_fits(kind, value),
    }
}

// The catalogue is immutable. Reuse its case-folded lookup across keystrokes and profiles.
type KnownSections = HashMap<String, HashMap<String, &'static Setting>>;

fn known_settings(file: &str) -> Option<&'static KnownSections> {
    static FILES: std::sync::OnceLock<HashMap<&str, KnownSections>> = std::sync::OnceLock::new();
    FILES
        .get_or_init(|| {
            let mut files: HashMap<&str, KnownSections> = HashMap::new();
            for row in catalog::all() {
                files
                    .entry(row.file)
                    .or_default()
                    .entry(row.section.to_ascii_lowercase())
                    .or_default()
                    .insert(row.key.to_ascii_lowercase(), row);
            }
            files
        })
        .get(file)
}

impl Document {
    pub fn build(file: &str, text: &str, base: &str, repeatable: &[String]) -> Self {
        let mut doc = Self::default();
        let known = known_settings(file);
        let (mut header, mut bytes, mut character, mut endings) = (None, 0, 0, 0);
        let mut section = String::new();
        let mut groups: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
        let mut counts = HashMap::new();
        let mut sections = HashMap::new();
        doc.large = text.len() >= 128 * 1024;
        for (i, raw) in ini::rows(text).enumerate() {
            doc.large |= raw.len() > 16_384 || i >= 8192;
            endings |= if raw.ends_with("\r\n") {
                1
            } else if raw.ends_with('\n') {
                2
            } else if raw.ends_with('\r') {
                4
            } else {
                0
            };
            let content = raw.trim_end_matches(['\r', '\n']);
            let clean = content.trim();
            let mut line = Line {
                bytes: bytes..bytes + raw.len(),
                character,
                header,
                key: 0..0,
                value: 0..0,
                setting: None,
                occurrence: 1,
                issue: None,
                changed: false,
            };
            if clean.starts_with('[') {
                if let Some(name) = clean
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    header = Some(i);
                    line.header = header;
                    section = name.to_ascii_lowercase();
                    let occurrence = sections.entry(section.clone()).or_insert(0);
                    *occurrence += 1;
                    line.occurrence = *occurrence;
                    line.key = inside(text, name);
                } else {
                    line.issue = Some("Check the section brackets");
                }
            } else if !clean.is_empty() && !clean.starts_with([';', '#']) && !clean.starts_with("//") {
                if let Some((key, value)) = content.split_once('=') {
                    let key = key.trim();
                    let (value, balanced) = span(value);
                    line.key = inside(text, key);
                    line.value = inside(text, value);
                    let folded = key.to_ascii_lowercase();
                    let counter = counts.entry((header, folded.clone())).or_insert(0);
                    *counter += 1;
                    line.occurrence = *counter;
                    line.setting = known
                        .and_then(|sections| sections.get(&section))
                        .and_then(|rows| rows.get(&folded))
                        .copied();
                    if key.is_empty() {
                        line.issue = Some("Missing key");
                    } else if header.is_none() {
                        line.issue = Some("Setting outside a section");
                    } else if !balanced {
                        line.issue = Some("Check quotes and parentheses");
                    } else if let Some(s) = line.setting.filter(|s| !valid(s, value)) {
                        line.issue = Some(s.input_error());
                    }
                    if let Some(s) = line.setting {
                        if !ini::repeats(key, value) && !repeatable.iter().any(|name| name.eq_ignore_ascii_case(key)) {
                            groups.entry((s.section, s.key)).or_default().push(i);
                        }
                    }
                } else {
                    line.issue = Some("No assignment delimiter");
                }
            }
            bytes += raw.len();
            character += raw.chars().count();
            doc.lines.push(line);
        }
        for group in groups.into_values().filter(|lines| lines.len() > 1) {
            if group.iter().any(|&i| sensitive(&text[doc.lines[i].bytes.clone()])) {
                continue;
            }
            for &i in &group {
                doc.lines[i].issue.get_or_insert("Repeated scalar setting");
            }
            doc.duplicates.push(group);
        }
        doc.endings = match endings {
            0 => "No line ending",
            1 => "CRLF",
            2 => "LF",
            4 => "CR",
            _ => "Mixed endings",
        };
        doc.problems = doc.lines.iter().enumerate().filter_map(|(i, l)| l.issue.map(|_| i)).collect();
        if text != base {
            doc.hunks = diff(base, text);
            for hunk in &doc.hunks {
                for line in doc.lines.iter_mut().skip(hunk.line).take_while(|l| l.bytes.start < hunk.new.end) {
                    line.changed = true;
                }
            }
        }
        doc
    }

    pub fn line_at(&self, character: usize) -> usize {
        self.lines.partition_point(|line| line.character <= character).saturating_sub(1)
    }

    pub fn section(&self, line: usize, length: usize) -> Range<usize> {
        let first = self.lines.get(line).and_then(|l| l.header).unwrap_or(0);
        self.lines.get(first).map_or(0, |l| l.bytes.start)
            ..self
                .lines
                .iter()
                .enumerate()
                .skip(first + 1)
                .find(|(i, l)| l.header == Some(*i))
                .map_or(length, |(_, l)| l.bytes.start)
    }

    pub fn deduplicate(&self, text: &str, first: bool) -> String {
        let mut drop = HashSet::new();
        for group in &self.duplicates {
            let keep = if first { group[0] } else { group[group.len() - 1] };
            drop.extend(group.iter().copied().filter(|i| *i != keep));
        }
        self.lines
            .iter()
            .enumerate()
            .filter(|(i, _)| !drop.contains(i))
            .map(|(_, l)| &text[l.bytes.clone()])
            .collect()
    }
}

/// Greedy equal-line anchors. Repeated or moved lines may be grouped into one
/// larger hunk. Every hunk remains an exact, independently reversible byte range.
pub(super) fn diff(base: &str, text: &str) -> Vec<Hunk> {
    let mut locations: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut offset = 0;
    for row in ini::rows(base) {
        locations.entry(row).or_default().push(offset);
        offset += row.len();
    }
    let (mut old, mut new, mut cursor, mut first) = (0, 0, 0, 0);
    let mut hunks = Vec::new();
    for (i, row) in ini::rows(text).enumerate() {
        if let Some(&pos) = locations
            .get(row)
            .and_then(|places| places.get(places.partition_point(|&p| p < old)))
        {
            if old != pos || new != cursor {
                hunks.push(Hunk {
                    old: old..pos,
                    new: new..cursor,
                    line: first,
                });
            }
            old = pos + row.len();
            new = cursor + row.len();
            first = i + 1;
        }
        cursor += row.len();
    }
    if old != base.len() || new != text.len() {
        hunks.push(Hunk {
            old: old..base.len(),
            new: new..text.len(),
            line: first,
        });
    }
    hunks
}

pub(super) fn byte(text: &str, character: usize) -> usize {
    text.char_indices().nth(character).map_or(text.len(), |(i, _)| i)
}

/// Return the two character offsets adjoining the caret. Ignore brackets in quoted strings.
pub(super) fn matching_pair(line: &str, column: usize) -> Option<(usize, usize)> {
    let mut brackets = Vec::new();
    let mut quote = None;
    let mut escape = false;
    let mut hit = None;
    for (i, c) in line.chars().take(16_384).enumerate() {
        let mut pair = None;
        if escape {
            escape = false;
        } else if quote.is_some() && c == '\\' {
            escape = true;
        } else if c == '"' {
            if let Some(start) = quote.take() {
                pair = Some(start);
            } else {
                quote = Some(i);
            }
        } else if quote.is_none() {
            match c {
                '(' => brackets.push((i, ')')),
                '[' => brackets.push((i, ']')),
                '{' => brackets.push((i, '}')),
                '}' | ']' | ')' => {
                    if let Some((start, expected)) = brackets.pop() {
                        if expected == c {
                            pair = Some(start);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(start) = pair {
            if start == column || i == column {
                return Some((start, i));
            }
            if start + 1 == column || i + 1 == column {
                hit = Some((start, i));
            }
        }
    }
    hit
}

pub(super) fn line_edit(text: &str, doc: &Document, index: usize, op: &str) -> Option<String> {
    let line = doc.lines.get(index)?;
    let mut result = text.to_owned();
    let row = &text[line.bytes.clone()];
    let body = row.trim_end_matches(['\r', '\n']);
    let eol = &row[body.len()..];
    match op {
        "Comment" => {
            let position = line.bytes.start + body.len() - body.trim_start().len();
            if text[position..].starts_with(';') {
                result.remove(position);
            } else {
                result.insert(position, ';');
            }
        }
        "Duplicate" => {
            if eol.is_empty() {
                let separator = index.checked_sub(1).and_then(|i| doc.lines.get(i)).map_or("\r\n", |previous| {
                    let r = &text[previous.bytes.clone()];
                    &r[r.trim_end_matches(['\r', '\n']).len()..]
                });
                result.push_str(separator);
                result.push_str(row);
            } else {
                result.insert_str(line.bytes.start, row);
            }
        }
        "Move up" | "Move down" => {
            let top = if op == "Move up" { index.checked_sub(1)? } else { index };
            let left = &doc.lines[top];
            let right = doc.lines.get(top + 1)?;
            let (a, b) = (&text[left.bytes.clone()], &text[right.bytes.clone()]);
            let (a0, b0) = (a.trim_end_matches(['\r', '\n']), b.trim_end_matches(['\r', '\n']));
            result.replace_range(
                left.bytes.start..right.bytes.end,
                &format!("{b0}{}{a0}{}", &a[a0.len()..], &b[b0.len()..]),
            );
        }
        _ => return None,
    }
    Some(result)
}

pub(super) fn set_scalar(text: &str, setting: &Setting, value: &str) -> String {
    // Guided input can arrive on every keystroke. Locate only this scalar's
    // final occurrence. The rest of the index belongs to the Source view.
    let mut active = false;
    let mut target = None;
    for raw in ini::rows(text) {
        let row = raw.trim_end_matches(['\r', '\n']).trim_start();
        if row.starts_with('[') {
            active = row
                .trim_end()
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .is_some_and(|name| name.trim().eq_ignore_ascii_case(setting.section));
        } else if active {
            if let Some((key, current)) = row.split_once('=') {
                if key.trim_end().eq_ignore_ascii_case(setting.key) {
                    target = Some(inside(text, span(current).0));
                }
            }
        }
    }
    if let Some(range) = target {
        let mut result = text.to_owned();
        result.replace_range(range, &value.replace(['\r', '\n'], " "));
        result
    } else {
        ini::set(text, setting.section, setting.key, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_scalar_preserves_the_space_and_comment_on_replacement() {
        let s = catalog::all().iter().find(|s| s.key == "AdminListURL").unwrap();
        for tail in [" ; note", "\t# Δ", "  ; # another"] {
            let empty = format!("[{}]\r\n{}={}\r\n", s.section, s.key, tail);
            let doc = Document::build(s.file, &empty, &empty, &[]);
            let at = empty.find('=').unwrap() + 1;
            assert_eq!(doc.lines[1].value, at..at);
            let changed = set_scalar(&empty, s, "https://example.org/#admins");
            assert_eq!(changed, empty.replacen('=', "=https://example.org/#admins", 1));
            assert_eq!(set_scalar(&changed, s, ""), empty);
        }
        assert_eq!(span("#fragment").0, "#fragment");
        assert_eq!(span(";literal").0, ";literal");
    }
    #[test]
    fn index_tracks_headers_unicode_tuples_and_eols() {
        let text = "[ServerSettings]\r\n  HarvestAmountMultiplier =  2.5  ; note\n+Mod=(Name=\"Δ; # = \",A=(1,2))\r[ServerSettings]\nHarvestAmountMultiplier=3";
        let d = Document::build("GameUserSettings.ini", text, text, &[]);
        assert_eq!(d.endings, "Mixed endings");
        assert_eq!(d.lines[3].occurrence, 2);
        assert_eq!(d.lines[4].header, Some(3));
        assert_eq!(d.duplicates, vec![vec![1, 4]]);
        assert_eq!(&text[d.lines[1].value.clone()], "2.5");
        assert_eq!(d.lines[2].issue, None);
        assert_eq!(byte(text, d.lines[3].character), d.lines[3].bytes.start);
        assert_eq!(d.deduplicate(text, true), text.trim_end_matches("HarvestAmountMultiplier=3"));
        let exceptions = Document::build("GameUserSettings.ini", text, text, &["harvestamountmultiplier".to_owned()]);
        assert!(exceptions.duplicates.is_empty());
    }
    #[test]
    fn deduplication_leaves_sensitive_groups_intact() {
        let text = "[ServerSettings]\nHarvestAmountMultiplier=1\nHarvestAmountMultiplier=2 ; URL=https://example.org/?token=abc\n";
        let doc = Document::build("GameUserSettings.ini", text, text, &[]);
        assert!(doc.duplicates.is_empty());
        assert_eq!(doc.deduplicate(text, true), text);
        assert_eq!(doc.deduplicate(text, false), text);
    }
    #[test]
    fn every_hunk_can_be_reverted_without_reformatting() {
        for (before, after) in [
            ("", "a"),
            ("a\n", ""),
            ("a\nb\nc\nd\n", "ä\rb\nc\nd\nx"),
            ("x\nx\ny\n", "x\ny\nx\n"),
            ("a\r\nb", "b\na\n"),
        ] {
            let mut result = after.to_owned();
            for h in diff(before, after).iter().rev() {
                result.replace_range(h.new.clone(), &before[h.old.clone()]);
            }
            assert_eq!(result, before);
        }
    }
    #[test]
    fn syntax_pairs_are_unicode_offsets_and_respect_strings() {
        assert_eq!(matching_pair("Δ=(A=\")\")", 2), Some((2, 8)));
        assert_eq!(matching_pair("Δ=(A=\")\")", 5), Some((5, 7)));
        assert_eq!(matching_pair("A=(B=1", 2), None);
        assert_eq!(matching_pair("A[3]", 4), Some((1, 3)));
    }
    #[test]
    fn line_commands_keep_trailing_newline_policy() {
        let text = "  é=2\rb=3";
        let d = Document::build("Game.ini", text, text, &[]);
        assert_eq!(line_edit(text, &d, 1, "Move up").unwrap(), "b=3\r  é=2");
        assert_eq!(line_edit(text, &d, 1, "Duplicate").unwrap(), "  é=2\rb=3\rb=3");
        assert_eq!(line_edit(text, &d, 0, "Comment").unwrap(), "  ;é=2\rb=3");
    }
}
