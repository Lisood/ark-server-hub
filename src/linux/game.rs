//! Launch and stop a game in its systemd unit ("Game units" and "The stop helper").
use super::cgroup::{unit_name, GameCgroup};
use super::fs as publish;
use super::process::{LiveProcess, ProcessIdentity};
use super::runner::{Generation, GAME_ROOT};
use crate::config::Server;
use crate::logwatch::{self, Event};
use crate::process::Process;
use crate::rcon::Rcon;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const TICK: Duration = Duration::from_millis(200);
const GAME_START_LIMIT: Duration = Duration::from_secs(120);
/// Type=exec makes the unit active once `game-run` runs, well inside `hubctl`'s 10 s wait.
const HELPER_LIMIT: Duration = Duration::from_secs(8);
/// How long game-stop waits for an ambiguous game lookup to settle before it gives up.
const HANDOFF_WAIT: Duration = Duration::from_secs(10);
const SAVE_LIMIT: Duration = Duration::from_secs(14 * 60);
const SAVE_RETRY: Duration = Duration::from_secs(4 * 60);
const EXIT_LIMIT: Duration = Duration::from_secs(30);
const TERM_LIMIT: Duration = Duration::from_secs(15);
const ZONEINFO: &str = "/usr/share/zoneinfo";
const CA_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
const RUNNER_HOST_CA_BUNDLE: &str = "/run/host/etc/ssl/certs/ca-certificates.crt";
const CERT_HEADER: &str = "-----BEGIN CERTIFICATE-----";
const VISIBILITY_PROBE: &str = r#"
if ! /usr/bin/grep -Fxq -- "$2" "$1"; then
    printf 'The game runner cannot read a CA bundle at %s\n' "$1" >&2
    exit 1
fi
host_ca=$(/usr/bin/sha256sum -- "$3")
if [ "${host_ca%% *}" != "$4" ]; then
    printf 'The game runner cannot read the host CA bundle at %s\n' "$3" >&2
    exit 1
fi
shift 4
while [ "$#" -gt 0 ]; do
    if [ "$(/usr/bin/stat -Lc '%d:%i' -- "$1")" != "$2" ]; then
        printf 'The game runner cannot see the host path %s\n' "$1" >&2
        exit 1
    fi
    if [ "$3" = ro ] && [ -w "$1" ]; then
        printf 'The shared game runner is writable inside the container at %s\n' "$1" >&2
        exit 1
    fi
    shift 3
done
printf 'arkhub game paths verified\n'
"#;
const RESPAWN_DINOS: &str = "-ForceRespawnDinos";
const ONE_SHOTS: [&str; 3] = ["-ForceWipeTinkerExploit", "-ForceWipeTinkerExploitNoDinos", "-ForceClearItemTraits"];

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message.into())
}

fn unit(id: &str) -> io::Result<String> {
    unit_name(id).ok_or_else(|| invalid("The profile's endpoint must have 1–64 ASCII letters, digits, hyphens or underscores"))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Launch {
    version: u32,
    program: PathBuf,
    game: PathBuf,
    args: Vec<String>,
    #[serde(default)]
    line: String,
    #[serde(default)]
    recurring_one_shots: Vec<String>,
    #[serde(default)]
    one_shots_pending: bool,
    #[serde(default)]
    respawn_once: bool,
    /// Rebuilt at adoption from settings, not from the launch itself: never read back as the run's line.
    #[serde(default)]
    guessed: bool,
    #[serde(default)]
    backup_root: Option<PathBuf>,
    win64: PathBuf,
    install: PathBuf,
    prefix: PathBuf,
    home: PathBuf,
    generation: PathBuf,
    rcon: Option<SocketAddr>,
    ini: PathBuf,
    world: Option<PathBuf>,
    log: PathBuf,
    tz: String,
    cpu_mask: u64,
    cpu_extra: Vec<u32>,
}

fn split_arguments(line: &str) -> io::Result<Vec<String>> {
    let mut args = crate::launch::split_args(line).into_iter().peekable();
    // Windows' optional batch-file "start" has no place in the game's argv.
    if args.peek().is_some_and(|arg| arg.eq_ignore_ascii_case("start")) {
        args.next();
    }
    args.map(|arg| {
        let inner = arg.strip_prefix('"').and_then(|arg| arg.strip_suffix('"')).unwrap_or(&arg);
        validate_argument(inner)?;
        Ok(inner.to_owned())
    })
    .collect()
}

fn is_launch_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn is_allowed_platform(value: &str) -> bool {
    matches!(value, "PC" | "PS5" | "XSX" | "WINGDK" | "ALL")
}

fn validate_argument(arg: &str) -> io::Result<()> {
    if arg
        .split('?')
        .skip(1)
        .chain(arg.strip_prefix('-'))
        .any(|part| part.split('=').next().unwrap_or_default().to_ascii_lowercase().contains("password"))
    {
        return Err(invalid("Put passwords in GameUserSettings.ini before starting a Linux game"));
    }
    if arg.contains(['"', '\0', '\r', '\n']) {
        return Err(invalid(
            "A launch argument needs embedded quotes. Wine quotes the entire argument, so ARK cannot read -Name=\"a b\". Use a value without spaces or quotes",
        ));
    }
    if let Some((_, value)) = arg.split_once('=').filter(|(flag, _)| flag.eq_ignore_ascii_case("-ActiveEvent")) {
        if !is_launch_token(value) {
            return Err(invalid(
                "ActiveEvent may only contain ASCII letters, digits, hyphens and underscores",
            ));
        }
    }
    if let Some((_, value)) = arg.split_once('=').filter(|(flag, _)| flag.eq_ignore_ascii_case("-ServerPlatform")) {
        if value.is_empty() || !value.split('+').all(is_allowed_platform) {
            return Err(invalid("ServerPlatform must only list PC, PS5, XSX, WINGDK or ALL"));
        }
    }
    Ok(())
}

fn validate_server_launch_fields(server: &Server) -> io::Result<()> {
    if !server.active_event.is_empty() && !is_launch_token(&server.active_event) {
        return Err(invalid(
            "ActiveEvent may only contain ASCII letters, digits, hyphens and underscores",
        ));
    }
    for event in &server.events {
        if !event.is_mod && !event.code.is_empty() && !is_launch_token(&event.code) {
            return Err(invalid(
                "Event codes may only contain ASCII letters, digits, hyphens and underscores",
            ));
        }
    }
    for platform in &server.platforms {
        if !is_allowed_platform(platform) {
            return Err(invalid("ServerPlatform must only list PC, PS5, XSX, WINGDK or ALL"));
        }
    }
    Ok(())
}

fn absolute(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    if path.as_os_str().as_encoded_bytes().contains(&b':') {
        return Err(invalid("Linux game paths cannot contain a colon"));
    }
    Ok(path)
}

fn named_zone(name: &str, database: &Path) -> Option<String> {
    let name = name.strip_prefix(':').unwrap_or(name);
    if name.is_empty()
        || !Path::new(name)
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return None;
    }
    fs::read(database.join(name))
        .is_ok_and(|bytes| bytes.len() >= 44 && bytes.starts_with(b"TZif"))
        .then(|| name.to_owned())
}

fn matching_zone_file(database: &Path, bytes: &[u8]) -> Option<String> {
    let mut pending = vec![database.to_path_buf()];
    let mut matched: Option<String> = None;
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(directory) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() && fs::read(&path).is_ok_and(|data| data == bytes) {
                let relative = path.strip_prefix(database).ok()?;
                if let Some(name) = named_zone(relative.to_str()?, database) {
                    matched = Some(match matched {
                        Some(current) => current.min(name),
                        None => name,
                    });
                }
            }
        }
    }
    matched
}

fn game_zone(tz: Option<&str>, localtime: &Path, timezone: &Path, database: &Path) -> String {
    let through_file = |file: &Path| {
        let real = fs::canonicalize(file).ok()?;
        let database = fs::canonicalize(database).ok()?;
        if let Ok(relative) = real.strip_prefix(&database) {
            return named_zone(relative.to_str()?, &database);
        }
        let metadata = real.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > 1024 * 1024 {
            return None;
        }
        let bytes = fs::read(real).ok()?;
        if !bytes.starts_with(b"TZif") {
            return None;
        }
        // A copied tzfile has no embedded zone name. Prefer the host's configured name when it matches.
        let configured = fs::read_to_string(timezone)
            .ok()
            .and_then(|name| named_zone(name.trim(), &database));
        configured
            .filter(|name| fs::read(database.join(name)).is_ok_and(|data| data == bytes))
            .or_else(|| matching_zone_file(&database, &bytes))
    };
    let zone = match tz
        .filter(|name| !name.is_empty())
        .map(|name| name.strip_prefix(':').unwrap_or(name))
    {
        Some(name) if Path::new(name).is_absolute() => through_file(Path::new(name)),
        Some(name) => named_zone(name, database),
        None => through_file(localtime).or_else(|| named_zone(fs::read_to_string(timezone).ok()?.trim(), database)),
    };
    zone.unwrap_or_else(|| {
        eprintln!("Could not determine a game time zone from the host's tzdata; the game will use UTC");
        "UTC".into()
    })
}

fn host_zone() -> String {
    game_zone(
        std::env::var("TZ").as_deref().ok(),
        Path::new("/etc/localtime"),
        Path::new("/etc/timezone"),
        Path::new(ZONEINFO),
    )
}

impl Launch {
    fn new(server: &Server, line: &str, generation: Generation, use_cpu: bool) -> io::Result<Self> {
        validate_server_launch_fields(server)?;
        let mut args = split_arguments(line)?;
        let cluster_authorized = (!server.cluster_id.trim().is_empty() && !server.cluster_folder().trim().is_empty())
            || crate::launch::split_args(&server.extra_args).into_iter().any(|arg| {
                arg.trim_matches('"')
                    .split_once('=')
                    .is_some_and(|(flag, _)| flag.eq_ignore_ascii_case("-ClusterDirOverride"))
            });
        let mut cluster_overrides = 0usize;
        for arg in &mut args {
            if let Some((flag, value)) = arg
                .split_once('=')
                .filter(|(flag, _)| flag.eq_ignore_ascii_case("-ClusterDirOverride"))
            {
                cluster_overrides += 1;
                if cluster_overrides > 1 {
                    return Err(invalid("At most one -ClusterDirOverride argument is allowed"));
                }
                if !cluster_authorized {
                    return Err(invalid("Unexpected -ClusterDirOverride argument in launch line"));
                }
                if let Some(path) = wine_cluster_path(value) {
                    absolute(&path)?;
                    continue;
                }
                let path = absolute(Path::new(value))?;
                let value = path.to_str().ok_or_else(|| invalid("The cluster folder needs a UTF-8 path"))?;
                if value.contains('\\') || value.contains(char::is_whitespace) {
                    return Err(invalid(
                        "Use a Linux cluster path without spaces or literal backslashes so ARK can read it under Wine",
                    ));
                }
                *arg = format!("{flag}=Z:{}", value.replace('/', "\\"));
            }
        }
        let binds = crate::launch::effective_line(line, server);
        let rcon = binds
            .rcon_enabled
            .then(|| {
                let ip = binds
                    .rcon_host()
                    .parse()
                    .map_err(|_| invalid("The game's RCON address must be an IP address"))?;
                Ok::<_, io::Error>(SocketAddr::new(ip, binds.rcon_port))
            })
            .transpose()?;
        let prefixes = Path::new(GAME_ROOT).join("prefixes").join(&server.endpoint);
        let recurring = Server {
            wipe_tinker_exploit: false,
            wipe_tinker_exploit_no_dinos: false,
            clear_item_traits: false,
            ..server.clone()
        };
        let recurring_args = crate::launch::split_args(&crate::launch::arguments(&recurring));
        let respawn_once = args.iter().any(|arg| arg.eq_ignore_ascii_case(RESPAWN_DINOS))
            && !recurring_args
                .iter()
                .any(|arg| arg.trim_matches('"').eq_ignore_ascii_case(RESPAWN_DINOS));
        let recurring_one_shots = recurring_args
            .into_iter()
            .filter(|arg| ONE_SHOTS.iter().any(|flag| arg.trim_matches('"').eq_ignore_ascii_case(flag)))
            .map(|arg| arg.trim_matches('"').to_owned())
            .collect();
        Ok(Self {
            version: 1,
            program: absolute(&server.program())?,
            game: absolute(&server.server_exe())?,
            args,
            line: line.into(),
            recurring_one_shots,
            one_shots_pending: true,
            respawn_once,
            guessed: false,
            backup_root: if server.backup_dir.trim().is_empty() {
                None
            } else {
                Some(std::path::absolute(&server.backup_dir)?)
            },
            win64: absolute(&server.win64())?,
            install: absolute(Path::new(&server.folder))?,
            prefix: prefixes.join(generation.name()),
            home: prefixes.join("home"),
            generation: generation.dir,
            rcon,
            ini: absolute(&server.ini_dir().join("GameUserSettings.ini"))?,
            world: crate::launch::world_on_line(server, line).as_deref().map(absolute).transpose()?,
            log: absolute(&server.current_log())?,
            tz: host_zone(),
            cpu_mask: if use_cpu { server.cpu_mask } else { 0 },
            cpu_extra: if use_cpu { server.cpu_extra.clone() } else { Vec::new() },
        })
    }

