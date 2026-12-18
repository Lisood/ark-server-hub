//! Design rules every page keeps, checked on each test run so a fixed problem can't come back.
//! They read the interface's own source, so a new page is covered the moment its file exists.
//! Colours and text sizes live in `theme.rs`; the pages only name them.

use crate::findings_guard::shipped_files;
use std::path::{Path, PathBuf};

/// The code of each `.rs` file under `folder`, as (file name, code): what ships, with every test module
/// blanked out line for line (code after one is still read) and every file that only holds tests left out.
fn read_sources(folder: &Path) -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = shipped_files(folder, true)
        .into_iter()
        .map(|(path, code)| (path.file_name().unwrap().to_string_lossy().into_owned(), code))
        .collect();
    files.sort();
    files
}

/// Each interface file's name and its code, including any in a folder below `src/ui`.
fn sources() -> Vec<(String, String)> {
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src").join("ui");
    let files = read_sources(&folder);
    assert!(files.len() > 10, "the interface files weren't found in {}", folder.display());
    files
}

/// Every source file under `src`, which is where buttons are drawn outside the interface folder too
/// (the web page and the bot). A new file is covered the moment it exists, with no list to keep.
pub(super) fn every_source() -> Vec<(String, String)> {
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let files = read_sources(&folder);
    assert!(files.len() > 30, "the source files weren't found in {}", folder.display());
    files
}

/// Tiny buttons looked clustered and were hard to click, so they're not allowed back.
pub(super) fn tiny_buttons(files: &[(String, String)]) -> Vec<String> {
    let tiny = concat!("small", "_button(");
    let small = concat!(".small", "()");
    places(files, |line| {
        line.contains(tiny) || (line.contains("Button::new") && line.contains(small))
    })
}

/// A plain tick box or number box looks wrong beside the rest, so each goes through the theme.
pub(super) fn raw_tick_or_number_boxes(files: &[(String, String)]) -> Vec<String> {
    let raw_tick = concat!(".check", "box(");
    // Even inside `number`, as only `amount` holds the arrow keys and a screen reader's value to the range.
    let raw_number = concat!("egui::Drag", "Value");
    let pages: Vec<(String, String)> = files.iter().filter(|(name, _)| name != "theme.rs").cloned().collect();
    places(&pages, |line| line.contains(raw_tick) || line.contains(raw_number))
}

/// This pairing squeezed buttons into columns one letter wide, so it isn't allowed back.
pub(super) fn greyed_groups_in_wrapping_rows(files: &[(String, String)]) -> Vec<String> {
    let group = concat!("add_enabled", "_ui(");
    let wrapping = concat!("horizontal", "_wrapped(");
    let indent = |line: &str| line.len() - line.trim_start().len();
    let mut hits = Vec::new();
    for (name, code) in files {
        let lines: Vec<&str> = code.lines().collect();
        for (number, line) in lines.iter().enumerate().filter(|(_, l)| l.contains(group)) {
            let mut floor = indent(line);
            let mut inside_wrapping = false;
            for ancestor in lines[..number].iter().rev() {
                let trimmed = ancestor.trim();
                if trimmed.is_empty() || trimmed.starts_with("//") {
                    continue;
                }
                let level = indent(ancestor);
                if level < floor {
                    floor = level;
                    if ancestor.contains(wrapping) {
                        inside_wrapping = true;
                        break;
                    }
                    // A nested vertical, grid or scroll layout resets wrapping width.
                    if ancestor.contains(".vertical(") || ancestor.contains("Grid::new(") || ancestor.contains("ScrollArea::") {
                        break;
                    }
                    if floor == 0 {
                        break;
                    }
                }
            }
            if inside_wrapping {
                hits.push(format!("{name}:{}: {}", number + 1, line.trim()));
            }
        }
    }
    hits
}

/// The pages, which use the theme rather than define it.
fn pages() -> Vec<(String, String)> {
    sources().into_iter().filter(|(name, _)| name != "theme.rs").collect()
}

/// Every place `needle` appears, as "file:line: text".
fn places(files: &[(String, String)], found: impl Fn(&str) -> bool) -> Vec<String> {
    // A line marked `// guards:` says why it is the exception, such as a window title.
    let skipped = |line: &str| line.trim_start().starts_with("//") || line.contains("// guards:");
    let mut hits = Vec::new();
    for (name, code) in files {
        let lines: Vec<&str> = code.lines().collect();
        for (number, line) in lines.iter().enumerate() {
            if skipped(line) {
                continue;
            }
            // The line alone, and up to the end of its statement, as rustfmt splits a long call over lines.
            let mut statement = String::new();
            for next in lines[number..].iter().take(12).filter(|next| !skipped(next)) {
                statement.push_str(next.trim());
                let code = next.split_once(" //").map_or(*next, |(code, _)| code);
                if code.trim_end().ends_with([';', '{', '}']) {
                    break;
                }
            }
            if found(line) || found(&statement) {
                hits.push(format!("{name}:{}: {}", number + 1, line.trim()));
            }
        }
    }
    hits
}

