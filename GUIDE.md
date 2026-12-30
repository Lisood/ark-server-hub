# Ark Server Hub operator guide

[Install on Windows](README.md#install-or-upgrade-on-windows) · [Import servers](#choosing-an-import-source) · [Startup queue](#starting-several-servers) · [Crashes](#when-a-server-stops-or-does-not-start) · [ArkAPI recovery](#when-arkapi-cannot-start) · [Another PC](#connect-another-pc) · [Passwords](#migrating-saved-passwords-and-waiting-edits) · [Privacy](#privacy-and-network-connections)

## Getting started

1. Open the app and choose **Add server**. Pick **Create a new server**, **Use a server already on this PC** or **Import from ArkASM or ASADedicatedManager**.
2. For a new server, choose a name, map, who can join and an install folder with at least 15 GB free, then **Create and install**. **Every platform** is chosen for you, and console players can only join if every mod on the server supports consoles. The Hub downloads SteamCMD and the game files and makes an admin password. For one you already have, pick its folder and check the name, map, ports and mods the Hub found before you choose **Add server**.
3. Start the server and join it from this PC. For friends outside your home, forward the game UDP port shown on Overview.

Open **App settings → Help** for searchable, step-by-step guides. Try **queue** to check startup limits, **ArkASM** to migrate a server or **fingerprint** to connect a browser. Settings shortcuts open the matching tab or section. On a remote connection, host-only changes are marked in the guide.

When the build includes the ASA CurseForge connection, leave **App settings → General → Advanced → Mod search → CurseForge access** blank to use it for browsing, downloads and automatic mod checks. A personal key overrides it. Builds without the ASA connection need a personal key for those features. Keep personal keys private. Manual ID checks can fall back to [CFWidget](https://cfwidget.com) when the default connection is unavailable. Public results can lag behind CurseForge and do not trigger automatic restarts.

Epic online lookups work immediately. **App settings → General → Advanced → Epic online lookups** has **Test connection** and an optional **Custom connection (advanced)**. Clear all three custom fields, or choose **Use built-in connection**, to restore the default.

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
4. To switch managers, close the other manager, then open **App settings** > **Import**. Choose **ArkASM** or **ASADedicatedManager**, then the button that finds it on this PC, or select the file or folder yourself. Review the servers and skipped items. With ArkASM, clear **Also add servers from ArkASM’s servers folder** to bring over app settings alone.
5. The app keeps its settings in `%APPDATA%\ArkServerHub` and its data in `%LOCALAPPDATA%\ArkServerHub`, so you can update the program files in place.

To run multiple profiles at once, give each its own INI files. The app refuses to start a profile while another uses the same physical settings files. Restoring a world backup from another profile or a legacy archive without an owner requires explicit confirmation.

### Choosing an import source

Keep a private backup of the whole installation, manager data and any external cluster folder. Disable the old manager’s automatic startup before switching. Review the map, world folder, ordered mods, ports, join access and RCON status before starting. Adding a server uses its existing installation in place. Its first launch writes the profile’s managed settings to disk.

| Source | What to choose | What transfers |
| --- | --- | --- |
| ArkASM schema 2 or legacy JSON | Arkasm.db, an Arkasm-*.db backup or MasterSettings.config | Supported app settings, scheduled messages and optionally the server folders it lists. Each server uses its own Settings.config or a valid .lastgood recovery. |
| ASADedicatedManager | The folder containing profils.json | Supported settings from Profile/serverProfil.json and selected mods from Profile/modInfos.json, the web port when available, and the first eligible Discord bot if none is configured here. Network access remains opt-in. The 3.8.2.5 installer templates and constructed profiles were tested separately. |
| One installed ASA server | **Add server** > **Use a server already on this PC** | The executable identifies the installation. GameUserSettings.ini supplies basic settings. The map comes from the world in the folder or from a manager profile. With several worlds, none, or one in another save folder, choose the map in the review. A world from another save folder sets `?AltSaveDirectoryName` for you. Start scripts are not read, so check the game port. A manager profile can supply launch options. If both managers are present, select one through **App settings** > **Import**. |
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

Use the Windows account that protected the settings or recover a readable history copy. **Forget unreadable secrets** in **App settings → General** clears inaccessible app keys and links. Restore passwords before opening settings with an older Hub that might start a server without them.

## World backups

**Backups → Options** sets how often a running server is backed up and how many automatic backups stay. Manual backups are never deleted for you. Three things are kept on top of the limit:

- **A world that shrank.** When a world comes back at under half the size of the backup before it, the Hub keeps every older backup and tells you once. It also looks each time a server starts, because the game can fill an empty map with wild dinos again before the next backup. If the world was lost, restore an older backup. If you started it over yourself outside the Hub, choose **Keep the new world**. The Hub asks once first, because later backups can then push out the older ones. A wipe or restore made in the Hub needs no answer. When the world is back at three quarters of its old size, the notice goes and the normal limits work again. A world found missing or small as its server started is the exception: that notice stays until you answer, for up to 30 days, whatever size the world grows to. The newest backup from before the change and the first one after it still stay for 30 days, because what grew back may be a different world. Without an answer, only those two are kept after 30 days, or neither once the world has grown back. The list of backups marks each copy kept for this as made before or after the world shrank, and each one from before an update. Restore one marked **before the world shrank** to get the old world back.
- **Game updates.** The last three backups made before a game update stay, so you can go back to an earlier build. **Options** shows how much space they use.
- **Low space.** Before each backup the Hub estimates the room it needs on the backup drive. When there is too little, it deletes the oldest automatic backups if that makes enough room. It never deletes the newest three or any kept for the reasons above. If there is still too little room, it skips the backup and tells you. A world that keeps shrinking and growing holds two backups each time, so delete old backups yourself when the drive runs short.

When your backup interval is a multiple of ARK's autosave, such as 15 or 30 minutes, the Hub makes timed backups just after ARK's own save and doesn't ask for another, so there are fewer save hitches. To get in step with ARK, a backup may now and then come sooner than the interval you set.

Two worlds are backed up at a time. Others wait their turn, and **Cancel backup** on the Backups page takes one out of the line. The server can start, stop or update while its backup waits.

## Remote backups

**Backups → Remote copies** on the local desktop uploads worlds, Hub settings and encrypted recovery snapshots to S3, compatible storage or a network folder. See [setup and upload limits](REMOTE_BACKUP_UX.md) and [how to recover a backup](DISASTER_RECOVERY.md).

## Shared Steam downloads and cluster storage

On the computer running the servers, open **App settings → General → Advanced → Storage locations**. Choose either folder independently, check the paths shown and select **Apply storage changes**. The local desktop checks the folders in the background. Remote clients cannot change these two host paths.

- **Steam cache parent** holds a dedicated `UpdateCache` subfolder. Leave it empty to follow the new server location. Choose a fast local drive with room for one extra server to keep the cache separate. Don't put personal files in the cache.
- **Copy the completed build** is on by default when switching paths. If the destination is new, Hub copies a completed public download locally, checks the Steam manifest and keeps the original. An existing Hub cache takes priority. If the old download is incomplete, Steam fills the new cache on the next update. Cancel during a copy to keep the current settings.
- **Default cluster folder** is the base for `clusters/<cluster ID>`. Leave it empty to use each server's parent folder. Existing cluster members keep their current paths when the default changes. To relocate a cluster, stop every member, back up and transfer its data, then set **Shared folder** on each member to the same base. Check custom launch arguments for an overriding path.

Shared downloads and Smart Copy are on by default. Compatible public servers can wait for the same download and copy just the changed files. Steam may still need to check release information or repair missing files. A requested file check, a branch change or a private branch can require a separate Steam operation.

## Starting several servers

If a map is waiting, check **Home** for its queue position and the reason. [Adjust the limits](#startup-limits) or [cancel queued work](#manage-the-queue).

### Startup limits

Under **App settings → General → Advanced → Starting servers**, **Manage startup load** is on by default. **Maximum maps loading at once** accepts **1 to 12**. New configurations and older configurations without a saved limit default to 12. An existing lower limit is preserved. Choose **1** to wait for each map to finish loading or exit. Turning management off removes the CPU, spacing and memory checks.

The limit applies across all clusters to manual starts, Start all, restarts and Keep running. The Hub allows one load per two logical processors, with at least one slot. It starts with up to three slots until it has two CPU readings. Above 80% CPU use it waits for current loads to finish or for utilization to fall to 70% or less. The limit drops to three if players are online, a running server stops responding, its console is down, a player list is missing, stale or incomplete, or CPU readings are unavailable. With RCON disabled on a running map, the Hub cannot confirm that it is empty. Existing loads keep running.

When no map is loading, the host checks for **4 GiB** of available memory by default. While maps are loading, the host waits at least **10 seconds** after the latest launch and checks for extra room above that minimum. It budgets **12 GiB** for a new map or the largest observed map footprint plus **25%**, whichever is larger. For a measured map, it uses that map's own recent peak with an 8 GiB minimum before the 25% margin. It also allows for the remaining growth of each loading map. Windows checks physical RAM and commit headroom separately. Linux checks available RAM and visible cgroup v2 memory limits. Choose a minimum that covers your largest map and the operating system.

Starts resume automatically as maps finish or memory recovers. If the host cannot read available memory, it loads one map at a time. Setting the minimum to **0 GiB** also keeps starts sequential and skips the memory check.

### Updates and rolling restarts

**Update all** groups servers sharing an installation. It picks confirmed empty installations first and checks player counts again after preparing the download. A selected sibling still starting can finish loading while other installations proceed. An active sibling outside the request prevents the group from replacing its files. For public builds with a compatible shared cache, the Hub downloads and checks the build while players are still online. It retries temporary Steam checks after 2, 4, 8 and 16 seconds. A busy shared cache has a separate five-minute wait. If verification still cannot finish, that group stays online. A failed shared download cancels outstanding updates and leaves plain restarts in place. Direct downloads and private branches still use their own update path.

With two or more installations to update, **Update one installation first** is ticked. The others wait until the first one is ready for players, as its log says. If it stays down, keeps crashing or takes far too long, Update all stops and the other servers keep the build they have. Automatic updates leave them on it too, until the first server comes up on the new version, Steam has a newer build or a day has passed. Closing the Hub, or rolling the first server back and starting it on the old version, doesn't end that. To install it on one of them anyway, choose **Update** for that server. Untick it to update the way earlier versions did. With `ark-server-hubctl bulk update-all`, `--no-one-first` does the same.

If the safety backup before an update fails, no game file has changed, so a server that was running starts again on the old build. With automatic updates on, the Hub tries again after three hours, and Start works meanwhile. It makes that backup while the server is still up, so nobody is warned or sent off until a backup works. Update all stops as well, since a full drive would fail the next backup too.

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

## When a server stops or does not start

The bell at the top of the window names the server, says what happened and has a button for the next step. The web page shows the same words on the server's card, how long ago it went down and what to do next. With four or more servers, **Needs attention** lists only those with a problem.

| The bell says | What to do |
| --- | --- |
| It crashed and is stopped, or it didn't start | Choose **Open log** to read the log of that run, fix the cause and choose **Start**. On a connected desktop the button opens the server's current log. With **Keep running** on, the Hub starts a crashed server again by itself and lists the crash under **Recent**. |
| It keeps crashing soon after it starts | The Hub waits longer between tries. Read the log. A mod or plugin that doesn't match the new game version is a common cause. |
| Ark Server Hub closed during its restart or update | The Hub or the PC stopped at a bad moment, so nobody started the server again. Choose **Start**, or **Leave it stopped**. |
| It loaded another map than the one you chose | Stop the server before players build there, then check the map's mod on the **Mods** page. The Hub usually sees this as soon as the server is ready. If not, it uses the public server list, which takes about five minutes. It only notices when the game loaded one of ARK's own maps. |
| A settings file changed after you edited it | Choose **See waiting changes**, remove the edit, start the server and make the edit again. |

If the PC's clock was wrong and is put right, timed restarts and messages follow the new time. A restart that would leave players less than their whole warning is skipped once, and the server's console says so.

## Check a cluster before a restart

1. Select the map you want to use as a reference. Open **Game settings → Compare servers and check mods**. Review the next-start settings, mod order and available installed file IDs. On a connected desktop, check for warnings about an older host or missing file information.
2. Review each proposed change before applying it. Maps that share an installation can share the same files. Refresh the comparison if someone else edits those files. Open a setting to see a confirmed live delivery when available. Expand **Compare unsaved draft** to check a local edit without including it in the next start. Accepted differences and standards stay on this computer by default.

   On a connected desktop or the browser, choose **Review shared cluster standard** to read the host's version. Operators with permission can publish the reviewed values or share an accepted difference. Publishing replaces the shared standard and clears its accepted differences. A changed value needs a fresh review. If another operator saves first, reload and check their changes before trying again. Sharing a standard does not edit server files.
3. Open **Server stats → Since last successful start** to compare launches. Use the event markers on the performance graph to check when a launch reached game readiness. RCON can answer at a different time.

By default, the Hub warns if the previous successful start used active mods and the next start has none. Scheduled restarts can still run. To prevent this on a particular map, open **Mods** and enable **Hold starts and restarts if all active mods disappear**.

**Starting without required mods can permanently remove structures, items and creatures.** Restore the mod list and check your backups first. If removing every active mod is intentional, stop the server and review **Start once without active mods** under **Since last successful start**. That exception covers one immediate attempt. The hold stays enabled for later restarts. If the Hub cannot verify the installation or startup history, investigate that warning before proceeding.

For a single local **Start**, a change to the previously working mod list can open a review. **Review mods** leaves the server stopped. **Back up first** waits for a successful world backup and checks the launch again. **Continue once** approves the reviewed start without taking a new backup. **Cancel** closes the review. Automatic and group starts still respect an enabled empty-list hold.

In a browser, open the server's **Server tools** and choose **Startup and mods** or **Compare**. The browser supports selected settings and configured mod lists. Available controls depend on the host version and your access.

<a id="investigate-a-missing-survivor"></a>

## Find and restore a player

1. Open **Players → Find a player**, or choose **Restore a player** in **Backups → World backups**. Search by name or EOS ID, match the account ID and choose **Check and restore**. Two players can share a name. If a server didn't answer, its players may still be online. A cluster filter leaves out servers whose cluster isn't known. If nobody matches, paste the 32-character ID and choose **Check and restore**, or choose **Search this server's backups**, which also finds tribes. If it says the backup folder can't be opened, connect its drive or network share and search again. On a server that runs with `-usestore`, ARK keeps characters inside the world file, so restoring one player may change nothing in the game. Restore the world there instead, which takes everyone back to that moment.
2. If the player vanished while moving between maps, open **Transfer details** and fill in **Came from**, **Went to** and the transfer time. In a browser, use **Server tools → Find a player**. Choose **Check now**. A check reads saves, cluster transfers and backups, and changes no files.
3. Read **Result**. Fix what it lists, such as missing folders, active transfers, unreadable backups or conflicting live copies. Stop every map in the check and choose **Check again**. **What was checked** shows the files, transfer clues and timeline behind the result. A possible match is a lead until its owner is confirmed.
4. Test the world backup. On the local desktop, choose **Test this backup**. From a connected desktop or browser, use the host test described below and check again within five minutes of the pass. Keep affected maps stopped. Restoring a player on a server without a cluster can require stopping every map on the host.
5. After the test passes, the review opens. On a connected desktop or in a browser, choose **Review and restore**. Match the EOS ID, map, backup time and whether the profile is replaced or created. Keep a separate current backup. The next restore replaces the previous Undo point. A change to the files can stop the restore even after you confirm it. Only the reviewed `.arkprofile` changes. The `.profilebak` spare stays untouched.
6. Choose **Restore this player** and wait for the result. The desktop then checks again by itself. On a connected desktop it does so if the same player is still open. If you switched away, open the player again. If you lose the connection, check the original job on the host before retrying. If you need **Backups → Undo last restore**, keep the maps stopped and undo before playing. The Hub checks again for transfers and conflicting copies. It refuses to overwrite a profile that has changed since the restore. Once satisfied with the files, start the map and check the player in game.

On a connected desktop, open **Backups → World backups** and select **Test** beside a complete ZIP tagged for this server. The browser offers **Test backup**. Both check the archive on the host without stopping the server or restoring files. You need control access. If the file changes, refresh the list and test it again. For encrypted copies, network shares or older hosts without **Test**, download the archive to a local drive and open **Backups → Test a download**. The passphrase stays on your computer. A readable archive can still contain a world that fails to load in ASA.

If the check can't offer a restore, follow [Restore one survivor](README.md#restore-one-survivor) and check the account, map and backup time yourself.

## Plan events and share server rules

Use **Restarts & Events → Calendar** to check upcoming restarts, wipes and events. Check the host time and any conditional entries before announcing downtime. In **Game settings → Breeding calculator**, compare estimated timings before reviewing rate changes. Confirm timing and imprint results in game before promising players an exact window.

**Restarts & Events → Events** can add and remove the yearly ARK events for you. The usual dates are those of 2026. ARK moves most events a little each year, so check the announcement and change the dates if they differ. **Reset to the 2026 dates** puts them back.

Open **Restarts & Events → Export guide** and check the public preview, especially any notes you added. In a browser, open **Server tools → Calendar and guide** to download Markdown or HTML. Review the file before sharing it with players.

## Edit an INI file

Open **Game settings** for common rates and rules. For a custom setting, open **Raw files**, select **Game.ini** or **GameUserSettings.ini**, and find the key in **Outline**. Use **Inspect** to change a known value or type directly in the file. **Ctrl+F** finds text, **Ctrl+H** opens replacement, **Ctrl+G** jumps to a line and **Ctrl+Space** opens insertion.

Review **Problems**, **Changes** and **Tools → Next start** before saving. The Hub applies managed values such as passwords at startup. A local raw save while the server runs waits for shutdown. If the game changes the same value, review the waiting edits before retrying. **Tools → History** lets you review earlier local versions. Keep a separate backup before making large changes.

If another program edited the file, choose **Review changes** after the save is refused. Compare the original, your draft and the disk version. Pick the version to keep for each conflict, then review the combined result. Saving checks the disk version again. If you see **Preview conversion** for a legacy file, stop every server sharing the installation first. Check the highlighted characters before selecting **Convert and keep backup**. Conversion preserves a private byte-for-byte copy of the original. Undefined Windows-1252 characters need manual repair.

The local editor accepts up to 64 MiB per file. Across all servers, queued file text must total less than 150 MiB before compression. The complete saved Hub settings must also fit under 150 MiB after compression and protection. If a save is too large, keep a separate copy of your edits and apply waiting changes on a stopped server before trying again. Resolve queued edits before reverting to an older Hub that cannot read compressed drafts.

On a connected desktop, check the draft status before closing the app. A draft kept on this PC has not been applied on the host. Hosts that support **History** show a limited view of earlier numeric and toggle settings. Recheck any waiting changes after an outside edit. An INI file saved from a connected desktop or browser while the server runs is written again at the next start, and replaces anything the game changed in it while closing.

Search by what you want to change, such as **wood** or **hatching**. Select the information icon beside a setting for its effect, accepted input, default and reference where available. In **Raw files**, place the cursor on a setting and press **Ctrl+I**. The editor identifies settings by file, section and key.

**Game default** means the line isn’t in the file and the game decides, which can vary by server version. **Reset** removes the line. ARK can write its own value into the file when the server starts, so a line you reset may come back holding the game’s value. You can reset or change several settings while the server runs, and all of them wait for its next start. **Reset this page** needs a stopped server. Input limits describe what the editor accepts. Examples and recommended ranges are guidance. The built-in help works offline. Opening a reference uses your browser.

To kick idle players, open **Launch options → Gameplay** and turn on **Kick idle players**. The time comes from **Idle time before a kick** in Game settings, which does nothing while that switch is off. **Destroy abandoned structures** is in the same place. It removes the buildings of players who stay away too long, and **Auto Destroy Old Structures Multiplier** in Game settings does nothing without it.

To give other servers the same game settings, open **Game settings → Copy and import** and choose **Copy game settings to other servers...**, or use **Copy** in the server's menu. Tick the servers and confirm once. A running server can't be ticked, so stop it first. Each server keeps its own name, ports and passwords. What the source still has waiting for its next start isn't copied. A server that runs from the same install as a ticked one changes too, and the question names it. The Hub first keeps the settings files each server had in its settings backups, without passwords; if it can't, that server stays as it was. If one can't take the copy, the others still get it and the bell says why.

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

Open **Game settings → Settings → Dragontopia**, or search for **Dragontopia**. Leave the two shutdown multipliers at **Game default** for the normal schedule. Since ARK 104.5 that is a shutdown every 3 in-game days instead of 5. **0 does not mean normal:** a duration of 0 keeps the island charged and dangerous all the time, and a frequency of 0 keeps it shut down and safe all the time. Leave a limit at **Game default** to let ARK decide. Enter a whole number to override it, or choose **Reset** to return to the game default. **Reset this page** does that for every setting in the group. For the store, open **Launch options → Gameplay** and turn on **Disable the Hexagon Store**. Restart the server to apply changes.

## Manage an ArkAPI plugin

Plugins add features such as shops, permissions and chat tags to your server. The Hub manages them on the Windows host only. **Server plugins** has three tabs: **Plugins** for your list, **ArkAPI** for the add-on that loads them, and **History** for the changes made here.

**First, install ArkAPI.** Plugins need this free add-on. The card at the top of the page says whether it is installed. Stop the server and choose **Install ArkAPI**. The **ArkAPI** tab has updates, removal and [help for a server that won't start](#when-arkapi-cannot-start).

**Next, turn on Load plugins.** The switch is in the same card. It starts off, so **turn it on or your plugins won't load**. A `Version.dll` in the server's `Win64` folder is [the one exception](#start-once-without-plugins). The change counts from the next start. If plugins are turned on while this switch is off, the card says so.

**Then add your plugins.** Each plugin has one row with its name, version, a **Settings** button and an on/off switch. Plugins with a problem come first. The arrow on a row shows that it opens. Click the row for the plugin's own page. Maps that share an installation share its plugins and settings, and the page names the other servers before you change anything.

### Add or update plugins

1. Get the plugin ZIP from a publisher you trust. No online plugin package has been independently verified for this build, so you supply the ZIPs.
2. Back up the plugin's data, including any external database.
3. Choose **Add plugin** and pick a ZIP (or up to 16 ZIPs to update plugins you already have), or drop them on the list. A plugin that is off stays off.
4. Read what will change and confirm. The Hub asks for a tick before it uses a ZIP nobody has verified, or an older version. **Package details** shows the version, compatibility and SHA-256. To add several new plugins, add them one at a time, starting with any that the others need.

When the previous defaults are available, **Compare config.json with the new defaults** shows how they differ from your JSON settings, so you can accept the safe changes. Where both sides changed, your value stays. Passwords and other private values stay hidden until you show them.

A ZIP with an older version or an unfamiliar version format may not work with the current database. If the Hub finds a SQLite database during this check, it refuses the install. Ask the publisher which database versions the older program can read.

### Change settings

Choose **Settings** in the plugin's row, edit the values and choose **Save**. Press **Ctrl+F** to find a setting. Passwords and other secrets stay masked until you reveal them. Use the menu beside **Save** for raw text, entries and comparing with the defaults.

**Save for later** on the confirm screen keeps your changes without applying them while maps are running or share the installation. Open the plugin, choose **Open and apply**, then **Apply now** when you are ready. If the file has changed since you saved, the Hub warns you instead of overwriting it.

### Turn a plugin on or off

Use the switch in its row. The change counts from the next start with ArkAPI. If other plugins depend on it, the Hub shows which ones change with it. Some plugins are essential and can't be turned off or removed.

With every map stopped and only one server using the installation, a switch or a settings change applies straight away once the Hub tracks that plugin. Everything else asks you to confirm first.

### If maps are running

The confirm screen lists the running maps. Stop them yourself, or let the Hub do it. It checks the package, gives players five minutes' warning, asks each map to save and waits for every game and loader to exit. It never forces an exit. If a map takes too long, the change stops there. Cancelling can't undo an exit already requested or a change already made.

Leave **Start them again afterwards** on to bring those maps back one at a time, even if the change is refused after they stop. If the plugin files changed while the servers were stopping, they come back with the files as they are. If a change is half finished and needs recovery, the maps stay stopped until you choose **Finish the change**. If a start or a plugin load can't be confirmed, check Overview, Console and the ArkAPI log before you start the rest.

### Once the Hub tracks a plugin

Looking at a plugin changes nothing. The first time you confirm a change to it, the Hub also starts keeping track of its files. From then on, update that plugin here and not by copying files by hand.

If you replace a tracked plugin's DLL or `PluginInfo.json` by hand, the list marks the plugin and the Hub blocks the next start with ArkAPI. Changes to other files the Hub installed, such as a README, can block a switch, update or removal even when the list looks fine.

If you made the changes yourself, choose **Use these files** on the plugin's page or in its menu. Check the fingerprints and any deletions before confirming. The Hub stops tracking deleted files. A later update can replace files you accepted. If you didn't make the changes, put the original files back instead.

### Check that a plugin loaded

A row shows what ArkAPI 2.11 reported when this run started. A plugin that is on can still fail to load. The list checks again by itself once the server has started or stopped. A missing, unclear, very large or custom-path log can leave the result unknown, so check Console for later errors too. The last version known to work comes from a run where the game was ready and the plugin was seen loading.

### Undo, remove and restore

* The plugin's page can undo the last change or go back to the previous version. Before you go back on a plugin that has already run, read the publisher's data migration instructions.
* **Remove** takes the plugin off the server and keeps a backup. Choose **Show removed plugins** at the bottom of the list to find it.
* From there you can restore the plugin, copy its backup to a local folder outside the server installation, or delete the backup. The Hub verifies the copy, which includes settings and local data. Keep it safe, as it can contain passwords.
* To delete a backup, stop every map on the installation, select a verified copy and read the separate confirmation. You then lose the plugin's undo, its previous package and its saved defaults. The copy holds only the last removed folder. A record of the files from when the Hub first tracked the plugin can remain.

### Check for new versions

For ArkShop and Permissions, **Check for updates** compares your version with the public source on GitHub, or turn on **More → Check every hour** while Server plugins is open. GitHub can see your IP address and which projects you check. The source can be ahead of or behind the ZIP you can download, so look at the publisher's page first. On the plugin's page you can choose **Skip this version**, or use the menu on the plugin's page for **Lock version** and **Stop skipping a version**.

A plugin's page also has its changelog, the size of its folder and its history under **More details**. If a plugin change was interrupted, finish it first. The page shows how. The plugin store can move with its installation on the same drive. The Hub refuses a copying move that would leave the store behind.

### Local privacy and recovery

The Windows desktop protects queued INI originals and local INI history with the current Windows account. Each file keeps up to 20 revisions. History previews have a 24 MiB text budget. Passwords and private values can appear in raw text and earlier versions, so check your screen before sharing it.

The Hub keeps its record of each plugin, plugins that are off, backups and settings saved for later in `ShooterGame/Binaries/Win64/.hub-plugins`. Preserve this folder with the installation. Do not copy it to a different server or share it with a support report. Plugin files and older import or removal backups may contain credentials and databases.

## When ArkAPI cannot start

ArkAPI downloads files made for your exact game version. After a game update those files may not exist yet, and ArkAPI can get stuck while the server starts. On the Windows host, stop the server and open **Server plugins → ArkAPI**.

### Start once without plugins

Choose **Start once without plugins**, then **Start without plugins**. The next normal start loads them again. To leave plugins off for longer, turn off **Load plugins when this server starts**. Your plugins stay installed. Finish pending automatic game updates first.

**Without ArkAPI, no plugin runs.** That includes plugins for permissions, protections, the economy and cluster rules. Game mods and plugin files stay in place.

A `Version.dll` in the server's `Win64` folder can load ArkAPI by itself. While it is there, the Hub can't start the server without plugins, and plugins can load even with the switch off.

### Game updates ArkAPI doesn't support yet

An automatic game update waits while ArkAPI has no files for the new build, so plugins don't stop working overnight. This needs ArkAPI 2.11 or later, **Load plugins when this server starts**, and **Download updates to a cache, then copy them to each server** in **App settings → General → Advanced**, which is on by default. The server stays on its build, Start works as usual, and the Hub looks again every 15 minutes. If the download sites can't be reached, the update waits three hours at most, or a day after they last said that the build isn't there yet. An update you start yourself never waits.

### Check the downloads

With ArkAPI 2.11 or later, choose **Check now** under **Download check**. The Hub checks the installed game build, validates both files saved on this server and tries to verify one full download from the known public download sites in ArkAPI's configuration. **Details** shows each result. If no download exists, the files for a new game build may not be published yet. Check again after a game update, as the earlier result no longer applies.

While plugins are on for a server with ArkAPI 2.11 or later, the Hub also checks in the background, even when automatic recovery is off. Background checks usually read only the first bytes of each ZIP. Good results last five minutes. During an outage the Hub retries every minute and tells you when downloads return. Custom download addresses are skipped. These checks never install files, stop a server or start it without plugins.

### Let the Hub recover by itself

Turn on **If ArkAPI gets stuck, try once without plugins** for each server where that is safe. It is off by default. Leave it off if you rely on plugins for permissions, protections, the economy or cluster rules. Restoring a server backup keeps the choice you made on the server you restore to.

The Hub needs at least three failed ArkAPI 2.11 download rounds for the same game build, no usable copy on the server, and a fresh retry at least five minutes after the first failure it saw. It checks the current game and loader again before stopping that start. A slow map, a failed download site, an old log or a failed update check can't trigger it. Reconnected games, shared installations, custom log paths and pending one-time launch options need you to step in. The normal startup timeout runs separately and may restart the server with plugins first.

If the recovery start fails too, **Keep running** pauses. Check Console, fix the cause and start the server yourself. A successful start seen by the Hub allows it to try again another time. The Hub never switches a running game back to plugins when downloads return. Check your plugins after the next normal start.

### Automatic ArkAPI updates

**Update ArkAPI automatically** is separate and also needs automatic game updates. The Hub downloads and checks the release before it asks a running server to stop. If it can't get the release information or the package fails its checks, the server stays up.

### On a connected host

While this window is connected to a Windows host, **Server plugins** shows whether ArkAPI is installed on that host and which version. To add, update or remove ArkAPI or plugins, or to change **Load plugins when this server starts** and **Update ArkAPI automatically**, open Ark Server Hub on that host. This page never touches plugin folders on this PC.

The Hub only manages plugins on Windows hosts. On a Linux host you can still install, update or remove ArkAPI, but not manage plugins.

## Update the Hub

Look beside the bell at the top of the window. **App update available** opens the release for review. During the download, **Preparing update** reopens progress. When the button turns solid green, select **Ready to install** to choose whether to restart. In narrow windows the button shows only its icon. Hover over it for details.

New desktop installs check `Lisood/ark-server-hub` at startup and every hour. If a temporary network or service problem interrupts a scheduled check, the Hub tries once more after five minutes. You choose when to download and restart. The Hub never closes itself just because it found an update.

For a manual check, choose **Home** > **More** > **Tools** > **Check for app updates**, or **Check now** in **App settings** > **General** > **App updates**. With automatic checks off, **Check now** checks the official project once.

On Windows, select **Choose version** to see compatible official Hub packages from Beta 2 onward, including betas. Beta 1 lacks the startup check used for rollback. The list includes the installed version even if it is unpublished. Choosing a version leaves your automatic checks unchanged.

Resolve queued INI changes in **Game settings** before switching to an older Hub. Older versions cannot read the new compressed drafts and may discard them. For an unreadable draft, use the original machine and account to recover it before downgrading.

Finish any interrupted changes in **Server plugins**. The Hub checks local plugin stores and waiting INI changes again before it restarts. If a store is locked or unavailable, finish the operation or reconnect the drive before retrying. Keep the recovery files in place.

Before reverting, stop local servers and make a separate copy of the Hub settings and data. An older Hub can drop unfamiliar settings and may lack recent security fixes. Beta 5 and earlier also delete automatic backups that Beta 6 keeps beyond your limit, so copy those elsewhere first. Choose **Review downgrade**, check the version, then download it. The Hub verifies the signature and package before offering **Restart now**. This changes the Hub program files only. It does not restore settings, worlds, plugins or game versions. To return from Beta 2, enable **Include test releases** and check for updates once the newer beta is public, or use your saved matching program and data.

**Include test releases** includes GitHub prereleases and versions with a suffix such as `-beta.1`. Fresh beta installations enable it. Your choice stays in effect after an upgrade, including a move to stable. Clear it to receive only stable releases. The Hub skips drafts and versions you already have. On Windows it prefers the newest eligible official release with the program ZIP, checksums and signature. GitHub must make the project and its releases public. Signing into a browser does not grant the Hub access.

1. On Windows, choose **Review update** in the panel or **Prepare update** in the bell. Read **What's new** when notes are available, then choose **Download update**. You can cancel while downloading. The Hub checks the signature, archive, programs and version before offering a restart. Changing the project never changes the trusted keys.
2. Save your edits, allow active file jobs to finish, and close any CLI or MCP sessions using the program folder. Choose **Restart now**, or **Later** to restart from the bell in this session. Quitting normally discards the staged download. Running game servers stay up while the Hub reconnects. Monitoring, schedules and bot commands pause during the restart.
3. If a download stops, check your connection and retry. When GitHub limits requests, wait for the time shown. If verification fails, keep the current version and report the release. A missing signature or unsupported platform leaves the release page available for manual review. Keep the six original program files together in a writable folder. A failed swap or relaunch triggers rollback. Leave the update folder in place for recovery on next startup.

## Antivirus warnings

The Hub verifies signed update checksums. Windows executables do not carry an Authenticode signature, so Windows may still show an unknown publisher warning. Treat unexpected warnings seriously. [Verify the download](README.md#install-or-upgrade-on-windows) and report a suspected false positive to [Microsoft](https://www.microsoft.com/wdsi/filesubmission). Each ZIP includes a `MANIFEST.json` with the revision and program hashes. The source ZIP lets you build that revision yourself. Differences in compiler, revision stamp and Windows SDK can change the resulting bytes.

## Privacy and network connections

| Feature | What leaves the machine |
| --- | --- |
| Public address | About every ten minutes the Hub asks ipify and Amazon Check IP for your public IPv4 address. If they cannot confirm it, the Hub also tries icanhazip and wtfismyip. These services see your source IP. **App settings** > **General** > **Display** > **Hide my public address** masks the display and copied join addresses. New installations start with masking on. Lookups continue. |
| Game and mod services | Installation and updates contact Steam and download providers. Searches and update checks send queries or mod IDs to CurseForge and may use CFWidget. Epic lookups use server or player identifiers. Custom connection details are private. |
| Hub and graphics downloads | New desktop installations request public GitHub release metadata at startup and hourly. The project can be changed or cleared. Manual checks contact GitHub once per check. Updates download from GitHub and its asset hosts only on request. On machines that need software rendering, the Hub may download Mesa from GitHub. |
| Alerts, bots and assistants | Enabled integrations can send server events, names or messages to the configured service. A connected assistant can receive results from the servers you share. Review its access and data handling before enabling it. |

**Remote console uses unencrypted RCON.** The admin password and commands travel in clear text. Use loopback on the same PC, or a trusted VPN or encrypted tunnel between machines. Keep RCON and the web management port off the public internet. Players need only the game UDP ports shown on Overview.

## Security

CLI and MCP access is off by default and all servers start **Hidden**. When enabled, the hub accepts tool requests over a local Windows named pipe from the same Windows account. **Watch only** gives a tool read access. **Control** allows server changes. Risky actions such as force stop and wipe also require a separate switch and the server ID as confirmation. A tool can supply this itself without prompting you. The bell records risky requests and access refusals. Server consoles and the hub log show tool actions and refusals. They also show changes made over the web and in Discord, with the access key's name or the Discord user ID and whether each was accepted. **Recent activity** in **App settings** > **CLI and MCP** lists the latest. Commands, file contents and passwords are never written there, and repeated refusals are counted instead of listed.

Restoring an earlier settings copy keeps your current web settings, password, API keys and Discord bot permissions. Server tool permissions and managed administrator lists stay with the matching server. The Hub clears them if it cannot identify a unique match. Restoring a single server’s settings from a backup keeps the destination’s administrators.

If the Hub recovers from a missing or damaged settings file, web, Discord bot and tool access start disabled. Review the recovered server settings and administrator lists before you restart servers or reconnect clients.

### Web access on Windows

Choose **Watch only** or **Control** under **Access keys**. Check older keys before upgrading and revoke any you no longer trust.

| Access | What it allows |
| --- | --- |
| **Watch only** (new keys) | Read status, players and settings without passwords through `/api/v1`, also with `hubctl --host` and an AI assistant over the web. Writes and `/api/host` requests return `403 watch_only`. |
| **Control** (including legacy keys) | Start, stop, update or wipe servers. Change mods, settings and schedules, send chat and broadcasts, or connect another Hub. |
| Web password | Full dashboard control. |

**Do not share the web password or a Control key to delegate access to just one map.** These credentials give broad dashboard access even if you hide a server from tools. **Hidden** keeps a server from local CLI and MCP tools. It does not hide it from someone who signs in with the web password or a Control key. Give an AI assistant or script that connects over the web its own **Watch only** key. `hubctl --host` and its `mcp` command then read servers, players, bans, mods, settings, schedules, checks, statistics and a backup list with fewer details, and refuse every change. Logs and the host's own details need a **Control** key. Start `mcp` again after you change its key.

A connected Hub and `hubctl --host` use the host API at `/api/host/1`. The web password or a Control key can see every server there and run the everyday actions, such as start, stop, kick, console commands, mods and schedules, on a Hidden one too. These also depend on the access you give tools to that server, which you can only change on the server PC, under **App settings** > **CLI and MCP**. You can leave the local CLI disabled:

| Tool access | What it adds on `/api/host/1` |
| --- | --- |
| **Watch only** | Player list and history, statistics, checks, settings files, shared cluster settings, and listing or searching backups. |
| **Control** | Edit settings files, create, test or clean up backups, copy mods onto the server, and preview a restore, Undo or wipe. |
| **Control** with risky actions on | Restore, Undo and wipe, and removing a server together with its files. Restore, Undo and wipe also need **Control** on any other server whose files they affect. |

A server removed with its files leaves the list first, then its folder is deleted. The connected Hub's host page and `hubctl` say how that ended. If files are left, they name the folder to delete by hand on the server PC. A server installed straight onto a drive, such as `D:\`, can only be removed with its files kept. If the Hub closes while it deletes, what is left can be in a folder beside it with `.deleting-` in its name. Delete that one by hand.

The web page is off by default, needs a password and only listens on this PC unless you allow your network. On this PC alone it uses plain HTTP; once your network is allowed it only answers HTTPS, with a self-signed certificate made for this install (its SHA-256 fingerprint is shown in the web settings so you can check it the first time your browser warns). Don't expose it to the internet. Saved keys and tokens are encrypted for your Windows user. Windows DPAPI protects server passwords in the app's settings. The game reads plaintext passwords from `GameUserSettings.ini`, so protect that file and any copies of it.

The Discord bot accepts commands only from the Discord server you choose. A role allowed to replace settings files can change ordinary settings. Only a Discord administrator can change passwords, private links or the admin list that way. The same goes for adding a line the game may read differently, such as one with `{` or `}`. Lines already in the file can stay. An uploaded file takes the place of changes that were waiting for the next start. The reply names the ones it replaced, and the settings backup made just before the upload keeps them. The web page requires a long password for network access and locks out an address after repeated failed attempts.

### Connect another PC

Ark Server Hub on one PC can manage the servers of another. On the PC that runs the servers, open **App settings → Web page**, set a password of at least 12 characters, and turn on the web page and **Let other devices on my network connect**. Under **Access keys**, make a key with **Control** access and copy it. Then open **App settings → CLI and MCP** and set each server to **Control** under **Servers tools can use**. Back on **Web page**, **Connect another Hub** shows the address and the connection fingerprint. On the other PC, choose the **Hosts** button in the title bar, enter the address and the access key, and choose **Add and connect**. It shows the fingerprint once, before it sends the key. Choose **It matches, connect** only if it is the same on both PCs.

New servers start **Hidden**. Until you change that, the other PC can start and stop them and change most settings, but it can't show their checks, backups, stats, online players or settings files. **Watch only** shows those without letting the other PC change them. You don't have to turn on **Let AI assistants and scripts connect** for this. If it is on, they get the same access to each server. To restore backups, wipe a world or choose **Keep the new world** from the other PC, also turn on the setting under **Risky actions**.

If the other PC can't reach the address, open **Windows Security → Firewall & network protection → Allow an app through firewall** on the PC that runs the servers. Choose **Change settings** and tick **Ark Server Hub** under **Private**. Then open **Settings → Network & internet**, choose **Wi-Fi** or **Ethernet**, and check **Network profile type**. The rule works only on a **Private network**. Choose that only if you trust the devices on it.

The connection fingerprint stays the same when the web page's certificate is renewed. It is not the certificate fingerprint a browser shows.

Some things can only be changed on the PC that runs the servers: install, backup and cluster folders, extra launch options, firewall rules, tool access, processor settings, ArkAPI and plugins. The other PC shows them greyed.

On a Linux host, make the access key with this command:

```sh
sudo -u arkhub ark-server-hubctl key create --sets read,operate,configure,files,credentials,host,backuplist,backupdownload,backupverify,backuprestore,backupprune,backupwipe --days 365 --label second-pc
```

Leave out any permission the other PC shouldn't have.

### Linux backup permissions

When creating a Linux access key with `ark-server-hubctl key create`, use `--sets backuplist,backupverify` for an operator who needs to list and test backups. These permissions do not allow a restore, cleanup or wipe. A connected desktop may also need `read` to discover servers and show the dashboard.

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