    fn read(files: &GameFiles) -> io::Result<Self> {
        let mut record: Self = files.read_json("json")?;
        if record.version != 1 {
            return Err(invalid("Unsupported game launch record version"));
        }
        if ![
            &record.program,
            &record.game,
            &record.win64,
            &record.install,
            &record.prefix,
            &record.home,
            &record.generation,
            &record.ini,
            &record.log,
        ]
        .into_iter()
        .chain(record.world.iter())
        .chain(record.backup_root.iter())
        .all(|path| path.is_absolute())
        {
            return Err(invalid("The game launch record must use absolute paths"));
        }
        let mut cluster_overrides = 0usize;
        for arg in &record.args {
            validate_argument(arg)?;
            if arg
                .split_once('=')
                .is_some_and(|(flag, _)| flag.eq_ignore_ascii_case("-ClusterDirOverride"))
            {
                cluster_overrides += 1;
                if cluster_overrides > 1 {
                    return Err(invalid("At most one -ClusterDirOverride argument is allowed"));
                }
            }
        }
        if let Some(world) = &mut record.world {
            let saved = record.install.join("ShooterGame/Saved");
            if let Ok(relative) = world.strip_prefix(&saved) {
                if let Some(root) = relative.iter().next().and_then(OsStr::to_str).filter(|root| root.contains('\\')) {
                    *world = saved
                        .join(root.replace('\\', "/"))
                        .join(relative.iter().skip(1).collect::<PathBuf>());
                }
            }
        }
        Ok(record)
    }

    fn require_complete_install(&self) -> io::Result<()> {
        if crate::steam::needs_repair(&self.install) {
            return Err(io::Error::other(format!(
                "The install at {} needs repair before starting. Update the server or check its files",
                self.install.display()
            )));
        }
        Ok(())
    }

    fn remove_one_shots(&mut self) -> bool {
        let respawn_once = std::mem::take(&mut self.respawn_once);
        let keep = |arg: &str| {
            let arg = arg.trim_matches('"');
            if respawn_once && arg.eq_ignore_ascii_case(RESPAWN_DINOS) {
                return false;
            }
            !ONE_SHOTS.iter().any(|flag| arg.eq_ignore_ascii_case(flag))
                || self.recurring_one_shots.iter().any(|flag| arg.eq_ignore_ascii_case(flag))
        };
        let count = self.args.len();
        self.args.retain(|arg| keep(arg));
        if count == self.args.len() {
            return false;
        }
        self.line = crate::launch::split_args(&self.line)
            .into_iter()
            .filter(|arg| keep(arg))
            .collect::<Vec<_>>()
            .join(" ");
        true
    }

    /// Before the runner starts: a record whose one-time switches already ran (a direct restart, or an
    /// old record with no pending marker) launches without them.
    fn drop_spent_one_shots(&mut self, files: &GameFiles) -> io::Result<()> {
        let mut next = self.clone();
        if !self.one_shots_pending && next.remove_one_shots() {
            files.write_json("json", &next)?;
            *self = next;
        }
        Ok(())
    }

    /// Once the runner started with them: a later launch from this record runs without the one-time
    /// switches. Returns this run's own line when it differs from what the record keeps.
    fn keep_next_launch(&self, files: &GameFiles) -> io::Result<Option<String>> {
        if !self.one_shots_pending {
            return Ok(None);
        }
        let mut next = self.clone();
        let removed = next.remove_one_shots();
        next.one_shots_pending = false;
        files.write_json("json", &next)?;
        Ok((removed && !self.line.is_empty()).then(|| self.line.clone()))
    }

    fn runner_command(&self, executable: &Path, display: &str, auth: &Path) -> Command {
        let generation = Generation {
            dir: self.generation.clone(),
        };
        let mut command = Command::new(executable);
        command
            .current_dir(&self.win64)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("TZ", named_zone(&self.tz, Path::new(ZONEINFO)).unwrap_or_else(host_zone))
            .env("DISPLAY", display)
            .env("XAUTHORITY", auth)
            .env("XDG_DATA_HOME", generation.xdg_data_home())
            .env("WINEPREFIX", &self.prefix)
            .env("PROTONPATH", generation.proton())
            .env("GAMEID", "umu-2430930")
            .env("PROTON_VERB", "run")
            .env("PROTONFIXES_DISABLE", "1")
            .env("PROTON_USE_XALIA", "0")
            .env("UMU_RUNTIME_UPDATE", "0")
            .env("UMU_HTTP_RETRIES", "0")
            .env("UMU_HTTP_TIMEOUT", "2")
            .env("PRESSURE_VESSEL_BWRAP", "/usr/bin/bwrap")
            .env("PRESSURE_VESSEL_SHARE_HOME", "0")
            .env("PRESSURE_VESSEL_HOME", &self.home)
            .env("WINEDLLOVERRIDES", "steamclient64=")
            .env("STEAM_COMPAT_INSTALL_PATH", &self.install);
        command
    }

    fn runner(&self, display: &str, auth: &Path) -> Command {
        let umu = Generation {
            dir: self.generation.clone(),
        }
        .umu_run();
        let mut command = self.runner_command(&umu, display, auth);
        command.arg(&self.program).args(&self.args);
        command
    }

    fn mounts(&self) -> io::Result<Mounts> {
        let install = fs::canonicalize(&self.install)?;
        let backup_root = self
            .backup_root
            .as_ref()
            .map(|path| fs::canonicalize(path).unwrap_or_else(|_| path.clone()));
        let mut mounts = Mounts {
            backup_root,
            ..Mounts::default()
        };
        mounts.add_runner(&self.generation)?;
        for path in [&self.install, &self.prefix, &self.home] {
            mounts.add(path, None)?;
        }
        for path in [&self.win64, &self.program, &self.game] {
            mounts.add_inside(path, &install)?;
        }

        // Verify game-writable subdirectories stay inside the install without ever
        // auto-exporting arbitrary symlinks inside them into PRESSURE_VESSEL_FILESYSTEMS_RW.
        let shooter = self.install.join("ShooterGame");
        for path in [
            shooter.join("Saved"),
            shooter.join("Plugins"),
            self.win64.join("ArkApi"),
            self.win64.join("ShooterGame/Mods"),
            self.win64.join("ShooterGame/ModsUserData"),
        ] {
            match fs::symlink_metadata(&path) {
                Ok(_) => {
                    mounts.add_inside(&path, &install)?;
                }
                Err(error) if error.kind() == ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
        }
        for arg in &self.args {
            if let Some((_, value)) = arg
                .split_once('=')
                .filter(|(flag, _)| flag.eq_ignore_ascii_case("-ClusterDirOverride"))
            {
                let path = wine_cluster_path(value).ok_or_else(|| invalid("The cluster folder must use Wine's Z: drive"))?;
                let path = absolute(&path)?;
                let resolved = crate::paths::resolve(&path)?;
                // Check even a new cluster folder reached through a link inside the install.
                for target in [&path, &resolved] {
                    if !target.starts_with(&install) {
                        mounts.refuse_writable_export(target)?;
                    }
                }
                if path.starts_with(&install) && !resolved.starts_with(&install) {
                    return Err(invalid(format!("The cluster path {} escapes the install folder", path.display())));
                }
                DirBuilder::new().mode(0o700).recursive(true).create(&path).map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!("Cannot create the cluster folder {}: {error}", path.display()),
                    )
                })?;
                mounts.add(&path, Some(&install))?;
            }
        }
        Ok(mounts)
    }

    fn check_runner(&self, display: &str, auth: &Path) -> io::Result<Mounts> {
        let bundle = Path::new(CA_BUNDLE);
        let ca = ca_bundle_hash(bundle)?;
        let mounts = self.mounts()?;
        // The pinned umu uses this entry point for Proton. Run a native command in that runtime
        // first, with the same home and explicit exports, without starting Wine or downloading a tool.
        let generation = Generation::pinned(Path::new(GAME_ROOT));
        if self.generation != generation.dir {
            return Err(invalid(
                "The launch record does not use the pinned game runner. Start it again from the Hub",
            ));
        }
        let runtime = self.generation.join("xdg/umu/steamrt4/umu");
        let mut probe = self.runner_command(Path::new("/usr/bin/timeout"), display, auth);
        mounts.export(&mut probe);
        probe
            .args(["--kill-after=5s", "45s"])
            .arg(runtime)
            .args(["--verb=run", "--"])
            .stderr(Stdio::inherit());
        mounts.probe_args(&mut probe, bundle, Path::new(RUNNER_HOST_CA_BUNDLE), &ca);
        generation.verify_launchers()?;
        let output = probe.output()?;
        if !output.status.success() || !output.stdout.ends_with(b"arkhub game paths verified\n") {
            return Err(io::Error::other(format!(
                "The game runner failed its path and CA bundle check ({})",
                output.status
            )));
        }
        Ok(mounts)
    }
}

fn wine_cluster_path(value: &str) -> Option<PathBuf> {
    let (drive, path) = value.split_once(':')?;
    if !drive.eq_ignore_ascii_case("z") {
        return None;
    }
    let path = PathBuf::from(path.replace('\\', "/"));
    path.is_absolute().then_some(path)
}

fn ca_bundle_hash(path: &Path) -> io::Result<String> {
    let pem = fs::read_to_string(path)
        .ok()
        .filter(|pem| pem.lines().any(|line| line == CERT_HEADER));
    let pem = pem.ok_or_else(|| {
        io::Error::other(format!(
            "Install or repair the host ca-certificates package; {} is missing or unreadable",
            path.display()
        ))
    })?;
    crate::hashing::sha256_of(&mut pem.as_bytes()).map(|(hash, _)| hash)
}

#[derive(Default)]
struct Mounts {
    rw: BTreeSet<PathBuf>,
    ro: BTreeSet<PathBuf>,
    check: BTreeMap<PathBuf, String>,
    backup_root: Option<PathBuf>,
}

impl Mounts {
    fn add_runner(&mut self, path: &Path) -> io::Result<()> {
        let meta = fs::metadata(path)?;
        for name in [absolute(path)?, absolute(&fs::canonicalize(path)?)?] {
            self.refuse_backup_export(&name)?;
            self.check.insert(name.clone(), format!("{}:{}", meta.dev(), meta.ino()));
            self.ro.insert(name);
        }
        Ok(())
    }

    fn refuse_writable_export(&self, path: &Path) -> io::Result<()> {
        if self.ro.iter().any(|runner| path.starts_with(runner) || runner.starts_with(path)) {
            return Err(invalid(format!(
                "The writable game mount {} would expose the shared game runner",
                path.display()
            )));
        }
        for reserved in [crate::state_dirs::SERVICE_STATE, crate::state_dirs::SERVICE_RUNTIME] {
            let reserved = Path::new(reserved);
            if path.starts_with(reserved) || reserved.starts_with(path) {
                return Err(invalid(format!(
                    "The writable game mount {} would expose the Hub's state or runtime directory",
                    path.display()
                )));
            }
        }
        self.refuse_backup_export(path)
    }

    fn refuse_backup_export(&self, path: &Path) -> io::Result<()> {
        if self
            .backup_root
            .as_ref()
            .is_some_and(|backup| path.starts_with(backup) || backup.starts_with(path))
        {
            return Err(invalid(format!(
                "The game mount {} would share the profile's backup folder",
                path.display()
            )));
        }
        Ok(())
    }

    fn add(&mut self, path: &Path, install: Option<&Path>) -> io::Result<PathBuf> {
        let path = absolute(path)?;
        let resolved = absolute(
            &fs::canonicalize(&path)
                .map_err(|error| io::Error::new(error.kind(), format!("Cannot resolve the game path {}: {error}", path.display())))?,
        )?;
        let meta = fs::metadata(&resolved)?;
        for name in [&path, &resolved] {
            if !install.is_some_and(|install| name.starts_with(install)) {
                self.refuse_writable_export(name)?;
                self.rw.insert(name.clone());
            }
            self.check.insert(name.clone(), format!("{}:{}", meta.dev(), meta.ino()));
        }
        Ok(resolved)
    }

    /// Verify a path beneath the install resolves inside `install` without exporting
    /// external symlink targets into `PRESSURE_VESSEL_FILESYSTEMS_RW`.
    fn add_inside(&mut self, path: &Path, install: &Path) -> io::Result<PathBuf> {
        let path = absolute(path)?;
        let resolved = absolute(
            &fs::canonicalize(&path)
                .map_err(|error| io::Error::new(error.kind(), format!("Cannot resolve the game path {}: {error}", path.display())))?,
        )?;
        if !resolved.starts_with(install) {
            return Err(invalid(format!("The game path {} escapes the install folder", path.display())));
        }
        let meta = fs::metadata(&resolved)?;
        for name in [&path, &resolved] {
            self.check.insert(name.clone(), format!("{}:{}", meta.dev(), meta.ino()));
        }
        Ok(resolved)
    }