/// The text inside the double quotes on a line, which is what people read.
fn quoted(line: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current: Option<String> = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match (&mut current, c) {
            (Some(text), '\\') => {
                text.push(c);
                if let Some(next) = chars.next() {
                    text.push(next);
                }
            }
            (Some(_), '"') => parts.push(current.take().unwrap_or_default()),
            (Some(text), _) => text.push(c),
            // A quote mark written as a character isn't the start of text.
            (None, '\'') if chars.peek() == Some(&'"') => {
                chars.next();
            }
            (None, '"') => current = Some(String::new()),
            (None, _) => {}
        }
    }
    parts
}

#[test]
fn colours_come_from_the_theme() {
    let named = |line: &str| {
        line.match_indices("Color32::").any(|(at, _)| {
            let rest = &line[at + "Color32::".len()..];
            !rest.starts_with("TRANSPARENT")
        })
    };
    let hits = places(&pages(), named);
    assert!(
        hits.is_empty(),
        "colours written into a page instead of named in theme.rs:\n{}",
        hits.join("\n")
    );
}

#[test]
fn text_sizes_come_from_the_scale() {
    let starts_with_digit = |line: &str, call: &str| {
        line.match_indices(call)
            .any(|(at, _)| line[at + call.len()..].starts_with(|c: char| c.is_ascii_digit()))
    };
    let literal = |line: &str| {
        [".size(", "FontId::proportional(", "FontId::monospace(", "FontId::new("]
            .iter()
            .any(|call| starts_with_digit(line, call))
            || (line.contains("TEXT_SIZE") && line.contains("f32 =") && !line.contains("scale::"))
    };
    let hits = places(&sources(), literal);
    assert!(
        hits.is_empty(),
        "text sizes off the type scale (use theme::scale):\n{}",
        hits.join("\n")
    );
}

#[test]
fn text_has_no_separator_marks_emoji_or_shouting() {
    let emoji = |c: char| matches!(u32::from(c), 0x1F300..=0x1FAFF | 0x2600..=0x27BF | 0x2B00..=0x2BFF);
    let marks = ['·', '•', '→', '←', '»', '«', '|'];
    let bad = |line: &str| {
        // Quoted text with no lower-case letter and no space is a code or a name the program uses, not words.
        quoted(line)
            .iter()
            .filter(|text| text.contains(' ') || text.chars().any(|c| c.is_lowercase()))
            .any(|text| {
                text.chars().any(|c| emoji(c) || marks.contains(&c))
                || text.contains(" - ")
                // A label in capitals shouts; short names such as CPU, UDP and IP are fine.
                || text.split(|c: char| !c.is_alphanumeric()).any(|word| word.len() >= 5 && word.chars().all(|c| c.is_ascii_uppercase()))
            })
            || line.contains(".to_uppercase()")
    };
    let hits = places(&pages(), bad);
    assert!(
        hits.is_empty(),
        "separator marks, emoji or capitals in what people read:\n{}",
        hits.join("\n")
    );
}

#[test]
fn pop_up_titles_share_one_look() {
    let hits = places(&pages(), |line| {
        line.contains(".family(semibold())") && line.contains("scale::TITLE")
    });
    assert!(hits.is_empty(), "pop-up titles go through dialog_title:\n{}", hits.join("\n"));
}

#[test]
fn no_page_uses_a_tiny_button() {
    let hits = tiny_buttons(&every_source());
    assert!(hits.is_empty(), "use a normal button:\n{}", hits.join("\n"));
}

#[test]
fn tick_boxes_and_number_boxes_use_the_shared_look() {
    let hits = raw_tick_or_number_boxes(&every_source());
    assert!(hits.is_empty(), "use tick or number:\n{}", hits.join("\n"));
}

#[test]
fn nothing_greyed_out_as_a_group_sits_in_a_wrapping_row() {
    let hits = greyed_groups_in_wrapping_rows(&every_source());
    assert!(hits.is_empty(), "use add_enabled on each button:\n{}", hits.join("\n"));
}

/// What differs between systems: a `cfg` on the target, Windows' own std parts and native window handles.
fn platform_code(files: &[(String, String)]) -> Vec<String> {
    let needles = [
        concat!("cfg(", "windows"),
        concat!("cfg(not(", "windows"),
        concat!("cfg!(", "windows"),
        concat!("target", "_os"),
        concat!("target", "_family"),
        concat!("os::", "windows"),
        concat!("os::", "unix"),
        concat!("Raw", "WindowHandle"),
        concat!("window", "_handle"),
        concat!("hw", "nd"),
    ];
    places(files, |line| needles.iter().any(|needle| line.contains(needle)))
}

