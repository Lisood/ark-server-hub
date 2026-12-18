# Contributing

Start with the [Windows build instructions](README.md#building). Use the pinned Rust toolchain and keep `Cargo.lock` in sync with intentional dependency changes. The [Windows CI workflow](.github/workflows/ci.yml) defines the checks on a push or pull request. The release process also exercises MCP over stdio.

## Test a change

Run the README commands from a fresh PowerShell session in the checkout. To keep temporary settings and logs away from your real profiles, set these paths in that session first. Close the shell when done.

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

1. Review the staged files with `git diff --cached --stat` and `git diff --cached --check`. Check the author, committer and annotated tagger identities privately. A GitHub noreply address can keep a personal mailbox out of Git. Check the history reachable from the intended branch and tag before sharing them.
2. Match the Cargo version, lockfile, release notes and tag. Verify the final commit with `git status --short` and `git rev-parse HEAD`. Push only the intended branch and reviewed tag. Avoid bulk tag and mirror pushes, which can include unrelated history.
3. Run the tests above on the exact revision. With the desktop closed, run `python -I tools/package.py --build` from a clean checkout. Retain the private symbols for this revision. A normal Cargo release build can contain local paths.
4. Review both ZIP inventories and manifests. Check the revision, executable hashes and source contents, including fixtures and images. Do not upload the whole `dist` directory. Keep `dist/private/`, PDBs, old builds, raw evidence and signing secrets private.
5. Test the extracted programs on a clean Windows account. Check startup, clipboard, Narrator, links, tray exit and `.\arkhub.exe help`. Try a fresh setup and an upgrade from the preceding release with disposable data. Exercise import, backup, restore, restart and restricted remote access. Record failures, skipped cases, memory behaviour and the exact build tested.
6. Follow the [signed release guide](packaging/RELEASING.md) to sign the exact packages you tested and verify the draft assets against the release version and revision. The desktop and CLI reject the fixture key. Mark betas as prereleases and check anonymous download access after publication.