    fn export(&self, command: &mut Command) {
        let paths = |set: &BTreeSet<PathBuf>| set.iter().map(|path| path.as_os_str()).collect::<Vec<_>>().join(OsStr::new(":"));
        command
            .env("PRESSURE_VESSEL_FILESYSTEMS_RO", paths(&self.ro))
            .env("PRESSURE_VESSEL_FILESYSTEMS_RW", paths(&self.rw));
    }

    fn probe_args(&self, probe: &mut Command, bundle: &Path, host_bundle: &Path, hash: &str) {
        probe
            .args(["/usr/bin/sh", "-c", VISIBILITY_PROBE, "arkhub-runner-probe"])
            .arg(bundle)
            .arg(CERT_HEADER)
            .arg(host_bundle)
            .arg(hash);
        for (path, identity) in &self.check {
            probe.arg(path).arg(identity).arg(if self.ro.contains(path) { "ro" } else { "rw" });
        }
    }
}

struct GameFiles<'a> {
    directory: File,
    path: PathBuf,
    id: &'a str,
}

impl<'a> GameFiles<'a> {
    fn state() -> io::Result<PathBuf> {
        #[cfg(not(test))]
        {
            crate::state_dirs::state_dir().map_err(io::Error::other)
        }
        // Tests keep to their own folder, never the state of a Hub installed on the machine.
        #[cfg(test)]
        {
            Ok(crate::config::data_dir())
        }
    }

    fn for_profile(id: &'a str, create: bool) -> io::Result<Self> {
        Self::open(&Self::state()?, id, create)
    }

    fn open(state: &Path, id: &'a str, create: bool) -> io::Result<Self> {
        unit(id)?;
        let parent = File::open(state)?;
        let directory = File::from(publish::child_dir(parent.as_fd(), OsStr::new("games"), create)?);
        if create {
            parent.sync_all()?;
        }
        Self::checked(state, id, directory)
    }

    // Only game-run and game-stop enter the unit's private mount namespace. Its one
    // deliberate mount crossing is the games bind. Keep NO_XDEV for every record
    // below it and for the Hub's own opens, including creation before unit start.
    fn in_unit(state: &Path, id: &'a str) -> io::Result<Self> {
        unit(id)?;
        let parent = File::open(state)?;
        let directory = File::from(publish::open_configured_root(parent.as_fd(), Path::new("games"))?);
        Self::checked(state, id, directory)
    }

    fn checked(state: &Path, id: &'a str, directory: File) -> io::Result<Self> {
        private_mode(&directory.metadata()?, 0o700)?;
        Ok(Self {
            directory,
            path: state.join("games"),
            id,
        })
    }

    fn name(&self, suffix: &str) -> String {
        format!("{}.{suffix}", self.id)
    }

    fn write(&self, suffix: &str, bytes: &[u8]) -> io::Result<()> {
        publish::publish_at(self.directory.as_fd(), OsStr::new(&self.name(suffix)), bytes, 0o600, true, |_| {
            Ok(())
        })
    }

