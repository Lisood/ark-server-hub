//! Index a private settings file by source ranges. Never round-trip values through floats or a map.
use std::collections::HashSet;
use std::ops::Range;

pub(super) const LIMIT: usize = 4 * 1024 * 1024;
const MAX_FIELDS: usize = 32_768;
const MAX_PATH: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Object,
    Array,
    String,
    Number,
    Bool,
    Null,
    Ini,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Object => "Object",
            Self::Array => "List",
            Self::String => "Text",
            Self::Number => "Number",
            Self::Bool => "Switch",
            Self::Null => "Null",
            Self::Ini => "Value",
        }
    }

    pub fn accepts(self, token: &str) -> bool {
        match self {
            Self::String => serde_json::from_str::<String>(token).is_ok(),
            Self::Number => {
                token.trim() == token
                    && matches!(token.as_bytes().first(), Some(b'-' | b'0'..=b'9'))
                    && serde_json::from_str::<serde::de::IgnoredAny>(token).is_ok()
            }
            Self::Bool => matches!(token, "true" | "false"),
            Self::Ini => !token.contains(['\n', '\r', '\0']),
            _ => false,
        }
    }
}

#[derive(Debug)]
pub(super) struct Field {
    pub label: String,
    pub kind: Kind,
    pub span: Range<usize>,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub(super) start: usize,
}

#[derive(Debug, Default)]
pub(super) struct Index {
    pub fields: Vec<Field>,
    pub plain: bool,
}

fn short(s: &str) -> String {
    if s.len() <= MAX_PATH {
        s.to_owned()
    } else {
        format!("{}…", &s[..s.floor_char_boundary(MAX_PATH)])
    }
}

impl Index {
    fn add(&mut self, start: usize, parent: Option<usize>, label: String, kind: Kind, span: Range<usize>) -> Option<usize> {
        if self.plain {
            return None;
        }
        if self.fields.len() >= MAX_FIELDS {
            self.fields.clear();
            self.plain = true;
            return None;
        }
        let i = self.fields.len();
        self.fields.push(Field {
            start,
            label,
            kind,
            span,
            parent,
            children: Vec::new(),
        });
        if let Some(parent) = parent {
            self.fields[parent].children.push(i);
        }
        Some(i)
    }

    pub fn parse(text: &str, json: bool) -> Result<Self, String> {
        if text.len() > LIMIT {
            return Err("This file exceeds the 4 MiB settings limit.".into());
        }
        if text.contains('\0') {
            return Err("Remove the NUL character before saving.".into());
        }
        if !json {
            let mut idx = Self::default();
            let mut offset = 0;
            let mut heading = String::new();
            for (n, line) in text.split_inclusive('\n').enumerate() {
                let row = line.trim();
                if row.starts_with('[') && row.ends_with(']') {
                    heading = short(row);
                } else if !row.is_empty() && !row.starts_with([';', '#']) {
                    let Some((key, value)) = line.trim_end_matches(['\r', '\n']).split_once('=') else {
                        return Err(format!("Line {} needs a section or key=value. Use Raw to repair it.", n + 1));
                    };
                    if key.trim().is_empty() {
                        return Err(format!("Line {} is missing a setting name.", n + 1));
                    }
                    let start = offset + key.len() + 1 + value.len() - value.trim_start().len();
                    let label = format!("{} {}  (line {})", heading, short(key.trim()), n + 1);
                    idx.add(start, None, label, Kind::Ini, start..start + value.trim().len());
                }
                offset += line.len();
            }
            return Ok(idx);
        }
        // Validate all syntax once. IgnoredAny bypasses serde_json's f64 materialisation.
        serde_json::from_str::<serde::de::IgnoredAny>(text).map_err(|e| {
            format!(
                "Invalid JSON at line {}, column {}. Comments and trailing commas need conversion to strict JSON in Raw.",
                e.line(),
                e.column()
            )
        })?;
        let mut parser = Parser {
            text,
            at: 0,
            index: Self::default(),
        };
        parser.ws();
        parser.value(0, None, "Root".into(), parser.at)?;
        Ok(parser.index)
    }

    pub fn remove(&self, i: usize) -> Option<Range<usize>> {
        let item = &self.fields[i];
        let siblings = &self.fields[item.parent?].children;
        let n = siblings.iter().position(|&k| k == i)?;
        Some(if let Some(&next) = siblings.get(n + 1) {
            item.start..self.fields[next].start
        } else if n > 0 {
            self.fields[siblings[n - 1]].span.end..item.span.end
        } else {
            item.start..item.span.end
        })
    }

    pub fn reposition(&self, text: &str, i: usize, delta: isize) -> Option<(Range<usize>, String)> {
        let siblings = &self.fields[self.fields[i].parent?].children;
        let n = siblings.iter().position(|&k| k == i)?;
        let j = *siblings.get(n.checked_add_signed(delta)?)?;
        let (a, b) = (&self.fields[i.min(j)], &self.fields[i.max(j)]);
        let range = a.start..b.span.end;
        Some((
            range,
            format!(
                "{}{}{}",
                &text[b.start..b.span.end],
                &text[a.span.end..b.start],
                &text[a.start..a.span.end]
            ),
        ))
    }
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
    index: Index,
}

