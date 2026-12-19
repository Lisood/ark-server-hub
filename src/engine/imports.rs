//! Adding servers: new ones, and those another manager or an install already has.
use super::*;
use crate::notices::Tone;
use crate::paths::host::{self, Key};
use std::thread::JoinHandle;

/// An explicit path is on the host. With no path, use the manager's local Windows settings.
#[derive(Clone, Debug, Hash)]
pub enum ManagerImport {
    ArkAsm { path: Option<PathBuf>, servers: bool },
    AsaDedicatedManager(Option<PathBuf>),
}

#[derive(Clone, PartialEq)]
pub struct ManagerPreview {
    pub settings: &'static str,
    pub servers: Vec<String>,
    pub unmapped: Vec<String>,
    pub details: Vec<String>,
    pub(crate) custom_backups: bool,
    pub(crate) fingerprint: [u8; 32],
}

#[derive(Clone, PartialEq)]
pub struct FileImportPreview {
    pub source: PathBuf,
    pub problem: Option<String>,
    pub details: String,
    pub(crate) fingerprint: [u8; 32],
}

fn arkasm_source(path: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = path {
        crate::import::check_host_path(path)?;
        Ok(path.to_path_buf())
    } else {
        crate::arkasm_db::on_this_pc().ok_or_else(|| {
            let Some(home) = crate::arkasm_db::home() else {
                return "ArkASM's settings weren't found on this host. Choose its settings file instead.".into();
            };
            let database = home.join("Arkasm.db");
            if database.is_file() {
                if let Err(error) = crate::arkasm_db::read(&database) {
                    return error;
                }
            }
            "ArkASM's folder is here, but none of its settings files could be read. Choose a settings file instead.".into()
        })
    }
}

fn arkasm_servers(settings: &serde_json::Value) -> Vec<(String, PathBuf)> {
    let get = crate::arkasm_db::get;
    let root = get(settings, "AllServersFolder").as_str().unwrap_or_default().trim();
    let leaf = get(settings, "ServerFilesFolderName").as_str().unwrap_or_default();
    if crate::import::foreign_path(Path::new(leaf)) {
        return Vec::new();
    }
    crate::arkasm_db::server_folders(Path::new(root), leaf)
        .into_iter()
        .map(|folder| {
            let name = folder
                .parent()
                .and_then(Path::file_name)
                .map_or_else(|| "Server".into(), |name| name.to_string_lossy().into_owned());
            (name, folder)
        })
        .collect()
}

fn check_asadm_source(home: &Path) -> Result<(), String> {
    crate::import::check_host_path(home)?;
    if !home.join("profils.json").is_file() && !home.join("config.json").is_file() {
        return Err("ASADedicatedManager's settings weren't found there. Its folder holds profils.json.".into());
    }
    if let Some(problem) = crate::asadm::problem(home) {
        return Err(problem.into());
    }
    Ok(())
}

fn asadm_source(path: Option<&Path>) -> Result<PathBuf, String> {
    path.map(Path::to_path_buf)
        .or_else(crate::asadm::home)
        .ok_or_else(|| "ASADedicatedManager's settings weren't found on this host. Choose its folder instead.".into())
}

fn mapping_message(paths: &[String]) -> String {
    if paths.is_empty() {
        String::new()
    } else {
        format!(" Map these paths before importing the affected items: {}.", paths.join(", "))
    }
}

struct Batch {
    preview: ManagerPreview,
    settings: serde_json::Value,
    servers: Vec<Server>,
    present: usize,
    unread: Vec<String>,
    moved: Vec<String>,
    left_out: usize,
    app: crate::config::Config,
    notices: Vec<String>,
}

fn check_revision(expected: Option<[u8; 32]>, actual: [u8; 32]) -> Result<(), String> {
    if expected.is_some_and(|old| old != actual) {
        return Err("Settings changed after preview. Review the import again.".into());
    }
    Ok(())
}

/// The longest name an imported server is given.
const MOST_NAME: usize = 64;

/// Adds what an import left out to its message.
fn with_skipped(mut message: String, skipped: &[&str]) -> String {
    if !skipped.is_empty() {
        message += &format!(" Not taken: {}.", skipped.join(", "));
    }
    message
}

/// Says which ports an import moved.
fn with_moved(mut message: String, moved: &[String]) -> String {
    if !moved.is_empty() {
        message += &format!(" Ports changed to keep clear of others: {}.", moved.join("; "));
    }
    message
}

/// Names the servers an import left out because their GameUserSettings.ini couldn't be read.
fn with_unread(mut message: String, unread: &[String]) -> String {
    if !unread.is_empty() {
        message += &format!(
            " Not added, as GameUserSettings.ini couldn't be read: {}. Close anything using it and import again.",
            unread.join("; ")
        );
    }
    message
}

/// Never install the unfiltered source, even if verification or the final write fails.
fn install_user_settings(server: &Server, source: &Path, bytes: Vec<u8>, backed_up: &HashSet<Key>) -> io::Result<()> {
    let settings = server.ini_dir().join("GameUserSettings.ini");
    let verify = || crate::paths::reject_reparse_beneath(&settings, Path::new(&server.folder));
    verify()?;
    let before = crate::ini::read_text(&settings)?;
    let copied = crate::ini::decode_ansi(&bytes)?;
    let kept = launch::without_foreign_admin_list(copied.clone(), &before, server);
    let unchanged = kept == copied;
    let clean = if unchanged { bytes } else { crate::ini::encode_like(&bytes, &kept) };
    fs::create_dir_all(server.ini_dir())?;
    crate::config::atomic_write_once(&settings, &clean, backed_up.contains(&host::key(&settings)), verify)?;
    if unchanged {
        if let Ok(time) = fs::metadata(source).and_then(|meta| meta.modified()) {
            let _ = OpenOptions::new()
                .write(true)
                .open(&settings)
                .and_then(|file| file.set_modified(time));
        }
    }
    Ok(())
}

/// Whether a copy into the server at `folder` may replace `target`. Files of the server's own data,
/// as `files_a_copy_replaces` finds them, only when `backed_up` holds them (by host path key), as one that
/// turned up after the backup began would otherwise be lost.
pub(super) fn import_may_replace(folder: &Path, backed_up: &HashSet<Key>, target: &Path) -> bool {
    !own_data(folder, target) || backed_up.contains(&host::key(target))
}

