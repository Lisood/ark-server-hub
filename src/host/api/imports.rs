//! Importing on the host: an install folder already there, another manager's settings and servers, and a host
//! folder's server files copied into a server. Each is a preview, then an execute with the plan id.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
};

use serde_json::{json, Value};

use crate::{
    config::Server,
    engine::{lock, Engine, Inspected, InstallReview, ManagerImport, State},
    import::Install,
};

use super::{
    super::{audit::MutationPolicy, canonical_digest, error::ErrorCode},
    error, invalid_field, profiles, validate_host_path_arg, ApiFailure, Caller, HostApi, Input, Result, OK,
};

#[cfg(target_os = "linux")]
use super::operators;

/// What an import would bring in, worked out the same way at preview and at execute.
struct ImportSnapshot {
    /// What an install's own files say, for the desktop to show. Never compared, as a running server saves its world
    /// again and again: what the import would do with it is in `targets`.
    found: Option<Value>,
    targets: Value,
    revisions: BTreeMap<String, String>,
    warnings: Vec<String>,
    start: ImportStart,
}

enum ImportStart {
    Install(Box<Server>, [u8; 32]),
    Manager(ManagerImport, [u8; 32]),
}

fn host_folder(field: &str, raw: &str) -> Result<PathBuf> {
    validate_host_path_arg(field, raw)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || !Path::new(trimmed).is_absolute() {
        return Err(invalid_field(field, "Path must be a non-empty absolute host path"));
    }
    Ok(PathBuf::from(trimmed))
}

fn optional_bool(input: &Input, field: &str) -> Result<bool> {
    input.0.get(field).map_or(Ok(false), |value| {
        value.as_bool().ok_or_else(|| invalid_field(field, "Expected a boolean"))
    })
}

fn refused(why: String) -> super::HostError {
    error(ErrorCode::OperationRefused, why)
}

/// The parts of a profile import request the preview and the execute both read.
#[derive(Clone)]
struct ImportRequest {
    kind: String,
    folder: PathBuf,
    name: Option<String>,
    map: Option<String>,
    /// Another folder in Saved to take the map's world from.
    save_folder: Option<String>,
    manager: Option<String>,
    servers: bool,
}

impl ImportRequest {
    fn read(input: &Input) -> Result<Self> {
        let kind = input.text("kind")?.to_owned();
        let folder = host_folder("folder", input.text("folder")?)?;
        let name = input.0.get("name").map(|_| input.text("name").map(str::to_owned)).transpose()?;
        if name.as_deref().is_some_and(|n| n.contains(['\0', '\r', '\n'])) {
            return Err(invalid_field("name", "Profile name must not contain NUL or newline characters"));
        }
        let map = input.0.get("map").map(|_| input.text("map").map(str::to_owned)).transpose()?;
        if map
            .as_deref()
            .is_some_and(|map| kind != "install" || !crate::import::plain_map(map))
        {
            return Err(invalid_field("map", "That map name can't be used"));
        }
        let save_folder = input
            .0
            .get("saveFolder")
            .map(|_| input.text("saveFolder").map(str::to_owned))
            .transpose()?;
        if save_folder.is_some() && map.is_none() {
            return Err(invalid_field("saveFolder", "Send the map of the world in that save folder too"));
        }
        let manager = input
            .0
            .get("manager")
            .map(|_| input.text("manager").map(str::to_owned))
            .transpose()?;
        let servers = optional_bool(input, "servers")?;
        match (kind.as_str(), manager.as_deref()) {
            ("install", None) => {}
            ("install", Some(_)) => return Err(invalid_field("manager", "Only a manager import names its manager")),
            ("manager", Some("arkasm" | "asadm")) => {}
            ("manager", _) => return Err(invalid_field("manager", "Manager must be arkasm or asadm")),
            _ => return Err(invalid_field("kind", "Kind must be install or manager")),
        }
        Ok(Self {
            kind,
            folder,
            name,
            map,
            save_folder,
            manager,
            servers,
        })
    }

    fn to_json(&self) -> Value {
        json!({"kind": self.kind, "folder": self.folder.to_string_lossy(), "name": self.name,
            "map": self.map, "saveFolder": self.save_folder, "manager": self.manager, "servers": self.servers})
    }
}

fn source_revision(secret: &ring::hmac::Key, hash: &[u8; 32]) -> String {
    crate::host::hex(ring::hmac::sign(secret, hash).as_ref())
}