    fn read(&self, suffix: &str) -> io::Result<Vec<u8>> {
        let mut file = publish::open_regular(self.directory.as_fd(), Path::new(&self.name(suffix)))?;
        private_mode(&file.metadata()?, 0o600)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn read_json<T: serde::de::DeserializeOwned>(&self, suffix: &str) -> io::Result<T> {
        Ok(serde_json::from_slice(&self.read(suffix)?)?)
    }

    fn write_json(&self, suffix: &str, value: &impl Serialize) -> io::Result<()> {
        self.write(suffix, &serde_json::to_vec(value)?)
    }

    fn note(&self, invocation: &str) -> io::Result<()> {
        self.write("stop", invocation.as_bytes())
    }

    fn noted(&self, invocation: &str) -> bool {
        self.read("stop").is_ok_and(|note| note_matches(&note, invocation))
    }
}

fn private_mode(meta: &Metadata, mode: u32) -> io::Result<()> {
    // SAFETY: geteuid has no preconditions.
    if meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o7777 == mode {
        return Ok(());
    }
    Err(io::Error::new(
        ErrorKind::PermissionDenied,
        format!("The game state needs owner-only mode {mode:o}"),
    ))
}

fn note_matches(note: &[u8], invocation: &str) -> bool {
    !invocation.is_empty() && note == invocation.as_bytes()
}

fn invocation() -> io::Result<String> {
    std::env::var("INVOCATION_ID")
        .ok()
        .filter(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| invalid("The game helper needs its systemd InvocationID"))
}

#[derive(Serialize, Deserialize)]
struct Invocation {
    id: String,
    process: Option<ProcessIdentity>,
    #[serde(default)]
    game_file: Option<(u64, u64)>,
    #[serde(default)]
    helper: Option<ProcessIdentity>,
    old_log: Option<LogMark>,
    #[serde(default)]
    active_line: Option<String>,
}

impl Invocation {
    fn for_process(files: &GameFiles, (pid, created): (u32, Option<u64>)) -> io::Result<Option<Self>> {
        let run: Self = match files.read_json("run") {
            Ok(run) => run,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut matched = false;
        for identity in [&run.process, &run.helper].into_iter().flatten() {
            if identity_matches(identity, (pid, created))? {
                matched = true;
                break;
            }
        }
        Ok(matched.then_some(run))
    }

    fn live_game(&self, group: &GameCgroup) -> io::Result<Option<Process>> {
        let Some(identity @ ProcessIdentity::LinuxV1 { pid, start_time, .. }) = &self.process else {
            return Ok(None);
        };
        if !group.members()?.pids.contains(pid) {
            return Ok(None);
        }
        let Some(_pidfd) = identity.open()? else { return Ok(None) };
        Ok(Process::open(*pid as u32).filter(|game| game.created() == Some(*start_time) && in_group(*pid, group) && game.alive()))
    }
}

fn identity_matches(identity: &ProcessIdentity, (pid, created): (u32, Option<u64>)) -> io::Result<bool> {
    let ProcessIdentity::LinuxV1 {
        pid: seen,
        start_time,
        boot_id,
    } = identity;
    Ok(u32::try_from(*seen).ok() == Some(pid)
        && Some(*start_time) == created
        && fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim() == boot_id)
}

/// Record a Hub-requested end before signalling the game or sending DoExit.
pub(crate) fn note_stop(id: &str, process: (u32, Option<u64>)) -> io::Result<()> {
    let files = match GameFiles::for_profile(id, false) {
        Ok(files) => files,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if let Some(run) = Invocation::for_process(&files, process)? {
        files.note(&run.id)?;
    }
    Ok(())
}

/// Takes back a stop request whose signal was refused, so a later crash of that run still counts as one.
pub(crate) fn withdraw_stop(id: &str, process: (u32, Option<u64>)) -> io::Result<()> {
    let files = GameFiles::for_profile(id, false)?;
    match Invocation::for_process(&files, process)? {
        Some(run) if files.noted(&run.id) => files.write("stop", b""),
        _ => Ok(()),
    }
}

#[derive(Serialize, Deserialize)]
enum StopResult {
    Saving(ProcessIdentity),
    Saved,
    NotSaved,
}

#[derive(Serialize, Deserialize)]
struct StopOutcome {
    invocation: String,
    game: ProcessIdentity,
    requested: bool,
    result: StopResult,
}

impl StopOutcome {
    fn write(&self, files: &GameFiles) {
        if let Err(error) = files.write_json("outcome", self) {
            eprintln!("Could not record the save outcome for {}: {error}", files.id);
        }
    }
}

#[derive(Default)]
pub(crate) struct StopState {
    pub asked: bool,
    pub waiting: bool,
    pub not_saved: bool,
}

fn read_stop_state(files: &GameFiles, process: &Process) -> StopState {
    let identity = (process.pid(), process.created());
    let noted = Invocation::for_process(files, identity).is_ok_and(|run| run.is_some_and(|run| files.noted(&run.id)));
    let outcome = files
        .read_json::<StopOutcome>("outcome")
        .ok()
        .filter(|outcome| !outcome.invocation.is_empty() && identity_matches(&outcome.game, identity).unwrap_or(false));
    let Some(outcome) = outcome else {
        return StopState {
            asked: noted,
            ..Default::default()
        };
    };
    let (waiting, not_saved) = match outcome.result {
        StopResult::Saving(helper) => {
            let alive = helper.open().is_ok_and(|process| process.is_some());
            (alive, !alive)
        }
        StopResult::Saved => (false, false),
        StopResult::NotSaved => (false, true),
    };
    StopState {
        asked: noted || outcome.requested,
        waiting,
        not_saved,
    }
}

pub(crate) fn stop_state(id: &str, process: &Process) -> StopState {
    let Ok(files) = GameFiles::for_profile(id, false) else {
        return StopState::default();
    };
    read_stop_state(&files, process)
}

pub(crate) fn report_stop_failure(id: &str, process: Option<&Process>, report: impl FnOnce()) {
    let Ok(files) = GameFiles::for_profile(id, false) else { return };
    let Ok(outcome) = files.read_json::<StopOutcome>("outcome") else {
        return;
    };
    if !matches!(outcome.result, StopResult::NotSaved)
        || outcome.invocation.is_empty()
        || process.is_some_and(|process| !identity_matches(&outcome.game, (process.pid(), process.created())).unwrap_or(false))
        || files
            .read("outcome-reported")
            .is_ok_and(|bytes| note_matches(&bytes, &outcome.invocation))
    {
        return;
    }
    report();
    if let Err(error) = files.write("outcome-reported", outcome.invocation.as_bytes()) {
        eprintln!("Could not mark the save failure for {id} as reported: {error}");
    }
}

fn get_game(group: &GameCgroup, program: &Path) -> io::Result<Option<Process>> {
    let members = group.members()?;
    let mut games = members.pids.into_iter().filter_map(|pid| {
        let process = Process::open(u32::try_from(pid).ok()?)?;
        (process.runs(program) && in_group(pid, group) && process.alive()).then_some(process)
    });
    let game = games.next();
    if games.next().is_some() || members.hidden != 0 {
        return Err(io::Error::other("The unit's game process could not be uniquely identified"));
    }
    Ok(game)
}

/// The daemon and game have distinct primary groups. When Linux denies the
/// daemon access to /proc/PID/exe and maps, use the game-run helper's verified
/// image identity, only for its own live game in the same, non-delegated unit.
pub(crate) fn recorded_image(id: &str, group: &GameCgroup, pid: libc::pid_t) -> Option<(u64, u64)> {
    let run: Invocation = GameFiles::for_profile(id, false).ok()?.read_json("run").ok()?;
    run.live_image(group, pid)
}

impl Invocation {
    fn live_image(&self, group: &GameCgroup, pid: libc::pid_t) -> Option<(u64, u64)> {
        let image = self.game_file?;
        let helper @ ProcessIdentity::LinuxV1 { pid: main, .. } = self.helper.as_ref()?;
        if pid == *main || !in_group(*main, group) || !in_group(pid, group) {
            return None;
        }
        let _helper = helper.open().ok()??;
        let game = self.live_game(group).ok()??;
        (game.pid() == u32::try_from(pid).ok()? && game.alive()).then_some(image)
    }
}

fn in_group(pid: libc::pid_t, group: &GameCgroup) -> bool {
    GameCgroup::of_process(pid).is_ok_and(|current| current == *group)
}

fn game_to_stop(group: &GameCgroup, program: Option<&Path>, run: Option<&Invocation>) -> io::Result<Option<Process>> {
    if let Some(run) = run {
        if let Some(game) = run.live_game(group)? {
            return Ok(Some(game));
        }
    }
    if let Some(program) = program {
        return get_game(group, program);
    }
    Ok(None)
}

fn unit_game(id: &str, program: &Path) -> io::Result<Option<Process>> {
    let Some(group) = GameCgroup::of_unit(id)? else {
        return Ok(None);
    };
    match get_game(&group, program) {
        Err(error) if error.kind() == ErrorKind::NotFound && !group.path().exists() => Ok(None),
        result => result,
    }
}

pub(crate) fn adopted_game(server: &Server) -> Option<Process> {
    unit_game(&server.endpoint, &server.server_exe()).ok().flatten()
}

/// The install a process in one of this Hub's game units runs, from that unit's launch record. None
/// for a process outside a game unit or when the record can't be read. The unit delegates nothing, so
/// a game can't move itself into another unit's cgroup.
pub(crate) fn unit_install_of(pid: libc::pid_t) -> Option<PathBuf> {
    let id = unit_instance(&super::process::cgroup_of(pid).ok()?)?;
    Launch::read(&GameFiles::for_profile(&id, false).ok()?)
        .ok()
        .map(|record| record.install)
}

pub(super) fn unit_instance(cgroup: &Path) -> Option<String> {
    let id = cgroup
        .file_name()?
        .to_str()?
        .strip_prefix("ark-hub-game@")?
        .strip_suffix(".service")?;
    unit_name(id).map(|_| id.to_owned())
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

impl Launch {
    /// Whether any configured path in this launch record overlaps the canonical `root`.
    /// Returns `None` if `self.install` cannot be canonicalized.
    fn touches_install(&self, root: &Path) -> Option<bool> {
        let install = fs::canonicalize(&self.install).ok()?;
        if paths_overlap(&install, root) {
            return Some(true);
        }
        for path in [
            &self.program,
            &self.game,
            &self.win64,
            &self.prefix,
            &self.home,
            &self.ini,
            &self.log,
        ]
        .into_iter()
        .chain(self.world.iter())
        {
            let resolved = fs::canonicalize(path)
                .or_else(|_| crate::paths::resolve(path))
                .unwrap_or_else(|_| path.clone());
            if paths_overlap(&resolved, root) {
                return Some(true);
            }
        }
        for arg in &self.args {
            if let Some((_, value)) = arg
                .split_once('=')
                .filter(|(flag, _)| flag.eq_ignore_ascii_case("-ClusterDirOverride"))
            {
                let Some(path) = wine_cluster_path(value) else {
                    return Some(true);
                };
                let resolved = fs::canonicalize(&path).or_else(|_| crate::paths::resolve(&path)).unwrap_or(path);
                if paths_overlap(&resolved, root) {
                    return Some(true);
                }
            }
        }
        Some(false)
    }
}

/// Canonical install path for a managed game unit, if its launch record can be read and resolved.
pub(super) fn unit_install_canonical(id: &str) -> Option<PathBuf> {
    let files = GameFiles::for_profile(id, false).ok()?;
    let record = Launch::read(&files).ok()?;
    fs::canonicalize(&record.install).ok()
}

/// Whether unit `id`'s launch record touches the canonical `root`. Returns `None` if the unit's
/// launch record cannot be read or canonicalized so callers fail closed.
pub(super) fn unit_shares_install(id: &str, root: &Path) -> Option<bool> {
    let files = GameFiles::for_profile(id, false).ok()?;
    let record = Launch::read(&files).ok()?;
    record.touches_install(root)
}

/// Whether unit `id` shares `target_install` or could hold the log file at `file` / `(device, inode)`.
/// Returns `None` if the unit's launch record cannot be read or canonicalized so callers fail closed.
pub(super) fn unit_may_hold_log(id: &str, target_install: Option<&Path>, file: Option<&Path>, device: u64, inode: u64) -> Option<bool> {
    let files = GameFiles::for_profile(id, false).ok()?;
    let record = Launch::read(&files).ok()?;
    let install = fs::canonicalize(&record.install).ok()?;
    if target_install.is_some_and(|target| paths_overlap(&install, target)) {
        return Some(true);
    }
    if file.is_some_and(|path| path.starts_with(&install)) {
        return Some(true);
    }
    if fs::metadata(&record.log).is_ok_and(|meta| (meta.dev(), meta.ino()) == (device, inode)) {
        return Some(true);
    }
    Some(false)
}

pub(crate) fn adopted_line(id: &str, process: &Process) -> Option<String> {
    let files = GameFiles::for_profile(id, false).ok()?;
    let run = Invocation::for_process(&files, (process.pid(), process.created())).ok()??;
    // The record drops one-time switches once they ran; this run was launched with them.
    run.active_line
        .or_else(|| Some(launched_line(Launch::read(&files).ok().filter(|record| !record.guessed)?)))
}

/// The line a run was launched with, as the Hub wrote it, or for an older record rebuilt from its arguments.
fn launched_line(record: Launch) -> String {
    if !record.line.is_empty() {
        return record.line;
    }
    record
        .args
        .iter()
        .map(|arg| {
            if let Some((name, rest)) = arg
                .split_once("=Z:\\")
                .filter(|(name, _)| name.eq_ignore_ascii_case("-ClusterDirOverride"))
            {
                format!("{name}=/{}", rest.replace('\\', "/"))
            } else if arg.contains(char::is_whitespace) {
                format!("\"{arg}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn recover_record(server: &Server, process: &Process, line: &str, guessed: bool, use_cpu: bool) -> io::Result<()> {
    let files = GameFiles::for_profile(&server.endpoint, true)?;
    if Launch::read(&files).is_ok() {
        return Ok(());
    }
    let game = unit_game(&server.endpoint, &server.server_exe())?;
    if game.is_none_or(|game| game.pid() != process.pid() || game.created() != process.created()) || !process.alive() {
        return Err(invalid("The adopted game is no longer the live game in this profile's unit"));
    }
    write_recovered_record(&files, server, line, guessed, use_cpu)
}

fn write_recovered_record(files: &GameFiles, server: &Server, line: &str, guessed: bool, use_cpu: bool) -> io::Result<()> {
    let mut record = Launch::new(server, line, Generation::pinned(Path::new(GAME_ROOT)), use_cpu)?;
    record.remove_one_shots();
    record.one_shots_pending = false;
    record.guessed = guessed;
    files.write_json("json", &record)
}

pub(super) fn systemctl(args: &[&str]) -> io::Result<String> {
    let mut command = Command::new("/usr/bin/systemctl");
    command.arg("--no-ask-password").args(args);
    let output = super::weight::bounded_output(&mut command, Duration::from_secs(5))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        let verb = args.first().copied().unwrap_or("");
        return Err(io::Error::other(if detail.is_empty() {
            format!("systemctl {verb} failed ({})", output.status)
        } else {
            format!("systemctl {verb} failed ({}): {detail}", output.status)
        }));
    }
    String::from_utf8(output.stdout).map_err(io::Error::other)
}

fn active_state(unit: &str) -> io::Result<String> {
    systemctl(&["show", "--property=ActiveState", "--value", unit]).map(|state| state.trim().to_owned())
}

fn start_allowed(unit: &str, state: &str, group: Option<GameCgroup>, ready: bool) -> io::Result<()> {
    if let Some(group) = group {
        if let Err(reason) = group.prove_empty() {
            let pids = group.members().map(|members| members.pids).unwrap_or_default();
            return Err(io::Error::other(if pids.len() > 1 {
                format!("{unit}: {reason} (PIDs {pids:?})")
            } else {
                format!("{unit}: {reason}")
            }));
        }
    }
    if !matches!(state, "inactive" | "failed") {
        return Err(io::Error::other(format!("{unit} is already active or has a pending job ({state})")));
    }
    if !ready {
        return Err(io::Error::other("Install or update the server first to fetch the game runner"));
    }
    Ok(())
}

pub(crate) fn preflight(id: &str) -> io::Result<()> {
    let unit = unit(id)?;
    start_allowed(
        &unit,
        &active_state(&unit)?,
        GameCgroup::of_unit(id)?,
        Generation::pinned(Path::new(GAME_ROOT)).ready(),
    )
}

/// Starts the unit and returns its helper (`game-run`, the unit's main process) as soon as it runs.
/// The engine follows the helper as it does a loader on Windows and finds the game with
/// `game_of_helper`, so a slow first Proton start never holds up the caller, and a start counts as
/// made, for its retries too, exactly when a Windows spawn would.
pub(crate) fn start(server: &Server, line: &str, use_cpu: bool) -> io::Result<Process> {
    if active_state("ark-server-hub.service").is_ok_and(|state| state == "activating") {
        return Err(io::Error::other("The Hub is still starting; try again in a moment"));
    }
    let id = &server.endpoint;
    let unit = unit(id)?;
    let files = GameFiles::for_profile(id, true)?;
    let record = Launch::new(server, line, Generation::pinned(Path::new(GAME_ROOT)), use_cpu)?;
    // Overlay, network and FAT-family filesystems would hide a running game from the install guard.
    publish::game_data_filesystem(&record.install)?;
    preflight(id)?;
    // The weight outlives a stop, so every start sets it again (Normal when CPU settings are off).
    super::weight::apply_weight(id, if use_cpu { server.priority.into() } else { 0 })?;
    files.write_json("json", &record)?;
    systemctl(&["start", "--no-block", &unit])?;
    let result = wait_for_helper(id, &unit, Instant::now() + HELPER_LIMIT);
    if result.is_err() {
        if let Err(error) = systemctl(&["stop", "--no-block", &unit]) {
            eprintln!("Could not stop {unit} after its failed start: {error}");
        }
    }
    result
}

fn wait_for_helper(id: &str, unit: &str, until: Instant) -> io::Result<Process> {
    loop {
        let shown = systemctl(&["show", "--property=ActiveState", "--property=MainPID", unit])?;
        let value = |name: &str| {
            shown
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
                .unwrap_or_default()
                .to_owned()
        };
        match (value("ActiveState").as_str(), value("MainPID").parse::<u32>()) {
            ("failed", _) => {
                return Err(io::Error::other(format!(
                    "{unit} failed before the game started. Check its system journal"
                )))
            }
            ("active", Ok(pid)) if pid > 0 => {
                // Only the unit's own helper, never a process that took the number since.
                let helper = Process::open(pid).filter(|_| {
                    libc::pid_t::try_from(pid)
                        .is_ok_and(|pid| GameCgroup::of_unit(id).ok().flatten().is_some_and(|group| in_group(pid, &group)))
                });
                if let Some(helper) = helper {
                    return Ok(helper);
                }
            }
            _ => {}
        }
        if Instant::now() >= until {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                format!("{unit} did not start its helper in time"),
            ));
        }
        thread::sleep(TICK);
    }
}

/// A helper remains tied to its own unit even if it ended just before the supervisor checked.
pub(crate) fn is_unit_helper(id: &str, (pid, created): (u32, u64)) -> bool {
    // A profile with a game unit run record starts only through its unit, even when that helper has
    // ended and a later run replaced the record: never look for its game host-wide.
    if let Ok(files) = GameFiles::for_profile(id, false) {
        if files.read_json::<Invocation>("run").is_ok() {
            return true;
        }
    }
    GameCgroup::of_unit(id).ok().flatten().is_some_and(|group| {
        Process::open(pid)
            .is_some_and(|process| process.created() == Some(created) && libc::pid_t::try_from(pid).is_ok_and(|pid| in_group(pid, &group)))
    })
}

/// The game of the run that `helper` (the unit's main process, started at `created`) began, once it
/// runs: in the unit's cgroup, recorded by this run's helper, and not followed by another server.
pub(crate) fn game_of_helper(server: &Server, (helper, created): (u32, u64), taken: &[u32]) -> Option<Process> {
    let files = GameFiles::for_profile(&server.endpoint, false).ok()?;
    let group = GameCgroup::of_unit(&server.endpoint).ok()??;
    // The game is whatever this run's game-run recorded, never a guess from the process list.
    let run: Invocation = files.read_json("run").ok()?;
    let matches_helper = match &run.helper {
        Some(identity) => identity_matches(identity, (helper, Some(created))).ok()?,
        None => libc::pid_t::try_from(helper).is_ok_and(|pid| in_group(pid, &group)),
    };
    let game = run.live_game(&group).ok()??;
    (matches_helper && !taken.contains(&game.pid()) && game.created().is_some_and(|when| when >= created)).then_some(game)
}

/// Whether game-run gave the launch record's one-time switches to a runner it started: it clears the
/// pending mark only after the spawn.
pub(crate) fn one_shots_given(id: &str) -> bool {
    GameFiles::for_profile(id, false)
        .and_then(|files| Launch::read(&files))
        .is_ok_and(|record| !record.one_shots_pending)
}

/// Whether the profile's game unit still has processes, as while its helper starts the game.
pub(crate) fn unit_running(id: &str) -> bool {
    GameCgroup::of_unit(id)
        .ok()
        .flatten()
        .is_some_and(|group| group.members().is_ok_and(|members| !members.pids.is_empty() || members.hidden != 0))
}

fn own_group(id: &str) -> io::Result<(libc::pid_t, GameCgroup)> {
    let unit = unit(id)?;
    // SAFETY: getpid has no preconditions.
    let me = unsafe { libc::getpid() };
    let group = GameCgroup::of_process(me)?;
    if group.path().file_name() != Some(OsStr::new(&unit)) {
        return Err(invalid(format!("This helper must run inside {unit}")));
    }
    Ok((me, group))
}

fn private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).recursive(true).create(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(invalid("The game home or prefix is not a directory"));
    }
    private_mode(&metadata, 0o700)
}

fn authority_bytes(cookie: &[u8; 16]) -> Vec<u8> {
    let mut bytes = b"\xff\xff\0\0\0\0\0\x12MIT-MAGIC-COOKIE-1\0\x10".to_vec();
    bytes.extend_from_slice(cookie);
    bytes
}

struct Authority(PathBuf);

impl Drop for Authority {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct Display {
    child: Child,
    auth: Authority,
}

impl Display {
    fn start(files: &GameFiles, invocation: &str) -> io::Result<(Self, String)> {
        let name = files.name(&format!("{invocation}.xauth"));
        publish::create_file(
            files.directory.as_fd(),
            OsStr::new(&name),
            &authority_bytes(&publish::random_id()?),
            0o600,
        )?;
        let auth = Authority(files.path.join(name));
        let child = Command::new("/usr/bin/Xvfb")
            .args(["-displayfd", "1", "-nolisten", "tcp", "-auth"])
            .arg(&auth.0)
            .args(["-screen", "0", "1024x768x16"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdout(Stdio::piped())
            .spawn()?;
        let mut display = Self { child, auth };
        let mut pipe = display.child.stdout.take().expect("Xvfb stdout was piped");
        let until = Instant::now() + Duration::from_secs(10);
        let mut number = String::new();
        loop {
            let mut fd = libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let left = until.saturating_duration_since(Instant::now()).as_millis();
            if left == 0 {
                return Err(io::Error::new(ErrorKind::TimedOut, "Xvfb did not announce a display"));
            }
            let timeout = libc::c_int::try_from(left).unwrap_or(libc::c_int::MAX);
            // SAFETY: fd is one live pollfd tied to the pipe.
            match unsafe { libc::poll(&mut fd, 1, timeout) } {
                0 => return Err(io::Error::new(ErrorKind::TimedOut, "Xvfb did not announce a display")),
                -1 if io::Error::last_os_error().kind() == ErrorKind::Interrupted => continue,
                -1 => return Err(io::Error::last_os_error()),
                _ => {}
            }
            let mut byte = [0];
            pipe.read_exact(&mut byte)?;
            match byte[0] {
                b'\n' if !number.is_empty() => return Ok((display, format!(":{number}"))),
                digit if digit.is_ascii_digit() && number.len() < 6 => number.push(char::from(digit)),
                _ => return Err(invalid("Xvfb announced an invalid display number")),
            }
        }
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // Once reaped, its PID may belong to another process, so only an unreaped child is opened by PID.
        let unreaped = matches!(self.child.try_wait(), Ok(None));
        if let Some(child) = unreaped
            .then(|| LiveProcess::open(self.child.id() as libc::pid_t).ok().flatten())
            .flatten()
        {
            let _ = child.signal(libc::SIGTERM);
            let until = Instant::now() + Duration::from_secs(2);
            while child.alive() && Instant::now() < until {
                thread::sleep(TICK);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// False only when every process of the group could be read and none is Wine's server: a failed
/// look is no proof it ended, and ending the game on one would lose its world unsaved.
fn wine_server_running(group: &GameCgroup) -> bool {
    let Ok(members) = group.members() else { return true };
    members.pids.into_iter().any(|pid| match LiveProcess::open(pid) {
        Ok(Some(process)) => match process.link("exe") {
            Ok(Some(exe)) => exe
                .file_name()
                .is_some_and(|name| matches!(name.to_str(), Some("wineserver" | "wineserver64"))),
            Ok(None) => false,
            Err(_) => true,
        },
        Ok(None) => false,
        Err(_) => true,
    })
}

/// Run the game unit's foreground helper as the service account.
pub fn run(id: &str) -> io::Result<()> {
    super::sealer::refuse_root("game-run")?;
    super::sealer::set_private_umask();
    let (me, group) = own_group(id)?;
    // Serve ownership probes immediately so starting this unit never blocks sibling servers.
    // An unavailable probe must never stop a live game.
    if let Err(error) = super::game_probe::serve(group.clone()) {
        eprintln!("Game ownership checks unavailable: {error}");
    }
    let files = GameFiles::in_unit(&GameFiles::state()?, id)?;
    let mut run = Invocation {
        id: invocation()?,
        helper: ProcessIdentity::capture(me)?.map(|(identity, _)| identity),
        process: None,
        game_file: None,
        old_log: None,
        active_line: None,
    };
    files.write_json("run", &run)?;
    let mut record = Launch::read(&files)?;
    publish::game_data_filesystem(&record.install)?;
    record.require_complete_install()?;
    // Kernel, AppArmor and limit checks run as the game unit, with its own limits.
    for note in super::weight::runner_preflight().map_err(io::Error::other)? {
        eprintln!("{note}");
    }
    run.old_log = log_mark(&record.log)?;
    let (mut display, name) = Display::start(&files, &run.id)?;
    private_dir(&record.home)?;
    private_dir(&record.prefix)?;
    if record.cpu_mask != 0 || !record.cpu_extra.is_empty() {
        if let Some(process) = Process::open(me as u32) {
            process.set_cpus(id, record.cpu_mask, &record.cpu_extra);
        }
    }
    let mounts = record.check_runner(&name, &display.auth.0)?;
    record.require_complete_install()?;
    // The probe can take up to 45 seconds. Recheck both entry points before consuming one-shot switches.
    Generation::pinned(Path::new(GAME_ROOT)).verify_launchers()?;
    record.drop_spent_one_shots(&files)?;
    // Given before the spawn: a one-time wipe must never run twice, so a helper killed in between
    // loses it rather than repeats it. A spawn that definitely failed arms it again.
    run.active_line = record.keep_next_launch(&files)?;
    files.write_json("run", &run)?;
    let mut command = record.runner(&name, &display.auth.0);
    mounts.export(&mut command);
    let spawned = command.spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            if let Err(write) = files.write_json("json", &record) {
                eprintln!("Could not arm the one-time switches again for {id}: {write}");
            }
            return Err(error);
        }
    };
    let until = Instant::now() + GAME_START_LIMIT;
    // A lookup that can't yet tell the game apart is not a failure while the start is under way.
    let game = loop {
        match get_game(&group, &record.game) {
            Ok(Some(game)) => break game,
            Err(error) if Instant::now() >= until => return Err(error),
            _ => {}
        }
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!(
                "The game runner ended before the game appeared ({status})"
            )));
        }
        if display.child.try_wait()?.is_some() || Instant::now() >= until {
            return Err(io::Error::other(
                "The game did not appear before its display ended or startup timed out",
            ));
        }
        thread::sleep(TICK);
    };
    let identity = ProcessIdentity::capture(game.pid() as libc::pid_t)?
        .map(|(identity, _)| identity)
        .filter(|_| game.alive())
        .ok_or_else(|| io::Error::other("The game ended before it could be tracked"))?;
    let image = fs::metadata(&record.game)?;
    if !game.runs(&record.game) {
        return Err(invalid("The game image changed during startup"));
    }
    run.game_file = Some((image.dev(), image.ino()));
    run.process = Some(identity);
    files.write_json("run", &run)?;
    while game.alive() {
        let _ = child.try_wait()?;
        let crashed = display.child.try_wait()?.is_some() || !wine_server_running(&group);
        if crashed && game.alive() {
            game.kill();
            return Err(io::Error::other("The game's display or wineserver ended"));
        }
        thread::sleep(TICK);
    }
    drop(display);
    if files.noted(&run.id) {
        Ok(())
    } else {
        Err(io::Error::other("The game exited without a stop request for this invocation"))
    }
}

#[derive(Serialize, Deserialize)]
struct LogMark {
    device: u64,
    inode: u64,
    size: u64,
}

impl From<Metadata> for LogMark {
    fn from(meta: Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
        }
    }
}

fn log_mark(path: &Path) -> io::Result<Option<LogMark>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta.into())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn still_loading(log: &Path, run: &Invocation) -> bool {
    const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
    const MAX_LINE_BYTES: u64 = 64 * 1024;
    let check = || -> io::Result<bool> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(log)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Ok(false);
        }
        // A previous run's log cannot prove that this game hasn't loaded.
        if run
            .old_log
            .as_ref()
            .is_some_and(|old| old.device == meta.dev() && old.inode == meta.ino() && old.size != 0)
        {
            return Ok(false);
        }
        let mut reader = BufReader::new(file.take(MAX_LOG_BYTES));
        let mut starting = false;
        let mut bytes_read: u64 = 0;
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = (&mut reader).take(MAX_LINE_BYTES).read_until(b'\n', &mut line)?;
            if read == 0 {
                break;
            }
            bytes_read += read as u64;
            let text = String::from_utf8_lossy(&line);
            match logwatch::parse(text.trim_end_matches(['\r', '\n'])) {
                Some(Event::Ready) => return Ok(false),
                Some(Event::Starting) => starting = true,
                _ => {}
            }
            if line.last() != Some(&b'\n') && read as u64 == MAX_LINE_BYTES {
                bytes_read += reader.skip_until(b'\n')? as u64;
            }
        }
        // If the log hit our read cap without seeing Ready, fail closed rather than claiming it is still loading.
        if bytes_read >= MAX_LOG_BYTES {
            return Ok(false);
        }
        Ok(starting)
    };
    check().unwrap_or(false)
}

