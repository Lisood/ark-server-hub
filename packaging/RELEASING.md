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
2. Check the [full feature list](../README.md#full-feature-list) against the build. Add new features, remove retired ones and note any platform limits. Review the [screenshots](../README.md#explore-the-desktop) and replace changed screens with sample data: run the test `readme_screens_show_sample_data` with `HUB_PICTURES` set to an empty folder and copy the four pictures to `assets/screenshots`. Check the operator guide, permissions, network connections and in-app help for changes to defaults or behaviour.
3. Run `python -I tools/release_docs.py --write` and review the diff. Commit the notes, README and any updated guides or screenshots together. Run `python -I tools/release_docs.py` to check them.

The README shows the first entry. The publisher takes the same text from the signed source archive for the GitHub draft. If a change is needed, update the source and rebuild before signing.

### Account for every feature

The release owner keeps one working table outside the public package. Start it when the first change lands. The reviewer checks it again after the last fix, including any fixes made during signing or draft review.

| Planned or discovered change | Entry point and result | Where it works and default | Evidence at candidate revision | Decision and public note |
| --- | --- | --- | --- | --- |
| Example, disappearing mods | Mods → Hold starts and restarts if all active mods disappear | Per server, warns by default | Record the revision, warn and hold tests, and the result of a second start after approval | Shipped with opt-in hold. Mention the data-loss risk and one-start exception. |

1. Start with the plan, outstanding review decisions and changes since the previous **public** tag. In the public checkout, run `git diff --stat <previous-tag> <candidate-sha>` and `git diff --name-status <previous-tag> <candidate-sha>`. Check newly added files, settings catalogues, platform flags, defaults, UI labels, API routes, installers and recovery behaviour. A single import can contain several features. Repeat the comparison for any commits after the first candidate.
2. Give every planned item and every extra user-facing change a row. Mark it **shipped**, **limited**, **deferred** or **removed**. Record verification separately as source review, automated test, live test or unverified. A successful archive check only establishes what the verifier measured. Record a game load separately. Escalate any unmet release gate for an explicit decision.
3. Trace each action from its visible control to the handler in the candidate. Check the local desktop, connected desktop, browser and host API separately. Record operating system, supported package, required role, default, opt-in behaviour and older-host limits. Confirm disabled features have a clear boundary in the notes. Check the actual downloadable packages before promising platform support.
4. Match each shipped or limited row to a bullet. Small related changes can share one, and details belong in GUIDE.md. Record a reason for omissions such as internal refactoring. Put deferred work in the follow-up list with a next test or decision. A second reviewer should be able to find each advertised action in the candidate and each new user-facing action in the notes.

### Write for the server owner

The reader runs a server at home and wants to know three things: do I need to do anything first, what is new, and is my problem fixed. Every release uses the same layout:

1. The platform line, then two or three sentences on what this release is about.
2. `### Before you update`: only what the owner must do or will be surprised by.
3. `### New`, `### Changed` and `### Fixed`, most useful first. Leave out a heading with nothing under it.
4. `### Known limits`: what doesn't work or wasn't tried for real, said plainly.
5. One line of links.

Write each bullet like this:

- One change per bullet, in one or two short sentences. Use a third only for a warning. If it needs more, explain it in GUIDE.md.
- Start with what the owner sees or can do. A fix names the problem they had, such as “A wipe started from a connected PC no longer reports a failure while it is still running.”
- Use the words on the screen, and bold only the names of buttons, switches and pages.
- Give numbers and names. Leave out praise, sales talk, and how it works inside.
- Keep any risk to worlds, backups or settings, even when shortening.
- Read it aloud. If you wouldn't say it to a friend who runs a server, rewrite it. Watch for the habits of generated text: everything in threes, “not just X but Y”, stock words such as “seamless” or “robust”, and sentences that only repeat the heading.

`python -I tools/release_docs.py` refuses other headings, lines over 300 characters, em dashes and the worst stock words. CI runs it too. It can't tell whether the text is clear or true, so someone who didn't write the notes reads them as an owner would before the release.

Use [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) for the human-facing summary. Use [GitHub’s generated notes](https://docs.github.com/en/repositories/releasing-projects-on-github/automatically-generated-release-notes) to cross-check merged pull requests and contributors. Link the full tag comparison at the end. Keep internal plans, test paths, credentials and unpublished work out of the public text.

- Use `###` subheadings inside a version. The [extractor](../tools/release_docs.py) stops at the next `## ` heading, even when it was meant as a subsection.
- Keep the body, including the install link, below 20 KiB in UTF-8. The [updater](../src/appupdate.rs) limits the text and the [desktop](../src/ui/title_bar.rs) displays it as plain text. Use short paragraphs and bullets. Put links last. Check both the GitHub rendering and the plain text.
- Use `###` for subheadings inside release notes. The release check validates inline HTTPS links, version-pinned project documents and their headings against the candidate, and the comparison range against the two latest entries. Open each link from the draft after tagging to check the rendered headings, comparison and external destinations.
- Where development and publication use separate checkouts, carry the approved entry and feature list into both before signing. Compare the generated sections. The sync check verifies matching text and version within one checkout. It cannot detect a missing feature or drift across checkouts.

### Check the release and handle corrections

1. Record the public tag, commit, signed manifest revision and intended update channel. Follow [Draft and review](#draft-and-review). Compare the draft body with the top entry in the source ZIP plus the install link appended by the [publisher](../tools/sign_release.py). Verify the tag still resolves to the signed revision. Reconcile every late change before publishing.
2. Record the draft’s prerelease and Latest choices separately from the Hub channel. The publisher requests a prerelease for a suffixed version. The Hub still treats a beta suffix as a test release even if someone changes GitHub’s label.
3. After publication, read the public release, check the default-branch README and changelog, and compare downloaded asset digests with the signed checksums. Record the reviewer, date, release URL, revision and evidence. Test the update from the previous supported package.
4. For a published wording error, prepare a dated correction in current documentation and a matching release description for approval. Keep the tag and signed downloads intact. Preserve the original release date and explain which text changed in the review record. Follow [GitHub’s release editing guidance](https://docs.github.com/en/repositories/releasing-projects-on-github/managing-releases-in-a-repository) when authorised. Verify the public body after editing. If a change requires new packaged content or code, use a new version and sign it through the full process.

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