/// The install at `folder`, and the choice there is when it holds several. A desktop that shows the choice asks again
/// with the folder chosen. Older ones, which can't, get the first install that is free.
fn found_install(engine: &Engine, folder: &Path) -> Result<(InstallReview, Vec<Install>)> {
    let taken = |name: &str| refused(format!("{name} already uses that folder."));
    match engine.inspect_install(folder).map_err(refused)? {
        Inspected::Review(review) => Ok((*review, Vec::new())),
        Inspected::Taken { name, .. } => Err(taken(&name)),
        Inspected::Several(installs) => {
            let Some(first) = installs.iter().find(|install| !install.taken) else {
                return Err(refused("Every server in that folder is in the Hub already.".into()));
            };
            match engine.inspect_install(Path::new(&first.folder)) {
                Ok(Inspected::Review(review)) => Ok((*review, installs)),
                Ok(Inspected::Taken { name, .. }) => Err(taken(&name)),
                Ok(Inspected::Several(_)) => Err(refused("That folder changed. Preview it again.".into())),
                Err(why) => Err(refused(format!("{}: {why}", first.name))),
            }
        }
    }
}

fn import_snapshot(secret: &ring::hmac::Key, engine: &Engine, request: &ImportRequest) -> Result<ImportSnapshot> {
    if engine.import_progress().is_some() {
        return Err(refused("An import is already running. Wait for it to finish.".into()));
    }
    let profile_names: Vec<String> = engine.config().servers.iter().map(|s| s.name.clone()).collect();
    match request.kind.as_str() {
        "install" => {
            let name = request.name.as_deref().map(str::trim).filter(|name| !name.is_empty());
            if name.is_some_and(|name| profile_names.iter().any(|taken| taken.trim().eq_ignore_ascii_case(name))) {
                return Err(invalid_field("name", "Another server already has that name"));
            }
            let (review, installs) = found_install(engine, &request.folder)?;
            let InstallReview {
                fingerprint: digest,
                notes,
                facts,
                ..
            } = &review;
            let map = request.map.as_deref().or(facts.map.as_deref()).unwrap_or(&review.server.map);
            let save = request.save_folder.as_deref();
            let found = review
                .settled(name.unwrap_or(&review.server.name), map, save)
                .map_err(|why| invalid_field("saveFolder", &why))?;
            let targets = json!({
                "kind": "install",
                "profiles": [{
                    "name": found.name,
                    "folder": found.folder,
                    "map": found.map,
                    "maxPlayers": found.max_players,
                    "port": found.port,
                    "rconPort": found.rcon_port,
                }],
                "unmapped": [],
                "settings": null,
            });
            let mut warnings = vec![crate::import::summary(&found, true)];
            warnings.extend(notes.iter().cloned());
            let unsettled = facts.map.is_none() && request.map.is_none();
            if unsettled {
                warnings.push("No manager map found. Check the selected map before starting.".into());
            }
            let held: Vec<String> = facts
                .worlds
                .iter()
                .map(|world| match &world.save_folder {
                    Some(folder) => format!("{} in the save folder {folder}", world.map),
                    None => world.map.clone(),
                })
                .collect();
            let held = held.join(", ");
            match facts.world(map, save) {
                Some(crate::import::World {
                    wanted: Some(wanted),
                    folder,
                    ..
                }) => warnings.push(format!(
                    "The {map} world is in the folder {folder}, where the game doesn't look, so this server would start a new one. Move it to {wanted} first."
                )),
                Some(_) if unsettled => warnings.push(format!(
                    "The folder holds more than one world: {held}. This server would play the one named {map}."
                )),
                Some(_) => {}
                None if held.is_empty() => warnings.push("No world was found, so this server would start a new one.".into()),
                None => warnings.push(format!(
                    "No {map} world was found, so this server would start a new one. The folder holds {held}."
                )),
            }
            let revisions = BTreeMap::from([(
                "import".to_owned(),
                canonical_digest(&json!([targets, profile_names, source_revision(secret, digest)])),
            )]);
            Ok(ImportSnapshot {
                found: Some(json!({"facts": facts, "notes": notes, "installs": installs})),
                targets,
                revisions,
                warnings,
                start: ImportStart::Install(Box::new(found), *digest),
            })
        }
        _ => {
            let manager = match request.manager.as_deref() {
                Some("arkasm") => ManagerImport::ArkAsm {
                    path: Some(request.folder.clone()),
                    servers: request.servers,
                },
                _ => ManagerImport::AsaDedicatedManager(Some(request.folder.clone())),
            };
            let preview = engine.preview_manager_import(&manager).map_err(refused)?;
            let targets = json!({
                "kind": "manager",
                "manager": request.manager,
                "settings": preview.settings,
                "profiles": preview.servers.iter().map(|name| json!({"name": name})).collect::<Vec<_>>(),
                "unmapped": preview.unmapped,
            });
            let mut warnings = vec![format!(
                "The host's current settings are kept in its settings history first; {} replace them",
                preview.settings
            )];
            if !preview.unmapped.is_empty() {
                warnings.push(format!(
                    "Not taken until mapped to paths on this host: {}",
                    preview.unmapped.join("; ")
                ));
            }
            warnings.extend(preview.details);
            let revisions = BTreeMap::from([(
                "import".to_owned(),
                canonical_digest(&json!([targets, profile_names, source_revision(secret, &preview.fingerprint)])),
            )]);
            Ok(ImportSnapshot {
                found: None,
                targets,
                revisions,
                warnings,
                start: ImportStart::Manager(manager, preview.fingerprint),
            })
        }
    }
}