/// Whether `path` in the server at `folder` lies in a folder of the game's that Check files or the mod
/// list brings back, or of logs and crash dumps, so a copy may replace what's there without a backup.
fn game_tree(folder: &Path, path: &Path) -> bool {
    let game = folder.join("ShooterGame");
    let saved = game.join("Saved");
    let trees = [
        folder.join("Engine"),
        folder.join("steamapps"),
        game.join("Content"),
        game.join("Binaries").join("Win64").join("ShooterGame").join("Mods"),
        saved.join("Logs"),
        saved.join("Crashes"),
    ];
    trees.iter().any(|tree| contains_folder(tree, path))
}

/// Whether the file `target` in the server at `folder` is the operator's own: anything outside the game's
/// folders but the programs beside the server program, and in ShooterGame/Plugins anything but programs
/// and packed game data. That takes in the saved data, the lists beside the server program, and plugins
/// with their settings and databases, wherever they sit.
fn own_data(folder: &Path, target: &Path) -> bool {
    let win64 = folder.join("ShooterGame").join("Binaries").join("Win64");
    let ends = |exts: &[&str]| {
        target.extension().is_some_and(|actual| {
            exts.iter().any(|ext| {
                if cfg!(windows) {
                    actual.eq_ignore_ascii_case(ext)
                } else {
                    actual == *ext
                }
            })
        })
    };
    let program = target.parent().is_some_and(|parent| host::key(parent) == host::key(&win64)) && ends(&["exe", "dll", "pdb"]);
    let plugin_binary =
        contains_folder(&folder.join("ShooterGame").join("Plugins"), target) && ends(&["exe", "dll", "pdb", "pak", "ucas", "utoc"]);
    !program && !plugin_binary && !game_tree(folder, target)
}

