use std::path::{Path, PathBuf};

/// The non-test part of each Rust source file, as (path, text), with every `#[cfg(test)] mod` block blanked
/// out line for line, so line numbers stay true even when a test module precedes shipped code.
fn shipped_sources() -> Vec<(PathBuf, String)> {
    shipped_files(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src"), true)
}

/// The shipped part of each `.rs` file under `folder` (and below it when `deep`), as (path, text), by path.
/// A file only a `#[cfg(test)] mod name;` line pulls in is test code from its first line, so it is left out
/// with whatever sits below it; that is how a test module moved to its own file stays out of the scan.
/// Both source scanners (this file's and `ui/guards.rs`) read through this.
pub(crate) fn shipped_files(folder: &Path, deep: bool) -> Vec<(PathBuf, String)> {
    fn walk(dir: &Path, deep: bool, out: &mut Vec<PathBuf>) {
        for path in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path()) {
            if path.is_dir() {
                if deep {
                    walk(&path, deep, out);
                }
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let mut paths = Vec::new();
    walk(folder, deep, &mut paths);
    paths.sort();
    let mut shipped = Vec::new();
    let mut test_files: Vec<PathBuf> = Vec::new();
    for path in paths {
        let text = std::fs::read_to_string(&path).expect("a source file");
        let (code, test_modules) = blank_test_modules(&text);
        // `x.rs` keeps its child modules in `x/`; `mod.rs`, `main.rs` and `lib.rs` keep theirs beside them.
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let home = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let home = if matches!(stem.as_str(), "mod" | "main" | "lib") {
            home
        } else {
            home.join(&stem)
        };
        for name in test_modules {
            test_files.push(home.join(format!("{name}.rs")));
            test_files.push(home.join(&name).join("mod.rs"));
        }
        shipped.push((path, code));
    }
    // A test module's own children (`tests/more.rs`) are test code too.
    let test_homes: Vec<PathBuf> = test_files.iter().map(|file| file.with_extension("")).collect();
    shipped.retain(|(path, _)| !test_files.contains(path) && !test_homes.iter().any(|home| path.starts_with(home) && path != home));
    shipped
}

/// `text` with each `#[cfg(test)]` module's lines left empty, and the names of the test modules it only
/// declares (`#[cfg(test)] mod tests;`), whose code is in another file. A module opens with `mod name {` on
/// the line after its attribute, and ends where its braces balance. Braces inside strings, characters and
/// comments aren't counted, since a test's text often holds lone ones (`"{\"ini\":["`, a raw string with
/// a `}` at the start of a line). A module that never closes is a panic, not a guess.
pub(crate) fn blank_test_modules(text: &str) -> (String, Vec<String>) {
    let lines: Vec<&str> = text.lines().map(|line| line.trim_end_matches('\r')).collect();
    let mut out = String::with_capacity(text.len());
    let mut declared = Vec::new();
    let mut test_attribute = false;
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        let tidy = line.trim();
        let module = tidy
            .strip_prefix("pub(crate) mod ")
            .or_else(|| tidy.strip_prefix("pub(super) mod "))
            .or_else(|| tidy.strip_prefix("pub mod "))
            .or_else(|| tidy.strip_prefix("mod "));
        match module {
            Some(rest) if test_attribute && tidy.ends_with('{') => {
                let end = module_end(&lines, at).unwrap_or_else(|| {
                    panic!(
                        "the test module `{}` (line {}) never closes",
                        rest.trim_end_matches('{').trim(),
                        at + 1
                    )
                });
                // The module's own lines, from its `mod` line to the closing brace, stay as empty lines.
                out.push_str(&"\n".repeat(end - at + 1));
                at = end + 1;
                test_attribute = false;
                continue;
            }
            Some(rest) if test_attribute && tidy.ends_with(';') => {
                declared.push(rest.trim_end_matches(';').trim().to_string());
                test_attribute = false;
            }
            // Other attributes and comments may sit between #[cfg(test)] and its module.
            _ => test_attribute = tidy == "#[cfg(test)]" || (test_attribute && (tidy.starts_with("#[") || tidy.starts_with("//"))),
        }
        out.push_str(line);
        out.push('\n');
        at += 1;
    }
    (out, declared)
}

/// The index of the line where the braces opened on line `start` balance, reading the source as Rust
/// does: no brace inside a string (plain or raw), a character, a line comment or a block comment counts.
fn module_end(lines: &[&str], start: usize) -> Option<usize> {
    #[derive(Clone, Copy, PartialEq)]
    enum Lex {
        Code,
        Block,
        Text,
        Raw,
    }
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let (mut state, mut depth, mut comments, mut hashes) = (Lex::Code, 0u32, 0u32, 0usize);
    for (number, line) in lines.iter().enumerate().skip(start) {
        let chars: Vec<char> = line.chars().collect();
        let at = |i: usize| chars.get(i).copied();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            match state {
                Lex::Block => {
                    if c == '/' && at(i + 1) == Some('*') {
                        comments += 1;
                        i += 1;
                    } else if c == '*' && at(i + 1) == Some('/') {
                        comments -= 1;
                        i += 1;
                        if comments == 0 {
                            state = Lex::Code;
                        }
                    }
                }
                Lex::Text => {
                    if c == '\\' {
                        i += 1;
                    } else if c == '"' {
                        state = Lex::Code;
                    }
                }
                Lex::Raw => {
                    if c == '"' && chars[i + 1..].iter().take_while(|h| **h == '#').count() >= hashes {
                        i += hashes;
                        state = Lex::Code;
                    }
                }
                Lex::Code => match c {
                    '/' if at(i + 1) == Some('/') => break,
                    '/' if at(i + 1) == Some('*') => {
                        (state, comments) = (Lex::Block, 1);
                        i += 1;
                    }
                    '"' => state = Lex::Text,
                    // r"..", r#".."#, br".." and the like, but not the `r` that ends a name.
                    'r' if i == 0 || !ident(chars[i - 1]) || (chars[i - 1] == 'b' && (i < 2 || !ident(chars[i - 2]))) => {
                        let marks = chars[i + 1..].iter().take_while(|h| **h == '#').count();
                        if at(i + 1 + marks) == Some('"') {
                            (state, hashes) = (Lex::Raw, marks);
                            i += 1 + marks;
                        }
                    }
                    // A character such as '{' or '\u{7b}', but not a lifetime ('a).
                    '\'' => {
                        if at(i + 1) == Some('\\') {
                            if let Some(close) = chars.get(i + 3..).and_then(|rest| rest.iter().position(|q| *q == '\'')) {
                                i += 3 + close;
                            }
                        } else if at(i + 2) == Some('\'') {
                            i += 2;
                        }
                    }
                    '{' => depth += 1,
                    '}' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return Some(number);
                        }
                    }
                    _ => {}
                },
            }
            i += 1;
        }
    }
    None
}