/// A files import's targets, revisions and warnings, and the install found at the folder.
type FilesSnapshot = (Value, BTreeMap<String, String>, Vec<String>, PathBuf, [u8; 32]);

/// What copying `source`'s server files into a stopped server would do.
fn files_snapshot(secret: &ring::hmac::Key, engine: &Engine, id: &str, source: &Path, without_saves: bool) -> Result<FilesSnapshot> {
    let (server, state, players) = profiles::snapshot(engine, id)?;
    if state != State::Stopped {
        return Err(refused("Stop the server first".into()));
    }
    if server.folder.trim().is_empty() {
        return Err(refused("Choose an install folder first".into()));
    }
    let preview = engine.preview_file_import(source).map_err(refused)?;
    let found = preview.source.clone();
    let targets = json!({
        "profileId": server.endpoint,
        "name": server.name,
        "state": state.label().to_ascii_lowercase(),
        "playersOnline": players,
        "folder": server.folder,
        "source": found.to_string_lossy(),
        "withoutSaves": without_saves,
        "backup": "The files it replaces are backed up first",
    });
    let mut revisions = profiles::revisions(secret, &server);
    revisions.insert(
        "importFiles".into(),
        canonical_digest(&json!([
            server.folder,
            found.to_string_lossy(),
            without_saves,
            source_revision(secret, &preview.fingerprint)
        ])),
    );
    let mut warnings = vec![format!(
        "The server files from {} replace those of {} in {}",
        found.display(),
        server.name,
        server.folder
    )];
    if without_saves {
        warnings.push("Keep the destination worlds, map, cluster and ports".into());
    } else {
        warnings.push("Copy worlds and use the source manager’s map and cluster. Destination ports stay".into());
    }
    warnings.push(crate::backup::PLUGIN_RECOVERY_WARNING.into());
    warnings.push(format!("Source settings: {}", preview.details));
    warnings.extend(preview.problem.clone());
    Ok((targets, revisions, warnings, found, preview.fingerprint))
}