/// The files of a server's own data in `folder` that copying `source` over it, leaving out `skip`,
/// replaces, as `own_data` tells them: every file the copy would actually overwrite, wherever it sits,
/// but game files and mods, as Check files and the mod list bring them back, and logs and crash dumps.
pub(super) fn files_a_copy_replaces(source: &Path, folder: &Path, skip: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    // Walks as `steam::copy_folder` plans the copy: folders in `leave_out` (any case) are skipped, links aren't followed.
    fn replaced(root: &Path, from: &Path, to: &Path, leave_out: &[PathBuf], found: &mut Vec<PathBuf>) -> io::Result<()> {
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let (source, target) = (entry.path(), to.join(entry.file_name()));
            if steam::excluded_from_copy(&source, entry.file_type()?.is_file(), leave_out)
                || steam::managed_copy_target(&target, entry.file_type()?.is_file())?
            {
                continue;
            }
            if entry.file_type()?.is_dir() {
                // The game's own folders are big and never backed up, so they aren't walked.
                if !game_tree(root, &target) {
                    replaced(root, &source, &target, leave_out, found)?;
                }
            } else if target.is_file() && own_data(root, &target) {
                found.push(target);
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    let mut leave_out = skip.to_vec();
    leave_out.push(source.join("steamapps"));
    replaced(folder, source, folder, &leave_out, &mut found)?;
    Ok(found)
}

fn source_files(source: &Path) -> Result<(FileImportPreview, crate::import::Settings), String> {
    let settings = crate::import::Settings::read(source, crate::import::Source::Auto)?;
    let paths = settings.unmapped();
    let problem = (!paths.is_empty()).then(|| mapping_message(&paths).trim().to_owned());
    let mut profile = Server {
        folder: source.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let fingerprint = crate::import::read_install(&mut profile, &settings)?;
    if !settings.has_map() {
        profile.map = "Map unknown".into();
    }
    let mut details = format!(
        "Source settings (defaults shown for missing values): {}. The destination backup root stays unchanged.",
        crate::import::summary(&profile, false)
    );
    if settings.recovered {
        details.push_str(", Recovered Settings.config.lastgood");
    }
    if !settings.has_map() {
        details.push_str(", No manager map found, destination map stays");
    }
    Ok((
        FileImportPreview {
            source: source.to_owned(),
            problem,
            fingerprint,
            details,
        },
        settings,
    ))
}
impl Engine {
    pub fn import_progress(&self) -> Option<&'static str> {
        *lock(&self.import_progress)
    }

    fn begin_import(&self, progress: &'static str) -> Result<(), String> {
        let mut active = lock(&self.import_progress);
        if active.is_some() {
            return Err("An import is already running. Wait for it to finish.".into());
        }
        *active = Some(progress);
        Ok(())
    }

    fn run_import(
        self: &Arc<Self>,
        copy: Option<(usize, Server)>,
        report: Option<std::sync::mpsc::Sender<bool>>,
        work: impl FnOnce(&Engine) -> Result<String, String> + Send + 'static,
    ) -> Result<JoinHandle<()>, String> {
        let engine = self.clone();
        let worker = std::thread::Builder::new().name("server-import".into()).spawn({
            let copy = copy.clone();
            move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    #[cfg(test)]
                    if let Some(wait) = lock(&engine.before_import).take() {
                        wait();
                    }
                    work(&engine)
                }))
                .unwrap_or_else(|_| Err("The import stopped unexpectedly. Check what came across before retrying.".into()));
                if let Some(report) = &report {
                    let _ = report.send(result.is_ok());
                }
                let (tone, message) = match result {
                    Ok(message) => (Tone::Good, message),
                    Err(message) => (Tone::Bad, message),
                };
                engine.notify(copy.as_ref().map(|(_, server)| server), tone, &message);
                engine.toast_only_with(tone, &message);
                if let Err(error) = engine.save_notices() {
                    engine.toast_error(format!("The import result could not be saved to notices: {error}"));
                }
                let mut active = lock(&engine.import_progress);
                if let Some((index, _)) = copy {
                    engine.set_stopped(index);
                }
                *active = None;
            }
        });
        worker.map_err(|error| {
            if let Some((index, _)) = copy {
                self.set_stopped(index);
            }
            *lock(&self.import_progress) = None;
            format!("The import could not start: {error}")
        })
    }

    #[cfg(test)]
    pub fn add_server(&self, server: Server) -> usize {
        let mut config = self.config();
        let (index, _) = Self::append_server(&mut config, server);
        self.live().push(Live::default());
        index
    }

    fn append_server(config: &mut crate::config::Config, mut server: Server) -> (usize, String) {
        server.tab_order = config.servers.iter().map(|s| s.tab_order + 1).max().unwrap_or(0);
        let endpoint = crate::config::new_id();
        server.endpoint = endpoint.clone();
        server.inherited_cluster_dir.clone_from(&config.default_cluster_dir);
        config.servers.push(server);
        (config.servers.len() - 1, endpoint)
    }

    /// Publish the row and allow installation only after the exact profile is on disk.
    pub(crate) fn add_saved_server(&self, server: Server) -> Result<(usize, String), String> {
        self.save_additions(false, |config| Self::append_server(config, server))
    }

    /// Keep the original and publish the entire batch in one save turn. A failed final write
    /// must not activate imported credentials or leave unsaved rows for a later save to pick up.
    fn save_additions<T>(&self, manager: bool, apply: impl FnOnce(&mut crate::config::Config) -> T) -> Result<T, String> {
        let turn = lock(&self.save_lock);
        let mut config = self.config();
        if manager {
            self.keep_before_import(&config)?;
        }
        let mut next = config.clone();
        let result = apply(&mut next);
        next.forget_replaced();
        self.write_config_in_turn(&turn, &next)
            .and_then(crate::config::SaveOutcome::require_persisted)
            .map_err(|error| {
                if manager {
                    format!("The imported settings could not be saved. Nothing changed. {error}")
                } else {
                    format!("The server couldn't be saved. Check the settings folder and try again. {error}")
                }
            })?;
        if config.update_test_releases != next.update_test_releases {
            self.invalidate_app_check(None);
        }
        let added = config.servers.len()..next.servers.len();
        *config = next;
        self.live().extend(added.map(|_| Live::default()));
        Ok(result)
    }

    /// Saves the settings in use and puts them into the settings history, so an import that replaces some
    /// of them can be undone. When this fails nothing has been changed.
    fn keep_before_import(&self, config: &crate::config::Config) -> Result<(), String> {
        #[cfg(test)]
        if let Some(target) = lock(&self.test_settings_target).clone() {
            return config
                .save_for_test(&target)
                .and_then(crate::config::SaveOutcome::require_persisted)
                .and_then(|_| crate::config::Config::keep_current_copy_at(&target))
                .map_err(|e| e.to_string());
        }
        config
            .save()
            .and_then(crate::config::SaveOutcome::require_persisted)
            .map_err(|e| format!("Your current settings couldn't be saved first, so nothing changed: {e}"))?;
        crate::config::Config::keep_current_copy().map_err(|e| format!("Your current settings couldn't be kept, so nothing changed: {e}"))
    }

    /// A name for an imported server: no control characters, not very long, and not one a server here already has.
    fn free_name(config: &crate::config::Config, wanted: &str) -> String {
        let clean: String = wanted
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(MOST_NAME)
            .collect();
        let base = Some(clean.trim()).filter(|n| !n.is_empty()).unwrap_or("Server").to_string();
        let taken = |name: &str| config.servers.iter().any(|s| s.name.trim().to_lowercase() == name.to_lowercase());
        (1..)
            .map(|n| if n == 1 { base.clone() } else { format!("{base} {n}") })
            .find(|name| !taken(name))
            .unwrap_or_default()
    }

    /// Adds the install at `folder` as a server named `name`, with what its own files say. A GameUserSettings.ini
    /// that can't be read leaves it out, naming it, as its passwords would come in blank.
    /// The ports changed to keep clear of the other servers', in words.
    #[cfg(test)]
    pub(super) fn adopt(&self, name: &str, folder: &Path) -> Result<Vec<String>, String> {
        let mut server = Server {
            name: Self::free_name(&self.config(), name),
            folder: folder.to_string_lossy().into_owned(),
            ..Server::default()
        };
        (server.port, server.rcon_port) = self.config().free_ports();
        crate::import::adopt_install(&mut server).map_err(|error| format!("{name} ({error})"))?;
        let moved = self.config().settle_ports(&mut server);
        if server.session_name.trim().is_empty() {
            server.session_name.clone_from(&server.name);
        }
        self.add_server(server);
        Ok(moved)
    }

    /// Whether a server here has its install at, in or around `folder`. The disk is read with the settings let go.
    fn has_install(&self, folder: &Path) -> bool {
        let installs: Vec<String> = self.config().servers.iter().map(|s| s.folder.clone()).collect();
        installs.iter().any(|install| overlaps(install, folder))
    }

    fn prepare_manager(&self, request: &ManagerImport) -> Result<Batch, String> {
        use crate::import::{Fingerprint, Settings, Source};
        let mut hash = Fingerprint::new();
        let mut details = Vec::new();
        let mut notices = Vec::new();
        let mut left_out = 0;
        let (label, source, settings, folders, mut unmapped) = match request {
            ManagerImport::ArkAsm { path, servers } => {
                let path = arkasm_source(path.as_deref())?;
                hash.add(path.as_os_str().as_encoded_bytes());
                let data = crate::arkasm_db::read(&path)?;
                let folders = if *servers { arkasm_servers(&data) } else { Vec::new() };
                let paths = crate::arkasm_db::unmapped(&data, *servers);
                if *servers && folders.is_empty() {
                    details.push("No server folders found. Only application settings will change.".into());
                }
                ("ArkASM app settings and scheduled messages", Source::Ark, data, folders, paths)
            }
            ManagerImport::AsaDedicatedManager(home) => {
                let home = asadm_source(home.as_deref())?;
                check_asadm_source(&home)?;
                hash.add(home.as_os_str().as_encoded_bytes());
                let list = crate::import::read_json(&home.join("profils.json"), true)?;
                let web = crate::import::read_json(&home.join("config.json"), false)?;
                hash.add(&serde_json::to_vec(&list).map_err(|e| e.to_string())?);
                let (folders, omitted, paths) = crate::asadm::listed(list.as_ref(), &mut notices);
                details.extend(notices.iter().cloned());
                left_out = omitted;
                (
                    "ASADedicatedManager web port and first available Discord bot",
                    Source::Asa,
                    web.unwrap_or_default(),
                    folders,
                    paths,
                )
            }
        };
        hash.add(&serde_json::to_vec(&settings).map_err(|e| e.to_string())?);
        let mut planned = self.config().clone();
        let before = planned.servers.len();
        let mut app = crate::config::Config {
            web_port: planned.web_port,
            discord_token: planned.discord_token.clone(),
            status_channel: planned.status_channel.clone(),
            ..Default::default()
        };
        hash.add(
            &serde_json::to_vec(&(
                &planned.discord_token,
                &planned.status_channel,
                planned.web_port,
                planned.dynamic_port,
            ))
            .map_err(|e| e.to_string())?,
        );
        if source == Source::Asa {
            crate::asadm::apply_app(&mut app, Some(&settings), std::iter::empty());
            if app.web_port != planned.web_port && (app.web_port == planned.dynamic_port || planned.server_uses_port(app.web_port)) {
                details.push(format!("Web port {} is in use. Keeping {}.", app.web_port, planned.web_port));
            } else {
                planned.web_port = app.web_port;
            }
        } else {
            let found = crate::arkasm_db::look(&settings, matches!(request, ManagerImport::ArkAsm { path: None, .. }));
            let skipped = crate::arkasm_db::apply_found(&mut planned, &settings, &found);
            if !skipped.is_empty() {
                details.push(format!("Skipping {}", skipped.join(", ")));
            }
            details.push(format!(
                "Web port {}, live settings port {}",
                planned.web_port, planned.dynamic_port
            ));
        }

        let mut present = 0;
        let mut moved = Vec::new();
        let mut unread = Vec::new();
        for (name, folder) in folders {
            let data = Settings::read(&folder, source).map_err(|why| format!("{name}: {why}"))?;
            hash.add(folder.as_os_str().as_encoded_bytes());
            hash.add(&serde_json::to_vec(&data.profile).map_err(|e| e.to_string())?);
            if source == Source::Asa {
                crate::asadm::apply_app(&mut app, None, data.profile.iter());
            }
            let paths = data.unmapped();
            if !paths.is_empty() {
                unmapped.extend(paths.into_iter().map(|p| format!("{name} — {p}")));
                continue;
            }
            if let Some(existing) = planned.servers.iter().find(|s| overlaps(&s.folder, &folder)) {
                details.push(format!("{name} — skipped, folder already in use"));
                if source == Source::Ark && same_folder(Path::new(&existing.folder), &folder) {
                    let mut incoming = Server {
                        folder: existing.folder.clone(),
                        ..Default::default()
                    };
                    match data.apply(&mut incoming, &folder) {
                        Ok(_) if !incoming.backup_dir.is_empty() && existing.backups_dir() != incoming.backups_dir() => {
                            details.push(format!(
                                "{} keeps backups in {}. ArkASM uses {}. To change this, open Backups and choose the base folder {}.",
                                existing.name,
                                existing.backups_dir().display(),
                                incoming.backups_dir().display(),
                                incoming.backup_dir
                            ));
                        }
                        Err(why) => details.push(format!("{name} — {why}")),
                        _ => {}
                    }
                }
                present += 1;
                continue;
            }
            let (port, rcon_port) = planned.free_ports();
            let mut server = Server {
                name: Self::free_name(&planned, &name),
                folder: folder.to_string_lossy().into_owned(),
                port,
                rcon_port,
                ..Default::default()
            };
            match crate::import::read_install(&mut server, &data) {
                Ok(digest) => hash.add(&digest),
                Err(why) => {
                    details.push(format!("{name} — skipped. {why}"));
                    unread.push(format!("{name} ({why})"));
                    continue;
                }
            }
            if server.session_name.trim().is_empty() {
                server.session_name.clone_from(&server.name);
            }
            let changes = planned.settle_ports(&mut server);
            details.push(format!(
                "{} — {}\n{}",
                server.name,
                server.folder,
                crate::import::summary(&server, true)
            ));
            if !folder.is_dir() {
                details.push("Game files missing. Update this server before starting.".into());
            }
            if data.recovered {
                let notice = format!("{name} — recovered from Settings.config.lastgood");
                details.push(notice.clone());
                notices.push(notice);
            }
            details.extend(changes.iter().cloned());
            moved.extend(changes);
            server.inherited_cluster_dir.clone_from(&planned.default_cluster_dir);
            planned.servers.push(server);
        }
        if source == Source::Asa {
            details.push(format!(
                "Web port {}, Discord bot {}, Network access unchanged",
                planned.web_port,
                if app.discord_token.is_empty() { "off" } else { "configured" }
            ));
        }
        let servers = planned.servers.split_off(before);
        let custom_backups = servers.iter().any(|s| !s.backup_dir.is_empty());
        if custom_backups {
            details.push("Check each backup destination before continuing. Shared folders must be trusted and writable by the account running the Hub. An unavailable drive won’t fall back to local saves.".into());
        }
        hash.add(&serde_json::to_vec(&(&details, &unmapped)).map_err(|e| e.to_string())?);
        let preview = ManagerPreview {
            settings: label,
            custom_backups,
            servers: servers.iter().map(|s| s.name.clone()).collect(),
            unmapped,
            details,
            fingerprint: hash.finish(),
        };
        Ok(Batch {
            preview,
            settings,
            servers,
            present,
            unread,
            moved,
            left_out,
            app,
            notices,
        })
    }

    pub fn preview_manager_import(&self, request: &ManagerImport) -> Result<ManagerPreview, String> {
        Ok(self.prepare_manager(request)?.preview)
    }

    #[cfg(test)]
    pub fn start_manager_import(self: &Arc<Self>, request: ManagerImport) -> Result<JoinHandle<()>, String> {
        self.start_manager_import_reported(request, None, None)
    }

    /// As `start_manager_import`, telling `report` whether the import succeeded once it ends.
    pub(crate) fn start_manager_import_reported(
        self: &Arc<Self>,
        request: ManagerImport,
        expected: Option<[u8; 32]>,
        report: Option<std::sync::mpsc::Sender<bool>>,
    ) -> Result<JoinHandle<()>, String> {
        self.begin_import(match request {
            ManagerImport::ArkAsm { .. } => "Importing ArkASM settings and servers",
            ManagerImport::AsaDedicatedManager(_) => "Importing ASADedicatedManager settings and servers",
        })?;
        self.run_import(None, report, move |engine| {
            let batch = engine.prepare_manager(&request)?;
            check_revision(expected, batch.preview.fingerprint)?;
            match request {
                ManagerImport::ArkAsm { path, servers } => engine.apply_arkasm(batch, servers, path.is_none()),
                ManagerImport::AsaDedicatedManager(_) => engine.apply_asadm(batch),
            }
        })
    }

    /// Brings in an ArkASM settings backup: its app-wide settings, then (with `servers`) every
    /// server it manages that isn't here yet. The settings in use go into the settings history first.
    /// `own` says the file is ArkASM's own on this PC, which alone may name the settings file editor.
    #[cfg(test)]
    pub(crate) fn restore_arkasm(&self, path: &Path, servers: bool, own: bool) -> Result<String, String> {
        self.apply_arkasm(
            self.prepare_manager(&ManagerImport::ArkAsm {
                path: Some(path.into()),
                servers,
            })?,
            servers,
            own,
        )
    }

    fn apply_arkasm(&self, batch: Batch, servers: bool, own: bool) -> Result<String, String> {
        let Batch {
            settings,
            preview,
            servers: ready,
            present,
            unread,
            moved,
            notices,
            ..
        } = batch;
        let get = crate::arkasm_db::get;
        let all = get(&settings, "AllServersFolder").as_str().unwrap_or_default().trim().to_string();
        // The folder checks touch the disk, so they're done before the settings are held.
        let found = crate::arkasm_db::look(&settings, own);
        let added = ready.len();
        let no_folders = added + present + unread.len() == 0;
        let empty = ready.iter().filter(|s| !Path::new(&s.folder).is_dir()).count();
        let last = get(&settings, "LastActiveServerFolderPath")
            .as_str()
            .map(str::trim)
            .filter(|l| servers && !l.is_empty() && !crate::import::foreign_path(Path::new(l)))
            .and_then(|last| {
                let installs: Vec<String> = self.config().servers.iter().map(|s| s.folder.clone()).collect();
                installs
                    .into_iter()
                    .chain(ready.iter().map(|s| s.folder.clone()))
                    .find(|folder| Path::new(folder).parent().is_some_and(|p| same_folder(Path::new(last), p)))
            });
        let (skipped, editor) = self.save_additions(true, |config| {
            let editor = (config.editor_path.clone(), config.editor_args.clone());
            let skipped = crate::arkasm_db::apply_found(config, &settings, &found);
            let editor = (editor != (config.editor_path.clone(), config.editor_args.clone()))
                .then(|| format!(" Open in my editor now runs {} {}", config.editor_path, config.editor_args));
            if servers {
                for server in ready {
                    Self::append_server(config, server);
                }
                if let Some(folder) = last.filter(|folder| config.servers.iter().any(|s| &s.folder == folder)) {
                    config.last_server = folder;
                }
            }
            (skipped, editor.unwrap_or_default())
        })?;
        let unmapped = preview.unmapped;
        if !servers {
            return Ok(with_skipped(
                "ArkASM's app settings were imported into this app's own settings. Your servers were left as they are.".into(),
                &skipped,
            ) + &editor
                + &mapping_message(&unmapped));
        }
        let mut message = match (no_folders, added) {
            (true, _) if all.is_empty() => "ArkASM's settings were restored. The backup names no servers folder, so add your servers with Import.".into(),
            (true, _) if !crate::arkasm_db::is_local(&all) => format!("ArkASM's settings were restored. Its servers folder, {all}, isn't a folder on this PC, so its servers weren't listed. Add them with Import."),
            (true, _) => format!("ArkASM's settings were restored. No servers were found in {all}, so add them with Import if they're elsewhere."),
            (false, 0) if !unread.is_empty() => "ArkASM's settings were restored, but no servers were added.".into(),
            (false, 0) => format!("ArkASM's settings were restored. All {present} of its servers were already here."),
            (false, n) => format!("ArkASM's settings were restored, with {n} server{} added. Check each one before starting it.", if n == 1 { "" } else { "s" }),
        };
        if added > 0 && present > 0 {
            message += &format!(" {present} more {} already here.", if present == 1 { "was" } else { "were" });
        }
        if empty > 0 {
            message += &format!(
                " {empty} of the new ones {} no installed files yet, so update {} before starting.",
                if empty == 1 { "has" } else { "have" },
                if empty == 1 { "it" } else { "them" }
            );
        }
        for notice in notices {
            message += &format!(" {notice}.");
        }
        Ok(with_skipped(with_unread(with_moved(message, &moved), &unread), &skipped) + &editor + &mapping_message(&unmapped))
    }

    /// Brings in ASADedicatedManager's settings from its folder `home`: its web page port and Discord bot,
    /// then every server it lists that isn't here yet, with that server's settings and mods. Servers
    /// already here are left as they are. The settings in use go into the settings history first.
    #[cfg(test)]
    pub(crate) fn import_asadm(&self, home: &Path) -> Result<String, String> {
        self.apply_asadm(self.prepare_manager(&ManagerImport::AsaDedicatedManager(Some(home.into())))?)
    }

    fn apply_asadm(&self, batch: Batch) -> Result<String, String> {
        let Batch {
            app,
            left_out,
            preview,
            servers,
            present,
            unread,
            moved,
            notices,
            ..
        } = batch;
        let unmapped = preview.unmapped;
        let mut skipped: Vec<&str> = Vec::new();
        let added = servers.len();
        let bot = self.save_additions(true, |config| {
            // A port a server or the live settings page already uses would stop one of them working.
            if app.web_port != config.web_port {
                if app.web_port != config.dynamic_port && !config.server_uses_port(app.web_port) {
                    config.web_port = app.web_port;
                } else {
                    skipped.push("the web page port (already in use)");
                }
            }
            let bot = config.discord_token.trim().is_empty() && !app.discord_token.trim().is_empty();
            config.discord_token = app.discord_token;
            config.status_channel = app.status_channel;
            for server in servers {
                Self::append_server(config, server);
            }
            bot
        })?;
        let mut message = match (added, present) {
            (0, _) if !unread.is_empty() => "ASADedicatedManager's app settings were imported, but no servers were added.".into(),
            (0, 0) => {
                "ASADedicatedManager's app settings were imported. It lists no servers that are still on this PC, so add them with Import."
                    .into()
            }
            (0, n) => format!("ASADedicatedManager's app settings were imported. All {n} of its servers were already here."),
            (n, _) => format!(
                "ASADedicatedManager's settings were imported, with {n} server{} added. Check each one before starting it.",
                if n == 1 { "" } else { "s" }
            ),
        };
        if left_out > 0 {
            message += &format!(
                " {left_out} listed {} left out, as {} folder isn't on this PC.",
                if left_out == 1 { "server was" } else { "servers were" },
                if left_out == 1 { "its" } else { "their" }
            );
        }
        if bot {
            message += " Its Discord bot was set up here too.";
        }
        let mut message = with_skipped(with_unread(with_moved(message, &moved), &unread), &skipped) + &mapping_message(&unmapped);
        for notice in notices {
            message += &format!(" {notice}.");
        }
        Ok(message)
    }

    fn persist_import(&self) -> Result<(), String> {
        self.try_save()
            .map_err(|error| format!("The imported settings could not be saved: {error}"))
    }

    pub fn preview_file_import(&self, picked: &Path) -> Result<FileImportPreview, String> {
        crate::import::check_host_path(picked)?;
        let source = crate::import::find_root(picked).ok_or("That folder doesn't hold an ARK server")?;
        source_files(&source).map(|(preview, _)| preview)
    }

    #[cfg(test)]
    pub fn preview_install_import(&self, server: Server) -> Result<Server, String> {
        self.review_install(server).map(|(server, _, _)| server)
    }
    pub(crate) fn review_install(&self, mut server: Server) -> Result<(Server, [u8; 32], Vec<String>), String> {
        let path = Path::new(&server.folder);
        crate::import::check_host_path(path)?;
        let roots = crate::import::find_roots(path);
        if roots.is_empty() {
            return Err("No ARK server was found in that folder".into());
        }
        let root = roots
            .into_iter()
            .find(|root| !self.has_install(root))
            .ok_or("Another server already uses that folder")?;
        let settings = crate::import::Settings::read(&root, crate::import::Source::Auto)?;
        let paths = settings.unmapped();
        if !paths.is_empty() {
            return Err(mapping_message(&paths).trim().to_string());
        }
        server.folder = root.to_string_lossy().into_owned();
        let digest = crate::import::read_install(&mut server, &settings)?;
        let mut notes = self.config().settle_ports(&mut server);
        if settings.recovered {
            notes.push("Using the recovered Settings.config.lastgood file.".into());
        }
        if !settings.has_map() {
            notes.push("No manager map found. Check the selected map before starting.".into());
        }
        if server.mods.is_empty() && crate::mods::library_path(&server).is_file() {
            notes.push("Downloaded mods were found but none were selected. Check the Mods page before starting.".into());
        }
        Ok((server, digest, notes))
    }

    #[cfg(test)]
    pub fn start_install_import(self: &Arc<Self>, server: Server) -> Result<(JoinHandle<()>, std::sync::mpsc::Receiver<String>), String> {
        self.start_install_import_reported(server, None, None)
    }

    /// As `start_install_import`, telling `report` whether the import succeeded once it ends.
    pub(crate) fn start_install_import_reported(
        self: &Arc<Self>,
        mut server: Server,
        expected: Option<[u8; 32]>,
        report: Option<std::sync::mpsc::Sender<bool>>,
    ) -> Result<(JoinHandle<()>, std::sync::mpsc::Receiver<String>), String> {
        self.begin_import("Adding an existing server")?;
        let (completed, receipt) = std::sync::mpsc::channel();
        let worker = self.run_import(None, report, move |engine| {
            let path = Path::new(&server.folder);
            crate::import::check_host_path(path)?;
            if engine.has_install(path) {
                return Err("Another server already uses that folder".into());
            }
            let settings = crate::import::Settings::read(path, crate::import::Source::Auto)?;
            let paths = settings.unmapped();
            if !paths.is_empty() {
                return Err(mapping_message(&paths).trim().to_string());
            }
            if expected.is_some() {
                let mut check = Server {
                    folder: server.folder.clone(),
                    ..Default::default()
                };
                check_revision(expected, crate::import::read_install(&mut check, &settings)?)?;
            } else {
                crate::import::read_install(&mut server, &settings)?;
            }
            let moved = engine.config().settle_ports(&mut server);
            if expected.is_some() && !moved.is_empty() {
                return Err("The available ports changed. Review this server again.".into());
            }
            let mut message = with_moved(format!("Added {}.", server.name), &moved);
            if !server.webhook_url.is_empty() {
                message += " A webhook link was imported. Check it on the server's Alerts page.";
            }
            let (_, endpoint) = engine.add_saved_server(server)?;
            let _ = completed.send(endpoint);
            Ok(message)
        })?;
        Ok((worker, receipt))
    }

    /// Copies another install's files into a stopped server. The server shows as installing, so
    /// the usual Cancel works and nothing can start it halfway through.
    #[cfg(test)]
    pub fn import_files(self: &Arc<Self>, endpoint: &str, source: PathBuf, without_saves: bool) -> Result<JoinHandle<()>, String> {
        self.import_files_reported(endpoint, source, without_saves, None, None)
    }

    /// As `import_files`, telling `report` whether the copy succeeded once it ends.
    pub(crate) fn import_files_reported(
        self: &Arc<Self>,
        endpoint: &str,
        source: PathBuf,
        without_saves: bool,
        expected: Option<[u8; 32]>,
        report: Option<std::sync::mpsc::Sender<bool>>,
    ) -> Result<JoinHandle<()>, String> {
        let cancel = Arc::new(AtomicBool::new(false));
        self.begin_import("Copying server files")?;
        let reserve = || {
            let config = self.config();
            let index = config
                .servers
                .iter()
                .position(|server| server.endpoint == endpoint)
                .ok_or("The server to copy into is no longer here")?;
            let mut live = self.live();
            let entry = live.get_mut(index).ok_or("The server to copy into is no longer here")?;
            if entry.state != State::Stopped || entry.backing_up || entry.writing_settings {
                return Err("Stop the server and wait for its backup to finish first");
            }
            // A reserved install cannot be removed or shifted by the removal of an earlier row.
            entry.state = State::Installing;
            entry.job = Some(Job::new("Copying files"));
            entry.cancel_job = cancel.clone();
            Ok((index, config.servers[index].clone()))
        };
        let (index, server) = reserve().map_err(|message| {
            *lock(&self.import_progress) = None;
            message.to_string()
        })?;
        self.run_import(Some((index, server.clone())), report, move |engine| {
            #[cfg(test)]
            tests::trip(&server.endpoint);
            crate::import::check_host_path(&source)?;
            if server.folder.is_empty() {
                return Err("Choose an install folder first".into());
            }
            crate::import::check_host_path(Path::new(&server.folder))?;
            let inside = host::within(Path::new(&server.folder), &source)
                .map_err(|error| format!("The import folders could not be checked: {error}"))?;
            if inside {
                return Err("This server is inside that folder, so it can't be copied here".into());
            }
            let exe = source.join(server.server_exe().strip_prefix(&server.folder).unwrap_or(Path::new("")));
            if process::find_running(&exe).is_some() {
                return Err("Stop that server before copying from it".into());
            }
            // Other servers on this install would share the copy and its Steam record swap, so they are held too.
            // So are both folders, as neither may be updated, moved or restored meanwhile.
            let held = engine.hold_sharing(index).map(|sharing| Sharing { engine, held: sharing })
                .and_then(|sharing| Ok((sharing, FileClaim::take(&[&source, Path::new(&server.folder)])?)))
                .map_err(|error| format!("Nothing was copied. {error}"))?;
            let (preview, data) = source_files(&source)?;
            check_revision(expected, preview.fingerprint)?;
            let unmapped = data.unmapped();
            let mut skip = if without_saves { steam::save_folders(&source) } else { Vec::new() };
            for (_, profile, active) in engine.file_profiles() {
                let folder = Path::new(&profile.folder);
                let destination = same_folder(folder, Path::new(&server.folder));
                if destination && (!profile.pending_files.is_empty() || !profile.pending_ini.is_empty() || engine.ini_edit_waiting(&profile.endpoint)) {
                    return Err(format!("Nothing was copied. Apply or discard the waiting settings for {} first.", profile.name));
                }
                if !(destination || without_saves && same_folder(folder, &source)) {
                    continue;
                }
                let profiles = std::iter::once(&profile).chain(active.as_ref().ok().and_then(Option::as_ref));
                if active.is_err() || profiles.clone().any(|s| launch::alt_save_unusable(&s.extra_args)) {
                    let message = format!("Nothing was copied. The world folder for {} could not be verified. Check its ?AltSaveDirectoryName launch option.", profile.name);
                    engine.note(index, &message);
                    return Err(message);
                }
                if without_saves {
                    for s in profiles {
                        if let Some(alt) = launch::alt_save_folder(&s.extra_args) {
                            skip.push(source.join("ShooterGame").join("Saved").join(alt));
                        }
                    }
                }
            }
            let ids: Vec<String> = engine.config().servers.iter().map(|s| s.endpoint.clone()).collect();
            skip.extend(backup::own_files(&source, &ids));
            // The copy replaces settings, bans and mods, and the world too if it's included. Every
            // file of this server's own data it replaces is backed up first, or nothing is copied.
            engine.set_job(index, Job::new("Backing up first"));
            let replaced = files_a_copy_replaces(&source, Path::new(&server.folder), &skip);
            // A folder another server's backups share is never pruned, as its imports would go too.
            let keep = if engine.shares_backups(index, &server).is_some() { usize::MAX } else { backup::IMPORT_KEEP };
            let kept = match &replaced {
                Ok(files) if files.is_empty() => Ok(String::new()),
                Ok(files) => {
                    let backups = server.backups_dir();
                    crate::import::check_host_path(&backups)?;
                    backup::create_import(Path::new(&server.folder), files, &backups, keep)
                        .map(|zip| format!(" The files it replaced were backed up to {}.", zip.display()))
                        .map_err(|error| format!("{error}, in {}", backups.join(backup::IMPORT_FOLDER).display()))
                }
                Err(error) => Err(error.to_string()),
            };
            let kept = match kept {
                Ok(kept) => kept,
                Err(error) => {
                    let message = format!("Nothing was copied, as the files it would replace couldn't be backed up: {error}");
                    engine.note(index, message.clone());
                    return Err(message);
                }
            };
            if !kept.is_empty() {
                engine.note(index, kept.trim());
            }
            check_revision(Some(preview.fingerprint), source_files(&source)?.0.fingerprint)?;
            engine.try_save().map_err(|error| format!("Nothing was copied. The current settings couldn't be saved. {error}"))?;
            engine.set_job(index, Job::new("Copying files"));
            // Only what was backed up may be replaced, though the source can change while the backup runs.
            let backed_up: HashSet<Key> = replaced.unwrap_or_default().iter().map(|path| host::key(path)).collect();
            let folder = PathBuf::from(&server.folder);
            // Include the original in the safety backup, but publish this one file separately.
            let mut check = Server { folder: source.to_string_lossy().into_owned(), ..Default::default() };
            let user_settings = check.ini_dir().join("GameUserSettings.ini");
            crate::paths::reject_reparse_beneath(&user_settings, &source).map_err(|e| e.to_string())?;
            skip.push(user_settings.clone());
            // Marked as part replaced before the first file is, as an update does, so nothing starts it on a mix
            // of two builds, not even once the app was closed. A source that is one itself leaves it marked.
            let (marked_before, whole) = (steam::needs_repair(&folder), !steam::needs_repair(&source));
            let mut started = false;
            // The server is stopped, so a lock left on its settings would only make the copy fail,
            // and the source's own lock would come along as read-only files.
            crate::ini::set_locked(&server.ini_dir(), false);
            let copied = steam::mark_repair(&folder).and_then(|()| {
                steam::copy_folder_replacing(
                    &source,
                    &folder,
                    &skip,
                    |target| import_may_replace(&folder, &backed_up, target),
                    &cancel,
                    |stage| {
                        started |= stage.done > 0;
                        engine.apply_stage(index, stage);
                    },
                )
            });
            crate::ini::set_locked(&server.ini_dir(), false);
            if matches!(copied, Ok(0)) {
                let checked = crate::import::read_install_checked(&mut check, &data, Some(&server))
                    .and_then(|checked| check_revision(Some(preview.fingerprint), checked.fingerprint).map(|_| checked))
                    .map_err(|why| format!("The copy could not be verified. {why}{kept}"))?;
                if let Some(bytes) = checked.user_settings {
                    install_user_settings(&server, &user_settings, bytes, &backed_up)
                        .map_err(|why| format!("GameUserSettings.ini couldn't be installed safely. Repeat the import before starting. {why}{kept}"))?;
                }
            }
            if copied.is_err() && !started && !marked_before {
                let _ = steam::clear_repair(&folder);
            }
            let manager = unmapped.is_empty().then_some((&data, source.as_path()));
            let message = match copied {
                Ok(0) if !whole => "Copied the files, but the server they came from was only partly updated. Update this one or check its files before starting it.".to_string(),
                Ok(0) if engine.apply_copied_settings(&server, manager, !without_saves) => {
                    let mut message = format!("Copied the files into {}.", server.name);
                    if data.recovered && manager.is_some() {
                        message += " Used Settings.config.lastgood.";
                    }
                    if !unmapped.is_empty() {
                        message += " The source's manager settings were left out.";
                        message += &mapping_message(&unmapped);
                    }
                    message
                }
                Ok(0) => format!("Copied the files into {}, but its GameUserSettings.ini couldn't be read, so its name, passwords and mods weren't taken on. Check them before starting it.", server.name),
                Ok(failed) => return Err(format!("{failed} files could not be copied. Check files can repair them.{kept}")),
                Err(_) if cancel.load(Ordering::Relaxed) => return Err(format!("Copy cancelled. Check files can repair anything half copied.{kept}")),
                Err(error) => return Err(format!("Copy failed: {error}.{kept}")),
            };
            engine.persist_import()?;
            if whole {
                engine.install_whole(&server.folder);
            }
            drop(held);
            Ok(message + &kept)
        })
    }

    /// Takes on what the copied settings files hold. This server's ports stay, so it can't clash. Returns false,
    /// taking nothing on, when GameUserSettings.ini couldn't be read, as its passwords would seem blank.
    #[cfg(test)]
    pub(super) fn adopt_imported_settings(&self, server: &Server, manager: Option<&Path>) -> bool {
        let data = manager.map(|folder| crate::import::Settings::read(folder, crate::import::Source::Auto).unwrap());
        self.apply_copied_settings(server, data.as_ref().zip(manager), true)
    }
    fn apply_copied_settings(&self, server: &Server, manager: Option<(&crate::import::Settings, &Path)>, world: bool) -> bool {
        let mut imported = server.clone();
        if crate::import::import_settings(&mut imported).is_err() {
            return false;
        }
        // The copied world belongs with the source's selection, including an explicit empty list.
        // Keep the destination's old selection only if there was no source list to adopt.
        let own_mods = std::mem::take(&mut imported.mods);
        let own_names = std::mem::take(&mut imported.mod_names);
        let own_flags = (
            std::mem::take(&mut imported.disabled_mods),
            std::mem::take(&mut imported.passive_mods),
            std::mem::take(&mut imported.dev_mods),
        );
        let own_link = imported.webhook_url.clone();
        let mut has_list = false;
        if let Some((data, folder)) = manager {
            if data.has_world() {
                imported.cluster_id.clear();
                imported.cluster_dir.clear();
                imported.extra_args.clear();
            }
            let Ok(list) = data.apply(&mut imported, folder) else {
                return false;
            };
            has_list = list;
        }
        if !has_list {
            imported.mods = own_mods;
            imported.mod_names = own_names;
            (imported.disabled_mods, imported.passive_mods, imported.dev_mods) = own_flags;
        }
        let mut config = self.config();
        if let Some((index, stored)) = config
            .servers
            .iter_mut()
            .enumerate()
            .find(|(_, s)| s.endpoint == server.endpoint && host::key(Path::new(&s.folder)) == host::key(Path::new(&server.folder)))
        {
            let link_changed = imported.webhook_url != own_link;
            stored.session_name = imported.session_name;
            stored.motd = imported.motd;
            stored.motd_seconds = imported.motd_seconds;
            stored.rcon_password = imported.rcon_password;
            stored.server_password = imported.server_password;
            stored.max_players = imported.max_players;
            stored.battleye = imported.battleye;
            stored.mods = imported.mods;
            stored.disabled_mods = imported.disabled_mods;
            stored.passive_mods = imported.passive_mods;
            stored.dev_mods = imported.dev_mods;
            stored.mod_names = imported.mod_names;
            stored.rcon_enabled = imported.rcon_enabled;
            stored.active_event = imported.active_event;
            if world && manager.is_some_and(|(data, _)| data.has_world()) {
                stored.cluster_id = imported.cluster_id;
                stored.cluster_dir = imported.cluster_dir;
                stored.map = imported.map;
                stored.custom_map = imported.custom_map;
                stored.map_mod = imported.map_mod;
                stored.extra_args = launch::with_world_options(&stored.extra_args, &imported.extra_args);
            }
            stored.auto_start = imported.auto_start;
            stored.auto_update = imported.auto_update;
            stored.max_backups = imported.max_backups;
            stored.webhook_url = imported.webhook_url;
            drop(config);
            if link_changed {
                self.note(
                    index,
                    "The alert webhook link came from the copied server. Check it on the Alerts page.",
                );
            }
        }
        true
    }
}

