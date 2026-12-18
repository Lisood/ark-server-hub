# Security policy

We review reports for the latest release of Ark Server Hub. The Windows x64 desktop supports signed updates. Linux packages and signing fixtures in the source tree are for testing.

## Report a vulnerability privately

Use **Security** > **Advisories** > **Report a vulnerability** on the [project repository](https://github.com/Lisood/ark-server-hub). If the option is unavailable, ask the maintainer for a private contact method in an issue. Leave out all vulnerability details until you have a private channel. See [GitHub’s private reporting guide](https://docs.github.com/en/enterprise-cloud%40latest/code-security/how-tos/report-and-fix-vulnerabilities/report-privately).

Include the version and revision from `MANIFEST.json`, operating system, affected feature, impact and steps using disposable data. Explain which permissions and network settings were in use. Share only the minimum redacted evidence needed. Never post live credentials, complete saves, dumps or a working configuration. If a secret has already been exposed, revoke or rotate it and review any copies.

## Share diagnostics safely

Use a disposable profile to reproduce the issue where possible. Check screenshots, copied text and log excerpts for account names, local and network paths, private and public IPs, player IDs, chat, bot tokens, custom API keys, webhooks and passwords. Replace sensitive values consistently with placeholders. Keep original files private.

## Monitor source and releases

The [Security review workflow](.github/workflows/security.yml) checks all three Cargo lockfiles daily, on publication and on manual runs. It also verifies the most recently published release, including prereleases, or the release that triggered the run. It checks the signature, archive and program hashes, tagged revision and packaged lockfile before running RustSec against that lockfile.

To repeat the release check, fetch the release tag and download all its assets into an empty folder. Install `cargo-audit` 0.22.0 and run `python -I tools/audit_release.py FOLDER vVERSION` from the checkout. Use a trusted checkout with the release and backup public keys. Stop distribution if integrity checks fail. For advisory matches, check which features and platforms ship, compare CVEs with [CISA's known exploited vulnerabilities](https://github.com/cisagov/kev-data), and publish fixes under a new signed tag. A dependency match alone does not establish exploitation.

## Protect a beta installation

### Downloads and network access

- Obtain the program, checksums and signature from the same trusted release. [Verify the Windows ZIP](README.md#install-or-upgrade-on-windows) before extracting it. The desktop and CLI reject signatures from the test key. If verification fails, keep your current installation and report the release.
- Keep the web page local where possible. On a trusted network, check the certificate fingerprint against the one displayed by the Hub. Give each monitor its own **Watch only** key. Review older keys, which may have **Control** rights. The web password grants control of the dashboard.

### Accounts and recovery

- On Linux, give each operator only the permissions they need. The dashboard accepts writes under `/api/v1/` for start, stop, restart, update, force stop, countdown cancellation and player kicks. Use `/api/host/1/` with the appropriate permissions for configuration and other administrative changes.
- Previewing or restoring a full Hub settings snapshot requires `host`, `configure` and `credentials`. Settings restores and copies that include configuration files also require `credentials` because they may replace private mod settings. Keep the host's `host-revision.key` private. Refresh any stale settings views after upgrading.
- Rotating or revoking an operator key invalidates pending work authorized by that key. A file replacement already in progress can finish to avoid a partial installation. Check the job status before requesting another update.
- The packaged Linux game and Hub services share the `arkhub` account. The game unit hides private Hub state, the control socket and the system bus. Restart running game services after upgrading to apply these restrictions. Keep `arkhub` out of the Hub administrators group. Games still share data and a user identity, so run only trusted game binaries, plugins and mods. Use a separate machine or VM to isolate other workloads.
- Folder imports and plugin removal can save original plugin files, including credentials, in local recovery archives. On Windows, new recovery archives require a filesystem that stores access permissions, such as NTFS. The Hub grants access to its account and Local System. Existing archives retain their previous permissions. Keep all recovery copies private.
- The Linux daemon disables core dumps and unprivileged tracing before it loads settings. Turning off automatic updates remotely requires permission to operate servers to cancel an active countdown. A settings-only edit leaves the current countdown running.

### Ports, tools and private data

- Keep the web and RCON ports closed to the internet. RCON sends the administrator password and commands without encryption. Use loopback or a VPN or encrypted tunnel to the server. Never assume that enabling HTTPS for the web page also protects RCON.
- Enable CLI and MCP only for trusted tools. A program running under the same Windows account can reach the enabled local interface. Restrict each server's permissions and keep risky actions subject to confirmation.
- Restrict access to server INIs, Hub settings, logs, backups and any network shares. Windows protects saved Hub secrets with DPAPI, but the game reads plaintext INI passwords. Older archives, safety copies and custom mod settings can contain secrets. Follow the [password recovery instructions](GUIDE.md#migrating-saved-passwords-and-waiting-edits) before moving between accounts or machines.
- Review [outbound connections](GUIDE.md#privacy-and-network-connections) before use. Hiding an address on screen leaves external IP checks enabled. Review bot, alert and assistant permissions before sharing server events or player information.
- Use a direct HTTPS link for administrator imports. Verify the source and review the IDs before applying them. Imports and webhooks refuse redirects. Use HTTPS for webhooks, too. A self-hosted HTTP receiver sends the link and alert in clear text. If you use a proxy, restrict its destinations because it can resolve names on the Hub's behalf.
- Windows uses PowerShell to verify Valve's signature on a freshly downloaded SteamCMD. Linux uses GNU tar to read only the expected bootstrap files and relies on HTTPS for their origin. The Hub requires a published checksum for Server API and CurseForge downloads. A checksum alone cannot establish that the publisher is trustworthy.
