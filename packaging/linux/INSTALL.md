# Testing the Ark Server Hub Linux installer

**Use a disposable test machine only.** The beta release contains the Windows and source ZIPs.
It has no Linux binaries or signed checksum list. Ubuntu 24.04 and 26.04 on x86-64 are qualification
targets. The examples below assume a trusted, locally prepared test build with these files.

- `ark-server-hub-<version>-linux-x86_64-headless.tar.gz`: the Hub service (`ark-server-hubd`) and its command line (`ark-server-hubctl`).
- `ark-server-hub-<version>-linux-x86_64-desktop.tar.gz`: the same two programs, byte for byte, plus the desktop window (`ark-server-hub`).
- `SHA256SUMS.txt`, which lists every file of the release with its SHA-256, and `SHA256SUMS.txt.minisig`, its signature.

Programs go to `/opt/ark-server-hub/<version>/`, and `/opt/ark-server-hub/current` points at the one in use.
The installer creates `/var/lib/ark-server-hub` for service state and `/srv/ark-server-hub` for games
if they are missing. The service can write to both. Keep a private copy of both folders, the sealing key
and any external backup and cluster folders before changing versions. Switching versions changes the
programs and system files. It does not restore earlier data.

## Release key

```
untrusted comment: minisign public key 2810A0F6C2F04127
RWQnQfDC9qAQKDqKOdGyj5iTNiqqn3iwBE5QD+a5nJ+11FOxzXGq/jiJ
```

Confirm the key independently before trusting a first install. The CLI also accepts the backup
key listed in the project README. Qualification builds use disposable keys and stay on test machines.

## First install

1. Put the test archive, `SHA256SUMS.txt` and `SHA256SUMS.txt.minisig` in one empty folder.
   Replace `<version>` with the build number in every command. For the desktop package, use
   `desktop` in place of `headless` in every archive and folder name. Choose a single role per version.
2. Check them. `minisign` is in Ubuntu's `minisign` package. The second command must print `OK` for your archive:

       minisign -V -m SHA256SUMS.txt -P RWQnQfDC9qAQKDqKOdGyj5iTNiqqn3iwBE5QD+a5nJ+11FOxzXGq/jiJ
       sha256sum --check --ignore-missing SHA256SUMS.txt

   The trusted comment that `minisign` prints must name the version you meant to install.
3. Unpack and install it. The installer lists any missing Ubuntu packages with the exact `apt install` line and
   changes nothing until they are installed:

       tar -xzf ark-server-hub-<version>-linux-x86_64-headless.tar.gz
       sudo ./ark-server-hub-<version>-linux-x86_64-headless/install.sh --admin "$USER"

   `--admin` adds an account to the `ark-server-hub` group, which may use the Hub's socket from the next login.
   The installer checks every unpacked file against `FILES.sha256` first and refuses a damaged folder.
4. Sign out and back in, then run `ark-server-hubctl doctor`, `ark-server-hubctl version` and
   `ark-server-hubctl status`. Check that the service reports the build you installed. Keep the output
   private and redact host details before sharing it.

## Upgrade

Use the same role as the installed build. Put the new test archive, `SHA256SUMS.txt` and
`SHA256SUMS.txt.minisig` in one folder as regular files. The installer rejects symbolic links.
Run the installed copy of the installer to check and install the download.

    sudo /opt/ark-server-hub/current/install.sh --upgrade ark-server-hub-<version>-linux-x86_64-headless.tar.gz --restart

The installer copies all three files into a private temporary folder under `/opt/ark-server-hub`.
It checks and unpacks the same copy, then removes the temporary folder on exit. Allow disk space
for the copied archive as well as the unpacked files and installed version.
Older installed versions may reopen the original download after verification. When upgrading
from one of those versions, first copy all three files into a private root-owned directory and
use the archive there so other accounts cannot change it during the upgrade.

The installed `ark-server-hubctl verify` checks the signature, the archive's SHA-256, that the signed list is for
the archive's own version and that the archive is for this machine's architecture. Check the intended
version yourself before installing. Nothing is unpacked from an archive that fails. You can run the same check alone.

    ark-server-hubctl verify ark-server-hub-<version>-linux-x86_64-headless.tar.gz