/// The screens are the same on every system; what differs lives in the platform modules outside
/// `src/ui` (spec "Where the platform boundary belongs", Window and platform).
#[test]
fn screens_hold_no_platform_code() {
    let hits = platform_code(&sources());
    assert!(
        hits.is_empty(),
        "move this into a platform module outside src/ui:\n{}",
        hits.join("\n")
    );
    let sample = |code: &str| platform_code(&[("page.rs".to_string(), code.to_string())]).len();
    assert_eq!(sample(concat!("#[cfg(", "windows)]\nfn f() {}\n")), 1);
    assert_eq!(sample(concat!("use std::os::", "windows::process::CommandExt;\n")), 1);
    assert_eq!(sample(concat!("let h = cc.window", "_handle();\n")), 1);
    assert_eq!(sample("crate::desktop::watch_breaks(&engine, cc);\n"), 0);
}

#[test]
fn the_button_rules_reach_pages_the_old_list_left_out() {
    // A violating page the checks never listed.
    let source_names: Vec<String> = every_source().into_iter().map(|(name, _)| name).collect();
    for left_out in ["game_editors.rs", "log_viewer.rs", "title_bar.rs"] {
        assert!(
            source_names.iter().any(|name| name == left_out),
            "{left_out} isn't among the files the rules read"
        );
    }
    let tiny = concat!("small", "_button(");
    let group = concat!("add_enabled", "_ui(");
    let wrapping = concat!("horizontal", "_wrapped(");
    let mut files = every_source();
    files.push((
        "fixture_page.rs".into(),
        format!(
            "fn draw() {{\n    if ui.{tiny}\"Go\") {{}}\n    ui.{wrapping}|ui| {{\n        ui.{group}false, |ui| {{}});\n    }});\n}}\n"
        ),
    ));
    assert!(
        tiny_buttons(&files).iter().any(|hit| hit.starts_with("fixture_page.rs:2:")),
        "a tiny button on a page nobody listed must be caught"
    );
    assert!(
        greyed_groups_in_wrapping_rows(&files)
            .iter()
            .any(|hit| hit.starts_with("fixture_page.rs:4:")),
        "a greyed group in a wrapping row must be caught"
    );
    let raw_tick = format!("ui{}&mut x, \"on\");\n", concat!(".check", "box("));
    assert_eq!(
        raw_tick_or_number_boxes(&[("fixture_page.rs".into(), raw_tick.clone()), ("theme.rs".into(), raw_tick)]).len(),
        1,
        "theme.rs may draw the raw box, a page may not"
    );
    // A clean page adds nothing.
    assert!(tiny_buttons(&[("clean.rs".into(), "ui.button(\"Go\");\n".into())]).is_empty());
}

#[test]
fn texts_the_word_check_misreads_state_their_own_tone() {
    let guessed = concat!(".to", "ast(");
    let texts = [
        "A server didn't stop, so the app stays open",
        "A file task is still in progress, so the app stays open",
        "The restart was called off",
        "Profile names cannot be empty",
        "Another link already has that name",
        "That saved map's name can't be used",
        "This folder doesn't exist yet",
        "missing)",
    ];
    let files = every_source();
    for text in texts {
        assert!(
            !places(&files, |line| line.contains(text) && line.contains("toast")).is_empty(),
            "nothing says \"{text}\" now"
        );
    }
    let hits = places(&files, |line| {
        line.contains(guessed) && texts.iter().any(|text| line.contains(text))
    });
    assert!(
        hits.is_empty(),
        "use toast_error, or toast_only_with and a tone:\n{}",
        hits.join("\n")
    );
}

#[test]
fn a_check_sees_a_call_rustfmt_split_over_lines() {
    let code = "fn f() {\n    x.call(\n        \"a\",\n        \"b\",\n    );\n}\n";
    let hits = places(&[("f.rs".into(), code.into())], |s| s.contains("call(") && s.contains("\"b\""));
    assert_eq!(hits, ["f.rs:2: x.call("]);
    // A trailing comment still ends the statement, and a line is checked on its own too.
    let code = "const SIZE: f32 = 18.0; // caption\nlet title = scale::TITLE;\n";
    let hits = places(&[("f.rs".into(), code.into())], |s| s.contains("18.0") && !s.contains("scale::"));
    assert_eq!(hits, ["f.rs:1: const SIZE: f32 = 18.0; // caption"]);
}

#[test]
fn the_reader_finds_text_in_quotes() {
    assert_eq!(
        quoted(r#"ui.label("Online"); x('"'); y("a \"b\" c")"#),
        vec!["Online".to_string(), r#"a \"b\" c"#.to_string()]
    );
}

#[test]
fn nested_greyed_groups_inside_wrapping_rows_are_caught() {
    let nested = format!(
        "fn f(ui: &mut Ui) {{\n    ui.{}(|ui| {{\n        if ready {{\n            ui.{}(true, |ui| {{}});\n        }}\n    }});\n}}\n",
        concat!("horizontal", "_wrapped"),
        concat!("add_enabled", "_ui"),
    );
    assert_eq!(
        greyed_groups_in_wrapping_rows(&[("nested.rs".into(), nested)]).len(),
        1,
        "must catch add_enabled_ui nested inside an if block inside horizontal_wrapped"
    );
}
