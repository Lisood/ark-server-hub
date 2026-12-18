# <img src="assets/icon.png" width="36" height="36" alt=""> Ark Server Hub

Run **ARK: Survival Ascended** dedicated servers from a Windows desktop. Start a whole cluster, check which maps still have players and restore a single survivor without rolling back everyone else.

**[Download the Windows x64 beta](https://github.com/Lisood/ark-server-hub/releases)** · [Install or upgrade](#install-or-upgrade-on-windows) · [Import a server](GUIDE.md#choosing-an-import-source) · [Operator guide](GUIDE.md) · [Build from source](CONTRIBUTING.md#building)

<!-- desktop-gallery -->
[![The Island PvE with 28 of 32 players online, CPU and memory history over the last hour](assets/screenshots/stats-running.png)](assets/screenshots/stats-running.png)

*The Island, 28 players online. CPU peaked at 80.7% earlier in the hour. Memory is still climbing. Switch to 24 hours, 7 days or 30 days to see how that compares with a typical evening.*

## Explore the desktop

| Game settings | Mods |
| --- | --- |
| [![World settings filtered by game mode, with difficulty and clock speed controls](assets/screenshots/game-settings.png)](assets/screenshots/game-settings.png) | [![Four mods in load order, including one update and one missing CurseForge listing](assets/screenshots/mod-updates.png)](assets/screenshots/mod-updates.png) |
| Select **Only what I changed** to review your overrides before a restart. Open **Raw files** to check the INIs. | **Check for updates** shows which mods have a release ready for the next start. Move a mod up or down to change load order. |

### Restore one survivor

A player lost their character overnight, but the rest of the tribe spent the morning building. Open the backup from last night and change **Everything** to **One player or tribe**. Choose the player and leave the world save alone.

[![Restore dialog for The Island showing Everything selected, with One player or tribe under Players and tribes](assets/screenshots/restore.png)](assets/screenshots/restore.png)

The Hub saves the files it replaces. If you picked the wrong survivor, stop the server and choose **Undo** in **Backups**. You can undo the last restore once. The mod list stays as it is.

*These screenshots use sample data. Select any image to see it at full size.*
<!-- /desktop-gallery -->

<!-- release -->
## Changes in v0.1.0-beta.2

The Windows build can browse CurseForge, download mods and check for updates without a personal API key. Leave **App settings → Mod search → CurseForge access** blank to use the built-in connection.

If you manage servers remotely, update both the desktop and the host. The restart control now checks whether the **host** can look for mod updates.
<!-- /release -->

[Release history](CHANGELOG.md)

## How the Hub runs a cluster

| When you… | What the host does |
| --- | --- |
| Select **Start all** | Gives slower maps a head start. It keeps up to six successful loads per map, profile and mod selection, then uses the median load time and the highest memory peak. [Load history](src/engine/startup_history.rs) |
| See **Queued #1** | Checks CPU, available RAM and Windows commit headroom before launching another map. If a map peaked at 12 GiB, the queue budgets 15 GiB for its next start. [Startup limits](src/engine/startup.rs) |
| Choose **Update all** | Groups maps that share files, checks empty installations first and rechecks players after the download. Maps sharing an installation stop together when those files need replacing. [Update code](src/engine/update.rs) |
| Restore a backup | Saves the files about to change so you can undo a restore. Restoring settings keeps the destination server’s managed passwords. [Restore code](src/engine/restore.rs) |
| Install a Hub update | Checks the signed checksum list against keys built into the app, then verifies the download before offering a restart. [Signature checks](src/release_sig.rs) |

[Adjust the start queue](GUIDE.md#starting-several-servers) · [Share Steam downloads](GUIDE.md#shared-steam-downloads-and-cluster-storage) · [Troubleshoot ArkAPI](GUIDE.md#when-arkapi-cannot-start)

## Day-to-day administration

- **Worlds and events.** Copy settings between maps, save mod collections and schedule temporary rates. Live settings revert when the event ends.
- **Players.** Check player history, manage bans and administrators, or warn everyone in chat before a scheduled restart.
- **Monitoring.** Post a status board to Discord and send crash or backup alerts to Discord, Slack or Teams. The optional web dashboard and REST API support read-only access.
- **Automation.** Run scheduled console commands or grant the local CLI and MCP tools access to individual servers. Start with **Watch only**. [Access and permissions](GUIDE.md#security)

In **App settings → Help**, search for **queue**, **import** or **fingerprint** to find the steps in the app.

## Install or upgrade on Windows

The Windows x64 beta includes the desktop app and `arkhub.exe`. No Hub account is required. Linux packages are [for testing](packaging/linux/INSTALL.md).

**Already running the Hub?** Open **App settings → General → App updates**, enable **Include test releases** for betas and select **Check now**. [Review the update](GUIDE.md#update-the-hub) and choose when to restart.

**For a first install or manual upgrade**, use 64-bit Windows 10 or later, or Windows Server 2016 or later with a desktop.

1. From [GitHub Releases](https://github.com/Lisood/ark-server-hub/releases), download `ark-server-hub-<version>.zip`, `SHA256SUMS.txt` and `SHA256SUMS.txt.minisig` from the same release. The separate `-source.zip` is for developers.
2. Verify the signed checksum list with minisign, then compare the ZIP’s SHA-256 hash.

   <details>
   <summary>Verification commands for PowerShell</summary>

   Open PowerShell in the download folder. Use a trusted copy of minisign. Confirm the [release key](packaging/release-keys/ark-server-hub-release.pub) (`2810A0F6C2F04127`) or [backup key](packaging/release-keys/ark-server-hub-backup.pub) (`4574C3D5452512FB`) through a trusted channel. The example uses the release key. If verification fails or the signed comment names a different version or commit, stop.

   ```powershell
   minisign -V -m SHA256SUMS.txt -P RWQnQfDC9qAQKDqKOdGyj5iTNiqqn3iwBE5QD+a5nJ+11FOxzXGq/jiJ
   ```

   Enter the exact filename of the program ZIP when prompted. Compare the entire hash with the line for that ZIP in the verified list. If the filename is missing or the hash differs, stop. The signature covers the archives through the checksum list. The individual Windows programs have no Authenticode signature.

   ```powershell
   Get-FileHash -Algorithm SHA256 -LiteralPath (Read-Host "Program ZIP filename")
   ```

   </details>

3. **Upgrading an existing Hub?** Finish active work, stop the servers and quit the Hub from its notification icon. Keep a private copy of the old program folder, both Hub folders listed in the [operator guide](GUIDE.md#running-on-a-windows-server), server installations and external cluster data. A second copy of the executable normally uses the same settings.
4. Extract the entire ZIP to a new folder. Open `ark-server-hub.exe` and keep `arkhub.exe` beside it. Review existing profiles or follow the setup guide. Check the map, ports, passwords and backup location before starting a server.
5. During beta, try a disposable world first. Make a manual backup, verify its location and practise a restore on a separate test installation. Check that the world loads and that the destination credentials still work before relying on scheduled backups.

If you need to roll back, stop the servers, quit the Hub and keep a separate copy of the current state. Restore the previous program and its matching settings and data together. Restoring a world snapshot loses progress since that snapshot. Older versions may handle protected passwords differently.

## Report a problem

[Open an issue](https://github.com/Lisood/ark-server-hub/issues/new/choose) with the Hub version, Windows version and steps to reproduce it. Remove player IDs, addresses, private paths and credentials from screenshots and log excerpts. [Report vulnerabilities privately](SECURITY.md#report-a-vulnerability-privately).

[Network connections](GUIDE.md#privacy-and-network-connections) · [Password recovery](GUIDE.md#migrating-saved-passwords-and-waiting-edits) · [Contributing](CONTRIBUTING.md) · [Release process](packaging/RELEASING.md)

Ark Server Hub is free and open source under the [MIT licence](LICENSE). Built with Rust and egui. Independent of Studio Wildcard.