impl HostApi<'_> {
    /// Contract: `POST /api/host/1/profiles/import/preview` `{hostId, kind: "install" | "manager", folder: <host
    /// path>, name?, map?, saveFolder?, manager?: "arkasm" | "asadm", servers?: bool}` → `200 {plan}` whose targets list what would
    /// be created (`profiles: [{name, folder, map, maxPlayers, port, rconPort}]`), the manager settings taken, and
    /// `unmapped`, each foreign path left out until mapped. An install also gives `found: {facts, notes, installs}`:
    /// what its files say (no `map` when that is still to be chosen), and every install in a folder that holds several,
    /// of which the plan adds the first free one. `saveFolder` takes the world of `map` from another save folder the
    /// facts list, and sets the launch option for it. Send `map` and `saveFolder` only to a host that gives `found`,
    /// as an older one refuses them. `.../import/execute` `{hostId, requestId, planId}` →
    /// `202 {jobId, result: "importing"}`; the job ends with the import. Operation `profileImport`, host set.
    pub(super) fn preview_profile_import(&self, engine: &Engine, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(
            body,
            &["hostId", "kind", "folder"],
            &["name", "map", "saveFolder", "manager", "servers"],
        )?;
        self.check_host(&input)?;
        let request = ImportRequest::read(&input)?;
        let snapshot = import_snapshot(&self.revision_key, engine, &request)?;
        let mut targets = snapshot.targets;
        targets["request"] = request.to_json();
        if let Some(found) = snapshot.found {
            targets["found"] = found;
        }
        let plan = lock(&self.plans).preview(
            &caller.id,
            &self.host_id,
            "profile_import",
            targets,
            snapshot.revisions,
            snapshot.warnings,
        );
        Ok((OK, json!({"plan": plan})))
    }

    pub(super) fn execute_profile_import(&self, engine: &Arc<Engine>, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "profile_import")?;
            let asked = &preview.targets["request"];
            let request = ImportRequest {
                kind: asked["kind"].as_str().unwrap_or_default().to_owned(),
                folder: PathBuf::from(asked["folder"].as_str().unwrap_or_default()),
                name: asked["name"].as_str().map(str::to_owned),
                map: asked["map"].as_str().map(str::to_owned),
                save_folder: asked["saveFolder"].as_str().map(str::to_owned),
                manager: asked["manager"].as_str().map(str::to_owned),
                servers: asked["servers"].as_bool().unwrap_or(false),
            };
            let snapshot = import_snapshot(&self.revision_key, engine, &request).map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            let mut targets = snapshot.targets;
            targets["request"] = request.to_json();
            if let Some(found) = preview.targets.get("found") {
                targets["found"] = found.clone();
            }
            if targets != preview.targets || snapshot.revisions != preview.revisions {
                return Err(error(
                    ErrorCode::PlanStale,
                    "The folder, its servers or this host's servers changed since preview",
                )
                .into());
            }
            event.operation = "profile_import".into();
            event.target = Some(request.folder.to_string_lossy().into_owned());
            event.revisions = preview.revisions;
            self.run_reported_job(event, policy, precreated, recorded, |done| {
                match snapshot.start {
                    ImportStart::Install(server, digest) => {
                        engine
                            .start_install_import_reported(*server, Some(digest), Some(done))
                            .map_err(refused)?;
                    }
                    ImportStart::Manager(manager, digest) => {
                        engine
                            .start_manager_import_reported(manager, Some(digest), Some(done))
                            .map_err(refused)?;
                    }
                }
                Ok(json!({"result": "importing", "kind": request.kind, "folder": request.folder.to_string_lossy()}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// Contract: `POST /api/host/1/profiles/{id}/import-files/preview` `{hostId, folder: <host path>,
    /// withoutSaves?: bool}` → `200 {plan}` naming the server, the install found at the folder and what is kept;
    /// `.../import-files/execute` `{hostId, requestId, planId}` → `202 {jobId, result: "copying"}`, the job ending
    /// with the copy. Operation `profileImportFiles`, host set and files set. The server must be stopped; the
    /// files it replaces are backed up first, as on the host's own window.
    pub(super) fn preview_import_files(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        #[cfg(target_os = "linux")]
        if !caller.allows(operators::Set::Files) {
            return Ok((
                403,
                json!({"error": "permission_required", "message": "Copying server files requires both host and files permissions", "fields": []}),
            ));
        }
        let input = Input::read(body, &["hostId", "folder"], &["withoutSaves"])?;
        self.check_host(&input)?;
        let source = host_folder("folder", input.text("folder")?)?;
        let without_saves = optional_bool(&input, "withoutSaves")?;
        let id = crate::web::decoded(id);
        let (targets, revisions, warnings, _, _) = files_snapshot(&self.revision_key, engine, &id, &source, without_saves)?;
        let mut targets = targets;
        targets["request"] = json!({"folder": source.to_string_lossy(), "withoutSaves": without_saves});
        let plan = lock(&self.plans).preview(&caller.id, &self.host_id, "profile_import_files", targets, revisions, warnings);
        Ok((OK, json!({"plan": plan})))
    }

    pub(super) fn execute_import_files(
        &self,
        engine: &Arc<Engine>,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
    ) -> Result<(u16, Value)> {
        #[cfg(target_os = "linux")]
        if !caller.allows(operators::Set::Files) {
            return Ok((
                403,
                json!({"error": "permission_required", "message": "Copying server files requires both host and files permissions", "fields": []}),
            ));
        }
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "profile_import_files")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let asked = PathBuf::from(preview.targets["request"]["folder"].as_str().unwrap_or_default());
            let without_saves = preview.targets["request"]["withoutSaves"].as_bool().unwrap_or(false);
            let (mut targets, revisions, _, source, digest) = files_snapshot(&self.revision_key, engine, &id, &asked, without_saves)
                .map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            targets["request"] = preview.targets["request"].clone();
            if targets != preview.targets || revisions != preview.revisions {
                return Err(error(ErrorCode::PlanStale, "The server, its folder or the source changed since preview").into());
            }
            let (_, name) = profiles::find(engine, &id)?;
            event.operation = "profile_import_files".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            event.target = Some(source.to_string_lossy().into_owned());
            event.revisions = preview.revisions;
            self.run_reported_job(event, policy, precreated, recorded, |done: mpsc::Sender<bool>| {
                engine
                    .import_files_reported(&id, source.clone(), without_saves, Some(digest), Some(done))
                    .map_err(refused)?;
                Ok(json!({"profileId": id, "result": "copying", "source": source.to_string_lossy()}))
            })
            .map_err(ApiFailure::from)
        })
    }
}
