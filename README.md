# Ark Server Hub

Ark Server Hub manages ARK: Survival Ascended servers. It is free, open source and written in Rust with egui. You can run it locally without a Hub account.

**Windows x64 beta** includes the desktop app and command line client. Linux builds are still in testing. The Linux installation files in the source tree are for disposable test systems.

[Install or upgrade](#install-or-upgrade-on-windows) · [Import servers](#choosing-an-import-source) · [Protect passwords](#migrating-saved-passwords-and-waiting-edits) · [Privacy](#privacy-and-network-connections) · [Report a problem](#report-a-problem) · [Build from source](#building)

<!-- desktop-gallery -->
![Server stats for The Island, with player count, CPU usage and memory charts](assets/screenshots/stats-running.png)

## Explore the desktop

Check how a busy evening affected server performance, adjust world rules, or recover a single player without rolling back the whole map. These examples use fictional servers and sample data. Select a screenshot to see it at full size.

| Game settings | Mod management | Backup recovery |
| --- | --- | --- |
| [![World settings and PvE and PvP filters](assets/screenshots/game-settings.png)](assets/screenshots/game-settings.png) | [![Mod load order and update status](assets/screenshots/mod-updates.png)](assets/screenshots/mod-updates.png) | [![Restore choices for a map, player or tribe](assets/screenshots/restore.png)](assets/screenshots/restore.png) |
| Search across eight categories or show only the settings you changed. | Check for updates, switch mods on or off and change their load order. | Choose which parts of a backup to restore. The Hub saves the files it replaces for undo. |

<!-- /desktop-gallery -->

## Beta highlights

- Open **Server stats** to see current players, uptime, CPU and memory alongside up to 30 days of history. Update both ends of a remote connection to use the charts.
- Track queued starts on **Home**. The host checks available memory before launching each server.
- Set separate folders for shared Steam downloads and cluster transfers in **App settings → General → Storage locations**.
- On Windows, **Server plugins** offers a one-time start without ArkAPI and an optional recovery retry. Leave the retry off if the server depends on plugins for permissions or protection.
- The Windows Hub checks GitHub for signed updates. Select **App update available** beside the bell to review a release, then **Ready to install** to choose when to restart.
- Restoring settings now stops before replacing files if the Hub cannot save queued edits. SteamCMD setup checks the downloaded program before replacing an existing copy.
- Import reviews show the source, skipped items and backup destination. ArkASM network shares and mapped drives retain their paths. Existing profiles keep their configured folders.
- World and settings backups omit managed password assignments. Restores keep the destination passwords. See [password migration](#migrating-saved-passwords-and-waiting-edits) before using older archives.
- Copying mods checks the reviewed profiles and preserves the previous settings if saving fails. Upgrade both Hubs before copying mods over a remote connection.
- Web controls handle reconnects, outdated player lists and changed countdowns. A delayed update for a stopped server can no longer restart it after someone has started it.

## Install or upgrade on Windows

1. From [GitHub Releases](https://github.com/Lisood/ark-server-hub/releases), download `ark-server-hub-<version>.zip`, `SHA256SUMS.txt` and `SHA256SUMS.txt.minisig` from the same release. The separate `-source.zip` is for developers.
2. Open PowerShell in the download folder. Use a trusted copy of minisign to verify the checksum list. Confirm the [release key](packaging/release-keys/ark-server-hub-release.pub) (`2810A0F6C2F04127`) or [backup key](packaging/release-keys/ark-server-hub-backup.pub) (`4574C3D5452512FB`) through a trusted channel. The example uses the release key. If verification fails or the signed comment names a different version or commit, stop.

   ```powershell
   minisign -V -m SHA256SUMS.txt -P RWQnQfDC9qAQKDqKOdGyj5iTNiqqn3iwBE5QD+a5nJ+11FOxzXGq/jiJ
   ```

   Replace the example ZIP version below with the one you downloaded. Compare the entire hash with the line for that ZIP in the verified list. If the filename is missing or the hash differs, stop. The signature covers the archives through the checksum list. The individual Windows programs have no Authenticode signature.

   ```powershell
   Get-FileHash -Algorithm SHA256 -LiteralPath .\ark-server-hub-0.1.0-beta.2.zip
   ```

3. **Upgrading an existing Hub?** Finish active work, stop the servers and quit the Hub from its notification icon. Keep a private copy of the old program folder, both Hub folders listed [below](#running-on-a-windows-server), server installations and external cluster data. A second copy of the executable normally uses the same settings.
4. Extract the entire ZIP to a new folder. Open `ark-server-hub.exe` and keep `arkhub.exe` beside it. Review existing profiles or follow the setup guide. Check the map, ports, passwords and backup location before starting a server.
5. During beta, try a disposable world first. Make a manual backup, verify its location and practise a restore on a separate test installation. Check that the world loads and that the destination credentials still work before relying on scheduled backups.

If you need to roll back, stop the servers, quit the Hub and keep a separate copy of the current state. Restore the previous program and its matching settings and data together. Restoring a world snapshot loses progress since that snapshot. Older versions may handle protected passwords differently.

## Features

- Guided setup that downloads SteamCMD and the server for you, or adopts a server you already have
- A home page with every server, plus smart checks that spot problems and fix them in one click
- Drag servers on the left to put them in any order
- Right click a server on the Home page or the left bar for every action, and right click mods, backups and players for quick actions
- Start, stop with a player countdown you can word yourself, restart, update on stop, force stop, and reconnecting to running servers
- Crash recovery, automatic game server updates, scheduled restarts, wipes and yearly events
- All game settings with search, presets, reset and raw file editing
- Mods: CurseForge browser with pictures and category filters, load order, on/off switches, dev mode, finding mods on disk, copying between servers, import, export and cleanup
- World backups with tiered retention, selective restore and undo
- Console, chat, log files, player history, bans, whitelist and hosted admin list
- **Server stats** shows live players, CPU, memory, uptime, ports and installation details. Compare the last hour, day, week or 30 days. Connected desktops need a host that advertises `serverStats` for live readings and charts.
- Timed messages and live settings on a timetable, with a setting list, dino colour chooser and temporary overrides, no restart needed
- Discord, Slack and Teams alerts, including one for crashes and failed backups, starts and updates, and a Discord bot with a live status board and permissions
- Optional password-protected web page and REST API, and remote console for other servers
- Optional local command line and MCP access for scripts and AI assistants, with per-server permissions
- Clusters, staggered restarts, copying settings between servers, CPU and priority control
- A shared update download, copying only changed files, missing certificate checks, and opening at sign-in
- The game version read from the server program, a warning when a server stops answering, and a log of changed settings file lines
- Discord commands that pick servers by name, console presets with replies, and a status board that survives reconnects
- Live settings that confirm the game received them and return to normal rates after an event, plus scheduled console commands
- Copying another install into a server, importing mods from another server folder, and picking Discord channels, roles and people by name
- Shared live settings profiles across servers, and server settings kept in backups
- Find a player or tribe across every backup and restore just them, and go back to earlier app settings
- Public server-list checks and names for banned IDs, using ARK's built-in public Epic connection with no setup
- Log event and connected player monitors, copying settings to the servers you pick, and locks for the server order and setting pages
- Restarts every few hours, the official ARK network status, and stopping every server as the app closes
- Favourite mods, search history, mod details, mod collections and a Markdown mod list
- Import supported server settings, launch options and mod selections from ASADedicatedManager and ArkASM

## Getting started

Open the app and follow the guide. It sets up everything and creates a secure admin password.

Open **App settings → Help** for searchable, step-by-step guides. Try **queue** to check startup limits, **ArkASM** to migrate a server or **fingerprint** to connect a browser. Settings shortcuts open the matching tab or section. On a remote connection, host-only changes are marked in the guide.

When the build includes the ASA CurseForge connection, leave **App settings → Mod search → CurseForge access** blank to use it for browsing, downloads and automatic mod checks. A personal key overrides it. Builds without the ASA connection need a personal key for those features. Keep personal keys private. Manual ID checks can fall back to [CFWidget](https://cfwidget.com) when the default connection is unavailable. Public results can lag behind CurseForge and do not trigger automatic restarts.

For maintainers, the optional build input `.cargo/asa-client.key` supplies the ASA client value for the game-specific endpoint. It is excluded from Git but embedded in the built program. Never use a personal API key there.

Epic online lookups work immediately. App settings includes **Test connection** and an optional custom connection under **Custom connection (advanced)**. Clear all three custom fields, or choose **Use built-in connection**, to restore the default.

## Shared Steam downloads and cluster storage

On the computer running the servers, open **App settings → General → Storage locations**. Choose either folder independently, check the paths shown and select **Apply storage changes**. The local desktop checks the folders in the background. Remote clients cannot change these two host paths.

- **Steam cache parent** holds a dedicated `UpdateCache` subfolder. Leave it empty to follow the new server location. Choose a fast local drive with room for one extra server to keep the cache separate. Don't put personal files in the cache.
- **Copy the completed build** is on by default when switching paths. If the destination is new, Hub copies a completed public download locally, checks the Steam manifest and keeps the original. An existing Hub cache takes priority. If the old download is incomplete, Steam fills the new cache on the next update. Cancel during a copy to keep the current settings.
- **Default cluster folder** is the base for `clusters/<cluster ID>`. Leave it empty to use each server's parent folder. Existing cluster members keep their current paths when the default changes. To relocate a cluster, stop every member, back up and transfer its data, then set **Shared folder** on each member to the same base. Check custom launch arguments for an overriding path.

Shared downloads and Smart Copy are on by default. Compatible public servers can wait for the same download and copy just the changed files. Steam may still need to check release information or repair missing files. A requested file check, a branch change or a private branch can require a separate Steam operation.

## Starting several servers

Under **App settings → General → Starting servers**, **Manage startup load** is on by default. **Maximum maps loading at once** accepts **1 to 12**. New configurations and older configurations without a saved limit default to 12. An existing lower limit is preserved. Choose **1** to wait for each map to finish loading or exit. Turning management off removes the CPU, spacing and memory checks.

The limit applies across all clusters to manual starts, Start all, restarts and Keep running. The Hub allows one load per two logical processors, with at least one slot. It starts with up to three slots until it has two CPU readings. Above 80% CPU use it waits for current loads to finish or for utilization to fall to 70% or less. The limit drops to three if players are online, a running server stops responding, its console is down, a player list is missing, stale or incomplete, or CPU readings are unavailable. With RCON disabled on a running map, the Hub cannot confirm that it is empty. Existing loads keep running.

When no map is loading, the host checks for **4 GiB** of available memory by default. While maps are loading, the host waits at least **10 seconds** after the latest launch and checks for extra room above that minimum. It budgets **12 GiB** for a new map or the largest observed map footprint plus **25%**, whichever is larger. For a measured map, it uses that map's own recent peak with an 8 GiB minimum before the 25% margin. It also allows for the remaining growth of each loading map. Windows checks physical RAM and commit headroom separately. Linux checks available RAM and visible cgroup v2 memory limits. Choose a minimum that covers your largest map and the operating system.

Starts resume automatically as maps finish or memory recovers. If the host cannot read available memory, it loads one map at a time. Setting the minimum to **0 GiB** also keeps starts sequential and skips the memory check.

**Update all** groups servers sharing an installation. It picks confirmed empty installations first and checks player counts again after preparing the download. A selected sibling still starting can finish loading while other installations proceed. An active sibling outside the request prevents the group from replacing its files. For public builds with a compatible shared cache, the Hub downloads and checks the build while players are still online. It retries temporary Steam checks after 2, 4, 8 and 16 seconds. A busy shared cache has a separate five-minute wait. If verification still cannot finish, that group stays online. A failed shared download cancels outstanding updates and leaves plain restarts in place. Direct downloads and private branches still use their own update path.

With managed starts, **Restart all** and **Reinstall and restart all** leave later maps online until they can take their turn. A reinstall still runs on a current build. A plain restart can split up maps sharing files. An update that replaces those files must take the whole installation down together, even if it contains more maps than the startup limit.

With enough available memory, up to three independent restarts or installations using the same public download can warn players together. Each group gets its own countdown. For example, twelve groups with five-minute countdowns can spend an hour on warnings alone. The next group can begin its countdown while previous maps finish loading. A request waiting four hours without progress expires before shutdown. Enable **Restart one server at a time** for sequential restarts.

Steam updates run one at a time. During a group restart, the host can prepare the next queued update while maps are loading. Start all can also back up eligible outdated installations while another job is running. When capacity blocks an automatic update, the Hub checks local conditions every 15 seconds. It checks Steam again when capacity opens or the next regular check is due.

Update warnings keep their configured duration unless you enable **Skip the countdown when nobody is online**. With this option, the Hub can move on to another installation while three or more maps are loading if every running map is confirmed empty and another launch fits. This can temporarily leave the cluster without a running map. An incomplete player list, a list from a previous run or one older than 75 seconds cannot authorize this or shorten an update warning.

On **Home**, look for **Queued #1** to see which start is next. The banner explains what is holding the queue. Select **Startup settings** to adjust the limits, **Cancel** on a server to remove its queued work, or **Cancel all waiting** to clear waiting starts, updates and restarts. A stop already counting down will still finish unless you cancel its countdown too.

The web dashboard shows queue positions and why the next start is waiting. Select **Waiting** to filter the list. Search and status filters work together, and totals always include every server.

Select a server in the sidebar, double-click its row or choose **Open** to see history and players. Right-click a row or sidebar icon, tap **⋯** or press **Shift+F10** on a focused server control for its menu. Use the arrow keys and **Enter** to choose an item. **Esc** closes the menu.

Use **Ctrl+K** (⌘K on Mac) to search by server name, **Enter** to open the first match and **Esc** to return to the list. On small screens, **Open** also shows CPU and memory.

The web API reports `cpu` as a percentage of all cores and `memory` in bytes when samples are available. Waiting servers can include `queuedAction`, `queuePosition` and `startWaitReason`. Local tool responses omit queue information because it can include hidden servers.

For each map the Hub launches, its console and `hub.log` report the time from launch to the game's ready message. This excludes the countdown, download and queue wait. **Start all** gives slower maps a head start within a new parallel batch. Earlier queued jobs keep their place. Rolling updates and restarts use typical load times to break ties between installations with the same player impact.

The Hub remembers up to six successful loads per profile, map and mod selection in `startup-history.json` in the host's data folder. It uses the middle load time and the highest recorded memory peak. On startup it discards samples over 30 days old and ignores history from a different logical processor count. To reset learning, close the Hub on the host and remove this file.

With managed starts enabled, the Hub watches how many maps actually load together. It lowers the limit when two different maps in one group show sustained CPU pressure, worse throughput than their own lighter runs or more than double their usual load time at the same concurrency. Loads overlapping detected maintenance still inform map estimates but do not train the host limit.

After two healthy groups at the learned limit, the Hub tries one extra slot. If that attempt causes another slowdown, it waits for four healthy groups, then up to eight after repeated setbacks. After seven days without confirmation, it tries just one more slot. Your settings, available memory, CPU use and player activity still take priority. The server console reports changes and the dashboard explains when the limit holds up the queue.

**Measuring a 15-minute recovery.** The local desktop's **Start all** also logs progress from the click, including the queue, updates and backups. Look for **Start all · 12/12** when twelve new maps were queued. Each map counts once when it reports ready. Failed or cancelled starts do not count. Exceeding 15 minutes is flagged in the log and never forces a map to stop, bypasses an update or marks it ready early. A slow map, long download or resource pressure can put recovery over the target.

If a server stays in **Starting**, check its console and log or stop it to let the queue continue. The host won't assume a slow map has finished just because time has passed.

## When ArkAPI cannot start

On a Windows host with ArkAPI 2.11, open **Server plugins → ArkAPI CDN health → Check now**. The Hub checks the exact installed game build, validates both local cache files and tries to verify one complete archive from the configured public mirrors. Expand **Mirror details** for each result. A missing archive can mean a new build has not been published yet. Check again after a game update, since the result for the previous build no longer applies.

Windows hosts check public mirrors in the background for enabled ArkAPI 2.11 installations even when automatic recovery is off. Background checks usually read only ZIP headers. Healthy results last five minutes. During an outage the Hub retries every minute and posts a notification when downloads return. Custom mirror addresses are skipped. These checks never install files, stop a server or authorize a bypass. Restoring a server backup keeps the destination profile's recovery choice.

On the Windows host, stop the affected server and open **Server plugins**. Choose **Start once without ArkAPI** and confirm the start for the named server. The next normal start uses the saved API preference. To leave it off across starts, clear **Use ArkAPI on normal starts**. A local `Win64/Version.dll` can still load ArkAPI directly, so the one-time action is blocked when that file is present. Finish pending automatic game updates first.

**A direct start skips all ArkAPI plugins.** Leave automatic recovery off if you depend on plugin permissions, protections, economy or cluster rules. Game mods and plugin files stay in place.

For unattended recovery, enable **Automatically retry once without ArkAPI** separately on each suitable profile. The Hub needs at least three failed AsaApi 2.11 cache rounds for the same game build, with no verified local cache and a fresh retry at least five minutes after the first observed failure. It checks the current game and loader again before stopping that startup. A slow map, failed mirror, old log or unsuccessful update check cannot trigger a bypass. Reattached games, shared installs, custom log paths and pending one-use options require manual intervention. The existing startup timeout runs independently and may restart the normal launch first.

If the recovery attempt fails, **Keep running** pauses for this incident. Check the console, fix the cause and start manually. A successful start observed by the Hub resets the allowance. The Hub never switches a running game back to plugins when connectivity returns. Check plugins separately after the next normal start.

Automatic API package updates are separate. The Hub prepares and checks the release before asking a running server to stop. If release information is unavailable or the package fails validation, the server stays up.

## Running on a Windows server

1. Unzip `ark-server-hub-<version>.zip` anywhere, for example `C:\ArkServerHub`, and open `ark-server-hub.exe`. Nothing needs installing. It needs 64-bit Windows 10, or Windows Server 2016 or later with the desktop.
2. On a server with no graphics card the window is drawn on the CPU. Windows can do that itself (WARP), but slowly, so the app uses Mesa, which is about ten times faster. Nothing needs setting up:
   - **First start:** before the window opens, the app downloads Mesa by itself (53 MB, version 26.2.6 from [mesa-dist-win](https://github.com/pal1000/mesa-dist-win/releases)), checks it and draws the window with it, so that first start takes a few seconds longer and nothing needs pressing.
   - **A slow connection:** the app waits up to 30 seconds for the download. After that the window opens the slow way and the download carries on. The dashboard shows how far it has got, and a notice says so on whatever page is open once Mesa is downloaded. Press **Restart now** on the dashboard, or close the app and open it again, and Mesa draws the window from then on. Running servers keep running through the restart. Restart now is only offered while no update, countdown, backup or unsaved raw file edit would be lost.
   - **Where it goes, and what is checked:** `%LOCALAPPDATA%\ArkServerHub\mesa`. The download and both files in it must match SHA-256 hashes built into the app, and the files are checked again every time the app loads them. A changed copy is not loaded. The app can replace its verified DLLs without deleting the cache directory.
   - **A PC with a graphics card** never downloads or loads Mesa, over Remote Desktop too. The app only uses it where it was about to use DirectX (a Remote Desktop session, Windows' own display driver, or after OpenGL failed once) and DirectX has no graphics card to draw with. The app log says what draws the window and why.
   - **No internet on the server:** the dashboard says the download failed and why, with **Try again**. To add Mesa by hand, make a folder named `mesa` beside `ark-server-hub.exe` and put `opengl32.dll` and `libgallium_wgl.dll` in it, from the `x64` folder of `mesa3d-26.2.6-release-mingw.7z`.
   - **Windows Server 2016** has no WARP for DirectX 12, so no window can open before Mesa is there. If the download before the window didn't finish, the app says so in a message box, downloads Mesa and then opens.
   - **Measured** with the frame bench on a 24-CPU PC: Mesa drew 75 to 100 frames a second and used under 1% of one core while idle, against 4 frames a second and about 7% for WARP. On a server over Remote Desktop a frame took about 33 ms with Mesa against 345-408 ms with WARP. While WARP draws, the window is only redrawn when something on it changes, nothing animates, and the app keeps itself to two CPUs; servers and SteamCMD still get every CPU.
   - Copying the two Mesa files beside `ark-server-hub.exe` itself makes the app use Mesa whatever the PC has, so only do that to test.
3. **Run in the background:** closing the window offers **Run in the background**. The window is hidden, nothing is drawn, and servers, restarts, backups and the web page keep running. Its icon stays in the notification area: click it, or open `ark-server-hub.exe` again, to bring the window back. Right-click it for **Open Ark Server Hub** and **Quit Ark Server Hub**, which asks first while servers run, as closing the window does. To start it hidden when the server boots, create a Task Scheduler task that runs `ark-server-hub.exe --background` **At log on** of the account that runs the servers, with **Run with highest privileges** ticked if the app runs as administrator. To check on servers from elsewhere, turn on the web page in **App settings** > **Web page**.
   - If the window ever uses more CPU than expected, start the app with the environment variable `ARK_HUB_FRAME_LOG=1`. `hub.log` then gets one line per frame, saying what asked for it and how long it took, plus egui and wgpu debug messages. Warnings from egui and wgpu, and window surface problems, are always logged, at most once a minute each.
   - Command line and MCP access also work with `--background`. Turn access on under **App settings** > **CLI and MCP**, choose which servers to share, and keep `arkhub.exe` beside `ark-server-hub.exe`. Run `.\arkhub.exe help` in PowerShell from that folder for CLI commands or copy the settings for your assistant from the tab. Cargo builds the same CLI as `ark-server-hubctl.exe`.
4. To switch managers, close the other manager, then open **App settings** > **Import**. Choose **ArkASM** or **ASADedicatedManager**, then **Find on this PC** or select the source manually. Review the servers and skipped items. With ArkASM, clear **Also add servers** to bring over app settings alone.
5. The app keeps its settings in `%APPDATA%\ArkServerHub` and its data in `%LOCALAPPDATA%\ArkServerHub`, so you can update the program files in place.

To run multiple profiles at once, give each its own INI files. The app refuses to start a profile while another uses the same physical settings files. Restoring a world backup from another profile or a legacy archive without an owner requires explicit confirmation.

### Choosing an import source

Keep a private backup of the whole installation, manager data and any external cluster folder. Disable the old manager’s automatic startup before switching. Review the map, world folder, ordered mods, ports, join access and RCON status before starting. Adding a server uses its existing installation in place. Its first launch writes the profile’s managed settings to disk.

| Source | What to choose | What transfers |
| --- | --- | --- |
| ArkASM schema 2 or legacy JSON | Arkasm.db, an Arkasm-*.db backup or MasterSettings.config | Supported app settings, scheduled messages and optionally the server folders it lists. Each server uses its own Settings.config or a valid .lastgood recovery. |
| ASADedicatedManager | The folder containing profils.json | Supported settings from Profile/serverProfil.json and selected mods from Profile/modInfos.json, the web port when available, and the first eligible Discord bot if none is configured here. Network access remains opt-in. The 3.8.2.5 installer templates and constructed profiles were tested separately. |
| One installed ASA server | **Add server** > **Use a server already on this PC** | The executable identifies the installation. GameUserSettings.ini supplies basic settings. A manager profile can supply launch options. If both managers are present, select one through **App settings** > **Import**. |
| A hosting panel or loose INIs | On the destination server, **Game settings** > **Copy and import** | Replace one Game.ini or GameUserSettings.ini at a time. Review managed values separately. INIs alone cannot reconstruct the manager’s launch command, active mods or external paths. |

One physical folder is added once. Move or map paths from another machine first. A downloaded mod is not necessarily active. Check the Mods page if the source lacks a selection. Copying files into a stopped server keeps its ports. Keeping its worlds also keeps its map and cluster. A full copy can use the source manager’s world settings. External cluster data needs its own transfer.

### ArkASM backup folders on Windows

When ArkASM overrides the default backup location, check the full destination shown in the import review. For example, a base of `\\NAS\ArkBackups` or `Z:\ArkBackups` normally puts Ragnarok backups in a `Ragnarok_WP` subfolder. Approve only locations you trust. Preview does not verify access to the share. The Windows account running the Hub must be able to write there. A mapped drive might be missing when running as administrator or under another account. Use a UNC path if the drive letter is unavailable.

If you already imported a server, review the ArkASM import again to compare the locations. Existing profiles keep their settings. To correct one, stop the server and open **Backups** > **Where backups are kept**. Enter the base folder without the map subfolder, select **Apply folder** and review the move of existing backups. Make a manual backup and check the ZIP in the intended folder. If the destination is offline, reconnect it and retry. The Hub will not redirect that backup to the local saves folder.

### Migrating saved passwords and waiting edits

After the first successful settings save, Windows DPAPI protects server admin and join passwords and values waiting for the next start. Use the same Windows account and PC to read them. Set passwords on Overview. If an old profile contains password arguments, review the protected fields and use **Remove password arguments** under Launch options before starting it.

World and settings ZIPs omit password assignments from INIs. Server Setup exports leave out managed passwords. Restoring settings from a new or old ZIP keeps the destination's passwords. Treat ZIPs as private because mods, player data and other files may contain sensitive information. Older ZIPs and full import safety copies may include plaintext passwords. Restrict access to existing copies and rotate passwords if a copy was shared.

For full recovery, stop the server and keep a separate encrypted offline backup of its complete installation, including the original INIs, together with the Hub state. Keep the recovery key separately and test recovery on a spare machine. On a new Windows PC, use your password manager or the protected original INI to re-enter passwords on Overview. Linux recovery also needs the sealing key described below.

Existing plaintext copies are not erased. Once you've confirmed that your new settings open and that you no longer need an older copy, review `%APPDATA%\ArkServerHub\config.bak`, `settings-history`, and any `config.bad-*.json`, `config.unreadable-*.json` or staged `config.restore.json` files. Keep needed copies in encrypted storage and remove the plaintext ones you no longer need. Rotate credentials if those copies were shared or exposed. Older app versions may not read the new protected values.

An old waiting file is only accepted as plaintext if it has a recognizable INI section or assignment. A blank one is an emptied file; a comment-only untagged value is ambiguous and must be re-entered. A password or waiting edit that can't be read is left out and everything else loads: the original settings file is kept as `config.unreadable-*.json` before anything is saved, and the app names what wasn't read. A server password that can't be read is taken from the server's `GameUserSettings.ini` meanwhile, where that file is the server's own and has one; it may be an older one, so the app names it. A secret that is only sealed (Windows couldn't open it this time) is written back as it was at every save and tried again at each start, and a server's password about once a minute, until you set it again. One that can be read again but differs from the one in use isn't switched to: the app says so, and setting the password settles it. Waiting edits that can't be read are dropped and named, as they could be older than the settings files by the time they could be read; they stay in the kept copy. A server left without a password isn't started until the password is read again or set, or you choose Start without it on its Overview page; one that is running is left running. App settings has Forget unreadable secrets for the app's own keys and links. Before opening settings with software that lacks password holds, restore the password to prevent an unprotected start. Use a readable history copy or the Windows account that protected it to get the rest back. If an edit must be recovered manually, keep a copy of the original first, then re-enter the edit in the app.

## Update the Hub

Look beside the bell at the top of the window. **App update available** opens the release for review. During the download, **Preparing update** reopens progress. When the button turns solid green, select **Ready to install** to choose whether to restart. In narrow windows the button shows only its icon. Hover over it for details.

New desktop installs check `Lisood/ark-server-hub` at startup and every hour. If a temporary network or service problem interrupts a scheduled check, the Hub tries once more after five minutes. You choose when to download and restart. The Hub never closes itself just because it found an update.

For a manual check, choose **Home** > **More** > **Tools** > **Check for app updates**, or **Check now** in **App settings** > **General** > **App updates**. With automatic checks off, **Check now** checks the official project once.

**Include test releases** includes GitHub prereleases and versions with a suffix such as `-beta.1`. Fresh beta installations enable it. Your choice stays in effect after an upgrade, including a move to stable. Clear it to receive only stable releases. The Hub skips drafts and versions you already have. On Windows it prefers the newest eligible official release with the program ZIP, checksums and signature. GitHub must make the project and its releases public. Signing into a browser does not grant the Hub access.

1. On Windows, choose **Review update** in the panel or **Prepare update** in the bell. Read **What's new** when notes are available, then choose **Download update**. You can cancel while downloading. The Hub checks the signature, archive, programs and version before offering a restart. Changing the project never changes the trusted keys.
2. Save your edits, allow active file jobs to finish, and close any CLI or MCP sessions using the program folder. Choose **Restart now**, or **Later** to restart from the bell in this session. Quitting normally discards the staged download. Running game servers stay up while the Hub reconnects. Monitoring, schedules and bot commands pause during the restart.
3. If a download stops, check your connection and retry. When GitHub limits requests, wait for the time shown. If verification fails, keep the current version and report the release. A missing signature or unsupported platform leaves the release page available for manual review. Keep the six original program files together in a writable folder. A failed swap or relaunch triggers rollback. Leave the update folder in place for recovery on next startup.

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

The CI test profile keeps the build small. For development and test isolation, see `CONTRIBUTING.md` in the repository. Cargo writes the debug programs to `target/current/debug/`. A Git checkout is required to package a tagged release.

`python tools/package.py --build` builds the release with local paths remapped, runs packaging, web and MCP tests, and writes the Windows archives and checksums to `dist/`. Keep `dist/private/` private. The PDB names the build PC's folders. Follow the [publisher guide](packaging/RELEASING.md) to prepare a signed GitHub release.

The web tests run the shipped page script with mocked HTTP responses and timers. For desktop releases, also check that a copied join address pastes outside the app, Narrator reads the focused controls, and help links open in the default browser.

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

## Antivirus warnings

The Hub verifies signed update checksums. Windows executables do not carry an Authenticode signature, so Windows may still show an unknown publisher warning. Treat unexpected warnings seriously. [Verify the download](#install-or-upgrade-on-windows) and report a suspected false positive to [Microsoft](https://www.microsoft.com/wdsi/filesubmission). Each ZIP includes a `MANIFEST.json` with the revision and program hashes. The source ZIP lets you build that revision yourself. Differences in compiler, revision stamp and Windows SDK can change the resulting bytes.

## Privacy and network connections

| Feature | What leaves the machine |
| --- | --- |
| Public address | About every ten minutes the Hub asks ipify and Amazon Check IP for your public IPv4 address. If they cannot confirm it, the Hub also tries icanhazip and wtfismyip. These services see your source IP. **App settings** > **Tools** > **Hide my public address** masks the display and copied join addresses. New installations start with masking on. Lookups continue. |
| Game and mod services | Installation and updates contact Steam and download providers. Searches and update checks send queries or mod IDs to CurseForge and may use CFWidget. Epic lookups use server or player identifiers. Custom connection details are private. |
| Hub and graphics downloads | New desktop installations request public GitHub release metadata at startup and hourly. The project can be changed or cleared. Manual checks contact GitHub once per check. Updates download from GitHub and its asset hosts only on request. On machines that need software rendering, the Hub may download Mesa from GitHub. |
| Alerts, bots and assistants | Enabled integrations can send server events, names or messages to the configured service. A connected assistant can receive results from the servers you share. Review its access and data handling before enabling it. |

**Remote console uses unencrypted RCON.** The admin password and commands travel in clear text. Use loopback on the same PC, or a trusted VPN or encrypted tunnel between machines. Keep RCON and the web management port off the public internet. Players need only the game UDP ports shown on Overview.

## Security

CLI and MCP access is off by default and all servers start **Hidden**. When enabled, the hub accepts tool requests over a local Windows named pipe from the same Windows account. **Watch only** gives a tool read access. **Control** allows server changes. Risky actions such as force stop and wipe also require a separate switch and the server ID as confirmation. A tool can supply this itself without prompting you. The bell records risky requests and access refusals. Server consoles and the hub log show tool actions and refusals.

Restoring an earlier settings copy keeps your current web settings, password, API keys and Discord bot permissions. Server tool permissions and managed administrator lists stay with the matching server. The Hub clears them if it cannot identify a unique match. Restoring a single server’s settings from a backup keeps the destination’s administrators.

If the Hub recovers from a missing or damaged settings file, web, Discord bot and tool access start disabled. Review the recovered server settings and administrator lists before you restart servers or reconnect clients.

Each REST API access key for the web page is **Watch only** or **Control**, set under **Access keys** in the web page settings. A Watch only key can only read the `/api/v1` routes (status, players and settings, with passwords left out); every change, and anything under `/api/host`, is refused with `403 watch_only`. A Control key can also start, stop, update, change settings, wipe a world, change a server's mods, edit its game settings and schedule, and send chat and broadcasts, and is needed to connect another Hub to this one. A new key is Watch only until you set it to Control; a key made by an earlier version keeps full rights as Control. The web page password always has full rights. Revoke any key you no longer trust before updating.

The web page is off by default, needs a password and only listens on this PC unless you allow your network. On this PC alone it uses plain HTTP; once your network is allowed it only answers HTTPS, with a self-signed certificate made for this install (its SHA-256 fingerprint is shown in the web settings so you can check it the first time your browser warns). Don't expose it to the internet. Saved keys and tokens are encrypted for your Windows user. Windows DPAPI protects server passwords in the app's settings. The game reads plaintext passwords from `GameUserSettings.ini`, so protect that file and any copies of it.

On Linux, saved secrets are sealed with a 32-byte key in `sealing.key` in the state folder (`/var/lib/ark-server-hub`), kept apart from the settings and backups. Without that key a new machine restores worlds and settings but every saved password, token and key must be entered again. Run `sudo -u arkhub ark-server-hubctl secrets export-key FILE` once to write a passphrase-protected copy of it, read back before it is reported, and keep FILE and its passphrase apart and outside the backups. `secrets status` says whether a verified copy exists, and the daemon says so at each start until one does. To recover, put the state folder back, run `secrets import-key FILE` as the same account and restart the Hub. The Hub never makes a new key over secrets sealed with a lost one: if the copy is gone too, `secrets new-key --discard-unreadable` starts a new key and the app lists each secret to enter again. A copy of the whole state folder holds the sealing key beside the secrets it opens, the web certificate's key among them, so keep any such copy as private as the passwords.

The Discord bot only takes commands from the one Discord server you name in the app. The web page locks an address out after repeated wrong passwords, and needs a long password when used over a network.

## Report a problem

Include the Hub version, Windows version, steps, expected result and what happened. For an import, name the old manager and describe the storage type (local folder, mapped drive or UNC share). Use invented names and paths. A short redacted excerpt from `hub.log` is usually enough.

Remove account names, addresses, paths, chat, player IDs, passwords, tokens and webhook URLs before sharing. Keep raw logs, configuration files, server saves, dumps and backups private. Check the entire screenshot even with address hiding enabled. For a suspected vulnerability, follow the [private reporting instructions](SECURITY.md#report-a-vulnerability-privately).

## Licence

MIT. This project isn't affiliated with Studio Wildcard.
