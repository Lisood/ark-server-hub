//! Proposed changes to private plugin settings. Never persist this report or log its paths.
//! Only replace individual source tokens or append members. A decoded JSON number can
//! lose precision, and the editor's shortened labels are not unique property names.
use crate::plugin_document::{Index, Kind, LIMIT};
use std::{collections::BTreeMap, ops::Range};

pub(crate) struct Proposal {
    pub(crate) text: String,
    pub(crate) applied: Vec<String>,
    pub(crate) conflicts: Vec<String>,
}

struct Document<'a> {
    text: &'a str,
    index: Index,
}

impl<'a> Document<'a> {
    fn parse(text: &'a str) -> Result<Self, String> {
        let index = Index::parse(text, true)?;
        if index.plain {
            return Err("Too many settings to merge safely. Compare the files manually.".into());
        }
        if index.fields.first().is_none_or(|f| f.kind != Kind::Object) {
            return Err("Only JSON objects support a defaults merge.".into());
        }
        Ok(Self { text, index })
    }

    fn raw(&self, id: usize) -> &'a str {
        &self.text[self.index.fields[id].span.clone()]
    }

    fn key(&self, id: usize) -> Result<String, String> {
        let field = &self.index.fields[id];
        let raw = self.text[field.start..field.span.start].trim_end().trim_end_matches(':').trim();
        serde_json::from_str(raw).map_err(|_| "Could not identify a JSON property.".into())
    }

    fn can_add(&self, id: usize, path: &str) -> Result<bool, String> {
        let field = &self.index.fields[id];
        if field.kind == Kind::Array || requires_manual_review(path) {
            return Ok(false);
        }
        // A whole new section can itself hide lists or ambiguous property names.
        for &child in &field.children {
            let next = child_path(path, &self.key(child)?)?;
            if !self.can_add(child, &next)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

// Sample credentials, data locations and outbound destinations never qualify
// as safe defaults, even if an operator retained the old publisher value.
fn requires_manual_review(path: &str) -> bool {
    let normalized = path.to_ascii_lowercase().replace(['_', '-', ' '], "");
    [
        "password",
        "passwd",
        "secret",
        "token",
        "apikey",
        "privatekey",
        "webhook",
        "connectionstring",
        "mysql",
        "database",
        "dbpath",
        "discord",
        "url",
        "endpoint",
    ]
    .iter()
    .any(|word| normalized.contains(word))
        || normalized.ends_with("/pass")
}

fn child_path(path: &str, key: &str) -> Result<String, String> {
    // Same JSON pointer escaping as the private side-by-side comparison.
    let next = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
    if next.len() > 512
        || key
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    {
        return Err("A setting path cannot be shown safely. Compare the files manually.".into());
    }
    Ok(next)
}

#[derive(Default)]
struct Changes {
    edits: Vec<(Range<usize>, String)>,
    applied: Vec<String>,
    conflicts: Vec<String>,
}

impl Changes {
    fn object(&mut self, docs: &[Document<'_>; 3], ids: [usize; 3], path: &str) -> Result<(), String> {
        let [old, local, new] = docs;
        let mut keys = BTreeMap::<String, [Option<usize>; 3]>::new();
        for (column, (doc, id)) in docs.iter().zip(ids).enumerate() {
            for &child in &doc.index.fields[id].children {
                keys.entry(doc.key(child)?).or_default()[column] = Some(child);
            }
        }

        // There is no schema-level proof that a new sibling isn't the replacement
        // for a removed property. Do not install a fresh default over a renamed override.
        let possible_rename = keys.values().any(|[o, _, n]| o.is_some() && n.is_none());
        let mut additions = Vec::new();
        for (key, fields) in keys {
            let next = child_path(path, &key)?;
            match fields {
                // A local-only property or one already removed on both sides.
                [None, _, None] | [_, None, None] => {}
                [None, None, Some(n)] if !possible_rename && new.can_add(n, &next)? => {
                    additions.push(n);
                    self.applied.push(next);
                }
                [None, Some(l), Some(n)] if local.raw(l) == new.raw(n) => {}
                [Some(o), None, Some(n)] if old.raw(o) == new.raw(n) => {}
                [Some(o), Some(l), Some(n)] => {
                    let kind = old.index.fields[o].kind;
                    let field = &local.index.fields[l];
                    if kind != field.kind || kind != new.index.fields[n].kind {
                        self.conflicts.push(next);
                    } else if kind == Kind::Object {
                        self.object(docs, [o, l, n], &next)?;
                    } else if local.raw(l) != new.raw(n) && old.raw(o) != new.raw(n) {
                        // Compare exact tokens, including numeric precision and string escapes.
                        if kind == Kind::Array || old.raw(o) != local.raw(l) || requires_manual_review(&next) {
                            self.conflicts.push(next);
                        } else {
                            self.edits.push((field.span.clone(), new.raw(n).to_owned()));
                            self.applied.push(next);
                        }
                    }
                }
                _ => self.conflicts.push(next),
            }
        }

        if !additions.is_empty() {
            let object = &local.index.fields[ids[1]];
            let first = object
                .children
                .first()
                .map_or(object.span.end - 1, |&i| local.index.fields[i].start);
            let at = object
                .children
                .last()
                .map_or(object.span.start + 1, |&i| local.index.fields[i].span.end);
            let indent = &local.text[object.span.start + 1..first];
            // A large whitespace prefix must not be repeated for every addition.
            let indent = if indent.len() <= 128 { indent } else { " " };
            let mut insertion = String::new();
            additions.sort_unstable();
            for i in additions {
                if !object.children.is_empty() || !insertion.is_empty() {
                    insertion.push(',');
                }
                insertion.push_str(indent);
                let field = &new.index.fields[i];
                insertion.push_str(&new.text[field.start..field.span.end]);
            }
            self.edits.push((at..at, insertion));
        }
        Ok(())
    }
}

pub(crate) fn propose(old: &str, local: &str, new: &str) -> Result<Proposal, String> {
    let mut changes = Changes::default();
    {
        let docs = [Document::parse(old)?, Document::parse(local)?, Document::parse(new)?];
        changes.object(&docs, [0; 3], "Root")?;
    }
    // Rebuild once. Repeated replace_range calls on thousands of keys are quadratic.
    changes.edits.sort_unstable_by_key(|(span, _)| span.start);
    let mut text = String::with_capacity(local.len());
    let mut cursor = 0;
    for (span, replacement) in changes.edits {
        text.push_str(&local[cursor..span.start]);
        text.push_str(&replacement);
        cursor = span.end;
    }
    text.push_str(&local[cursor..]);
    if text.len() > LIMIT {
        return Err("The proposed settings exceed the 4 MiB limit.".into());
    }
    // Individually valid files can exceed the field count limit when combined.
    Document::parse(&text)?;
    Ok(Proposal {
        text,
        applied: changes.applied,
        conflicts: changes.conflicts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_requested_source_spans_change_and_the_second_pass_is_a_no_op() {
        let old = r#"{"rate":1,"General":{"flag":false,"local":2}}"#;
        let local = concat!(
            " {\r\n\t\"\\u0072ate\":1,\r\n\t",
            r#""unknown":[18446744073709551619,"é","\u0061",1.200e+2],"General":{"local":5,"flag":false}"#,
            "\r\n}\r\n"
        );
        let new = r#"{"General":{"flag":true,"local":2,"z":3,"a":"\u0061"},"rate":1.0200e+3,"b":null}"#;
        let expected = local
            .replace("ate\":1,", "ate\":1.0200e+3,")
            .replace("false}", r#"true,"z":3,"a":"\u0061"}"#)
            .replace("\r\n}", ",\r\n\t\"b\":null\r\n}");
        let plan = propose(old, local, new).unwrap();
        assert_eq!(plan.text, expected);
        assert_eq!(plan.applied.len(), 5);
        assert!(plan.conflicts.is_empty());
        let again = propose(old, &plan.text, new).unwrap();
        assert!(again.applied.is_empty() && again.conflicts.is_empty());
        assert_eq!(again.text, expected);
    }

    #[test]
    fn retain_incompatible_changes_without_blocking_safe_sibling_edits() {
        let old = r#"{"count":1,"id":18446744073709551616,"list":[1],"type":false,"deleted":1,"empty":{}}"#;
        let local = r#"{"count":1,"id":18446744073709551617,"list":[1],"type":false,"empty":{},"local":"private"}"#;
        let new = r#"{"count":2,"id":3,"list":[2],"type":0,"deleted":2,"empty":{"x":1},"local":"other","extra":{"arr":[]}}"#;
        let plan = propose(old, local, new).unwrap();
        assert_eq!(plan.text, local.replace("count\":1", "count\":2").replace("{}", r#"{"x":1}"#));
        assert_eq!(plan.applied, ["Root/count", "Root/empty/x"]);
        assert_eq!(
            plan.conflicts,
            ["Root/deleted", "Root/extra", "Root/id", "Root/list", "Root/local", "Root/type"]
        );
    }

    #[test]
    fn never_switch_data_or_service_destinations_as_a_side_effect() {
        let old = r#"{"UseMysql":false,"DB_Path":"old","webhook":"a","x":1}"#;
        let new = r#"{"UseMysql":true,"DB_Path":"new","webhook":"b","x":2,"service":{"ApiKey":"c"}}"#;
        let plan = propose(old, old, new).unwrap();
        assert_eq!(plan.applied, ["Root/x"]);
        assert_eq!(plan.conflicts.len(), 4);
        assert_eq!(plan.text, old.replace('1', "2"));
    }

    #[test]
    fn do_not_guess_renames_or_reinsert_intentionally_removed_settings() {
        let old = r#"{"old":1,"absent":false}"#;
        let local = r#"{"old":2}"#;
        let new = r#"{"new":1,"absent":false}"#;
        let plan = propose(old, local, new).unwrap();
        assert!(plan.applied.is_empty());
        assert_eq!(plan.conflicts, ["Root/new", "Root/old"]);
        assert_eq!(plan.text, local);
    }

    #[test]
    fn escaped_and_truncated_display_names_never_alias() {
        let prefix = "a".repeat(258);
        let old = format!(r#"{{"{prefix}a":0,"{prefix}b":1,"a/b~":2,"a":{{"b~":3}}}}"#);
        let local = old.replace("a/b~", r#"a\/b~"#);
        let new = old.replace("b\":1", "b\":4").replace("~\":2", "~\":5");
        let plan = propose(&old, &local, &new).unwrap();
        assert_eq!(plan.text, new.replace("a/b~", r#"a\/b~"#));
        assert!(plan.applied.contains(&"Root/a~1b~0".into()));
        assert_eq!(plan.applied.len(), 2);
    }

    #[test]
    fn reject_invalid_baselines_and_unsafe_inputs_without_exposing_values() {
        assert!(propose("{}", "{}", r#"{"new":{"name\u202e":"private"}}"#).is_err());
        let too_deep = format!(r#"{{"a":{}0{}}}"#, "[".repeat(64), "]".repeat(64));
        let too_long = format!(r#"{{"{}":1}}"#, "p".repeat(510));
        for bad in [
            "",
            "null",
            "[]",
            r#"{"a":[{"x":"private","\u0078":"private"}]}"#,
            r#"{"a":"private",}"#,
            r#"{"a\nb":"private"}"#,
            &too_deep,
            &too_long,
        ] {
            for inputs in [[bad, "{}", "{}"], ["{}", bad, "{}"], ["{}", "{}", bad]] {
                let [old, local, new] = inputs;
                let error = propose(old, local, new).err().expect("unsafe input accepted");
                assert!(!error.contains("private"));
            }
        }
    }

    #[test]
    fn reject_oversized_union_of_individually_valid_objects() {
        let local = format!(r#"{{"secret":"{}"}}"#, "x".repeat(LIMIT - 13));
        assert_eq!(local.len(), LIMIT);
        let result = propose("{}", &local, r#"{"x":0}"#);
        assert!(result.err().unwrap().contains("4 MiB"));
    }
}
