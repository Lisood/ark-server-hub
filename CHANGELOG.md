# Release notes

## v0.1.0-beta.7

Windows x64 · Test release

This update makes restores safer and saves you some repeated work. A restore from a damaged backup keeps your last undo, the web page tells you why a server is down, and you can copy game settings to several servers at once.

### Before you update

- Back up your worlds, Hub settings and plugin data.
- If you connect to your servers from another PC, update the Hub on both PCs.
- If you set the PvP decay options in **Game settings**, set them again. Earlier versions wrote them under names ARK doesn't read, so they did nothing.

### New

- **Copy game settings to other servers...** gives several servers the same game settings in one go. Each keeps its own name, ports and passwords, and the Hub keeps its old settings first.
- When you add a server, the Hub asks who can join. **Every platform** is chosen for you.
- The web page says why a server is down, how long ago it happened and what to do next.
- A **Watch only** key now works with `hubctl --host` and with an AI assistant that connects over the web. It can read but never change anything.
- **Destroy abandoned structures** is a new switch in **Launch options**. ARK ignores **Auto Destroy Old Structures Multiplier** without it.
- The Hub tells you once when alerts are on but have no working link.

### Changed

- `hubctl` and other tools can no longer restore a player who is online, because that crashes the server. The Hub's own window already refused.
- A restore checks the backup and the free space before it changes any file.
- Timed backups now use the save ARK has just made by itself where they can, so there are fewer save hitches. This works when the backup interval is a multiple of ARK's autosave, such as 15 or 30 minutes.

### Fixed

- A restore from a damaged backup no longer wipes the undo of the restore before it.
- When **Update all** stops because the first server didn't come up, the other servers now stay on the old version after you close the Hub too. Choose **Update** on a server to install it anyway.
- **Find a player** no longer says there is no backup when it couldn't open the backup folder.
- Old backups are no longer deleted when only part of the backup folder could be read.
- After you upload a settings file on Discord, the reply names the waiting changes it replaced. The settings backup made just before keeps them.
- The Hub waits until ARK has finished both parts of a save before it says the world is saved.
- An update no longer fails when Windows holds on to the program for a moment after the Hub closes. The Hub now waits up to ten seconds.

### Known limits

- Connecting a second PC has only been tested with two Hubs on one PC.
- Restoring a player was tested with real player files on a real server, but nobody joined to check the character in the game. Keep your own copy of any world you care about.
- With the launch option `-usestore`, ARK keeps characters inside the world file, so restoring one player may change nothing in the game. Restoring the world does bring them back, along with everything else as it was then.
- If the first file of a restore is locked by another program, the restore fails and the undo before it is lost.
- Searching backups by name only finds players the Hub has seen join. Use the ID for anyone else.
- You can't manage plugins or ArkAPI from a connected PC.
- Online plugin downloads are still off, so you supply the ZIPs yourself.

