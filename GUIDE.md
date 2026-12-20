# Ark Server Hub operator guide

[Install on Windows](README.md#install-or-upgrade-on-windows) · [Import servers](#choosing-an-import-source) · [Startup queue](#starting-several-servers) · [ArkAPI recovery](#when-arkapi-cannot-start) · [Passwords](#migrating-saved-passwords-and-waiting-edits) · [Privacy](#privacy-and-network-connections)

## Getting started

Open the app and follow the guide. It sets up everything and creates a secure admin password.

Open **App settings → Help** for searchable, step-by-step guides. Try **queue** to check startup limits, **ArkASM** to migrate a server or **fingerprint** to connect a browser. Settings shortcuts open the matching tab or section. On a remote connection, host-only changes are marked in the guide.

When the build includes the ASA CurseForge connection, leave **App settings → Mod search → CurseForge access** blank to use it for browsing, downloads and automatic mod checks. A personal key overrides it. Builds without the ASA connection need a personal key for those features. Keep personal keys private. Manual ID checks can fall back to [CFWidget](https://cfwidget.com) when the default connection is unavailable. Public results can lag behind CurseForge and do not trigger automatic restarts.

Epic online lookups work immediately. App settings includes **Test connection** and an optional custom connection under **Custom connection (advanced)**. Clear all three custom fields, or choose **Use built-in connection**, to restore the default.

## Running on a Windows server

1. Unzip `ark-server-hub-<version>.zip` anywhere, for example `C:\ArkServerHub`, and open `ark-server-hub.exe`. Nothing needs installing. It needs 64-bit Windows 10, or Windows Server 2016 or later with the desktop.
2. On a server with no graphics card the window is drawn on the CPU. Windows can do that itself (WARP), but slowly, so the app uses Mesa, which is about ten times faster. Nothing needs setting up:
   - **First start:** before the window opens, the app downloads Mesa by itself (53 MB, version 26.2.6 from [mesa-dist-win](https://github.com/pal1000/mesa-dist-win/releases)), checks it and draws the window with it, so that first start takes a few seconds longer and nothing needs pressing.
   - **A slow connection:** the app waits up to 30 seconds for the download. After that the window opens the slow way and the download carries on. The dashboard shows how far it has got, and a notice says so on whatever page is open once Mesa is downloaded. Press **Restart now** on the dashboard, or close the app and open it again, and Mesa draws the window from then on. Running servers keep running through the restart. Restart now is only offered while no update, countdown, backup or unsaved raw file edit would be lost.
   - **Where it goes, and what is checked:** `%LOCALAPPDATA%\ArkServerHub\mesa`. The download and both files in it must match SHA-256 hashes built into the app, and the files are checked again every time the app loads them. A changed copy is not loaded. The app can replace its verified DLLs without deleting the cache directory.
   - **A PC with a graphics card** never downloads or loads Mesa, over Remote Desktop too. The app only uses it where it was about to use DirectX (a Remote Desktop session, Windows' own display driver, or after OpenGL failed once) and DirectX has no graphics card to draw with. The app log says what draws the window and why.
   - **No internet on the server:** the dashboard says the download failed and why, with **Try again**. To add Mesa by hand, make a folder named `mesa` beside `ark-server-hub.exe` and put `opengl32.dll` and `libgallium_wgl.dll` in it, from the `x64` folder of `mesa3d-26.2.6-release-mingw.7z`.
   - **Windows Server 2016** has no WARP for DirectX 12, so no window can open before Mesa is there. If the download before the window didn't finish, the app says so in a message box, downloads Mesa and then opens.
   - **Frame timings** from the frame bench on a 24-CPU PC: Mesa drew 75 to 100 frames a second and used under 1% of one core while idle, against 4 frames a second and about 7% for WARP. On a server over Remote Desktop a frame took about 33 ms with Mesa against 345-408 ms with WARP. While WARP draws, the window is only redrawn when something on it changes, nothing animates, and the app keeps itself to two CPUs; servers and SteamCMD still get every CPU.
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

#### If Windows cannot read a password or a pending edit

Before saving anything else, the Hub keeps the original settings in `config.unreadable-*.json`. Keep a private copy before recovering edits by hand. The Hub loads the settings it can read and lists the rest.

- **Missing server password.** The Hub checks that server’s own `GameUserSettings.ini` for a fallback. The password there may be older. If there is no password, the Hub holds the next start until you recover it, set a replacement or select **Start without it** on Overview. A running server stays up.
- **Temporarily locked password.** The Hub keeps the protected value and retries at startup and on each save. It also retries server passwords about once a minute. If the recovered password differs from the active one, set the intended password on Overview.
- **Pending INI edit.** An unreadable edit might be older than the server file, so the Hub skips it. Review the saved copy and re-enter the edit. Legacy plaintext needs a recognisable INI section or assignment. A blank file clears the contents. Re-enter an untagged file containing only comments.

Use the Windows account that protected the settings or recover a readable history copy. **Forget unreadable secrets** in App settings clears inaccessible app keys and links. Restore passwords before opening settings with an older Hub that might start a server without them.

## Remote backups

**Backups → Remote copies** on the local desktop uploads worlds, Hub settings and encrypted recovery snapshots to S3, compatible storage or a network folder. See [setup and upload limits](REMOTE_BACKUP_UX.md) and [how to recover a backup](DISASTER_RECOVERY.md).

## Shared Steam downloads and cluster storage

On the computer running the servers, open **App settings → General → Storage locations**. Choose either folder independently, check the paths shown and select **Apply storage changes**. The local desktop checks the folders in the background. Remote clients cannot change these two host paths.

- **Steam cache parent** holds a dedicated `UpdateCache` subfolder. Leave it empty to follow the new server location. Choose a fast local drive with room for one extra server to keep the cache separate. Don't put personal files in the cache.
- **Copy the completed build** is on by default when switching paths. If the destination is new, Hub copies a completed public download locally, checks the Steam manifest and keeps the original. An existing Hub cache takes priority. If the old download is incomplete, Steam fills the new cache on the next update. Cancel during a copy to keep the current settings.
- **Default cluster folder** is the base for `clusters/<cluster ID>`. Leave it empty to use each server's parent folder. Existing cluster members keep their current paths when the default changes. To relocate a cluster, stop every member, back up and transfer its data, then set **Shared folder** on each member to the same base. Check custom launch arguments for an overriding path.

Shared downloads and Smart Copy are on by default. Compatible public servers can wait for the same download and copy just the changed files. Steam may still need to check release information or repair missing files. A requested file check, a branch change or a private branch can require a separate Steam operation.

## Starting several servers

If a map is waiting, check **Home** for its queue position and the reason. [Adjust the limits](#startup-limits) or [cancel queued work](#manage-the-queue).

### Startup limits

Under **App settings → General → Starting servers**, **Manage startup load** is on by default. **Maximum maps loading at once** accepts **1 to 12**. New configurations and older configurations without a saved limit default to 12. An existing lower limit is preserved. Choose **1** to wait for each map to finish loading or exit. Turning management off removes the CPU, spacing and memory checks.

The limit applies across all clusters to manual starts, Start all, restarts and Keep running. The Hub allows one load per two logical processors, with at least one slot. It starts with up to three slots until it has two CPU readings. Above 80% CPU use it waits for current loads to finish or for utilization to fall to 70% or less. The limit drops to three if players are online, a running server stops responding, its console is down, a player list is missing, stale or incomplete, or CPU readings are unavailable. With RCON disabled on a running map, the Hub cannot confirm that it is empty. Existing loads keep running.

When no map is loading, the host checks for **4 GiB** of available memory by default. While maps are loading, the host waits at least **10 seconds** after the latest launch and checks for extra room above that minimum. It budgets **12 GiB** for a new map or the largest observed map footprint plus **25%**, whichever is larger. For a measured map, it uses that map's own recent peak with an 8 GiB minimum before the 25% margin. It also allows for the remaining growth of each loading map. Windows checks physical RAM and commit headroom separately. Linux checks available RAM and visible cgroup v2 memory limits. Choose a minimum that covers your largest map and the operating system.

Starts resume automatically as maps finish or memory recovers. If the host cannot read available memory, it loads one map at a time. Setting the minimum to **0 GiB** also keeps starts sequential and skips the memory check.

### Updates and rolling restarts

**Update all** groups servers sharing an installation. It picks confirmed empty installations first and checks player counts again after preparing the download. A selected sibling still starting can finish loading while other installations proceed. An active sibling outside the request prevents the group from replacing its files. For public builds with a compatible shared cache, the Hub downloads and checks the build while players are still online. It retries temporary Steam checks after 2, 4, 8 and 16 seconds. A busy shared cache has a separate five-minute wait. If verification still cannot finish, that group stays online. A failed shared download cancels outstanding updates and leaves plain restarts in place. Direct downloads and private branches still use their own update path.

With managed starts, **Restart all** and **Reinstall and restart all** leave later maps online until they can take their turn. A reinstall still runs on a current build. A plain restart can split up maps sharing files. An update that replaces those files must take the whole installation down together, even if it contains more maps than the startup limit.

With enough available memory, up to three independent restarts or installations using the same public download can warn players together. Each group gets its own countdown. For example, twelve groups with five-minute countdowns can spend an hour on warnings alone. The next group can begin its countdown while previous maps finish loading. A request waiting four hours without progress expires before shutdown. Enable **Restart one server at a time** for sequential restarts.

Steam updates run one at a time. During a group restart, the host can prepare the next queued update while maps are loading. Start all can also back up eligible outdated installations while another job is running. When capacity blocks an automatic update, the Hub checks local conditions every 15 seconds. It checks Steam again when capacity opens or the next regular check is due.

Update warnings keep their configured duration unless you enable **Skip the countdown when nobody is online**. With this option, the Hub can move on to another installation while three or more maps are loading if every running map is confirmed empty and another launch fits. This can temporarily leave the cluster without a running map. An incomplete player list, a list from a previous run or one older than 75 seconds cannot authorize this or shorten an update warning.

### Manage the queue

On **Home**, look for **Queued #1** to see which start is next. The banner explains what is holding the queue. Select **Startup settings** to adjust the limits, **Cancel** on a server to remove its queued work, or **Cancel all waiting** to clear waiting starts, updates and restarts. A stop already counting down will still finish unless you cancel its countdown too.

The web dashboard shows queue positions and why the next start is waiting. Select **Waiting** to filter the list. Search and status filters work together, and totals always include every server.

Select a server in the sidebar, double-click its row or choose **Open** to see history and players. Right-click a row or sidebar icon, tap **⋯** or press **Shift+F10** on a focused server control for its menu. Use the arrow keys and **Enter** to choose an item. **Esc** closes the menu.

Use **Ctrl+K** (⌘K on Mac) to search by server name, **Enter** to open the first match and **Esc** to return to the list. On small screens, **Open** also shows CPU and memory.

The web API reports `cpu` as a percentage of all cores and `memory` in bytes when samples are available. Waiting servers can include `queuedAction`, `queuePosition` and `startWaitReason`. Local tool responses omit queue information because it can include hidden servers.

### What the Hub learns from each start

For each map the Hub launches, its console and `hub.log` report the time from launch to the game's ready message. This excludes the countdown, download and queue wait. **Start all** gives slower maps a head start within a new parallel batch. Earlier queued jobs keep their place. Rolling updates and restarts use typical load times to break ties between installations with the same player impact.

The Hub remembers up to six successful loads per profile, map and mod selection in `startup-history.json` in the host's data folder. It uses the middle load time and the highest recorded memory peak. On startup it discards samples over 30 days old and ignores history from a different logical processor count. To reset learning, close the Hub on the host and remove this file.

With managed starts enabled, the Hub watches how many maps actually load together. It lowers the limit when two different maps in one group show sustained CPU pressure, worse throughput than their own lighter runs or more than double their usual load time at the same concurrency. Loads overlapping detected maintenance still inform map estimates but do not train the host limit.

After two healthy groups at the learned limit, the Hub tries one extra slot. If that attempt causes another slowdown, it waits for four healthy groups, then up to eight after repeated setbacks. After seven days without confirmation, it tries just one more slot. Your settings, available memory, CPU use and player activity still take priority. The server console reports changes and the dashboard explains when the limit holds up the queue.

**Measuring a 15-minute recovery.** The local desktop's **Start all** also logs progress from the click, including the queue, updates and backups. Look for **Start all · 12/12** when twelve new maps were queued. Each map counts once when it reports ready. Failed or cancelled starts do not count. Exceeding 15 minutes is flagged in the log and never forces a map to stop, bypasses an update or marks it ready early. A slow map, long download or resource pressure can put recovery over the target.

If a server stays in **Starting**, check its console and log or stop it to let the queue continue. The host won't assume a slow map has finished just because time has passed.

## Check a cluster before a restart

1. Select the map you want to use as a reference. Open **Game settings → Compare servers and check mods**. Review the next-start settings, mod order and available installed file IDs. On a connected desktop, check for warnings about an older host or missing file information.
2. Review each proposed change before applying it. Maps that share an installation can share the same files. Refresh the comparison if someone else edits those files. Open a setting to see a confirmed live delivery when available. Expand **Compare unsaved draft** to check a local edit without including it in the next start. Accepted differences and standards stay on this computer by default.

   On a connected desktop or the browser, choose **Review shared cluster standard** to read the host's version. Operators with permission can publish the reviewed values or share an accepted difference. Publishing replaces the shared standard and clears its accepted differences. A changed value needs a fresh review. If another operator saves first, reload and check their changes before trying again. Sharing a standard does not edit server files.
3. Open **Server stats → Since last successful start** to compare launches. Use the event markers on the performance graph to check when a launch reached game readiness. RCON can answer at a different time.

By default, the Hub warns if the previous successful start used active mods and the next start has none. Scheduled restarts can still run. To prevent this on a particular map, open **Mods** and enable **Hold starts and restarts if all active mods disappear**.

**Starting without required mods can permanently remove structures, items and creatures.** Restore the mod list and check your backups first. If removing every active mod is intentional, stop the server and review **Start once without active mods** under **Since last successful start**. That exception covers one immediate attempt. The hold stays enabled for later restarts. If the Hub cannot verify the installation or startup history, investigate that warning before proceeding.

For a single local **Start**, a change to the previously working mod list can open a review. **Review mods** leaves the server stopped. **Back up first** waits for a successful world backup and checks the launch again. **Continue once** approves the reviewed start without taking a new backup. **Cancel** closes the review. Automatic and group starts still respect an enabled empty-list hold.

In a browser, open the server's **Server tools** and choose **Startup and mods** or **Compare**. The browser supports selected settings and configured mod lists. Available controls depend on the host version and your access.

## Investigate a missing survivor

1. In **Players → All servers**, search by name or EOS ID. Match the account ID before choosing **Find survivor**. Two players can share a name. An incomplete live roster leaves their online status uncertain. If a host cannot confirm the cluster, use the all-clusters view. A specific cluster filter excludes unknown memberships.
2. Enter the expected source, destination and transfer time if you know them. In a browser, use **Server tools → Find player** and expand **Transfer details**. Check the timeline, transfer clues and archive ownership. A possible match is a lead until verified.
3. Resolve missing folders, active transfers, unreadable archives or conflicting live copies. Stop every map in the scan and scan again. Scanning and testing leave the server files unchanged.
4. Test the exact world ZIP tagged for the intended server. On the local desktop, choose **Verify archive** beside the candidate. From a connected desktop or browser, use the host test described below and repeat the investigation within five minutes of the pass. Keep affected maps stopped. An unclustered recovery can require stopping every map on the host.
5. Choose **Review recovery** or **Review recovery on host**. Match the EOS ID, map, archive time and proposed creation or replacement. Keep a separate current backup. The next restore replaces the previous Undo point. Confirm only after checking the details. A change to the evidence can stop the restore even after confirmation. Only the reviewed `.arkprofile` changes. The `.profilebak` spare stays untouched.
6. Wait for the job result. The connected desktop checks the host job and rescans if you still have the same search open. If you switched away, repeat **Find survivor**. If you lose the connection, check the original job on the host before retrying. If you need **Backups → Undo last restore**, keep the maps stopped and undo before playing. The Hub checks again for transfers and conflicting copies. It refuses to overwrite a profile that has changed since recovery. Once satisfied with the files, start the map and verify ownership in game.

On a connected desktop, open **Backups → World backups** and select **Test** beside a complete ZIP tagged for this server. The browser offers **Test backup**. Both check the archive on the host without stopping the server or restoring files. You need control access. If the file changes, refresh the list and test it again. For encrypted copies, network shares or older hosts without **Test**, download the archive to a local drive and open **Backups → Test a download**. The passphrase stays on your computer. A readable archive can still contain a world that fails to load in ASA.

The guided restore is local only. For other cases follow [Restore one survivor](README.md#restore-one-survivor) and verify the account, map and backup time manually.

## Plan events and share server rules

Use **Restarts & Events → Calendar** to check upcoming restarts, wipes and events. Check the host time and any conditional entries before announcing downtime. In **Game settings → Breeding calculator**, compare estimated timings before reviewing rate changes. Confirm timing and imprint results in game before promising players an exact window.

Open **Restarts & Events → Export guide** and check the public preview, especially any notes you added. In a browser, open **Server tools → Calendar and guide** to download Markdown or HTML. Review the file before sharing it with players.

## Edit an INI file

Open **Game settings** for common rates and rules. For a custom setting, open **Raw files**, select **Game.ini** or **GameUserSettings.ini**, and find the key in **Outline**. Use **Inspect** to change a known value or type directly in the file. **Ctrl+F** finds text, **Ctrl+H** opens replacement, **Ctrl+G** jumps to a line and **Ctrl+Space** opens insertion.

Review **Problems**, **Changes** and **Tools → Next start** before saving. The Hub applies managed values such as passwords at startup. A local raw save while the server runs waits for shutdown. If the game changes the same value, review the waiting edits before retrying. **Tools → History** lets you review earlier local versions. Keep a separate backup before making large changes.

If another program edited the file, choose **Review changes** after the save is refused. Compare the original, your draft and the disk version. Pick the version to keep for each conflict, then review the combined result. Saving checks the disk version again. If you see **Preview conversion** for a legacy file, stop every server sharing the installation first. Check the highlighted characters before selecting **Convert and keep backup**. Conversion preserves a private byte-for-byte copy of the original. Undefined Windows-1252 characters need manual repair.

The local editor accepts up to 64 MiB per file. Across all servers, queued file text must total less than 150 MiB before compression. The complete saved Hub settings must also fit under 150 MiB after compression and protection. If a save is too large, keep a separate copy of your edits and apply waiting changes on a stopped server before trying again. Resolve queued edits before reverting to an older Hub that cannot read compressed drafts.

On a connected desktop, check the draft status before closing the app. A draft kept on this PC has not been applied on the host. Hosts that support **History** show a limited view of earlier numeric and toggle settings. Recheck any waiting changes after an outside edit.

Search by what you want to change, such as **wood** or **hatching**. Select the information icon beside a setting for its effect, accepted input, default and reference where available. In **Raw files**, place the cursor on a setting and press **Ctrl+I**. The editor identifies settings by file, section and key.

**Hub default** is the value Reset writes. Remove an override to use the game’s own default, which can vary by server version. Input limits describe what the editor accepts. Examples and recommended ranges are guidance. The built-in help works offline. Opening a reference uses your browser.

## Configure maps and DLCs

Open **Game settings → Settings** and clear any filters. Pick a name in **DLCs**, or use **Choose expansion** in a narrow window. **Ctrl+F** searches every group by name, effect, INI key or file. These controls edit the selected server. Choosing a group leaves its map and installed content unchanged.

| To change | Open |
| --- | --- |
| Outposts, caches, sigils, Tek bunkers, Cryo Hospital, Bloodforge or Veilwyn | Lost Colony |
| King Titan schedule or Gacha feeding | Extinction |
| Trains and treasure on Scorched Earth, Cosmo and Tesla coils on Aberration, Armadoggo on Extinction | Bob’s Tall Tales |
| Missions, Hexagons, Club ARK tokens and prices | Genesis & Club ARK |
| Anchored ships and powered aquatic compartments | Tides of Fortune |
| Names on the memorial, such as `Ada;Sam;` | Valguero |
| Biome teleport | Astraeos |
| Burrowbuck decay, mixed packs, mounted weapons, platform saddles, cloning chambers or Tribe Tower buffs | Shared rules |

**Reset this page** applies to the selected group only. Shared settings still apply on The Island, The Center and Ragnarok. Aberration creature imports remain under **Transfers**.

The **Genesis mission controls** card lists four options from the DevKit. Check their effects on your ASA version before relying on them. An INI value can be saved even when a server ignores it.

### Configure Dragontopia

Open **Game settings → Settings → Dragontopia**, or search for **Dragontopia**. The two shutdown multipliers use 1 for the normal schedule. Leave a limit at **Game default** to let ARK decide. Enter a whole number to override it, or choose **Remove** to return to the game default. **Reset this page** clears the six limits and resets changed multipliers to 1. For the store, open **Launch options → Gameplay** and turn on **Disable the Hexagon Store**. Restart the server to apply changes.

## Manage an ArkAPI plugin

On the Windows host, open **Server plugins** and check the affected profiles. Maps sharing an installation share its plugins and settings. Choose **Review and adopt** beside a local plugin to record an existing installation. For a new plugin, choose **Install from ZIP**.

Open the plugin details to distinguish the installed version, whether it is enabled and what the loader observed on this run. **Last known working version** requires an observed load on a game-ready run. Use **Measure data size** for a folder breakdown or read the package changelog when available. Resolve any interrupted plugin transaction first. A managed plugin store can move with its installation on the same drive. The Hub refuses a copying move that would leave the store behind.

Before a change, back up plugin data and review every map sharing the install. Stop them yourself or, when offered, select **Save and stop the running maps listed above**. The Hub checks the package, gives players five minutes’ warning, requests a save on each map and waits for all games and loaders to exit. A timeout stops the maintenance job. The Hub never forces an exit. Cancelling cannot undo an exit already requested or a change already committed.

To bring the previously running maps back one at a time, select **Restart those maps in order and check plugin loads after each start**. If a start or load cannot be confirmed, check Overview and the loader log before starting the remaining maps.

* Choose **Settings** in the plugin’s row. Type directly in the list, or use **Ctrl+F**, the arrow keys and **Enter** to reach a field. Use **Edited in draft** to check edits together. The **Raw files** and **Structure** tabs are available for advanced edits. After editing, choose **Stage for maintenance** to save a proposal for later. Open **Settings** again when the maps are stopped to review and apply it.
* Back up external databases and stop every map using the installation before applying changes. Click the switch beside **Settings** and check which dependencies would change before confirming.
* To update, choose **Update from ZIP** on the **Updates** tab or in the plugin’s **•••** menu. Obtain the ZIP from a publisher you trust. Check the version, compatibility, settings changes and recovery options before confirming. This build has no independently verified online plugin packages.
* With two or more eligible plugins, choose **Update multiple ZIPs** and select one archive per plugin, up to 16. Review each package. Disabled plugins stay off. Where previous defaults are available, use **Reveal and compare** to review a JSON file and opt into safe changes. Conflicting values stay local.
* For ArkShop and Permissions, **Updates** offers an optional comparison with the public source on GitHub. The hourly option runs while Server plugins is open. GitHub can see your IP and the projects checked. The source version can be ahead of or behind the downloadable ZIP. Check the publisher page before downloading. Use the row menu to pin the installed version or skip a source version.
* The switch controls the next ArkAPI start. Each row can show what ArkAPI 2.11 reported during this run’s startup. Choose **Refresh** after launch. Missing, ambiguous, oversized or custom-path logs can leave the result unverified. Check the console for later errors and the publisher’s data migration instructions before rolling back a plugin that has run.
* A ZIP with an older version or an unfamiliar version format may be incompatible with the current database. If the Hub finds a SQLite database during this check, it refuses the install. Review **Versions** and ask the publisher which database versions the older program can read.
* After removal, open **Versions → Export retained data**. Choose a local folder outside the server installation. The Hub verifies a new private copy of the removed folder, including its settings and local data. Keep that folder safe. It can contain credentials.
* To give up rollback for a removed plugin, stop all maps on its installation. Choose **Review cleanup**, select the verified export and read the separate confirmation. Cleanup deletes the removal snapshot, previous package and saved defaults. The export contains only the last removed folder. An original adoption baseline can remain in the private store.

### Local privacy and recovery

The Windows desktop protects queued INI originals and local INI history with the current Windows account. Each file keeps up to 20 revisions. History previews have a 24 MiB text budget. Passwords and private values can appear in raw text and earlier versions, so check your screen before sharing it.

The plugin manager stores its manifest, disabled plugins, recovery copies and staged settings in `ShooterGame/Binaries/Win64/.hub-plugins`. Preserve this folder with the installation. Do not copy it to a different server or share it with a support report. Plugin files and older import or removal backups may contain credentials and databases.

## When ArkAPI cannot start

On a Windows host with ArkAPI 2.11, open **Server plugins → ArkAPI → ArkAPI CDN health → Check now**. The Hub checks the exact installed game build, validates both local cache files and tries to verify one complete archive from the configured public mirrors. Expand **Mirror details** for each result. A missing archive can mean a new build has not been published yet. Check again after a game update, since the result for the previous build no longer applies.

Windows hosts check public mirrors in the background for enabled ArkAPI 2.11 installations even when automatic recovery is off. Background checks usually read only ZIP headers. Healthy results last five minutes. During an outage the Hub retries every minute and posts a notification when downloads return. Custom mirror addresses are skipped. These checks never install files, stop a server or authorize a bypass. Restoring a server backup keeps the destination profile's recovery choice.

On the Windows host, stop the affected server and open **Server plugins**. Choose **Start once without ArkAPI** and confirm the start for the named server. The next normal start uses the saved API preference. To leave it off across starts, clear **Use ArkAPI on normal starts**. A local `Win64/Version.dll` can still load ArkAPI directly, so the one-time action is blocked when that file is present. Finish pending automatic game updates first.

**A direct start skips all ArkAPI plugins.** Leave automatic recovery off if you depend on plugin permissions, protections, economy or cluster rules. Game mods and plugin files stay in place.

For unattended recovery, enable **Automatically retry once without ArkAPI** separately on each suitable profile. The Hub needs at least three failed AsaApi 2.11 cache rounds for the same game build, with no verified local cache and a fresh retry at least five minutes after the first observed failure. It checks the current game and loader again before stopping that startup. A slow map, failed mirror, old log or unsuccessful update check cannot trigger a bypass. Reattached games, shared installs, custom log paths and pending one-use options require manual intervention. The existing startup timeout runs independently and may restart the normal launch first.

If the recovery attempt fails, **Keep running** pauses for this incident. Check the console, fix the cause and start manually. A successful start observed by the Hub resets the allowance. The Hub never switches a running game back to plugins when connectivity returns. Check plugins separately after the next normal start.

Automatic API package updates are separate. The Hub prepares and checks the release before asking a running server to stop. If release information is unavailable or the package fails validation, the server stays up.

## Update the Hub

Look beside the bell at the top of the window. **App update available** opens the release for review. During the download, **Preparing update** reopens progress. When the button turns solid green, select **Ready to install** to choose whether to restart. In narrow windows the button shows only its icon. Hover over it for details.

New desktop installs check `Lisood/ark-server-hub` at startup and every hour. If a temporary network or service problem interrupts a scheduled check, the Hub tries once more after five minutes. You choose when to download and restart. The Hub never closes itself just because it found an update.

For a manual check, choose **Home** > **More** > **Tools** > **Check for app updates**, or **Check now** in **App settings** > **General** > **App updates**. With automatic checks off, **Check now** checks the official project once.

On Windows, select **Choose version** to see compatible official Hub packages from Beta 2 onward, including betas. Beta 1 lacks the startup check used for rollback. The list includes the installed version even if it is unpublished. Choosing a version leaves your automatic checks unchanged.

Resolve queued INI changes in **Game settings** before switching to an older Hub. Older versions cannot read the new compressed drafts and may discard them. For an unreadable draft, use the original machine and account to recover it before downgrading.

Finish any interrupted changes in **Server plugins**. The Hub checks local plugin stores and waiting INI changes again before it restarts. If a store is locked or unavailable, finish the operation or reconnect the drive before retrying. Keep the recovery files in place.

Before reverting, stop local servers and make a separate copy of the Hub settings and data. An older Hub can drop unfamiliar settings and may lack recent security fixes. Choose **Review downgrade**, check the version, then download it. The Hub verifies the signature and package before offering **Restart now**. This changes the Hub program files only. It does not restore settings, worlds, plugins or game versions. To return from Beta 2, enable **Include test releases** and check for updates once the newer beta is public, or use your saved matching program and data.

**Include test releases** includes GitHub prereleases and versions with a suffix such as `-beta.1`. Fresh beta installations enable it. Your choice stays in effect after an upgrade, including a move to stable. Clear it to receive only stable releases. The Hub skips drafts and versions you already have. On Windows it prefers the newest eligible official release with the program ZIP, checksums and signature. GitHub must make the project and its releases public. Signing into a browser does not grant the Hub access.

1. On Windows, choose **Review update** in the panel or **Prepare update** in the bell. Read **What's new** when notes are available, then choose **Download update**. You can cancel while downloading. The Hub checks the signature, archive, programs and version before offering a restart. Changing the project never changes the trusted keys.
2. Save your edits, allow active file jobs to finish, and close any CLI or MCP sessions using the program folder. Choose **Restart now**, or **Later** to restart from the bell in this session. Quitting normally discards the staged download. Running game servers stay up while the Hub reconnects. Monitoring, schedules and bot commands pause during the restart.
3. If a download stops, check your connection and retry. When GitHub limits requests, wait for the time shown. If verification fails, keep the current version and report the release. A missing signature or unsupported platform leaves the release page available for manual review. Keep the six original program files together in a writable folder. A failed swap or relaunch triggers rollback. Leave the update folder in place for recovery on next startup.

## Antivirus warnings

The Hub verifies signed update checksums. Windows executables do not carry an Authenticode signature, so Windows may still show an unknown publisher warning. Treat unexpected warnings seriously. [Verify the download](README.md#install-or-upgrade-on-windows) and report a suspected false positive to [Microsoft](https://www.microsoft.com/wdsi/filesubmission). Each ZIP includes a `MANIFEST.json` with the revision and program hashes. The source ZIP lets you build that revision yourself. Differences in compiler, revision stamp and Windows SDK can change the resulting bytes.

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

### Web access on Windows

Choose **Watch only** or **Control** under **Access keys**. Check older keys before upgrading and revoke any you no longer trust.

| Access | What it allows |
| --- | --- |
| **Watch only** (new keys) | Read status, players and settings without passwords through `/api/v1`. Writes and `/api/host` requests return `403 watch_only`. |
| **Control** (including legacy keys) | Start, stop, update or wipe servers. Change mods, settings and schedules, send chat and broadcasts, or connect another Hub. |
| Web password | Full dashboard control. |

**Do not share the web password or a Control key to delegate access to just one map.** These credentials give broad dashboard access through `/api/v1` even if you hide a server from tools.

The host API at `/api/host/1` applies separate per-server tool permissions to legacy connections. A visible server allows listing and searching backups. Grant **Control** on the server to create or test a backup or preview a recovery action. Restore, Undo and wipe also require the risky actions switch and **Control** on any other server whose files the operation affects. You can leave the local CLI disabled.

The web page is off by default, needs a password and only listens on this PC unless you allow your network. On this PC alone it uses plain HTTP; once your network is allowed it only answers HTTPS, with a self-signed certificate made for this install (its SHA-256 fingerprint is shown in the web settings so you can check it the first time your browser warns). Don't expose it to the internet. Saved keys and tokens are encrypted for your Windows user. Windows DPAPI protects server passwords in the app's settings. The game reads plaintext passwords from `GameUserSettings.ini`, so protect that file and any copies of it.

The Discord bot accepts commands only from the Discord server you choose. The web page requires a long password for network access and locks out an address after repeated failed attempts.

### Linux backup permissions

When creating a Linux operator key with `ark-server-hubctl key create`, use `--sets backuplist,backupverify` for an operator who needs to list and test backups. These permissions do not allow a restore, cleanup or wipe. A connected desktop may also need `read` to discover servers and show the dashboard.

These grants apply across the host. Choose only the operations the operator needs.

| Host API grant | What the operator can do |
| --- | --- |
| `backuplist` | List archives and search for a survivor. |
| `backupdownload` | Download a listed ZIP owned by the selected server. Pair with `backuplist` or `read`. |
| `backupverify` | Start, follow or cancel a ZIP test. A passing result gives no permission to restore. |
| `backuprestore` | Preview and confirm a restore or Undo. Settings and credentials still require separate permissions. |
| `backupprune` | Preview and confirm pruning old backups. |
| `backupwipe` | Preview and confirm a world wipe. |

Creating a backup requires `operate`. Adding a narrow grant to a key that already has `read` or `operate` leaves its broader permissions in place. A key with only a narrow grant may need a profile ID supplied by an administrator.

The host backup list reports available actions in `backupGrants`. Grant **download** only to operators trusted with the entire archive, including private settings and player data. Listing, testing and operating a server do not grant download access. These permissions leave remote storage settings private.

On a supported Linux host, use **Download a host backup** on the connected desktop’s Backups page or **Download backup** under Server tools in a browser that supports streaming to a local file. Choose a new file in a private folder. For the CLI, use the exact profile ID and filename from the listing. For example, with a connection already configured, run

```text
ark-server-hubctl backup download alpha --file TheIsland_WP_01.01.2026_12.00.00_Manual.zip --output recovered.zip
```

The host logs access when it authorises the first chunk and checks permission and file identity throughout the transfer. Each ticket expires after ten minutes. If the selection expires or the file changes, refresh the list and select it again. The desktop and CLI publish the chosen filename only after checking every chunk. A forced exit can leave a private `.part` file, and a cancelled browser download can leave an empty file. Discard these incomplete files before retrying.

For an encrypted recovery test, use **Remote copies** on the Windows host to save a copy, then test that file locally. Keep the recovery password on the machine doing the test.

### Linux recovery key

The Linux host stores its 32-byte key in `/var/lib/ark-server-hub/sealing.key`. A copy of the whole state directory contains both the key and the secrets it unlocks, including the web certificate’s private key. Protect that directory like a password.

1. Run `sudo -u arkhub ark-server-hubctl secrets export-key FILE` and choose a passphrase. Keep the encrypted file and passphrase separately, outside your backups. The Hub reads the file back to verify it. Check `secrets status` or the daemon’s startup log for confirmation.
2. On a replacement host, restore the state folder, run `secrets import-key FILE` as the same account and restart the Hub.
3. If both keys are lost, you can recover worlds and settings. You must re-enter every saved password, token and key. Use `secrets new-key --discard-unreadable` only after confirming the old key is gone. The Hub lists which secrets need replacing.

## Report a problem

Include the Hub version, Windows version, steps, expected result and what happened. For an import, name the old manager and describe the storage type (local folder, mapped drive or UNC share). Use invented names and paths. A short redacted excerpt from `hub.log` is usually enough.

Remove account names, addresses, paths, chat, player IDs, passwords, tokens and webhook URLs before sharing. Keep raw logs, configuration files, server saves, dumps and backups private. Check the entire screenshot even with address hiding enabled. For a suspected vulnerability, follow the [private reporting instructions](SECURITY.md#report-a-vulnerability-privately).
