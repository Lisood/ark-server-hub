# Contributing to Ark Server Hub

## Building

Build on 64-bit Windows with the MSVC C++ build tools and the Windows SDK's resource compiler. Rustup uses the repository's Rust 1.96.1 toolchain with rustfmt and Clippy. The crate declares Rust 1.95 as its minimum. Install Node.js and Python 3.11 or later for the tool tests. Run from the source root with the Hub closed for the MCP test.

```powershell
cargo build --locked
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --config .github/ci.toml
node --test tools/test_web.mjs
python -I tools/test_package.py
python -I tools/test_mcp.py
```

The CI test profile keeps the build small. Use the [isolated test folders](#test-a-change) before running tests with local data. Cargo writes the debug programs to `target/current/debug/`. A Git checkout is required to package a tagged release.

`python tools/package.py --build` builds the release with local paths remapped, runs packaging, web and MCP tests, and writes the Windows archives and checksums to `dist/`. Keep `dist/private/` private. The PDB names the build PC's folders. Follow the [publisher guide](packaging/RELEASING.md) to prepare a signed GitHub release.

The web tests run the shipped page script with mocked HTTP responses and timers. For desktop releases, also check that a copied join address pastes outside the app, Narrator reads the focused controls, and help links open in the default browser.

For maintainers, the optional build input `.cargo/asa-client.key` supplies the ASA client value for the game-specific endpoint. It is excluded from Git but embedded in the built program. Never use a personal API key there.

## Test a change

The [CI workflow](.github/workflows/ci.yml) lists the required checks. Keep `Cargo.lock` in sync with intentional dependency changes. For a documentation change, run `python -I tools/release_docs.py` and `python -I tools/test_package.py`.

Run the build commands above from a fresh PowerShell session in the checkout. To keep temporary settings and logs away from your real profiles, set these paths in that session first. Close the shell when done.

```powershell
$sandbox = New-Item -ItemType Directory -Path (Join-Path $PWD "target\test-$([guid]::NewGuid())") -Force
foreach ($name in 'APPDATA', 'LOCALAPPDATA', 'TEMP', 'TMP') {
    $folder = New-Item -ItemType Directory -Path (Join-Path $sandbox.FullName $name)
    Set-Item -Path "Env:$name" -Value $folder.FullName
}
```

Use `cargo test --locked --config .github/ci.toml` for the full default Windows suite. The profile changes compiler settings. Ignored tests still need their own prerequisites. List them with `cargo test --locked --config .github/ci.toml -- --ignored --list` and check each fixture before running it. Some tests need a real installation, live services, Docker or a long timeout. Keep production profiles out of these runs.

For the dependency policy, install the CI version with `cargo install cargo-deny --version 0.20.2 --locked --debug` and run `cargo deny --locked check`. Review [exceptions](deny.toml) when changing dependencies or ZIP handling. Compare any full-lockfile audit findings with the Windows build using `cargo tree --locked --target x86_64-pc-windows-msvc -i CRATE`. Document why each exception remains applicable.

For Linux work, see the [test installer](packaging/linux/INSTALL.md), [compatibility evidence](tools/linux-evidence/README.md) and [performance harness](tools/perf/README.md). Windows tests alone cannot qualify Linux.

## Review a change

- For a bug fix, add a regression test that fails before the fix and passes after it.
- Keep every test and its assertions unless you can show that another test covers exactly the same behavior.
- Use code comments to explain why the code works this way. Keep review IDs, ticket numbers, change history and descriptions of obvious code out of comments.
- Use the standard library or existing dependencies when a few lines will do.
- Update user-facing instructions, **App settings** > **Help**, and the relevant command help whenever behaviour changes. Document defaults, upgrade effects and any new data sent outside the machine.
- Use synthetic profiles and credentials in fixtures. Remove private paths, player data, webhook URLs, screenshots of real installations and unredacted logs. See [security reporting](SECURITY.md) for sensitive issues.

## Prepare a Windows beta

[Refresh the release notes and README](packaging/RELEASING.md#update-the-documentation) before committing. CI and the publisher check that both match the Cargo version.

1. Review the staged files with `git diff --cached --stat` and `git diff --cached --check`. Check the author, committer and annotated tagger identities privately. A GitHub noreply address can keep a personal mailbox out of Git. Check the history reachable from the intended branch and tag before sharing them.
2. Match the Cargo version, lockfile, release notes and tag. Verify the final commit with `git status --short` and `git rev-parse HEAD`. Push only the intended branch and reviewed tag. Avoid bulk tag and mirror pushes, which can include unrelated history.
3. Run the tests above on the exact revision. With the desktop closed, run `python -I tools/package.py --build` from a clean checkout. Retain the private symbols for this revision. A normal Cargo release build can contain local paths.
4. Review both ZIP inventories and manifests. Check the revision, executable hashes and source contents, including fixtures and images. Do not upload the whole `dist` directory. Keep `dist/private/`, PDBs, old builds, raw evidence and signing secrets private.
5. Test the extracted programs on a clean Windows account. Check startup, clipboard, Narrator, links, tray exit and `.\arkhub.exe help`. Try a fresh setup and an upgrade from the preceding release with disposable data. Exercise import, backup, restore, restart and restricted remote access. Record failures, skipped cases, memory behaviour and the exact build tested.
6. Follow the [signed release guide](packaging/RELEASING.md) to sign the exact packages you tested and verify the draft assets against the release version and revision. The desktop and CLI reject the fixture key. Mark betas as prereleases and check anonymous download access after publication.

## Project layout

| Path | Purpose |
|---|---|
| `src/ui/` | The window, one file per page, and the shared `theme.rs` |
| `src/engine.rs`, `src/engine/` | Starts, stops, updates and backs up servers, one file per job |
| `src/supervise.rs` | The once-a-second watch: logs, schedules, auto-start |
| `src/checks.rs` | Smart checks and their fixes |
| `src/launch.rs` | Command line and server ini values |
| `src/process.rs`, `src/conpty.rs`, `src/net.rs` | Windows process control, live SteamCMD output, ports and public address |
| `src/rcon.rs`, `src/steam.rs` | RCON client, SteamCMD and Ark Server API |
| `src/arkversion.rs` | Reads the game version from the server program |
| `src/banlist.rs` | Reads and writes the game's ban file |
| `src/backup.rs`, `src/mods.rs` | Backups and restore, mods |
| `src/schedule.rs`, `src/events.rs`, `src/dynamic.rs` | Timing, yearly events, live settings |
| `src/logwatch.rs`, `src/ini.rs`, `src/catalog.rs` | Reading logs and ini files, the settings list |
| `src/web.rs`, `src/bot.rs`, `src/webhooks.rs` | Web page, Discord bot, alerts |
| `src/ipc.rs`, `src/ipc/` | Same-user named pipe, tool permissions, activity and events |
| `src/bin/hubctl.rs`, `src/catalogue.rs`, `src/mcp.rs`, `src/mcp_settings.rs` | Command line client, MCP tool catalogue, protocol and assistant settings |
| `src/ui/cli_tools.rs` | CLI and MCP settings tab, server access and recent activity |
| `src/eos.rs` | Public server list and player name lookups |
| `src/arkasm_db.rs`, `src/asadm.rs` | Importing from ArkASM and ASADedicatedManager |
| `src/import.rs`, `src/import/source.rs`, `src/engine/imports.rs` | Detecting sources, reviewing changes and applying imports |
| `src/appupdate.rs`, `src/selfupdate.rs`, `src/release_sig.rs` | Release discovery, installation and signature checks |
| `src/host/`, `src/host_runtime.rs`, `src/bin/hubd.rs` | Host API, background services and the Linux daemon |
| `src/config.rs`, `src/secure.rs`, `src/certs.rs` | Saved settings, secret encryption, Windows certificates |

## Interface design

Ark Server Hub has its own near-black design with a yellow accent, with a Discord-inspired server rail and a dashboard for all servers. Each server groups its pages under Server, World and Automation; backups sit beside its status, console and players. Orange indicates warnings, separately from selected navigation and primary actions. Dashboard actions wrap onto another row in a narrow window.

## Interface rules

- Every button is one height (`BUTTON_HEIGHT`). There are no smaller buttons.
- Buttons that belong together use `button_row`, which gives them equal widths.
- Grey out buttons one at a time with `add_enabled` when they sit in a wrapping row.
- On and off settings use the `tick` switch and number boxes use `number`, so on and off are easy to tell apart and a number never looks like a button.
- A Remove with no dialog behind it uses `remove_button`, which takes a second click.
- On Windows, `theme::icon` uses the system icon font and text uses Segoe UI with a built-in fallback. The non-Windows desktop embeds Inter and a Bootstrap Icons subset documented in `assets/fonts/README.md`.
- The side rail expands to show server names and returns to exactly its narrow size. It stays narrow in a small window, so pages keep their room.
- Colours are named in `theme.rs`, and text sizes come from `theme::scale`. Pop-up titles use `dialog_title`.
- Numbers use the fixed-width face and words use the text face (`fact_tile`, `stat_strip`).
- A card never sits inside another card. A note inside a card is drawn as a coloured line instead of a box.
- Labels have no dash, dot or pipe separators, no emoji and no words in capitals. "More" goes last in a toolbar.
- File and folder checks go through `on_disk`, which asks the disk once a second at most.
- The app draws its own title bar (`title_bar.rs`) with the window buttons and a notification bell. Anything that needs a fix and anything that happened (crashes, finished updates, failures) goes to the bell through `engine.notify`, not into banners on a page. Toasts only confirm what was just clicked.

The tests fail if any of these are broken, except the order of toolbar buttons and the use of `on_disk`, which are kept by review. `src/ui/guards.rs` checks the interface source itself, so a new page is covered as soon as it exists. A card inside a card stops a debug build.
