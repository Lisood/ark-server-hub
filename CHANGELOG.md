# Release notes

## v0.1.0-beta.3

GitHub lists this build as Latest. The Hub still treats it as a beta. To update, open **App settings → General → App updates**, enable **Include test releases** and select **Check now**.

On Windows, open **App updates → Choose version** to review a signed Hub release or return to Beta 2. Back up settings and data and stop local servers before reverting.

On the Windows host, open **Backups → Remote copies** to send backups to a network folder, Amazon S3 or compatible storage. Keep the recovery passphrase somewhere you can reach if the host fails.

In **Game settings → Raw files**, use **Tools → Next start** to check what the Hub will write when the map starts. Press **Ctrl+I** on an INI key for its default and accepted values where available.

Before a restart, [compare cluster settings and mods](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.3/GUIDE.md#check-a-cluster-before-a-restart) and review the last successful launch alongside performance events. A disappearing active mod list triggers a warning by default. You can enable a hold per server.

[Search across maps and investigate a missing survivor](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.3/GUIDE.md#investigate-a-missing-survivor) using the account ID, transfer clues and backup evidence. Test an archive before choosing a manual restore.

[Check the event calendar, estimate breeding times and export a community guide](https://github.com/Lisood/ark-server-hub/blob/v0.1.0-beta.3/GUIDE.md#plan-events-and-share-server-rules). Update both host and desktop to use the new remote controls.

## v0.1.0-beta.2

The Windows build can browse CurseForge, download mods and check for updates without a personal API key. Leave **App settings → Mod search → CurseForge access** blank to use the built-in connection.

If you manage servers remotely, update both the desktop and the host. The restart control now checks whether the **host** can look for mod updates.
