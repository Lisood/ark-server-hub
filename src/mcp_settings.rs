//! Assistant configuration shared by the desktop UI and the standalone CLI.
use serde_json::json;
use std::path::Path;

pub fn mcp_settings(exe: &Path, client: &str) -> String {
    mcp_settings_with(exe, client, &["mcp"])
}

#[cfg_attr(not(windows), allow(dead_code))]
fn quote_powershell(text: &str) -> String {
    let escaped = text
        .replace('\x60', "\x60\x60")
        .replace('"', "\x60\"")
        .replace('$', "\x60$")
        .replace('\r', "\x60r")
        .replace('\n', "\x60n");
    format!("\"{escaped}\"")
}

#[cfg_attr(windows, allow(dead_code))]
fn quote_posix(text: &str) -> String {
    if text.contains(['\r', '\n']) {
        let mut out = String::from("$'");
        for ch in text.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("\\'"),
                '\r' => out.push_str("\\r"),
                '\n' => out.push_str("\\n"),
                other => out.push(other),
            }
        }
        out.push('\'');
        out
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

fn quote_shell(text: &str) -> String {
    #[cfg(windows)]
    {
        quote_powershell(text)
    }
    #[cfg(not(windows))]
    {
        quote_posix(text)
    }
}

/// Settings that start `exe` with `args`, such as `--host <address> mcp` for a paired remote Hub.
pub fn mcp_settings_with(exe: &Path, client: &str, args: &[&str]) -> String {
    let exe = exe.to_string_lossy();
    let entry = json!({"command": exe, "args": args});
    match client {
        "vscode" => {
            let mut entry = entry;
            entry["type"] = json!("stdio");
            format!("{}\n", json!({"servers": {"ark-server-hub": entry}}))
        }
        "codex" => {
            let has_control = exe.chars().any(char::is_control);
            let literal = if !has_control && !exe.contains('\'') {
                format!("'{exe}'")
            } else if !has_control && !exe.contains("'''") && !exe.ends_with('\'') {
                format!("'''{exe}'''")
            } else {
                entry["command"].to_string()
            };
            // A JSON array of strings is also a TOML array of basic strings.
            format!(
                "[mcp_servers.ark-server-hub]\ncommand = {literal}\nargs = {}\ntool_timeout_sec = 300\n",
                entry["args"]
            )
        }
        "claude-code" => {
            let plain_flag = |arg: &str| {
                arg == "mcp" || (arg.starts_with('-') && arg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
            };
            let words: Vec<_> = args
                .iter()
                .map(|arg| if plain_flag(arg) { (*arg).to_owned() } else { quote_shell(arg) })
                .collect();
            let settings = json!({"mcpServers": {"ark-server-hub": entry}});
            format!(
                "claude mcp add --transport stdio --scope user ark-server-hub -- {} {}\n\n{settings}\n",
                quote_shell(exe.as_ref()),
                words.join(" ")
            )
        }
        _ => format!("{}\n", json!({"mcpServers": {"ark-server-hub": entry}})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn client_settings_preserve_windows_paths() {
        let exe = Path::new(r"C:\Program Files\Ark Server Hub\arkhub.exe");
        let path = exe.to_str().unwrap();
        let shared = json!({"mcpServers": {"ark-server-hub": {"command": path, "args": ["mcp"]}}});
        for client in ["claude-desktop", "cursor"] {
            assert_eq!(serde_json::from_str::<Value>(&mcp_settings(exe, client)).unwrap(), shared);
        }
        let vscode = serde_json::from_str::<Value>(&mcp_settings(exe, "vscode")).unwrap();
        assert_eq!(
            vscode,
            json!({"servers": {"ark-server-hub": {"type": "stdio", "command": path, "args": ["mcp"]}}})
        );
        let claude_code = mcp_settings(exe, "claude-code");
        let (command, settings) = claude_code.split_once("\n\n").unwrap();
        assert_eq!(
            command,
            format!(
                "claude mcp add --transport stdio --scope user ark-server-hub -- {} mcp",
                quote_shell(path)
            )
        );
        assert_eq!(serde_json::from_str::<Value>(settings).unwrap(), shared);
        assert_eq!(
            mcp_settings(exe, "codex"),
            format!("[mcp_servers.ark-server-hub]\ncommand = '{path}'\nargs = [\"mcp\"]\ntool_timeout_sec = 300\n")
        );
    }

    #[test]
    fn remote_settings_start_the_cli_against_the_paired_host() {
        let exe = Path::new("/usr/bin/ark-server-hubctl");
        let args = ["--host", "https://hub.lan:8443", "mcp"];
        let shared = json!({"mcpServers": {"ark-server-hub": {"command": "/usr/bin/ark-server-hubctl", "args": args}}});
        assert_eq!(
            serde_json::from_str::<Value>(&mcp_settings_with(exe, "cursor", &args)).unwrap(),
            shared
        );
        let claude_code = mcp_settings_with(exe, "claude-code", &args);
        let (command, settings) = claude_code.split_once("\n\n").unwrap();
        assert_eq!(
            command,
            format!(
                "claude mcp add --transport stdio --scope user ark-server-hub -- {} --host {} mcp",
                quote_shell("/usr/bin/ark-server-hubctl"),
                quote_shell("https://hub.lan:8443")
            )
        );
        assert_eq!(serde_json::from_str::<Value>(settings).unwrap(), shared);
        assert_eq!(
            mcp_settings_with(exe, "codex", &args),
            "[mcp_servers.ark-server-hub]\ncommand = '/usr/bin/ark-server-hubctl'\nargs = [\"--host\",\"https://hub.lan:8443\",\"mcp\"]\ntool_timeout_sec = 300\n"
        );
    }

    #[test]
    fn settings_escape_quotes_newlines_and_control_characters() {
        let evil_exe = Path::new("C:\\bin\\hub\"$(id)\n[injected]\x60.exe");
        let codex = mcp_settings(evil_exe, "codex");
        assert!(!codex.contains("\n[injected]"), "TOML newline injection must be escaped: {codex}");
        assert!(
            codex.contains("command = \""),
            "control chars fall back to TOML basic string: {codex}"
        );

        let trailing_quote = Path::new("C:\\bin\\hub'");
        let codex_trailing = mcp_settings(trailing_quote, "codex");
        assert!(codex_trailing.contains("command = \"C:\\\\bin\\\\hub'\""), "{codex_trailing}");

        let claude = mcp_settings_with(
            Path::new("C:\\bin\\hub.exe"),
            "claude-code",
            &["--host", "https://hub.lan\" ; whoami", "--bad flag", "mcp"],
        );
        let (command, _) = claude.split_once("\n\n").unwrap();
        #[cfg(windows)]
        {
            assert!(command.contains("\x60\""), "double quotes are escaped: {command}");
            assert!(command.contains("\"--bad flag\""), "flags with spaces are quoted: {command}");
        }
        #[cfg(not(windows))]
        {
            assert!(
                command.contains("'https://hub.lan\" ; whoami'"),
                "POSIX single quotes isolate metacharacters: {command}"
            );
            assert!(command.contains("'--bad flag'"), "flags with spaces are quoted: {command}");
        }
        assert!(!command.contains('\n'), "command stays on one line: {command}");

        assert_eq!(quote_powershell("a\"$b`c\nd"), "\"a`\"`$b``c`nd\"");
        assert_eq!(quote_posix("a\"$b`c'd"), "'a\"$b`c'\\''d'");
        assert_eq!(quote_posix("a'b\nc\\d"), "$'a\\'b\\nc\\\\d'");
    }
}
