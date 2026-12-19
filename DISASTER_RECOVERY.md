# Recovering Server Hub from an offsite backup

**Keep your recovery password somewhere you can reach after losing this machine.** Keep a separate way to sign in to your storage provider. Test a download and decryption before relying on a new destination.

## Choose the right copy

- A **world backup** is one server's existing ZIP. After decrypting it, put it in that server's backup folder with its original filename. Refresh Backups, check the server and map, then use the normal restore controls.
- A **settings history copy** is one dated JSON file containing Hub preferences and server profiles. Give it its original `config-YYYYMMDD-HHMMSS.json` name, including any numeric suffix, in the Hub's `settings-history` folder. Preserve any existing copy. Select the recovered entry under **App settings → Tools → Earlier settings**.
- A **Hub disaster backup** is a ZIP containing the Hub's saved state and local secrets. Use the recovery steps below. Keep separate world backups and copies of any external files needed to rebuild your game servers.

## Browse and prepare a restore

On the local Windows desktop open **Backups → Remote copies → Browse remote backups → List backups**. A replacement installation can use the same provider and prefix without the original upload history. Check the [optional read permissions](REMOTE_BACKUP_UX.md#optional-remote-browsing). Choose a copy from a trusted installation and enter its original recovery password if encrypted.

Filter by backup type to find the newest copies across all pages. For an emergency during quiet hours, select **Allow this download during quiet hours at the configured speed limit**. Uploads stay paused. If an upload is already open, pause it and return it to the queue first. That upload will restart from the beginning when resumed.

- **Download and verify** saves a new private, readable ZIP or JSON. Keep it outside Hub's live folders. Full Hub snapshots use this route, followed by the offline disaster procedure below.
  A full snapshot must contain readable current settings. If a previous restore saved a damaged file in settings history, verification preserves that copy and reports how many earlier copies it could not read. Choose a readable copy if you need to roll back.
- **Add to world backups** checks the selected server identity, map, paths and ZIP integrity. **Review world backups** returns to the existing restore controls. A mismatched profile on a replacement machine may need its original settings recovered first.
- **Add to Earlier settings** requires a Hub-encrypted settings copy. **Open Earlier settings** lets you review the restore separately. Only import trusted history because the Hub may use it automatically if both current settings files become unreadable.

None of these buttons replaces an existing backup or immediately applies a restore. For sensitive data, keep an offline copy and rehearse the restore on a separate machine.

## Download and decrypt with a separate storage client

The steps below apply to encrypted `.ashb` objects. If you chose destination-managed protection for a world ZIP or settings-history JSON, download that file using your provider and follow the matching instructions above. Even an older settings copy can contain plaintext credentials. Always handle it as private.

1. Download the chosen encrypted object from your storage provider to a private local folder with enough room for both the encrypted and decrypted files.
2. In **Backups → Remote copies → Recover a file**, choose the encrypted file. This control is also available from **App settings → Tools → Earlier settings → Remote copies**.
3. Use **Save decrypted file as…** to choose a new file in a private folder. Enter the **Original recovery password** and select **Decrypt file**. Stop if authentication or decryption fails.
4. For a disaster ZIP, inspect `recovery.json`. Use a compatible Hub version on the same platform. Extract into a new private staging folder. Keep the decrypted ZIP and its contents away from shared folders and cloud sync.

## Restore a disaster backup

**Windows protected values may only open under the original Windows account and system.** The recovery password unlocks the archive. It cannot replace Windows DPAPI keys. Keep an independent record of credentials and be prepared to re-enter them after an OS reinstall. Linux backups include the Hub's local sealing key when present. Anyone holding the archive and recovery password may be able to use saved secrets.

1. Stop Hub and any service using the same data folders. Prevent automatic startup and disconnect the recovery machine from the network while validating an older configuration. Preserve the current folders separately, including all database sidecars, before changing anything.
2. Restore the **contents** of each ZIP section to its corresponding **empty** folder. Keep subfolders intact. With an explicit `--data-root` or `ARK_HUB_DATA_ROOT`, both sections go into that root. Otherwise use the following defaults.

| ZIP section | Windows | Linux desktop |
| --- | --- | --- |
| `settings/` | `%APPDATA%\ArkServerHub` | `$XDG_CONFIG_HOME/ark-server-hub` or `~/.config/ark-server-hub` |
| `data/` | `%LOCALAPPDATA%\ArkServerHub` | `$XDG_STATE_HOME/ark-server-hub` or `~/.local/state/ark-server-hub` |

3. Give access only to the account running Hub and required system administrators. On Linux restore ownership to the Hub account, with private directories at mode `0700` and files at `0600`. Restore the matching `sealing.key` before first launch. Preserve the database and audit files as a set. Never combine an old WAL, SHM, journal or fallback database with a restored database.
4. Start Hub in isolation. Check server folders, pending actions, schedules, application access, certificate fingerprints, operator grants and stored credentials. An older backup can restore a revoked grant. Revoke stale access and replace exposed secrets before reconnecting. Verify history and at least one test world restore before returning to service.
5. If validation fails, stop Hub, put the preserved folders back together and investigate before retrying. Remove unneeded decrypted material from the staging location when finished.

## Scope and limits

The disaster ZIP contains `settings/config.json`, dated settings history, saved remote hosts and drafts, host identity and revision key, operators, web certificate, active and rotated host audit files, and the host-state database when present. The data section includes available notices, startup history, the startup review journal, status board, metrics database and Linux root identities and sealing key. Each live database is copied through SQLite and checked before upload. The files are captured in sequence, so avoid administrative changes while capturing. Unsaved edits can be absent.

Restore `data/startup-review.json` before the first launch. The empty-mod-list hold uses this journal to identify a previous successful start with active mods. If the journal is absent or you change the profile endpoint, installation folder or map, check the active mods manually before starting the world.

The archive excludes game installations, worlds, plugin binaries, arbitrary files, the remote backup configuration and transfer queue, and OS account keys. Reinstall software separately. Reconfigure the destination and schedules after recovery. Retain the relevant keys and access to your storage outside the Hub.

Capture rejects links and fails if a database exceeds 128 MiB, an ordinary file reaches 150 MiB, or there are more than 128 dated settings copies or 16 rotated audit files. Allow space for the uncompressed contents plus at least 64 MiB of free space on the temporary drive. No migration or automatic replacement of live state takes place.