fn requested_stop(result: Option<&str>, main_pid: Option<&str>) -> bool {
    result == Some("success") && main_pid.and_then(|pid| pid.parse::<u32>().ok()).is_some_and(|pid| pid > 0)
}

fn rcon_command(
    group: &GameCgroup,
    game: &Process,
    addr: SocketAddr,
    password: &str,
    command: &str,
    until: Instant,
) -> Result<(), (bool, io::Error)> {
    let failed = |error| (false, error);
    if !game.alive() {
        return Err(failed(io::Error::other("The game ended")));
    }
    if !crate::process::group_listens_on(group, addr) {
        // A refused connection can prove there is nothing to save during load. Send no credentials.
        let left = until.saturating_duration_since(Instant::now()).min(TICK);
        let error = TcpStream::connect_timeout(&addr, left)
            .err()
            .filter(|error| error.kind() == ErrorKind::ConnectionRefused);
        return Err(failed(error.unwrap_or_else(|| {
            io::Error::other("The game's cgroup does not own its configured RCON listener")
        })));
    }
    let mut rcon = Rcon::connect_before(addr, password, until.min(Instant::now() + crate::rcon::LOGIN_TIMEOUT)).map_err(failed)?;
    rcon.run_checked_before(command, until.min(Instant::now() + crate::rcon::LOGIN_TIMEOUT))
        .map(drop)
}

fn world_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn settled_world(world: &Path, before: Option<(SystemTime, u64)>, previous: &mut Option<(SystemTime, u64)>) -> bool {
    let now = world_stamp(world).filter(|stamp| Some(*stamp) != before);
    let without_journal = fs::metadata(world.with_extension("ark-journal")).is_err_and(|error| error.kind() == ErrorKind::NotFound);
    let now = now.filter(|_| without_journal);
    let prior = std::mem::replace(previous, now);
    now.is_some() && prior == now
}

enum Save {
    Confirmed,
    StillLoading,
    Unconfirmed,
}

fn save_world(group: &GameCgroup, game: &Process, record: &Launch, run: Option<&Invocation>, addr: SocketAddr, password: &str) -> Save {
    let until = Instant::now() + SAVE_LIMIT;
    let before = record.world.as_deref().and_then(world_stamp);
    let mut previous = None;
    let mut retry_at = Instant::now();
    let mut sent = false;
    while game.alive() && Instant::now() < until {
        if sent
            && record
                .world
                .as_deref()
                .is_some_and(|world| settled_world(world, before, &mut previous))
        {
            return Save::Confirmed;
        }
        if Instant::now() >= retry_at {
            let answer = rcon_command(group, game, addr, password, "SaveWorld", until);
            if !sent
                && answer
                    .as_ref()
                    .is_err_and(|(_, error)| error.kind() == ErrorKind::ConnectionRefused)
                && run.is_some_and(|run| still_loading(&record.log, run))
            {
                return Save::StillLoading;
            }
            let attempted = !matches!(answer, Err((false, _)));
            sent |= attempted;
            retry_at = Instant::now() + if attempted { SAVE_RETRY } else { Duration::from_secs(5) };
        }
        thread::sleep(TICK);
    }
    Save::Unconfirmed
}

fn remaining(group: &GameCgroup, except: libc::pid_t) -> io::Result<Vec<LiveProcess>> {
    let mut processes = Vec::new();
    let members = group.members()?;
    if members.hidden != 0 {
        return Err(io::Error::other("The game cgroup still holds processes this helper cannot see"));
    }
    for pid in members.pids.into_iter().filter(|pid| *pid != except) {
        if let Some(process) = LiveProcess::open(pid)?.filter(|process| {
            process
                .cgroup()
                .ok()
                .flatten()
                .is_some_and(|cgroup| GameCgroup::at(Path::new(super::cgroup::MOUNT).join(cgroup)) == *group)
        }) {
            processes.push(process);
        }
    }
    Ok(processes)
}