impl Parser<'_> {
    fn byte(&self) -> u8 {
        self.text.as_bytes().get(self.at).copied().unwrap_or(0)
    }
    fn ws(&mut self) {
        while self.byte().is_ascii_whitespace() {
            self.at += 1;
        }
    }
    fn string(&mut self) -> Result<String, String> {
        let begin = self.at;
        self.at += 1;
        loop {
            match self.byte() {
                0 => return Err("Unterminated JSON string.".into()),
                b'"' => {
                    self.at += 1;
                    break;
                }
                b'\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
        serde_json::from_str(&self.text[begin..self.at]).map_err(|_| format!("Invalid string near byte {}.", begin + 1))
    }

    fn value(&mut self, depth: u8, parent: Option<usize>, label: String, start: usize) -> Result<(), String> {
        let kind = match self.byte() {
            b'{' => Kind::Object,
            b'[' => Kind::Array,
            b'"' => Kind::String,
            b't' | b'f' => Kind::Bool,
            b'n' => Kind::Null,
            _ => Kind::Number,
        };
        let i = self.index.add(start, parent, label, kind, self.at..self.at);
        match kind {
            Kind::Object | Kind::Array => {
                if depth >= 64 {
                    return Err("JSON nesting exceeds 64 levels.".into());
                }
                self.at += 1;
                self.ws();
                let mut seen = HashSet::new();
                let mut n = 0;
                while !matches!(self.byte(), b']' | b'}') {
                    let start = self.at;
                    let key = if kind == Kind::Object {
                        let k = self.string()?;
                        let label = short(&k);
                        if !seen.insert(k) {
                            return Err(format!(
                                "Duplicate JSON key near byte {}. Use Raw to choose which to keep.",
                                start + 1
                            ));
                        }
                        self.ws();
                        self.at += 1;
                        self.ws();
                        label
                    } else {
                        format!("[{n}]")
                    };
                    // A child can reach MAX_FIELDS and clear the entire index.
                    // Continue validating the rest of the document in raw mode.
                    let path = i
                        .and_then(|i| self.index.fields.get(i))
                        .map_or_else(String::new, |field| short(&format!("{} / {key}", field.label)));
                    self.value(depth + 1, i, path, start)?;
                    n += 1;
                    self.ws();
                    if self.byte() != b',' {
                        break;
                    }
                    self.at += 1;
                    self.ws();
                }
                self.at += 1;
            }
            Kind::String => {
                self.string()?;
            }
            _ => {
                while !matches!(self.byte(), 0 | b',' | b']' | b'}') && !self.byte().is_ascii_whitespace() {
                    self.at += 1;
                }
            }
        }
        if let Some(field) = i.and_then(|i| self.index.fields.get_mut(i)) {
            field.span.end = self.at;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_edits_preserve_numbers_unicode_order_escapes_and_line_endings() {
        let mut text = "{\r\n  \"id\":18446744073709551619,\"clé\":[false,1.0200e+3,\"\\u00e9\"]\r\n}".to_string();
        let index = Index::parse(&text, true).unwrap();
        let field = &index.fields[3];
        assert_eq!(field.label, "Root / clé / [0]");
        text.replace_range(field.span.clone(), "true");
        assert_eq!(text, "{\r\n  \"id\":18446744073709551619,\"clé\":[true,1.0200e+3,\"\\u00e9\"]\r\n}");
    }

    #[test]
    fn reject_decoded_duplicates_invalid_dialects_excess_depth_and_invalid_numbers() {
        for s in [r#"{"x":1,"\u0078":2}"#, r#"{"x":1,}"#, r#"{"x"://oops}"#] {
            assert!(Index::parse(s, true).is_err());
        }
        for n in [64, 65] {
            assert_eq!(Index::parse(&format!("{}0{}", "[".repeat(n), "]".repeat(n)), true).is_ok(), n == 64);
        }
        assert!(Kind::Number.accepts("12345678901234567890123456789"));
        assert!(!Kind::Number.accepts("true"));
        assert!(!Kind::Number.accepts("1,0"));
    }

    #[test]
    fn oversized_form_falls_back_to_raw_and_still_checks_remaining_keys() {
        let at_limit = format!("[{}0]", "0,".repeat(MAX_FIELDS - 2));
        assert_eq!(Index::parse(&at_limit, true).unwrap().fields.len(), MAX_FIELDS);
        let large = format!(r#"{{"items":{at_limit},"after":1}}"#);
        let index = Index::parse(&large, true).unwrap();
        assert!(index.plain && index.fields.is_empty());
        let duplicate = large.replace("after", "items");
        assert!(Index::parse(&duplicate, true).is_err());
    }

    #[test]
    fn structural_edits_keep_sibling_delimiters_valid() {
        let s = r#"{"a":[1, {"z":3}, 4],"b":9}"#;
        let index = Index::parse(s, true).unwrap();
        let mut moved = s.to_string();
        let (span, new) = index.reposition(s, 3, -1).unwrap();
        moved.replace_range(span, &new);
        assert_eq!(moved, r#"{"a":[{"z":3}, 1, 4],"b":9}"#);
        for n in 1..index.fields.len() {
            let mut edited = s.to_string();
            edited.replace_range(index.remove(n).unwrap(), "");
            Index::parse(&edited, true).unwrap();
        }
    }

    #[test]
    fn ini_preserves_repeats_trivia_and_equals() {
        let mut text = ";heading\r\n[x]\r\n foo = abc=123 \r\n foo=2".to_string();
        let index = Index::parse(&text, false).unwrap();
        assert_eq!(index.fields.len(), 2);
        text.replace_range(index.fields[0].span.clone(), "bar");
        assert_eq!(text, ";heading\r\n[x]\r\n foo = bar \r\n foo=2");
    }
}