[How to update](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.7/GUIDE.md#update-the-hub) · [Every change since Beta 6](https://github.com/Lisood/ark-server-hub/compare/v0.1.0-beta.6...v0.1.0-beta.7)

## v0.1.0-beta.6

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

## v0.1.0-beta.5

Windows x64 · Test release

Beta 5 simplifies Server plugins into one list and makes routine plugin changes faster and safer. It also refreshes the ArkAPI tab and connected-host ArkAPI page.

### Before you update

- Back up your worlds, Hub settings and plugin data, including any external databases. In **App settings → General → App updates**, keep **Include test releases** on to see beta updates.
- Beta 4 plugin data, undo copies and saved settings carry over. Going back with **Choose version** keeps your current plugins and files, though Beta 4 may refuse a plugin folder or ZIP that holds a `.dll.ArkApi` copy. Stop local servers and finish any interrupted plugin change first.

### Simpler Server plugins page

- **Server plugins** now uses three tabs (**Plugins**, **ArkAPI** and **History**), with one plugin list that puts problems first and keeps removed plugins under **Show removed plugins**. Search (**Ctrl+F**) and filters appear once an install has seven or more plugins.
- A card at the top of **Plugins** shows whether ArkAPI is installed and holds the **Load plugins** switch, which starts off on new servers.
- Clicking a plugin opens one page for settings, updates, version locks, undo and removed-plugin backups, with folder size, changelog and history under **More details**.
- Hand-installed plugins no longer need a separate adopt step. The Hub starts tracking a plugin's files on your first confirmed change, and simple on/off or settings changes on a single stopped server apply straight away.
- Plugin settings open directly to the editable list while masking passwords, keys and logins one by one, and hide values whenever the window loses focus. Use the menu beside **Save** in the editor for raw text, adding or removing entries, comparing with defaults or hiding values.

### ArkAPI and reliability improvements

- **Server plugins → ArkAPI** puts install, update, **Start once without plugins** and **Download check** in a clearer layout, and connected desktops show the matching view for the remote host without touching local folders.
- Installing or updating ArkAPI updates the recorded version on every server sharing that folder, and old checks no longer show **Up to date** or **Update available** while **Load plugins** is off.
- After a plugin change on running maps, the Hub brings the maps back if **Start them again afterwards** is on, even if the change is refused, unless a change is half finished. A change the Hub can already tell will be refused no longer stops a server first, and your unsaved settings edits stay open if a save is refused.
- **Use these files**, called **Review local files** in Beta 4, now also accepts extra files that came with a plugin and that you edited or deleted, and names each one before you confirm. In Beta 4, a changed README could stop you from updating, switching or removing the plugin.
- Plugin ZIPs that hold an extra `.dll.ArkApi` copy now install, and turning off or removing the last active plugin on running maps restarts cleanly.
- INI edits saved from a connected desktop or browser while the server runs now survive its shutdown. In Beta 4, the game could write its old settings back and the edit was lost. Your saved file replaces anything the game changed in it while closing.

### Known limits

- Local plugin management works on Windows hosts only. Connected desktops manage ArkAPI on the host and do not manage plugins remotely.
- Online plugin package downloads remain disabled in this build, so you supply your own trusted ZIPs. **Check for updates** compares ArkShop and Permissions versions on GitHub and never downloads files.
- Add new plugins one ZIP at a time, starting with any plugin others need. You can select up to 16 ZIPs at once to update plugins you already have.

[Manage an ArkAPI plugin](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.5/GUIDE.md#manage-an-arkapi-plugin) · [When ArkAPI cannot start](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.5/GUIDE.md#when-arkapi-cannot-start) · [Update the Hub](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.5/GUIDE.md#update-the-hub) · [Full comparison](https://github.com/Lisood/ark-server-hub/compare/v0.1.0-beta.4...v0.1.0-beta.5)

## v0.1.0-beta.4

Windows x64 · Test release

Beta 4 lets you verify a backup and recover one survivor from a connected desktop or browser. It also helps you resolve conflicting INI edits and plan maintenance across maps that share an installation.

### Before you update

- Back up your Hub settings, saves and external cluster folders. In App settings → General → App updates, enable Include test releases and select Check now. Update both host and desktop to use the new remote controls.
- Finish queued edits before going back to an older Hub. Beta 4 can compress large protected drafts that older versions cannot read. Stop local servers and finish plugin changes before using Choose version.
- If launch reports a non-UTF-8 INI, review the file in Game settings → Raw files on the host. Convert only if the Windows-1252 preview is correct. The Hub keeps a private copy of the original. Resolve uncertain characters before starting.

### Recover a survivor and check backups

- In Players → Find survivor, search by EOS ID. Check the map, account, archive and exact profile before approving recovery. Stop the affected maps. Undo requires unchanged evidence, so decide before playing or saving the character. Check tribe membership in game. Older hosts may show unknown cluster membership.
- Test an eligible ZIP on the host without extracting it into live saves. Follow progress, cancel the test or check a failed result. The connected desktop tracks the restore job. If the connection drops, check the original job before retrying.
- Remote copies shows the last confirmed upload and skipped automatic copies per server. Re-save an existing folder destination while the correct drive or share is connected to enable folder identity checks. Keep a separate copy until you have tested recovery on your storage.
- Restricted operators see only permitted profiles. Shared saves and risky actions need the appropriate control permissions. Linux hosts built from source can grant listing, verification, download, restore, pruning and wipe separately. Treat downloaded ZIPs as private. This release includes Windows binaries and source code.

### Review settings and launch changes

- In Raw files, compare the original, your draft and the current file. Resolve conflicts individually. Page through search results, jump between changes and edit parts of very long lines. Large edits may require a checkpoint. Connected history shows supported settings only.
- Choose individual preset changes. Inspect the source and tested build of a setting where known. A saved value alone cannot confirm its effect in game.
- Compare disk settings, queued edits and mod order. Keep a cluster standard private or explicitly share selected values and accepted differences with other authorised operators on the host.
- Review changed mods on a manual start and choose Back up first or Continue once. Warnings are the default. The optional hold still blocks automatic starts if all active mods disappear. Server stats separates game readiness, RCON and plugin load evidence and keeps startup events on the history chart.

### Maintain Windows plugins and plan events

- On the Windows host, Server plugins distinguishes installed, enabled and observed loads. Review package changes and data size. Maintenance can save and stop shared maps gracefully, then restart the approved maps in sequence. After an exit request, cancelling can leave maps stopped.
- Export and verify a removed plugin’s recovery copy before deleting retained data. Back up publisher databases separately before changing versions. Supply trusted plugin ZIPs yourself. Direct downloads remain disabled pending package and migration checks.
- Calendar flags overlapping work on shared installations. Review the public fields before exporting a guide as Markdown, Discord messages or HTML. Breeding results are estimates and flag uncertain imprint boundaries.

[Recovery guide](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.4/GUIDE.md#investigate-a-missing-survivor) · [INI editing](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.4/GUIDE.md#edit-an-ini-file) · [Plugin maintenance](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.4/GUIDE.md#manage-an-arkapi-plugin) · [Full comparison](https://github.com/Lisood/ark-server-hub/compare/v0.1.0-beta.3...v0.1.0-beta.4)

## v0.1.0-beta.3

19 December 2026 · Windows x64

Beta 3 adds a Windows ArkAPI plugin manager, 60 game settings and new ways to check a restart, investigate a missing survivor and test a backup.

### Before you update

- In App settings → General → App updates, enable Include test releases and select Check now. The Hub treats Beta 3 as a beta even when GitHub marks it Latest.
- Update both the host and the connected desktop for the new remote controls. Browser actions depend on host support and permissions. This release includes a Windows download and source code. There is no Linux binary in this release.
- App updates → Choose version lists compatible signed Windows releases from the official project, starting with Beta 2. Switching versions replaces the program files. Back up settings and data and stop local servers before reverting.

### Game settings and ArkAPI plugins

- Server plugins on the Windows host can adopt existing plugins, install publisher ZIPs, check dependencies and stage settings for maintenance. Stop all maps sharing the installation before applying changes.
- In Server plugins → Updates, review up to 16 local ZIPs together. Disabled plugins stay off. Compare supported JSON defaults and keep local changes. Optional GitHub checks for ArkShop and Permissions compare source versions. You still supply the ZIPs.
- In Game settings → Raw files, use Outline to jump to a section, Ctrl+H to replace text and Ctrl+I to inspect a key. Review Problems and Changes before saving. On the local desktop, Tools → Next start previews profile overrides and Tools → History keeps up to 20 revisions per file. Saves made while the map runs wait for shutdown. Review conflicts if the game changes the file.
- Game settings adds eight Dragontopia controls for shutdowns, islands, outposts, nests and sky platform generators. Other groups cover Lost Colony, Extinction, Bob’s Tall Tales, Genesis & Club ARK, Tides of Fortune, Valguero, Astraeos and shared rules. In Launch options → Gameplay, you can now disable the Hexagon Store.

### Cluster checks and monitoring

- Open Compare servers and check mods in Game settings or Mods to see differences in next-start settings, mod order and available installed file IDs. Review changes before applying. Saved standards and accepted differences stay on the reviewing computer.
- In Server stats → Since last successful start, check what changed in the game build, mods, managed plugin versions and selected rates since the last game-ready run. The game can become ready at a different time from RCON.
- If all previously active mods disappear, the Hub warns you by default. Scheduled starts can still proceed. To block them for a server, open Mods and enable “Hold starts and restarts if all active mods disappear”. If removal is intentional, stop the server and review “Start once without active mods” under Since last successful start. It covers one attempt. Starting without required mods can permanently remove creatures, items and structures.
- In Server stats → Performance history, line up player, CPU and memory changes with starts, saves, backups, updates and unexpected exits. Show the highest sampled player count and open the event list for timestamps.

### Backups and missing survivors

- Backups → Remote copies on the Windows host can send worlds, settings history and encrypted disaster snapshots to a network folder, Amazon S3 or compatible storage. Set transfer limits and quiet hours. Use Browse remote backups to find and download earlier copies. Keep the recovery passphrase separately.
- Backup testing checks archive contents, ownership and integrity before a restore. Connected desktops use Backups → Test a download on a local copy. The browser can test supported unencrypted archives on the host. Only a game launch can confirm that ASA loads a world.
- Players → All servers searches names and EOS IDs across accessible maps. Filter by cluster, map, status or last sighting. Incomplete rosters leave online status uncertain.
- Players → Find survivor uses transfer details, live profiles and backups to build a timeline. It separates verified candidates from uncertain leads. Investigation is read-only and restoration remains manual.

### Events, breeding and community information

- Restarts & Events → Calendar shows seven days of restarts, wipes and events in host time. Check conflicts and conditional entries before announcing downtime.
- Game settings → Breeding calculator estimates hatching or gestation, growth and imprint opportunities for eight creatures. Try rates before reviewing edits. Confirm actual timing in game.
- Restarts & Events → Export guide previews public map names, selected rates, rules and joining instructions. Review before copying Discord messages or saving Markdown or HTML. Browser users can download Markdown or HTML. Nothing posts automatically.

### Browser dashboard

Open Server tools for Startup and mods, Compare, Find player, Test backup, Calendar and guide, or Breeding. Compare lets you review individual setting changes and merge or replace configured mod lists. Managing ArkAPI plugin ZIPs and configuring remote uploads require the local Windows desktop.

### Recovery fixes

- Disaster backups now retain the startup history used by the empty-mod hold.
- A restored plugin installation can reconnect after verification under the original Windows account. Check conflicting copies and pending work first.

### Further reading

[Plugin setup](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.3/GUIDE.md#manage-an-arkapi-plugin) · [Cluster checks](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.3/GUIDE.md#check-a-cluster-before-a-restart) · [Recovery instructions](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.3/DISASTER_RECOVERY.md) · [All changes since Beta 2](https://github.com/Lisood/ark-server-hub/compare/v0.1.0-beta.2...v0.1.0-beta.3)

## v0.1.0-beta.2

The Windows build can browse CurseForge, download mods and check for updates without a personal API key. Leave **App settings → Mod search → CurseForge access** blank to use the built-in connection.

If you manage servers remotely, update both the desktop and the host. The restart control now checks whether the **host** can look for mod updates.
