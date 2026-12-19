# Shipping a signed Hub update

The desktop checks public GitHub releases. Keep the repository private until you are ready for public downloads. A private release returns a project error to the app even if your browser can open it. Older builds cannot learn a new trust key from a download.

## Before opening the Windows beta

- Check that the repository name matches the updater, publisher and README links. Review the full tracked tree, both ZIPs and GitHub’s source archives for personal data, credentials, private paths, stale screenshots and build outputs. Keep debug symbols private.
- Confirm permission to distribute each bundled service client. Verify that the Windows notices include the Bootstrap Icons license. Share the release key fingerprints through a separate trusted channel so users can check their first download.
- Protect the release branch and tags, require passing CI and enable private vulnerability reporting. Verify that an outside tester can find the reporting form and download the Windows x64 prerelease. Keep an eye on private reports throughout the beta.
- Build the Windows programs with `python tools/package.py --build` to link the Visual C++ runtime statically. Extract the ZIP on a clean Windows installation without the Visual C++ redistributable. Check `arkhub.exe --help`, desktop startup, tray access and restart.
- On a disposable server, check a backup, restore, Undo and update before and after a restart. Include a shared installation. Confirm player progress, administrator membership and revoked access after recovery.

## Signing machine

Use the publisher's Windows account and a trusted Python 3.11+ installation with `cryptography>=41` and `pywin32`. Install GitHub CLI and sign in only on the publishing machine. Desktop users need neither Python nor a GitHub login.

The two public keys live in `packaging/release-keys`. The signer reads the encrypted private keys from `%LOCALAPPDATA%\ArkServerHubSigning`. Windows DPAPI protects them for the current account. Neither private key belongs in the repository, a release asset, a log or CI. Keep the signing account secure. A process running as that account can use its keys. Both keys depend on the same Windows profile. Back up that profile and verify recovery independently before relying on it. Copying the encrypted files alone to another account won't work.

`python -P tools/sign_release.py check-keys` signs a random challenge with each key. Use `init` only to bootstrap a new project without keys. It refuses to overwrite either pair. Use `--key backup` with both prepare and draft for an intentional switch. To rotate keys, ship the replacement public key in a build signed with a key existing clients already trust. Remove the retired key after users have upgraded. If both keys are lost or compromised, distribute a fresh trusted build manually.

## Update the documentation

1. Add a section at the top of [CHANGELOG.md](../CHANGELOG.md) headed `## vVERSION`, using the exact package version from Cargo.toml. Describe the visible change, who needs it and any upgrade steps. Use absolute links in release notes so they work on the GitHub release page.
2. Check the [full feature list](../README.md#full-feature-list) against the build. Add new features, remove retired ones and note any platform limits. Review the [screenshots](../README.md#explore-the-desktop) and replace changed screens with sample data. Check the operator guide, permissions, network connections and in-app help for changes to defaults or behaviour.
3. Run `python -I tools/release_docs.py --write` and review the diff. Commit the notes, README and any updated guides or screenshots together. Run `python -I tools/release_docs.py` to check them.

The README shows the first entry. The publisher takes the same text from the signed source archive for the GitHub draft. If a change is needed, update the source and rebuild before signing.

## Before a release

Use a fresh version greater than any public release in its channel. Match `Cargo.toml`, `Cargo.lock` and the display strings in `assets/app.rc`. The fixed Windows version fields and `assets/app.manifest` use the three core numbers followed by zero. Use file flags `0x2` for prereleases and `0x0` for stable builds. The tag is `v` plus the exact Cargo version. A prerelease suffix such as `-beta.1` keeps the release off the stable channel. Commit the reviewed files and check that the checkout is clean. Run the [build and test checks](../CONTRIBUTING.md#building) and these commands from the repository root.

```powershell
cargo build --locked
python -P tools/test_sign_release.py
cargo test --locked --config .github/ci.toml --lib selfupdate::smoke -- --ignored --nocapture
python -P tools/sign_release.py check-keys
python tools/package.py --build
python -P tools/sign_release.py prepare dist/github
```

The smoke tests use a public GitHub repository for transport and temporary signing keys for a real executable swap in a disposable folder. The publisher test mocks GitHub writes. Run the packager with the Hub closed. Use a new empty output folder per release. For a combined release pass `--lane dist --lane <linux-lane>` to prepare. The installer checks a legacy minisign Ed25519 signature over the exact bytes of `SHA256SUMS.txt`. The signed comment includes the version and full Git revision. Do not edit, rename or re-compress the outputs.

On an interactive Windows desktop with the Hub closed, run the GUI rehearsal below. It uses temporary keys and an isolated settings folder. It checks that the updated desktop confirms startup, finishes recovery and stays running, then closes the disposable instance. It also checks that the installed version is no longer offered. Run it again with the downloaded draft assets during final verification.

```powershell
$env:ARK_HUB_UPGRADE_GUI = "1"
try {
    cargo test --locked --config .github/ci.toml --lib selfupdate::smoke::github_windows_upgrade -- --ignored --test-threads=1
} finally {
    Remove-Item Env:ARK_HUB_UPGRADE_GUI
}
```

## Draft and review

When ready, push the release commit and its matching tag. Run `python -P tools/sign_release.py draft dist/github` to verify the signature, checksums and remote tag, then create a **draft** at `Lisood/ark-server-hub`. Only the named program and source ZIPs, any validated Linux archives, `release-manifest.json`, `SHA256SUMS.txt` and `SHA256SUMS.txt.minisig` are uploaded. Never upload the build folder or PDBs.

Review the draft notes and prerelease setting. To verify the uploaded bytes, download the draft assets into a new directory and check them before publishing. Substitute the intended tag and the backup public key if appropriate.

```powershell
$tag = "v" + (cargo metadata --format-version 1 --no-deps --locked | ConvertFrom-Json).packages[0].version
gh release download $tag --repo Lisood/ark-server-hub --dir dist/review
python tools/package.py --check-assets dist/review --tag $tag --key packaging/release-keys/ark-server-hub-release.pub
$env:ARK_HUB_SIGNED_ASSETS = (Resolve-Path dist/review).Path
try {
    cargo test --locked --config .github/ci.toml --lib selfupdate::smoke::github_windows_upgrade -- --ignored
} finally {
    Remove-Item Env:ARK_HUB_SIGNED_ASSETS
}
```

With this variable set, the smoke test also installs the downloaded assets into a second disposable directory using only the embedded release keys. It relaunches with `--version` and compares both executables against the local release build. Keep the build from the packaging step in place until this passes.

Publish from GitHub after review. Use **Check now** on a disposable older signed installation with the right channel enabled. Check the release notes, cancel and retry the download, restart, and verify the reported version. Check again to confirm the offer is gone. Keep published assets immutable. Correct a bad release with a higher version.
