# <img src="assets/icon.png" width="36" height="36" alt=""> Ark Server Hub

Ark Server Hub is a **free, open-source ARK: Survival Ascended server manager for Windows**. Run one ASA dedicated server or a whole cluster from your desktop. Install CurseForge mods, schedule restarts and restore a single survivor without rolling back the map. No Hub account is required.

**[Download the Windows x64 beta](https://github.com/Lisood/ark-server-hub/releases)** · **[Full feature list](#full-feature-list)** · [Install or upgrade](#install-or-upgrade-on-windows) · [Import a server](GUIDE.md#choosing-an-import-source) · [Operator guide](GUIDE.md) · [Build from source](CONTRIBUTING.md#building)

<!-- desktop-hero -->
[![The Island PvE with 28 of 32 players online, CPU and memory history over the last hour](assets/screenshots/stats-running.png)](assets/screenshots/stats-running.png)

*The Island, 28 players online. CPU peaked at 80.7% earlier in the hour. Memory is still climbing. Switch to 24 hours, 7 days or 30 days to see how that compares with a typical evening.*
<!-- /desktop-hero -->

## Full feature list

### Server setup and cluster management

| Feature | What you can do |
| --- | --- |
| **Dedicated server setup** | Choose a map and install folder. The wizard downloads SteamCMD and the ASA server files, generates an admin password and shows the game ports players need. |
| **Import and migration** | Adopt an existing installation, copy one into another server folder or [import supported settings, launch options and mods](GUIDE.md#choosing-an-import-source) from ArkASM or ASADedicatedManager. |
| **Home dashboard** | See every server, reorder and lock the sidebar, or press **Ctrl+K** to find a map or setting. Right-click a server for actions. |
| **Server controls** | Start, save, stop, restart or force stop a map. Set a player countdown, update on shutdown or reconnect to running servers when the Hub reopens. |
| **Clusters** | Set a cluster ID and shared transfer folder. Copy settings to selected maps and stagger restarts so later maps can stay online until their turn. |
| **CPU and memory** | Set process priority and CPU affinity. Limit simultaneous map loads, reserve memory for the host and see why the [startup queue](GUIDE.md#starting-several-servers) is waiting. |
| **Windows hosting** | Run in the notification area, start in the background at sign-in or stop all servers when you quit. [Windows Server setup](GUIDE.md#running-on-a-windows-server) covers hosts without a graphics card. |

### Game settings, mods and plugins

| Feature | What you can do |
| --- | --- |
| **Game settings** | Search for taming, breeding and harvesting rates. Filter by PvE or PvP, show only changed values, apply presets, reset settings or lock a page against edits. |
| **INI editor** | Edit `Game.ini` and `GameUserSettings.ini` directly, import individual files, add custom sections and review which lines changed. |
| **Game data** | Replace dinos, change crafting ingredients and stack sizes, and adjust player and dino stats. |
| **Launch options** | Set the map, ports, passwords and extra launch arguments for each profile. Check the installed game build and verify server files. |
| **CurseForge mods** | Browse by category, save favourites and revisit searches. Find mods on disk, set load order, switch mods on or off, use development mode and clean up unused files. |
| **Mod collections** | Save a named set for other maps, copy mods between servers, import a list or server folder, and export a Markdown list for players. |
| **ArkAPI on Windows** | Install, update or remove ArkAPI. Check download mirrors for your game build. [Start once without plugins](GUIDE.md#when-arkapi-cannot-start) only if your server can run safely without them. |

### Updates, backups and scheduled events

| Feature | What you can do |
| --- | --- |
| **Game and mod updates** | Set separate update policies for Steam and CurseForge. Install game updates automatically or at scheduled restarts. Choose whether a mod update triggers a restart. |
| **Shared Steam downloads** | [Cache a public build](GUIDE.md#shared-steam-downloads-and-cluster-storage) while maps are online. Smart Copy transfers only changed files to compatible installations. |
| **Restarts and recovery** | Restart at set times, after a running interval or after memory stays above your limit for 30 seconds. Enable **Keep running** to restart a crashed server. |
| **World backups** | Back up on demand or on a schedule. Choose the destination and how many recent and older copies to keep. Back up external cluster transfers separately. |
| **Remote backups** | From the Windows host, send copies to a network folder, Amazon S3 or compatible storage. Browse and verify a download before restoring. |
| **Selective restore** | Search backups for a player or tribe. Recover one profile, a tribe, the world, tribute data or settings. Undo the last file restore or return to an earlier Hub configuration. |
| **Scheduler** | Schedule world wipes, wild dino wipes, seasonal events, chat messages and console commands. Set your own warnings before maintenance. |
| **Live settings** | Share rate profiles across maps, choose dino colours and run temporary overrides. After the initial restart, change supported rates live. The normal schedule resumes when an override ends. |
| **Hub updates** | Review signed Windows updates, choose whether to include beta releases and decide when the desktop restarts. |

### Monitoring, players and remote access

| Feature | What you can do |
| --- | --- |
| **Server stats** | Compare player count, CPU and RAM over an hour, a day, a week or 30 days. Check uptime, ports and installation details. |
| **Smart checks** | Find port conflicts, low disk space, overdue backups and missing prerequisites. Apply suggested fixes such as assigning new ports or setting up SteamCMD. |
| **Server visibility** | Check the public server listing and official ARK network status. Copy a join address or hide your public address on screen. |
| **Console and logs** | Follow live output and chat, browse log files, monitor events and connected players, and run saved commands. Use RCON over a private connection for servers outside the Hub. |
| **Player history** | See who’s online. Search a server’s history by name or player ID to find visit counts and first and last connection dates. |
| **Bans and permissions** | Kick, ban or unban players, look up names for banned IDs, and manage each server’s whitelist and in-game administrators. |
| **Discord bot** | Pick servers by name in slash commands, set permissions and keep a live status board in a channel. Run console presets and read replies in Discord. |
| **Alerts** | Send crash notifications and reports of failed starts, updates or backups to Discord, Slack or Microsoft Teams. |
| **Web dashboard** | Check maps, players and queued jobs from a phone or browser on your network. Connect another Hub desktop to manage a remote host. |
| **REST API, CLI and MCP** | Give monitoring tools read-only API keys. Choose which servers local scripts and assistants can watch or control through `arkhub.exe` and MCP. [Review access and permissions](GUIDE.md#security). |

In **App settings → Help**, search for **queue**, **import** or **fingerprint** to find the steps in the app.

<!-- desktop-gallery -->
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
## Changes in v0.1.0-beta.3

GitHub lists this build as Latest. The Hub still treats it as a beta. To update, open **App settings → General → App updates**, enable **Include test releases** and select **Check now**.

On Windows, open **App updates → Choose version** to review a signed Hub release or return to Beta 2. Back up settings and data and stop local servers before reverting.

On the Windows host, open **Backups → Remote copies** to send backups to a network folder, Amazon S3 or compatible storage. Keep the recovery passphrase somewhere you can reach if the host fails.

In **Game settings → Raw files**, use **Tools → Next start** to check what the Hub will write when the map starts. Press **Ctrl+I** on an INI key for its default and accepted values where available.

Before a restart, [compare cluster settings and mods](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.3/GUIDE.md#check-a-cluster-before-a-restart) and review the last successful launch alongside performance events. A disappearing active mod list triggers a warning by default. You can enable a hold per server.

[Search across maps and investigate a missing survivor](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.3/GUIDE.md#investigate-a-missing-survivor) using the account ID, transfer clues and backup evidence. Test an archive before choosing a manual restore.

[Check the event calendar, estimate breeding times and export a community guide](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.3/GUIDE.md#plan-events-and-share-server-rules). Update both host and desktop to use the new remote controls.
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

[Set up remote backups](REMOTE_BACKUP_UX.md)

Use **Browse remote backups** to find copies from this or an earlier installation, verify a download and review it in the existing restore controls. [Full Hub recovery](DISASTER_RECOVERY.md) is an offline procedure.

## Install or upgrade on Windows

The Windows x64 beta includes the desktop app and `arkhub.exe`. Linux packages are [for testing](packaging/linux/INSTALL.md).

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

Ark Server Hub is written in Rust with egui and released under the [MIT licence](LICENSE). It’s independent of Studio Wildcard.