#[cfg(test)]
mod manager_tests {
    use super::*;

    #[test]
    fn failed_manager_save_keeps_the_whole_batch_inactive_until_retry() {
        for ark in [true, false] {
            let root = crate::paths::TestDir::new("manager-final-write");
            let installs = root.join("installs");
            let island = installs.join("Island");
            let folder = island.join("Server Files");
            fs::create_dir_all(folder.join("Profile")).unwrap();
            let picked = root.join("MasterSettings.config");
            if ark {
                fs::write(island.join("Settings.config"), "{}").unwrap();
                let settings = serde_json::json!({
                    "AllServersFolder": installs, "ServerFilesFolderName": "Server Files",
                    "LastActiveServerFolderPath": island, "EnablePreReleases": true,
                });
                fs::write(&picked, settings.to_string()).unwrap();
            } else {
                let list = serde_json::json!([{"Name": "Island", "ServerPath": folder}]);
                fs::write(root.join("profils.json"), list.to_string()).unwrap();
                fs::write(
                    folder.join("Profile").join("serverProfil.json"),
                    r#"{"DiscordBotToken":"example","discordChannelId":"123"}"#,
                )
                .unwrap();
            }
            let engine = Engine::new(
                crate::config::Config {
                    update_test_releases: false,
                    ..Default::default()
                },
                false,
            );
            let target = root.join("app").join("config.json");
            engine.use_test_settings_target(&target);
            let import = || {
                if ark {
                    engine.restore_arkasm(&picked, true, false)
                } else {
                    engine.import_asadm(&root)
                }
            };
            // The history snapshot succeeds. Only the final candidate write is forced to fail.
            engine.fail_saves.store(true, Ordering::SeqCst);
            assert!(import().unwrap_err().contains("could not be saved"));
            assert!(target.is_file());
            assert!(engine.live().is_empty());
            {
                let config = engine.config();
                assert!(config.servers.is_empty() && config.last_server.is_empty());
                assert!(!config.update_test_releases && config.discord_token.is_empty());
            }
            engine.fail_saves.store(false, Ordering::SeqCst);
            engine.try_save().unwrap();
            let saved: crate::config::Config = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
            assert!(saved.servers.is_empty() && saved.last_server.is_empty());
            assert!(!saved.update_test_releases && saved.discord_token.is_empty());
            import().unwrap();
            assert_eq!(engine.live().len(), 1);
            let config = engine.config();
            assert_eq!(config.servers.len(), 1);
            if ark {
                assert!(config.update_test_releases);
                assert_eq!(config.last_server, config.servers[0].folder);
            } else {
                assert_eq!(config.discord_token, "example");
            }
        }
    }
}