fn end_leftovers(group: &GameCgroup, me: libc::pid_t) -> io::Result<()> {
    let until = Instant::now() + TERM_LIMIT;
    let mut first_error = None;
    for process in remaining(group, me)? {
        if let Err(error) = process.signal(libc::SIGTERM) {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
    }
    while Instant::now() < until {
        if remaining(group, me)?.is_empty() {
            return first_error.map_or(Ok(()), Err);
        }
        thread::sleep(TICK);
    }
    for process in remaining(group, me)? {
        if let Err(error) = process.signal(libc::SIGKILL) {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Save and end the game in this instance's cgroup, even while the Hub is unavailable.
pub fn stop(id: &str) -> io::Result<()> {
    super::sealer::refuse_root("game-stop")?;
    super::sealer::set_private_umask();
    let (me, group) = own_group(id)?;
    let files = GameFiles::in_unit(&GameFiles::state()?, id)?;
    let invocation = invocation()?;
    let run = files.read_json::<Invocation>("run").ok().filter(|run| run.id == invocation);
    let record =
        Launch::read(&files).map_err(|error| io::Error::other(format!("Could not read the launch record for profile {id}: {error}")));
    let main_pid = std::env::var("MAINPID").ok();
    let requested = requested_stop(std::env::var("SERVICE_RESULT").ok().as_deref(), main_pid.as_deref());
    let note_request = || {
        // A full or read-only state folder must not cost the world its save.
        if requested {
            if let Err(error) = files.note(&invocation) {
                eprintln!("Could not record the stop request for {id}: {error}");
            }
        }
    };
    // Recorded first, so a stop is never taken for a crash whatever the lookup below finds.
    note_request();
    // A lookup that matches two processes for a moment (a launch still settling) is waited out.
    let program = record.as_ref().ok().map(|record| record.game.as_path());
    let until = Instant::now() + HANDOFF_WAIT;
    let game = loop {
        match game_to_stop(&group, program, run.as_ref()) {
            Ok(game) => break game,
            Err(error) if Instant::now() >= until => return Err(error),
            Err(_) => thread::sleep(TICK),
        }
    };
    let Some(game) = game else {
        record?;
        return end_leftovers(&group, me);
    };
    let mut outcome = match (fs::read_to_string("/proc/sys/kernel/random/boot_id"), ProcessIdentity::capture(me)) {
        (Ok(boot), Ok(Some((helper, _)))) => game.created().map(|created| StopOutcome {
            invocation: invocation.clone(),
            game: ProcessIdentity::LinuxV1 {
                pid: game.pid() as libc::pid_t,
                start_time: created,
                boot_id: boot.trim().into(),
            },
            requested: requested || files.noted(&invocation),
            result: StopResult::Saving(helper),
        }),
        _ => None,
    };
    if let Some(outcome) = &outcome {
        outcome.write(&files);
    }
    note_request();
    let record = match record {
        Ok(record) => record,
        Err(error) => {
            if let Some(outcome) = &mut outcome {
                outcome.result = StopResult::NotSaved;
                outcome.write(&files);
            }
            return Err(error);
        }
    };
    let password = crate::ini::read_existing(&record.ini)
        .ok()
        .and_then(|ini| crate::ini::get(&ini, "ServerSettings", "ServerAdminPassword"));
    let rcon = record.rcon.zip(password);
    let save = rcon.as_ref().map_or(Save::Unconfirmed, |(addr, password)| {
        save_world(&group, &game, &record, run.as_ref(), *addr, password)
    });
    if let Some(outcome) = &mut outcome {
        outcome.result = if matches!(save, Save::Unconfirmed) {
            StopResult::NotSaved
        } else {
            StopResult::Saved
        };
        outcome.write(&files);
    }
    if let Some((addr, password)) = rcon {
        if !matches!(save, Save::StillLoading) && game.alive() {
            let until = Instant::now() + EXIT_LIMIT;
            let _ = rcon_command(&group, &game, addr, &password, "DoExit", until);
            while game.alive() && Instant::now() < until {
                thread::sleep(TICK);
            }
        }
    }
    // If RCON could not end it, signal the verified game first. Give game-run time to
    // reap its display and publish its own exit status before ending other processes.
    if game.alive() {
        let _ = game.terminate();
    }
    if let Some(main) = main_pid
        .and_then(|pid| pid.parse().ok())
        .filter(|pid| in_group(*pid, &group))
        .and_then(|pid| LiveProcess::open(pid).ok().flatten())
    {
        let until = Instant::now() + Duration::from_secs(3);
        while main.alive() && Instant::now() < until {
            thread::sleep(TICK);
        }
    }
    let leftovers = end_leftovers(&group, me);
    if matches!(save, Save::Unconfirmed) {
        return Err(io::Error::other(format!(
            "The world for profile {id} was not saved before the game unit stopped"
        )));
    }
    leftovers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::TestDir;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn recorded_image_requires_the_live_helper_and_exact_game_identity() {
        let me = std::process::id() as libc::pid_t;
        let group = GameCgroup::of_process(me).unwrap();
        let mut child = Command::new("/bin/cat").stdin(Stdio::piped()).spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let mut run = Invocation {
            id: "live".into(),
            process: Some(ProcessIdentity::capture(pid).unwrap().unwrap().0),
            helper: Some(ProcessIdentity::capture(me).unwrap().unwrap().0),
            game_file: Some((3, 7)),
            old_log: None,
            active_line: None,
        };
        assert_eq!(run.live_image(&group, pid), Some((3, 7)));
        assert_eq!(run.live_image(&group, me), None);
        let helper = run.helper.take();
        assert_eq!(run.live_image(&group, pid), None);
        run.helper = helper;
        let ProcessIdentity::LinuxV1 { start_time, .. } = run.process.as_mut().unwrap();
        *start_time += 1;
        assert_eq!(run.live_image(&group, pid), None);
        child.wait().unwrap();
    }

    fn record(root: &Path) -> Launch {
        let program = root.join("Win64/ArkAscendedServer.exe");
        Launch {
            version: 1,
            game: program.clone(),
            program,
            args: vec!["TheIsland_WP?Port=7777".into(), "-servergamelog".into()],
            line: String::new(),
            recurring_one_shots: Vec::new(),
            one_shots_pending: false,
            backup_root: None,
            win64: root.join("Win64"),
            install: root.into(),
            prefix: root.join("prefix"),
            home: root.join("home"),
            generation: root.join("generation"),
            rcon: Some("127.0.0.1:27020".parse().unwrap()),
            ini: root.join("GameUserSettings.ini"),
            world: Some(root.join("TheIsland_WP.ark")),
            log: root.join("ShooterGame.log"),
            respawn_once: false,
            guessed: false,
            tz: "Australia/Brisbane".into(),
            cpu_mask: 0,
            cpu_extra: Vec::new(),
        }
    }

    /// Adoption compares this with the line the settings give now, so any difference reads as a
    /// change waiting for a restart. The line starts with Windows' `start`, which the arguments drop.
    #[test]
    fn an_adopted_run_reads_back_the_exact_line_it_was_launched_with() {
        let server = Server {
            folder: "/srv/hub/asa".into(),
            map: "TheIsland_WP".into(),
            cluster_id: "c1".into(),
            cluster_dir: "/srv/cluster".into(),
            ..Server::default()
        };
        let line = crate::launch::arguments(&server);
        assert!(line.starts_with("start "));
        let generation = Generation {
            dir: "/srv/hub/runners/g1".into(),
        };
        let record = Launch::new(&server, &line, generation, false).unwrap();
        assert_eq!(launched_line(record), line);
    }

    #[test]
    fn unit_only_uses_existing_private_launch_records_and_rejects_links() {
        let root = TestDir::new("game-unit-state");
        fs::create_dir(&*root).unwrap();
        assert!(GameFiles::in_unit(&root, "river").is_err());
        let hub = GameFiles::open(&root, "river", true).unwrap();
        hub.write("run", b"start").unwrap();
        let helper = GameFiles::in_unit(&root, "river").unwrap();
        assert_eq!(helper.read("run").unwrap(), b"start");
        helper.write("run", b"stop").unwrap();
        assert_eq!(hub.read("run").unwrap(), b"stop");
        fs::rename(root.join("games"), root.join("records")).unwrap();
        std::os::unix::fs::symlink("records", root.join("games")).unwrap();
        assert!(GameFiles::in_unit(&root, "river").is_err());
        fs::remove_file(root.join("games")).unwrap();
        fs::create_dir(root.join("games")).unwrap();
        fs::set_permissions(root.join("games"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(GameFiles::in_unit(&root, "river").is_err());
    }

    #[test]
    fn record_replaces_atomically_and_requires_owner_only_files() {
        let root = TestDir::new("game-record");
        fs::create_dir(&*root).unwrap();
        let files = GameFiles::open(&root, "river", true).unwrap();
        let mut values = record(&root);
        files.write_json("json", &values).unwrap();
        let path = root.join("games/river.json");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
        assert_eq!(Launch::read(&files).unwrap(), values);
        let previous = File::open(&path).unwrap();
        values.tz = "UTC".into();
        files.write_json("json", &values).unwrap();
        assert_ne!(previous.metadata().unwrap().ino(), fs::metadata(&path).unwrap().ino());
        assert_eq!(Launch::read(&files).unwrap(), values);
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(Launch::read(&files).unwrap_err().kind(), ErrorKind::PermissionDenied);
    }

    #[test]
    fn parses_whole_arguments_and_refuses_embedded_quotes_or_passwords() {
        assert_eq!(
            split_arguments(r#"start "The Island?Port=7777" -mods=É% -trail=abc\"#).unwrap(),
            ["The Island?Port=7777", "-mods=É%", "-trail=abc\\"],
        );
        assert!(split_arguments(r#"Map -Name="a b""#)
            .unwrap_err()
            .to_string()
            .contains("Wine quotes"));
        assert!(split_arguments(r#"Map "unclosed"#).is_err());
        for line in [
            "Map?ServerAdminPassword=private -log",
            "Map -ServerPassword=private",
            "Map -ServerAdminPassword private",
        ] {
            let error = split_arguments(line).unwrap_err().to_string();
            assert!(error.contains("GameUserSettings.ini"));
            assert!(!error.contains("private"));
        }
    }

    #[test]
    fn a_game_units_cgroup_names_its_profile_and_nothing_else_does() {
        let of = |path: &str| unit_instance(Path::new(path));
        assert_eq!(
            of("system.slice/system-ark\\x2dhub\\x2dgame.slice/ark-hub-game@b66.service").as_deref(),
            Some("b66")
        );
        assert_eq!(
            of("system.slice/ark-hub-game@River_3-East.service").as_deref(),
            Some("River_3-East")
        );
        for other in [
            "system.slice/ark-server-hub.service",
            "ark-hub-game@a b.service",
            "ark-hub-game@.service",
            "user.slice",
            "",
        ] {
            assert_eq!(of(other), None, "{other:?}");
        }
    }

    #[test]
    fn validates_instance_ids_before_using_them_as_paths() {
        assert_eq!(unit("River_3-East").unwrap(), "ark-hub-game@River_3-East.service");
        assert!(unit(&"z".repeat(64)).is_ok());
        for bad in ["", "../River", "river.service", "river@3", "river region", "日本", &"z".repeat(65)] {
            assert!(unit(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn p5_wa_nested_save_options_follow_wine_directories() {
        let root = TestDir::new("nested-world");
        let server = Server {
            folder: root.display().to_string(),
            ..Default::default()
        };
        for path in ["a/b", r"a\b"] {
            let line = format!("TheIsland_WP?AltSaveDirectoryName={path} -log");
            let record = Launch::new(&server, &line, Generation::pinned(&root), false).unwrap();
            assert_eq!(
                record.world.unwrap(),
                root.join("ShooterGame/Saved/a/b/TheIsland_WP/TheIsland_WP.ark")
            );
        }
    }

    #[test]
    fn p5_wa_runner_uses_a_profile_home() {
        let record = record(Path::new("/fixture"));
        let command = record.runner(":4", Path::new("/fixture/auth"));
        let env: BTreeMap<_, _> = command.get_envs().collect();
        assert_eq!(env.get(OsStr::new("PRESSURE_VESSEL_SHARE_HOME")), Some(&Some(OsStr::new("0"))));
        assert_eq!(
            env.get(OsStr::new("PRESSURE_VESSEL_HOME")),
            Some(&Some(OsStr::new("/fixture/home")))
        );
    }

    #[test]
    fn p5_wa_mounts_resolve_redirected_game_data_and_refuse_colons_and_backups() {
        use std::os::unix::fs::symlink;

        let root = TestDir::new("runner-mounts");
        let mut values = record(&root.join("install"));
        values.generation = root.join("generation");
        let shooter = values.install.join("ShooterGame");
        let win_shooter = values.win64.join("ShooterGame");
        for directory in [
            &values.prefix,
            &values.home,
            &values.generation,
            &shooter.join("Saved"),
            &shooter.join("Plugins"),
            &values.win64.join("ArkApi"),
            &win_shooter.join("Mods"),
            &win_shooter.join("ModsUserData"),
        ] {
            fs::create_dir_all(directory).unwrap();
        }
        fs::write(&values.program, "").unwrap();
        let outside = root.join("other-server");
        let backups = root.join("backups");
        let cluster = root.join("cluster");
        for directory in [&outside, &backups, &cluster.join("clusters")] {
            fs::create_dir_all(directory).unwrap();
        }
        // Symlinks placed inside game-writable directories must NEVER be auto-exported into RW mounts.
        for link in [
            shooter.join("Saved/escape"),
            shooter.join("Plugins/escape"),
            values.win64.join("ArkApi/escape"),
            win_shooter.join("Mods/escape"),
            win_shooter.join("ModsUserData/escape"),
            cluster.join("clusters/escape"),
        ] {
            symlink(&outside, link).unwrap();
        }
        let cluster_arg = cluster.display().to_string().replace('/', "\\");
        values.args.push(format!("-ClusterDirOverride=Z:{cluster_arg}"));
        values.backup_root = Some(backups.clone());
        let mounts = values.mounts().unwrap();
        assert!(mounts.ro.contains(&values.generation));
        assert!(!mounts.rw.contains(&values.generation));
        assert!(
            !mounts.rw.contains(&outside),
            "symlinks inside game-writable dirs must not be exported"
        );
        assert!(!mounts.rw.contains(&backups));
        assert!(mounts.rw.contains(&values.install));
        assert!(mounts.rw.contains(&cluster));
        assert!(mounts.check.contains_key(&shooter.join("Saved")));
        let mut command = values.runner(":4", Path::new("/fixture/auth"));
        mounts.export(&mut command);
        let env: BTreeMap<_, _> = command.get_envs().collect();
        assert_eq!(
            env.get(OsStr::new("PRESSURE_VESSEL_FILESYSTEMS_RO")),
            Some(&Some(values.generation.as_os_str()))
        );
        let writable = env[OsStr::new("PRESSURE_VESSEL_FILESYSTEMS_RW")].unwrap();
        assert!(std::env::split_paths(writable).all(|path| path != values.generation && path != outside));
        assert!(std::env::split_paths(writable).any(|path| path == values.install));

        // Replacing a top-level game-writable dir with a symlink escaping the install is refused.
        fs::remove_dir_all(shooter.join("Saved")).unwrap();
        symlink(&outside, shooter.join("Saved")).unwrap();
        assert!(values.mounts().err().unwrap().to_string().contains("escapes the install folder"));
        fs::remove_file(shooter.join("Saved")).unwrap();
        fs::create_dir(shooter.join("Saved")).unwrap();

        // Cluster overrides targeting the runner, backup root, Hub state, or colon paths are refused.
        values.args.pop();
        let service_state = PathBuf::from(crate::state_dirs::SERVICE_STATE);
        let bad_colon = root.join("bad:path");
        for (target, expected) in [
            (&values.generation, "shared game runner"),
            (&backups, "backup folder"),
            (&service_state, "state or runtime"),
            (&bad_colon, "colon"),
        ] {
            let wine = target.display().to_string().replace('/', "\\");
            values.args.push(format!("-ClusterDirOverride=Z:{wine}"));
            assert!(
                values.mounts().err().unwrap().to_string().contains(expected),
                "expected {expected} for {}",
                target.display()
            );
            values.args.pop();
        }
    }

    #[test]
    fn launch_rejects_injected_event_platform_and_cluster_flags() {
        let root = TestDir::new("launch-injection");
        let generation = Generation::pinned(&root);

        let mut bad_event = Server {
            folder: root.display().to_string(),
            active_event: "Winter -ClusterDirOverride=Z:/tmp/evil".into(),
            ..Default::default()
        };
        let line = crate::launch::arguments(&bad_event);
        assert!(Launch::new(&bad_event, &line, generation.clone(), false).is_err());

        bad_event.active_event.clear();
        bad_event.platforms = vec!["PC -ClusterDirOverride=Z:/tmp/evil".into()];
        let line = crate::launch::arguments(&bad_event);
        assert!(Launch::new(&bad_event, &line, generation.clone(), false).is_err());

        let clean = Server {
            folder: root.display().to_string(),
            ..Default::default()
        };
        let injected_line = "TheIsland_WP?Port=7777 -ClusterDirOverride=/tmp/evil";
        assert!(Launch::new(&clean, injected_line, generation.clone(), false)
            .unwrap_err()
            .to_string()
            .contains("Unexpected -ClusterDirOverride"));

        let dup_line = "TheIsland_WP?Port=7777 -ClusterDirOverride=/tmp/a -ClusterDirOverride=/tmp/b";
        let with_cluster = Server {
            folder: root.display().to_string(),
            cluster_id: "c1".into(),
            cluster_dir: "/tmp/a".into(),
            ..Default::default()
        };
        assert!(Launch::new(&with_cluster, dup_line, generation, false)
            .unwrap_err()
            .to_string()
            .contains("At most one -ClusterDirOverride"));

        assert!(validate_argument("-ActiveEvent=Winter_2026").is_ok());
        assert!(validate_argument("-ActiveEvent=Winter=bad").is_err());
        assert!(validate_argument("-ServerPlatform=PC+PS5+XSX").is_ok());
        assert!(validate_argument("-ServerPlatform=PC+EVIL").is_err());
        assert!(validate_argument("-foo\n-bar").is_err());
    }

    #[test]
    fn launch_touches_install_distinguishes_same_and_unrelated_installs() {
        let root = TestDir::new("launch-touches");
        let install_a = root.join("install-a");
        let install_b = root.join("install-b");
        fs::create_dir_all(&install_a).unwrap();
        fs::create_dir_all(&install_b).unwrap();
        let rec_b = record(&install_b);
        assert_eq!(rec_b.touches_install(&fs::canonicalize(&install_a).unwrap()), Some(false));
        assert_eq!(rec_b.touches_install(&fs::canonicalize(&install_b).unwrap()), Some(true));
        let missing = record(&root.join("missing-install"));
        assert_eq!(missing.touches_install(&fs::canonicalize(&install_a).unwrap()), None);
    }

    #[test]
    fn p5_wa_creates_a_new_cluster_path_and_refuses_broken_saved_or_mods_links() {
        use std::os::unix::fs::symlink;

        let root = TestDir::new("runner-cluster");
        let mut values = record(&root.join("install"));
        values.generation = root.join("generation");
        let shooter = values.install.join("ShooterGame");
        let win_shooter = values.win64.join("ShooterGame");
        for directory in [&values.prefix, &values.home, &values.generation, &win_shooter, &shooter] {
            fs::create_dir_all(directory).unwrap();
        }
        fs::write(&values.program, "").unwrap();
        let cluster = root.join("new/cluster");
        let wine = cluster.display().to_string().replace('/', "\\");
        values.args.push(format!("-ClusterDirOverride=Z:{wine}"));
        assert!(!cluster.exists());
        assert!(values.mounts().unwrap().rw.contains(&cluster));
        for directory in [&cluster, cluster.parent().unwrap()] {
            assert_eq!(fs::metadata(directory).unwrap().mode() & 0o777, 0o700);
        }
        let alias = values.install.join("runtime-link");
        symlink(&values.generation, &alias).unwrap();
        let wine = alias.join("new-cluster").display().to_string().replace('/', "\\");
        values.args.push(format!("-ClusterDirOverride=Z:{wine}"));
        assert!(values.mounts().err().unwrap().to_string().contains("shared game runner"));
        assert!(!values.generation.join("new-cluster").exists());
        values.args.pop();
        for link in [shooter.join("Saved"), win_shooter.join("Mods")] {
            let missing = root.join("missing-target");
            symlink(&missing, &link).unwrap();
            let error = values.mounts().err().unwrap();
            assert!(error.to_string().contains(link.to_str().unwrap()));
            assert!(!missing.exists());
            fs::remove_file(link).unwrap();
        }
    }

    #[test]
    fn p5_wa_probe_rejects_a_hidden_path_and_an_absent_ca_bundle() {
        let root = TestDir::new("runner-probe");
        fs::create_dir(&*root).unwrap();
        let saved = root.join("saved");
        let bundle = root.join("roots.pem");
        fs::create_dir(&saved).unwrap();
        let mut mounts = Mounts::default();
        mounts.add(&saved, None).unwrap();
        let probe = |hash| {
            let mut command = Command::new("/usr/bin/env");
            mounts.probe_args(&mut command, &bundle, &bundle, hash);
            command.output().unwrap()
        };
        assert!(ca_bundle_hash(&bundle).is_err());
        assert!(!probe("").status.success());
        fs::write(&bundle, format!("{CERT_HEADER}\n")).unwrap();
        let hash = ca_bundle_hash(&bundle).unwrap();
        assert!(probe(&hash).status.success());
        assert!(!probe("unexpected-sha256").status.success());
        let mut readonly = Mounts::default();
        readonly.add_runner(&saved).unwrap();
        let mut command = Command::new("/usr/bin/env");
        readonly.probe_args(&mut command, &bundle, &bundle, &hash);
        let result = command.output().unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("writable inside the container"));
        fs::rename(&saved, root.join("hidden")).unwrap();
        fs::create_dir(&saved).unwrap();
        let result = probe(&hash);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("cannot see the host path"));
    }

    #[test]
    fn p5_wa_game_zone_uses_valid_tzdata_names_and_falls_back_to_utc() {
        use std::os::unix::fs::symlink;

        let root = TestDir::new("game-zone");
        let database = root.join("zoneinfo");
        let localtime = root.join("localtime");
        let timezone = root.join("timezone");
        fs::create_dir_all(database.join("Australia")).unwrap();
        for zone in ["Australia/Brisbane", "UTC"] {
            fs::copy(Path::new(ZONEINFO).join(zone), database.join(zone)).unwrap();
        }
        symlink(database.join("Australia/Brisbane"), &localtime).unwrap();
        let zone = |tz| game_zone(tz, &localtime, &timezone, &database);
        assert_eq!(zone(None), "Australia/Brisbane");
        assert_eq!(zone(Some(":Australia/Brisbane")), "Australia/Brisbane");
        let file = localtime.to_str().unwrap();
        let colon_file = format!(":{file}");
        assert_eq!(zone(Some(&colon_file)), "Australia/Brisbane");
        assert_eq!(zone(Some(file)), "Australia/Brisbane");
        fs::remove_file(&localtime).unwrap();
        fs::copy(database.join("Australia/Brisbane"), &localtime).unwrap();
        assert_eq!(zone(Some(&colon_file)), "Australia/Brisbane");
        fs::remove_file(&localtime).unwrap();
        fs::write(&timezone, "Australia/Brisbane\n").unwrap();
        assert_eq!(zone(None), "Australia/Brisbane");
        fs::write(&timezone, "Australia/Nowhere\n").unwrap();
        assert_eq!(zone(None), "UTC");
    }

    #[test]
    fn p5_wa_direct_start_reads_a_launch_with_the_one_shots_consumed() {
        let root = TestDir::new("game-one-shot");
        fs::create_dir(&*root).unwrap();
        let files = GameFiles::open(&root, "river", true).unwrap();
        let server = Server {
            folder: root.display().to_string(),
            wipe_tinker_exploit: true,
            clear_item_traits: true,
            extra_args: "-ForceWipeTinkerExploitNoDinos -custom".into(),
            ..Default::default()
        };
        let line = crate::launch::arguments(&crate::launch::for_start(&server, true));
        let values = Launch::new(&server, &line, Generation::pinned(&root), false).unwrap();
        files.write_json("json", &values).unwrap();
        assert!(values.args.iter().any(|arg| arg == ONE_SHOTS[0]));
        assert_eq!(values.keep_next_launch(&files).unwrap().as_deref(), Some(line.as_str()));
        let next = Launch::read(&files).unwrap();
        for one_time in [ONE_SHOTS[0], ONE_SHOTS[2], "-ForceRespawnDinos"] {
            assert!(!next.args.iter().any(|arg| arg == one_time));
            assert!(!next.line.split(' ').any(|arg| arg == one_time));
        }
        assert!(next.args.iter().any(|arg| arg == ONE_SHOTS[1]));
        assert!(next.args.iter().any(|arg| arg == "-custom"));
        let recurring = crate::launch::for_start(&server, true);
        let mut recurring = Launch::new(&recurring, &line, Generation::pinned(&root), false).unwrap();
        recurring.remove_one_shots();
        assert!(recurring.args.iter().any(|arg| arg == "-ForceRespawnDinos"));
        assert!(next.keep_next_launch(&files).unwrap().is_none());
        let mut previous = values.clone();
        previous.one_shots_pending = false;
        previous.drop_spent_one_shots(&files).unwrap();
        assert!(previous.keep_next_launch(&files).unwrap().is_none());
        assert!(!previous.args.iter().any(|arg| arg == ONE_SHOTS[0]));
        // A record still pending keeps its switches until the runner has them.
        let mut pending = values.clone();
        pending.drop_spent_one_shots(&files).unwrap();
        assert!(pending.args.iter().any(|arg| arg == ONE_SHOTS[0]));
        crate::steam::mark_repair(&values.install).unwrap();
        assert!(next.require_complete_install().unwrap_err().to_string().contains("needs repair"));
        crate::steam::clear_repair(&values.install).unwrap();
        next.require_complete_install().unwrap();
    }

    #[test]
    fn p5_wa_recovered_launch_is_written_even_without_the_invocation_file() {
        let root = TestDir::new("game-recovered");
        fs::create_dir(&*root).unwrap();
        let files = GameFiles::open(&root, "river", true).unwrap();
        let server = Server {
            folder: root.display().to_string(),
            ..Default::default()
        };
        let line = "TheIsland_WP?AltSaveDirectoryName=a/b -ForceClearItemTraits";
        assert!(Launch::read(&files).is_err());
        assert!(files.read_json::<Invocation>("run").is_err());
        write_recovered_record(&files, &server, line, false, false).unwrap();
        let next = Launch::read(&files).unwrap();
        assert_eq!(
            next.world.unwrap(),
            root.join("ShooterGame/Saved/a/b/TheIsland_WP/TheIsland_WP.ark")
        );
        assert!(!next.args.iter().any(|arg| arg == "-ForceClearItemTraits"));
        assert!(!next.guessed);
        // One rebuilt from settings is kept as a guess, never read back as the run's own line.
        files.write("json", b"{}").unwrap();
        write_recovered_record(&files, &server, line, true, false).unwrap();
        assert!(Launch::read(&files).unwrap().guessed);
    }

    #[test]
    fn p5b_one_shots_count_as_given_only_once_the_runner_has_them() {
        let root = TestDir::new("game-given");
        fs::create_dir(&*root).unwrap();
        let files = GameFiles::open(&root, "river", true).unwrap();
        let server = Server {
            folder: root.display().to_string(),
            clear_item_traits: true,
            ..Default::default()
        };
        let line = crate::launch::arguments(&server);
        let record = Launch::new(&server, &line, Generation::pinned(&root), false).unwrap();
        files.write_json("json", &record).unwrap();
        let given = || Launch::read(&files).is_ok_and(|record| !record.one_shots_pending);
        assert!(!given(), "written by the Hub, not yet given to a runner");
        record.keep_next_launch(&files).unwrap();
        assert!(given());
    }

    #[test]
    fn p5_wc_adoption_reports_an_offline_save_failure_once() {
        let id = "p5-wc-offline-save";
        fs::create_dir_all(crate::config::data_dir()).unwrap();
        let files = GameFiles::for_profile(id, true).unwrap();
        let game = ProcessIdentity::capture(std::process::id() as libc::pid_t).unwrap().unwrap().0;
        files
            .write_json(
                "outcome",
                &StopOutcome {
                    invocation: crate::config::new_id(),
                    game,
                    requested: true,
                    result: StopResult::NotSaved,
                },
            )
            .unwrap();
        let config = || crate::config::Config {
            servers: vec![Server {
                endpoint: id.into(),
                ..Default::default()
            }],
            no_save: true,
            ..Default::default()
        };
        let note = |engine: &crate::engine::Engine| {
            engine.live()[0]
                .log
                .iter()
                .any(|line| line.contains("The world was not saved before the game unit stopped"))
        };
        let first = crate::engine::Engine::new(config(), false);
        first.adopt_running();
        assert!(note(&first));
        let second = crate::engine::Engine::new(config(), false);
        second.adopt_running();
        assert!(!note(&second));
    }

    #[test]
    fn p5_wc_unit_helper_ignores_a_game_outside_its_unit() {
        let root = TestDir::new("unit-helper-game");
        let id = "p5-wc-helper-game";
        let server = Server {
            endpoint: id.into(),
            folder: root.display().to_string(),
            ..Default::default()
        };
        let program = server.server_exe();
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::copy("/usr/bin/python3", &program).unwrap();

        fs::create_dir_all(crate::config::data_dir()).unwrap();
        let files = GameFiles::for_profile(id, true).unwrap();
        // A record left by an earlier run of this test would make the profile a unit start already.
        let _ = fs::remove_file(files.path.join(files.name("run")));
        let helper = Process::open(std::process::id()).unwrap();
        let identity = ProcessIdentity::capture(helper.pid() as libc::pid_t).unwrap().unwrap().0;
        let lookup = || {
            let loader = (helper.pid(), helper.created().unwrap());
            crate::engine::game_of_loader((loader, Vec::new(), String::new()), &server).map(|game| game.pid())
        };
        let mut child = Command::new(program)
            .args(["-IS", "-c", "import time; time.sleep(30)"])
            .spawn()
            .unwrap();
        let outside_unit = lookup();
        let write = files.write_json(
            "run",
            &serde_json::json!({
                "id": "test-run", "helper": identity, "process": null, "old_log": null,
            }),
        );
        let from_unit = lookup();
        let _ = child.kill();
        child.wait().unwrap();
        write.unwrap();
        assert_eq!(outside_unit, Some(child.id()));
        assert_eq!(from_unit, None);
    }

    #[test]
    fn p5_wc_stop_note_matches_the_startup_helper() {
        let root = TestDir::new("game-stop-helper");
        fs::create_dir(&*root).unwrap();
        let files = GameFiles::open(&root, "river", true).unwrap();
        let helper = Process::open(std::process::id()).unwrap();
        let identity = ProcessIdentity::capture(helper.pid() as libc::pid_t).unwrap().unwrap().0;
        files
            .write_json(
                "run",
                &serde_json::json!({
                    "id": "this-run", "helper": identity, "process": null, "old_log": null,
                }),
            )
            .unwrap();
        files.note("previous-run").unwrap();
        assert!(!read_stop_state(&files, &helper).asked);
        files.note("this-run").unwrap();
        assert!(read_stop_state(&files, &helper).asked);
    }

    #[test]
    fn p5_wa_stop_falls_back_to_the_live_cgroup_identity_and_reports_save_failure() {
        let root = TestDir::new("game-stop-identity");
        fs::create_dir(&*root).unwrap();
        let files = GameFiles::open(&root, "river", true).unwrap();
        let pid = std::process::id();
        let game = Process::open(pid).unwrap();
        let group = GameCgroup::of_process(pid as libc::pid_t).unwrap();
        let (identity, _) = ProcessIdentity::capture(pid as libc::pid_t).unwrap().unwrap();
        let mut run = Invocation {
            id: "live".into(),
            process: Some(identity.clone()),
            game_file: None,
            helper: None,
            old_log: None,
            active_line: None,
        };
        let replaced = root.join("RenamedServer.exe");
        // In a PID namespace (including WSL) the live cgroup can have hidden members.
        // With no verified identity, an incomplete process list must fail closed.
        let hidden = group.members().unwrap().hidden != 0;
        let assert_no_match = |result: io::Result<Option<Process>>| {
            if hidden {
                assert!(matches!(result, Err(error) if error.to_string().contains("uniquely identified")));
            } else {
                assert!(result.unwrap().is_none());
            }
        };
        assert_no_match(get_game(&group, &replaced));
        assert_eq!(game_to_stop(&group, Some(&replaced), Some(&run)).unwrap().unwrap().pid(), pid);
        fs::write(root.join("cgroup.procs"), format!("{pid}\n")).unwrap();
        assert!(game_to_stop(&GameCgroup::at(&*root), Some(&replaced), Some(&run))
            .unwrap()
            .is_none());
        let ProcessIdentity::LinuxV1 { start_time, .. } = run.process.as_mut().unwrap();
        *start_time += 1;
        assert_no_match(game_to_stop(&group, Some(&replaced), Some(&run)));

        let mut outcome = StopOutcome {
            invocation: "live".into(),
            game: identity.clone(),
            requested: true,
            result: StopResult::Saving(identity),
        };
        outcome.write(&files);
        assert!(read_stop_state(&files, &game).waiting);
        outcome.result = StopResult::NotSaved;
        outcome.write(&files);
        assert_eq!(fs::metadata(root.join("games/river.outcome")).unwrap().mode() & 0o7777, 0o600);
        let status = read_stop_state(&files, &game);
        assert!(status.asked && status.not_saved && !status.waiting);
        outcome.game = run.process.unwrap();
        outcome.write(&files);
        assert!(!read_stop_state(&files, &game).not_saved);
    }

    #[test]
    fn runner_environment_contains_only_the_pinned_values() {
        let record = record(Path::new("/fixture"));
        let command = record.runner(":4", Path::new("/fixture/auth"));
        let expected = BTreeMap::from([
            ("HOME", "/fixture/home"),
            ("PATH", "/usr/bin:/bin"),
            ("LANG", "C.UTF-8"),
            ("TZ", "Australia/Brisbane"),
            ("DISPLAY", ":4"),
            ("XAUTHORITY", "/fixture/auth"),
            ("XDG_DATA_HOME", "/fixture/generation/xdg"),
            ("WINEPREFIX", "/fixture/prefix"),
            ("PROTONPATH", "/fixture/generation/proton"),
            ("GAMEID", "umu-2430930"),
            ("PROTON_VERB", "run"),
            ("PROTONFIXES_DISABLE", "1"),
            ("PROTON_USE_XALIA", "0"),
            ("UMU_RUNTIME_UPDATE", "0"),
            ("UMU_HTTP_RETRIES", "0"),
            ("UMU_HTTP_TIMEOUT", "2"),
            ("PRESSURE_VESSEL_BWRAP", "/usr/bin/bwrap"),
            ("PRESSURE_VESSEL_SHARE_HOME", "0"),
            ("PRESSURE_VESSEL_HOME", "/fixture/home"),
            ("WINEDLLOVERRIDES", "steamclient64="),
            ("STEAM_COMPAT_INSTALL_PATH", "/fixture"),
        ]);
        let actual = command
            .get_envs()
            .map(|(key, value)| (key.to_str().unwrap(), value.unwrap().to_str().unwrap()))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(actual, expected);
        assert_eq!(command.get_program(), "/fixture/generation/tools/umu/umu-run");
        assert_eq!(command.get_current_dir(), Some(Path::new("/fixture/Win64")));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["/fixture/Win64/ArkAscendedServer.exe", "TheIsland_WP?Port=7777", "-servergamelog"],
        );
    }

    #[test]
    fn a_cgroup_that_cannot_be_read_is_no_proof_wine_server_ended() {
        let root = TestDir::new("p5-wine-server");
        assert!(wine_server_running(&GameCgroup::at(root.join("no-such-cgroup"))));
    }

    #[test]
    fn xauthority_is_one_family_wild_entry_with_a_sixteen_byte_cookie() {
        let cookie = *b"1234567890123456";
        assert_eq!(
            authority_bytes(&cookie),
            [b"\xff\xff\0\0\0\0\0\x12".as_slice(), b"MIT-MAGIC-COOKIE-1", b"\0\x10", &cookie].concat(),
        );
    }

    #[test]
    fn stop_decisions_require_the_current_invocation_and_its_loading_log() {
        let root = TestDir::new("game-stop");
        fs::create_dir(&*root).unwrap();
        let files = GameFiles::open(&root, "river", true).unwrap();
        let mut run = Invocation {
            id: "old".into(),
            process: None,
            game_file: None,
            helper: None,
            old_log: None,
            active_line: None,
        };
        assert!(!files.noted("old"));
        files.note("old").unwrap();
        assert!(files.noted("old"));
        assert!(!files.noted("new"));
        assert!(!note_matches(b"", ""));
        assert!(requested_stop(Some("success"), Some("42")));
        for inputs in [
            (Some("exit-code"), Some("42")),
            (Some("success"), None),
            (Some("success"), Some("0")),
        ] {
            assert!(!requested_stop(inputs.0, inputs.1));
        }
        fs::write(root.join("cgroup.procs"), "").unwrap();
        let values = record(&root);
        let group = GameCgroup::at(&*root);
        assert!(get_game(&group, &values.game).unwrap().is_none());
        assert!(end_leftovers(&group, 0).is_ok());
        assert!(!still_loading(&values.log, &run));
        fs::write(&values.log, "Log file open, startup\n").unwrap();
        assert!(still_loading(&values.log, &run));
        run.old_log = log_mark(&values.log).unwrap();
        assert!(!still_loading(&values.log, &run));
        run.old_log = None;
        fs::write(
            &values.log,
            "Log file open, startup\nServer has completed startup and is now advertising for join\n",
        )
        .unwrap();
        assert!(!still_loading(&values.log, &run));
    }

    #[test]
    fn save_confirmation_requires_consecutive_equal_readings_without_a_journal() {
        let root = TestDir::new("game-world");
        fs::create_dir(&*root).unwrap();
        let world = root.join("map.ark");
        let journal = root.join("map.ark-journal");
        fs::write(&world, "first").unwrap();
        let before = world_stamp(&world);
        let mut previous = None;
        assert!(!settled_world(&world, before, &mut previous));
        fs::write(&world, "changed").unwrap();
        assert!(!settled_world(&world, before, &mut previous));
        fs::write(&journal, "").unwrap();
        assert!(!settled_world(&world, before, &mut previous));
        fs::remove_file(journal).unwrap();
        assert!(!settled_world(&world, before, &mut previous));
        assert!(settled_world(&world, before, &mut previous));
    }

    #[test]
    fn refuses_an_active_unit_leftovers_or_an_uninstalled_runner() {
        let root = TestDir::new("game-busy");
        fs::create_dir(&*root).unwrap();
        let name = unit("river").unwrap();
        assert!(start_allowed(&name, "active", None, true)
            .unwrap_err()
            .to_string()
            .contains("already active"));
        assert!(start_allowed(&name, "inactive", None, false)
            .unwrap_err()
            .to_string()
            .contains("fetch the game runner"));
        fs::write(root.join("cgroup.procs"), "42\n").unwrap();
        assert!(start_allowed(&name, "failed", Some(GameCgroup::at(&*root)), true)
            .unwrap_err()
            .to_string()
            .contains("process 42"));
        fs::write(root.join("cgroup.procs"), "").unwrap();
        fs::write(root.join("cgroup.events"), "populated 0\n").unwrap();
        assert!(start_allowed(&name, "inactive", Some(GameCgroup::at(&*root)), true).is_ok());
    }
}