/// The scan above must cover every shipped line and no test: a miscounted brace would end it early or late.
#[test]
fn the_shipped_code_scanned_is_all_of_it() {
    let sources = shipped_sources();
    // Shipped code from after a first test module, where the old scan stopped. Found in any scanned file, so
    // moving it to another file (or its tests to `x/tests.rs`) doesn't fail the guard, while losing it from the scan does.
    for code in [
        "pub fn settle_ports(",
        "fn free_ports_in(",
        "pub fn new_ports_for(",
        "pub(crate) fn effective_binds(",
        "pub(crate) fn running_ports(",
        "Fix::NewPorts(endpoint) =>",
        "Forward UDP port",
        "pub(crate) fn apply_install(",
    ] {
        assert!(
            sources.iter().any(|(_, text)| text.contains(code)),
            "no scanned file holds `{code}`: it must be scanned up to and past it"
        );
    }
    for (path, text) in &sources {
        assert!(
            !text.lines().any(|line| line.trim_start().starts_with("#[test]")),
            "{} still has test code in the scan",
            path.display()
        );
        assert_eq!(
            text.lines().count(),
            std::fs::read_to_string(path).unwrap().lines().count(),
            "{} keeps its line numbers",
            path.display()
        );
    }
}

/// ARK: Survival Evolved used the port above the game port too; ASA doesn't. Shipped code that adds one to
/// a port (`port + 1`, `port.saturating_add(1)` and the like) is how that rule came back in every place it
/// was found. This is a lint on those spellings, not the guard: it misses other forms (`1 + port`, `port += 1`),
/// and the behaviour tests (`asa_game_ports_next_to_each_other_dont_clash` and the others) are what
/// keep the rule from coming back. Honest code that needs the next port up, such as a search for a free page
/// port, says so with `// port-scan: allow` and why on that line.
#[test]
fn no_shipped_code_adds_one_to_a_port() {
    let mut found = Vec::new();
    for (path, text) in shipped_sources() {
        for (number, line) in joined_lines(&text) {
            if flagged_as_adding_to_a_port(&line) {
                found.push(format!("{}:{number}: {}", path.display(), line.trim()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "shipped code adds one to a port, as ARK: Survival Evolved's port above the game port did: {found:#?}"
    );
}

/// Each line, numbered from 1, with the lines rustfmt split off it (they start with `.` or `+`), so a split chain
/// such as `server.rcon_port` then `.saturating_add(1)` reads as one.
fn joined_lines(text: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = text.lines().collect();
    (0..lines.len())
        .map(|at| {
            let mut joined = lines[at].trim_end().to_string();
            for next in lines[at + 1..].iter().map(|l| l.trim()).take_while(|l| l.starts_with(['.', '+'])) {
                if next.starts_with('+') {
                    joined.push(' ');
                }
                joined.push_str(next);
            }
            (at + 1, joined)
        })
        .collect()
}

/// Whether the lint objects to `line`: its code, without a trailing comment (a `//` inside a string, as in a URL,
/// isn't one), adds one to a port, and the line doesn't carry the allow marker.
fn flagged_as_adding_to_a_port(line: &str) -> bool {
    if line.contains("// port-scan: allow") {
        return false;
    }
    let (mut quoted, mut end, mut previous) = (false, line.len(), ' ');
    for (at, c) in line.char_indices() {
        if c == '"' && previous != '\\' {
            quoted = !quoted;
        } else if !quoted && c == '/' && previous == '/' {
            end = at - 1;
            break;
        }
        previous = c;
    }
    adds_one_to_a_port(&line[..end])
}

#[test]
fn the_port_lint_reads_code_after_a_url_and_honours_its_allow_marker() {
    assert!(
        flagged_as_adding_to_a_port(r#"let page = format!("https://x/{}", port + 1);"#),
        "code after a URL in a string is still code"
    );
    assert!(!flagged_as_adding_to_a_port(
        "let next = port + 1; // port-scan: allow the web page's port is free to move up"
    ));
    assert!(!flagged_as_adding_to_a_port("// the old rule was port + 1"));
    assert!(flagged_as_adding_to_a_port("let next = port + 1; // not allowed"));
    for split in [
        "let next = server\n    .rcon_port\n    .saturating_add(1);\n",
        "let next = launched.port\n    + 1;\n",
    ] {
        assert!(
            joined_lines(split).iter().any(|(_, line)| flagged_as_adding_to_a_port(line)),
            "a chain rustfmt split over lines is still read: {split}"
        );
    }
}

/// True when `code` adds one to a name ending in `port`, or to `game`, in any of the forms the old rule took.
fn adds_one_to_a_port(code: &str) -> bool {
    [".saturating_add(1)", ".checked_add(1)", ".wrapping_add(1)", " + 1", "+1"]
        .iter()
        .any(|pattern| {
            code.match_indices(pattern).any(|(at, _)| {
                // The name just before it, such as `launched.port` or `server.rcon_port`.
                let name: String = code[..at]
                    .chars()
                    .rev()
                    .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '.')
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                let last = name.rsplit('.').next().unwrap_or("").to_lowercase();
                last.ends_with("port") || last == "game"
            })
        })
}

/// The guard above would miss its own target if it couldn't see one, so it is tried on the forms that came back.
#[test]
fn the_port_guard_sees_each_form_of_the_old_rule() {
    let hits = adds_one_to_a_port;
    for old in [
        "[launched.port, launched.port.saturating_add(1)]",
        "let game = [server.port, server.port + 1];",
        "used.contains(&(game + 1))",
        "free(port+1)",
    ] {
        assert!(hits(old), "{old}");
    }
    for fine in [
        "failures.saturating_add(1)",
        "keep.max(1).saturating_add(1)",
        "list_imports(folder).len() + 1",
        "port + console_offset",
    ] {
        assert!(!hits(fine), "{fine}");
    }
}

/// The attributes of the function on line `at`, joined: the lines above it back to the end of the previous item
/// (a line ending in `}`, `;` or `{`) or a blank line, without comments. An attribute may run over several lines.
fn attributes_above(lines: &[&str], at: usize) -> String {
    let above: Vec<&str> = lines[..at]
        .iter()
        .rev()
        .map(|l| l.trim())
        .take_while(|l| !l.is_empty() && (l.starts_with("//") || !(l.ends_with('}') || l.ends_with(';') || l.ends_with('{'))))
        .filter(|l| !l.starts_with("//"))
        .collect();
    above.into_iter().rev().collect::<Vec<_>>().join(" ")
}

/// Attributes that stop a test running: `#[ignore]`, or one behind a condition (`#[cfg_attr(windows, ignore)]`), on one line or several.
fn ignores_the_test(attributes: &str) -> bool {
    attributes.contains("#[ignore") || (attributes.contains("#[cfg_attr(") && attributes.contains("ignore"))
}

#[test]
fn an_ignore_behind_a_condition_is_an_ignore_too() {
    assert!(ignores_the_test("#[ignore]") && ignores_the_test("#[ignore = \"slow\"]"));
    assert!(
        ignores_the_test("#[cfg_attr(windows, ignore)]")
            && ignores_the_test("#[cfg_attr(all(test, windows), ignore = \"needs a display\")]")
    );
    assert!(!ignores_the_test("#[test]") && !ignores_the_test("#[cfg_attr(test, allow(dead_code))]"));
    // Over several lines, with a comment between.
    let lines = [
        "fn other() {}",
        "#[test]",
        "#[cfg_attr(",
        "    windows,",
        "    // slow",
        "    ignore",
        ")]",
        "fn reg_x_thing() {}",
    ];
    let above = attributes_above(&lines, 7);
    assert!(above.contains("#[test]") && ignores_the_test(&above), "{above}");
    // Not the previous function's attributes.
    let lines = ["#[ignore]", "fn earlier() {}", "#[test]", "fn reg_x_thing() {}"];
    assert!(!ignores_the_test(&attributes_above(&lines, 3)));
}

/// The web page's regression tests are Node tests, which cargo doesn't run by itself; this runs them with the Rust
/// ones. Without `node` it says so and passes, as a PC with no Node can still build and test the program, and
/// `tools/package.py` refuses to package without it.
#[test]
fn the_web_page_tests_run_with_cargo_test() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if std::process::Command::new("node").arg("--version").output().is_err() {
        eprintln!("skipped: node isn't installed, so tools/test_web.mjs didn't run");
        return;
    }
    let run = std::process::Command::new("node")
        .args(["--test", "tools/test_web.mjs"])
        .current_dir(&root)
        .output()
        .expect("node ran");
    assert!(
        run.status.success(),
        "node --test tools/test_web.mjs failed:\n{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}

/// The version is typed in Cargo.toml, the manifest and the resource file; the exe's file properties follow the last two.
#[test]
fn the_version_is_the_same_in_cargo_the_manifest_and_the_resource() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let read = |name: &str| std::fs::read_to_string(root.join(name)).expect(name);
    let cargo = read("Cargo.toml");
    let version = cargo
        .lines()
        .find_map(|line| line.trim().strip_prefix("version = \"")?.strip_suffix('"'))
        .expect("the package version")
        .to_string();
    // Windows needs four numbers for the assembly and fixed fields. The display strings keep the full version.
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
    let four = concat!(
        env!("CARGO_PKG_VERSION_MAJOR"),
        ".",
        env!("CARGO_PKG_VERSION_MINOR"),
        ".",
        env!("CARGO_PKG_VERSION_PATCH"),
        ".0"
    );
    let commas = four.replace('.', ",");
    let flags = if env!("CARGO_PKG_VERSION_PRE").is_empty() { "0x0" } else { "0x2" };
    let manifest = read("assets/app.manifest");
    assert!(
        manifest.contains(&format!("name=\"ArkServerHub\" version=\"{four}\"")),
        "the manifest's assemblyIdentity must say {four}"
    );
    let resource = read("assets/app.rc");
    for expected in [
        format!("FILEVERSION {commas}"),
        format!("PRODUCTVERSION {commas}"),
        format!("FILEFLAGS {flags}"),
        format!("VALUE \"FileVersion\", \"{version}\""),
        format!("VALUE \"ProductVersion\", \"{version}\""),
    ] {
        assert!(resource.contains(&expected), "assets/app.rc must say `{expected}`");
    }
}

// The inline eframe dependency in [dependencies] is the only entry that grants
// these features directly to this app. A comment or a similarly named feature
// cannot satisfy the assertion.
fn assert_eframe_feature(feature: &str) {
    let dependencies = include_str!("../Cargo.toml")
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .skip_while(|line| *line != "[dependencies]")
        .skip(1)
        .take_while(|line| !line.starts_with('['));
    let inline = dependencies
        .filter_map(|line| line.split_once('='))
        .find_map(|(key, value)| (key.trim() == "eframe").then_some(value))
        .expect("inline eframe dependency");
    let features = inline
        .split_once("features = [")
        .and_then(|(_, list)| list.split_once(']'))
        .expect("eframe features")
        .0;
    let quoted = format!("\"{feature}\"");
    assert!(
        features.split(',').any(|item| item.trim() == quoted),
        "eframe must enable {feature}"
    );
}

#[test]
fn clipboard_feature_is_enabled() {
    assert_eframe_feature("clipboard");
}

#[test]
fn accessibility_feature_is_enabled() {
    assert_eframe_feature("accesskit");
}

#[test]
fn browser_links_feature_is_enabled() {
    assert_eframe_feature("links");
}

/// The scanner's own fixtures: the layouts a pure move produces, and the ones that fooled the old brace-free reader.
#[test]
fn a_test_module_is_found_by_its_braces_not_its_layout() {
    let text = "fn shipped_before() {}\n#[cfg(test)]\n#[allow(unused)]\nmod tests {\n    const RAW: &str = r#\"\n}\n\"#;\n    const QUOTE: char = '\"';\n    const OPEN: char = '{';\n    fn a<'a>(x: &'a str) { /* } */ }\n    // }\n}\nfn shipped_after() {}\n";
    let (code, declared) = blank_test_modules(text);
    assert!(declared.is_empty());
    assert_eq!(code.lines().count(), text.lines().count(), "line numbers stay true");
    assert!(
        code.contains("fn shipped_before() {}") && code.contains("fn shipped_after() {}"),
        "code on both sides stays: {code:?}"
    );
    assert!(
        !code.contains("RAW") && !code.contains("QUOTE") && !code.contains("OPEN"),
        "the module's body goes: {code:?}"
    );
    // Indented, as a module nested in another one is.
    let (code, _) =
        blank_test_modules("mod outer {\n    #[cfg(test)]\n    mod tests {\n        fn t() {}\n    }\n    fn shipped() {}\n}\n");
    assert!(code.contains("fn shipped() {}") && !code.contains("fn t()"), "{code:?}");
    let (code, _) = blank_test_modules("#[cfg(test)]\npub(super) mod tests {\n    #[test] fn t() {}\n}\nfn shipped() {}\n");
    assert!(code.contains("fn shipped() {}") && !code.contains("#[test]"), "{code:?}");
    // Without the test attribute a module is shipped code.
    assert!(blank_test_modules("mod menu {\n    fn x() {}\n}\n").0.contains("fn x()"));
}

#[test]
#[should_panic(expected = "never closes")]
fn a_test_module_that_never_closes_is_a_failure_not_a_guess() {
    blank_test_modules("#[cfg(test)]\nmod tests {\n    fn t() { let s = \"}\"; \n");
}

#[test]
fn a_test_module_in_its_own_file_is_left_out_of_the_scan() {
    let (code, declared) =
        blank_test_modules("fn shipped() {}\n#[cfg(test)]\nmod tests;\n#[cfg(test)]\npub(crate) mod fixtures;\nmod real;\n");
    assert_eq!(declared, ["tests", "fixtures"]);
    assert!(code.contains("fn shipped()") && code.contains("mod real;"));

    let root = std::env::temp_dir().join(format!("hub-guard-scan-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (file, text) in [
        ("main.rs", "#[cfg(test)]\nmod top;\nmod a;\nmod b;\n"),
        ("top.rs", "fn only_a_test() {}\n"),
        ("a.rs", "#[cfg(test)]\nmod tests;\nfn a() {}\n"),
        ("a/tests.rs", "fn test_a() {}\n"),
        ("a/tests/more.rs", "fn test_more() {}\n"),
        ("a/deeper/real.rs", "fn deeper() {}\n"),
        ("b/mod.rs", "#[cfg(test)]\nmod t;\nfn b() {}\n"),
        ("b/t.rs", "fn test_b() {}\n"),
    ] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let names = |deep| -> Vec<String> {
        let mut found: Vec<String> = shipped_files(&root, deep)
            .iter()
            .map(|(p, _)| {
                p.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/")
            })
            .collect();
        found.sort();
        found
    };
    assert_eq!(names(true), ["a.rs", "a/deeper/real.rs", "b/mod.rs", "main.rs"]);
    assert_eq!(names(false), ["a.rs", "main.rs"], "a shallow read stays in its folder");
    std::fs::remove_dir_all(&root).unwrap();
}