`--restart` stops the Hub's service, switches `current` and starts it again. Running games keep running. Without
`--restart` the installer refuses while another version runs. If the new version doesn't start, for example because
it refuses the settings it finds, the installer points `current` back at the version that ran before, starts that
one again and tells you. The new version stays in its folder for another try.

Schedule a normal restart of each running game after upgrading. Until then, the game keeps its old
service restrictions and helper. The Hub may be unable to identify a shared log or a changed console
port, and will block install removal when it cannot confirm that the files are unused.

From a version whose `install.sh` has no `--upgrade`, check the download as in
"First install" and run the new archive's `install.sh --restart`.

## Roll back

Every installed version stays in `/opt/ark-server-hub/<version>/`, and `/opt/ark-server-hub/previous` points at the
one used before the last switch. To go back, run that version's own installer:

    sudo /opt/ark-server-hub/previous/install.sh --restart

or `sudo /opt/ark-server-hub/<version>/install.sh --restart` for any other kept version. A version number is never
reused, so a different build of an installed version is refused.

## Recovery

- **The Hub doesn't start.** `journalctl --unit ark-server-hub.service --boot` says why, and
  `ark-server-hubctl doctor` checks packages, the account, units and folders. Exit status 67 means a folder or
  setting it can't use; the message names it.
- **A package was removed later.** `ark-server-hubctl doctor` names it with the `apt install` line. Install it and
  start the Hub with `sudo systemctl start ark-server-hub.service`.
- **A unit, the polkit rule or `current` was changed or removed by hand.** Run the installed version's installer
  again: `sudo /opt/ark-server-hub/<version>/install.sh --restart`. It checks the kept files against their
  `FILES.sha256` and puts the system files back.
- **The settings need restoring.** Stop the Hub, restore `/var/lib/ark-server-hub` from your backup with its owner
  `arkhub` and mode 0700, then start it. The sealing key's recovery copy is described by `ark-server-hubctl doctor`.

## What a game can reach

The game unit hides the Hub's state directory, control socket and system bus behind read-only temporary
mounts. It shares only the `games` subdirectory of Hub state for launch records, X authority and stop results.
Keep game files, libraries and cluster paths outside `/var/lib/ark-server-hub` and `/run/ark-server-hub`.
Restart each game during a maintenance window after upgrading to apply the mounts to existing processes.

The system management rule checks for the Hub service with `NoNewPrivileges=yes`. On older system buses
such as Ubuntu 24.04's, polkit can lack the unit name and uses the Hub process group instead. **Keep
the service account `arkhub` out of the administrator group `ark-server-hub`.** The Hub unit assigns that
group to its own processes. Only add human administrators to the group. If a host cannot report either
identity, the rule denies access. Check the installed rule, D-Bus and polkit before retrying a failed start.

The Hub and games still share a Unix user. Processes with that identity can affect each other. Use a
separate host or VM for workloads requiring isolation from plugins.

Each game runs as the `arkhub` account inside the pinned Steam Linux Runtime, with its own home
(`PRESSURE_VESSEL_SHARE_HOME=0`). The Hub adds the install, the profile's prefix and home, the cluster folder and
any folder that `Saved`, `Mods` or plugin data link to, and checks from inside the runtime that each is visible
before the game starts. The runtime also shares `/srv`, `/opt`, `/mnt`, `/media`, `/run/media`, `/tmp` and
`/var/tmp` by default, so a game, and any plugin it loads, can read and write what `arkhub` owns there: other
profiles' installs under `/srv/ark-server-hub`, the runner generations and, by default, the world backups, which
sit beside the world in `Saved/SavedArks/<map>` as on Windows. To keep backups out of a game's reach, choose a
backup folder outside those paths, such as one under `/var/backups`, owned by `arkhub` with mode 0700. Run only
plugins you trust.

## Uninstall

    sudo /opt/ark-server-hub/current/install.sh --uninstall

Stop every game first. The uninstaller refuses while a game unit runs. It removes the programs, units, polkit rule
and command links, and keeps `/var/lib/ark-server-hub`, `/srv/ark-server-hub`, the `arkhub` account and the
`ark-server-hub` group. On Ubuntu 24.04 the AppArmor profile `/etc/apparmor.d/bwrap-userns-restrict` stays too,
because other programs that use bubblewrap may rely on it. Review retained settings, keys, worlds, backups and
external storage separately before retiring the test host.
