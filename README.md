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
| **Import and migration** | Add an installed server from its folder and review its name, map, ports and mods first, copy one into another server folder or [import supported settings, launch options and mods](GUIDE.md#choosing-an-import-source) from ArkASM or ASADedicatedManager. |
| **Home dashboard** | See every server, reorder and lock the sidebar, or press **Ctrl+K** to find a map or setting. Right-click a server for actions. |
| **Server controls** | Start, save, stop, restart or force stop a map. Set a player countdown, update on shutdown or reconnect to running servers when the Hub reopens. |
| **Clusters** | Set a cluster ID and shared transfer folder. Copy settings to selected maps and stagger restarts so later maps can stay online until their turn. |
| **CPU and memory** | Set process priority and CPU affinity. Limit simultaneous map loads, reserve memory for the host and see why the [startup queue](GUIDE.md#starting-several-servers) is waiting. |
| **Windows hosting** | Run in the notification area, start in the background at sign-in or stop all servers when you quit. [Windows Server setup](GUIDE.md#running-on-a-windows-server) covers hosts without a graphics card. |

### Game settings, mods and plugins

| Feature | What you can do |
| --- | --- |
| **Game settings** | Search for taming, breeding and harvesting rates. Filter by PvE or PvP, show only changed values, see the game’s own defaults, apply presets, reset settings or lock a page against edits. |
| **INI editor** | [Edit and inspect INI files](GUIDE.md#edit-an-ini-file), resolve outside changes against your draft, search large files and review earlier revisions. On the host, preview Windows-1252 conversion or check the next start. |
| **Maps and DLCs** | [Configure expansion rules](GUIDE.md#configure-maps-and-dlcs), including Dragontopia shutdowns and limits. Disable the Hexagon Store from Launch options. |
| **Breeding calculator** | Compare hatching, gestation, growth and imprint estimates for eight creatures before changing rates. |
| **Game data** | Replace dinos, change crafting ingredients and stack sizes, and adjust player and dino stats. |
| **Launch options** | Set the map, ports, passwords and extra launch arguments for each profile. Check the installed game build and verify server files. |
| **CurseForge mods** | Browse by category, save favourites and revisit searches. Find mods on disk, set load order, switch mods on or off, use development mode and clean up unused files. |
| **Mod collections** | Save a named set for other maps, copy mods between servers, import a list or server folder, and export a Markdown list for players. |
| **ArkAPI on Windows** | Install, update or remove ArkAPI. Check that its downloads work for your game build. Automatic game updates wait until ArkAPI 2.11 or later supports the new build. [Start once without plugins](GUIDE.md#when-arkapi-cannot-start) only if your server can run safely without them. |
| **Server plugins** | On the Windows host, [manage ArkAPI plugins from one list](GUIDE.md#manage-an-arkapi-plugin). Add or update them from ZIPs, change settings, turn them on or off, undo changes and restore removed plugins. The Hub can warn players, stop shared maps and start them again. |
| **Compare servers and check mods** | [Compare next-start settings and mod order](GUIDE.md#check-a-cluster-before-a-restart). Keep a private standard or publish selected values to the host. Warn by default or hold starts when all active mods disappear. |

### Updates, backups and scheduled events

| Feature | What you can do |
| --- | --- |
| **Game and mod updates** | Set separate update policies for Steam and CurseForge. Install game updates automatically or at scheduled restarts. [Update one installation first](GUIDE.md#updates-and-rolling-restarts), and the rest follow once it is ready for players. Choose whether a mod update triggers a restart. |
| **Shared Steam downloads** | [Cache a public build](GUIDE.md#shared-steam-downloads-and-cluster-storage) while maps are online. Smart Copy transfers only changed files to compatible installations. |
| **Restarts and recovery** | Restart at set times, after a running interval or after memory stays above your limit for 30 seconds. Enable **Keep running** to restart a crashed server. [Crash messages](GUIDE.md#when-a-server-stops-or-does-not-start) open the log of that run. |
| **World backups** | Back up on demand or on a schedule. Choose the destination and how many recent and older copies to keep. If a world suddenly shrinks, its older backups are kept and you are told. Back up external cluster transfers separately. |
| **Remote backups** | From the Windows host, send copies to a network folder, Amazon S3 or compatible storage. Browse and verify a download before restoring. |
| **Selective restore** | Search backups for a player or tribe. Recover one profile, a tribe, the world, tribute data or settings. Undo the last file restore or return to an earlier Hub configuration. |
| **Scheduler** | Schedule world wipes, wild dino wipes, seasonal events, chat messages and console commands. Set your own warnings before maintenance. |
| **Live settings** | Share rate profiles across maps, choose dino colours and run temporary overrides. After the initial restart, change supported rates live. The normal schedule resumes when an override ends. |
| **Calendar and guide** | [Review the next seven days](GUIDE.md#plan-events-and-share-server-rules) in host time and export selected public rates, events and rules for players. |
| **Backup testing** | Check archive integrity before restoring. Test an eligible ZIP on the host from a connected desktop or browser, or verify a downloaded copy locally. |
| **Hub updates** | Review signed Windows updates, opt in to betas and decide when the desktop restarts. Use [Choose version](GUIDE.md#update-the-hub) to switch between compatible official releases from Beta 2 onward. |

### Monitoring, players and remote access

| Feature | What you can do |
| --- | --- |
| **Server stats** | Compare player count, CPU and RAM over an hour, a day, a week or 30 days. Check chart events, uptime, ports and installation details. Compare startup attempts with the last game-ready run. |
| **Smart checks** | Find port conflicts, low disk space, overdue backups and missing prerequisites. Apply suggested fixes such as assigning new ports or setting up SteamCMD. |
| **Server visibility** | Check the public server listing and official ARK network status. Copy a join address or hide your public address on screen. |
| **Console and logs** | Follow live output and chat, browse log files, monitor events and connected players, and run saved commands. Use RCON over a private connection for servers outside the Hub. |
| **Player history** | See who’s online. Search a server’s history by name or player ID to find visit counts and first and last connection dates. |
| **Find and restore a player** | Search every server you may see by name or EOS ID. [Check a lost player's saves, transfers and backups](GUIDE.md#find-and-restore-a-player), then bring them back from a tested backup while the maps are stopped. |
| **Bans and permissions** | Kick, ban or unban players, look up names for banned IDs, and manage each server’s whitelist and in-game administrators. |
| **Discord bot** | Pick servers by name in slash commands, set permissions and keep a live status board in a channel. Run console presets and read replies in Discord. |
| **Alerts** | Send crash notifications and reports of failed starts, updates or backups to Discord, Slack or Microsoft Teams. |
| **Web dashboard** | Check maps, players and queued jobs from a phone or browser on your network. [Connect another PC](GUIDE.md#connect-another-pc) that runs the Hub to manage your servers from there. |
| **REST API, CLI and MCP** | Give monitoring tools read-only API keys. Choose which servers local scripts and assistants can watch or control through `arkhub.exe` and MCP. [Review access and permissions](GUIDE.md#security). |

In **App settings → Help**, search for **queue**, **import** or **fingerprint** to find the steps in the app.

<!-- desktop-gallery -->
## Explore the desktop

| Game settings | Mods |
| --- | --- |
| [![World settings filtered by game mode, with difficulty and clock speed controls](assets/screenshots/game-settings.png)](assets/screenshots/game-settings.png) | [![Mods in load order, one with an update available and one not downloaded yet](assets/screenshots/mod-updates.png)](assets/screenshots/mod-updates.png) |
| Select **Only what I changed** to review your overrides before a restart. Open **Raw files** to check the INIs. | **Check for updates** shows which mods have a release ready for the next start. Move a mod up or down to change load order. |

### Restore one survivor

A player lost their character overnight, but the rest of the tribe spent the morning building. Open the backup from last night and change **Everything** to **One player or tribe**. Choose the player and leave the world save alone.

[![Restore dialog for The Island showing Everything selected, with One player or tribe under Players and tribes](assets/screenshots/restore.png)](assets/screenshots/restore.png)

The Hub saves the files it replaces. If you picked the wrong survivor, stop the server and choose **Undo last restore** in **Backups**. You can undo the last restore once. The mod list stays as it is.

*These screenshots use sample data. Select any image to see it at full size.*
<!-- /desktop-gallery -->

<!-- release -->
## Changes in v0.1.0-beta.6

Windows x64 · Test release

This update is mostly about not losing a world. The Hub now notices when a save suddenly shrinks and keeps your older backups. Crash messages are more useful, game settings are clearer, and a second PC is easier to connect.

### Before you update

- Back up your worlds, Hub settings and plugin data.
- If you connect to your servers from another PC, update the Hub on both PCs.
- Backups may use more disk space. The Hub now keeps the last three made before an update on top of your normal limit.
- **Update all** now does one installation first and waits for it to be ready before the rest. If servers are running it asks first. Untick **Update one installation first** there to update the old way.
- If you go back to Beta 5, its next backup can delete the extra backups Beta 6 kept, so copy them somewhere else first. Settings that are new in Beta 6 are lost, and you may have to pair your other PCs again.

### New

- If a world's save drops below half its size, the Hub warns you and stops deleting that map's older backups. Restore the newest backup from before that, or choose **Keep the new world** if you meant to start over. Your normal backup limit then applies again.
- The Hub checks for free space before each backup. If it has to make room, it deletes the oldest automatic backups but never the newest three.
- Only two backups run at once, and you can cancel one that is waiting.
- **Players → Find a player** searches your backups for a lost player and lets you restore them from the same place.
- The Hub tells you when copies to your remote storage keep failing.
- On servers that load plugins, automatic updates wait until ArkAPI supports the new game version. **Update anyway** skips the wait. This needs ArkAPI 2.11 or later and **Download updates to a cache, then copy them to each server**, which is on by default.
- Crash messages say how long the server ran and let you open the log or start the server again. If the log says the save is damaged, you can go straight to your backups.
- The Hub warns you when a server loads the wrong map, or stays stopped because the Hub closed during a restart.
- **Kick idle players** is a new switch in **Launch options**. ARK ignores the idle time without it.
- There are new game settings for third-person view, offline raid protection, generator limits, wireless crafting, transfer storage and recall beacons.
- Server consoles and the Hub's log show who made a change from the web page, another PC or Discord.

### Changed

- **Hosts** shows how to connect a second PC, step by step. The address and fingerprint you need are on the PC that runs the servers, under **App settings → Web page → Connect another Hub**.
- From a connected PC you can now change game settings and mods while a server runs, after you choose **Unlock**. They apply at the next start.
- A connected PC also shows the answers to console commands, and can remove a server together with its files.
- Game settings show ARK's own default where it is known, and **Reset** goes back to it.
- **Automation** has four pages instead of six. Less used options in **App settings → General** are now at the bottom, under **Advanced**.
- To add a server that is already on this PC, pick its folder and check what the Hub found.
- Yearly event dates you never changed now match the ones ARK used in 2026. Winter Wonderland runs until 11 January.
- On Discord, only an administrator can change passwords, private links or the admin list by uploading a file.

### Fixed

- A failed safety backup before an update no longer leaves a running server down. It starts again on its old version. With automatic updates on, the Hub tries again about three hours later.
- Several game defaults were shown wrongly, such as cave building in PvP, structure pickup, the tame limit per tribe and the Cryopod penalty.
- Timed restarts and messages work again after the PC's clock was wrong.
- Rolling back a game version also removes files that only the newer version had.
- Saving **Raw files** on a stopped server no longer drops changes that were waiting for the next start.
- A wipe started from a connected PC no longer reports a failure while it is still running.
- Changes you typed on a connected PC are no longer lost if the Hub closes while saving them.
- A connected PC lists backups in its own local time.
- A long player name no longer pushes the list of online players partly off the window.
- Starting several servers that share one installation no longer fails now and then with "The Hub cannot reserve this installation".

### Known limits

- Connecting a second PC has only been tested with two Hubs on one PC.
- Restoring a player, a full drive and an ArkAPI outage have only been tested with made-up data. Keep your own copy of any world you care about.
- You can't manage plugins or ArkAPI from a connected PC.
- Online plugin downloads are still off, so you supply the ZIPs yourself.
- When you add a server, the Hub doesn't find worlds that are one folder deeper than usual.
- A daily wild dino wipe that halves the save can keep up to about 60 extra backups.

[How to update](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.6/GUIDE.md#update-the-hub) · [Connect another PC](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.6/GUIDE.md#connect-another-pc) · [When a server stops or does not start](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.6/GUIDE.md#when-a-server-stops-or-does-not-start) · [Every change since Beta 5](https://github.com/Lisood/ark-server-hub/compare/v0.1.0-beta.5...v0.1.0-beta.6)
<!-- /release -->

[Release history](CHANGELOG.md)

## How the Hub runs a cluster

| When you… | What the host does |
| --- | --- |
| Select **Start all** | Gives slower maps a head start. It keeps up to six successful loads per map, profile and mod selection, then uses the median load time and the highest memory peak. [Load history](src/engine/startup_history.rs) |
| See **Queued #1** | Checks CPU, available RAM and Windows commit headroom before launching another map. If a map peaked at 12 GiB, the queue budgets 15 GiB for its next start. [Startup limits](src/engine/startup.rs) |
| Choose **Update all** | Groups maps that share files, checks empty installations first and rechecks players after the download. One installation goes first, and the rest follow once it is ready for players. Maps sharing an installation stop together when those files need replacing. [Update code](src/engine/update.rs) |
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
2. Verify the signed checksum list with [minisign](https://jedisct1.github.io/minisign/), then compare the ZIP’s SHA-256 hash.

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
4. Extract the entire ZIP to a new folder. Open `ark-server-hub.exe` and keep `arkhub.exe` beside it. Windows may warn about an unknown publisher, because the programs carry no Authenticode signature. If the check in step 2 passed, choose **More info**, then **Run anyway**. Review existing profiles or follow the setup guide. Check the map, ports, passwords and backup location before starting a server.
5. During beta, try a disposable world first. Make a manual backup, verify its location and practise a restore on a separate test installation. Check that the world loads and that the destination credentials still work before relying on scheduled backups.

If you need to roll back, stop the servers, quit the Hub and keep a separate copy of the current state. Restore the previous program and its matching settings and data together. Restoring a world snapshot loses progress since that snapshot. Older versions may handle protected passwords differently.

## Report a problem

[Open an issue](https://github.com/Lisood/ark-server-hub/issues/new/choose) with the Hub version, Windows version and steps to reproduce it. Remove player IDs, addresses, private paths and credentials from screenshots and log excerpts. [Report vulnerabilities privately](SECURITY.md#report-a-vulnerability-privately).

[Network connections](GUIDE.md#privacy-and-network-connections) · [Password recovery](GUIDE.md#migrating-saved-passwords-and-waiting-edits) · [Contributing](CONTRIBUTING.md) · [Release process](packaging/RELEASING.md)

Ark Server Hub is written in Rust with egui and released under the [MIT licence](LICENSE). It’s independent of Studio Wildcard.
