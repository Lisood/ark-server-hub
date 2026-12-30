//! Host routes the shared screens need beside the profile routes: folder browsing, host facts, the smart checks
//! of a profile, a countdown cancel whoever started it, the player history and the Ark Server API.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use serde_json::{json, Value};

use crate::{
    checks::{self, Fix},
    engine::{lock, Engine, State},
};

use super::{
    super::{
        audit::{AuditEvent, MutationPolicy, SafetyAction},
        canonical_digest,
        error::{ErrorCode, HostError},
    },
    error, invalid_field, profiles, validate_host_path_arg, ApiFailure, Caller, HostApi, Input, Result, ACCEPTED, OK,
};

/// The most subfolders one listing names. Past it the listing says `truncated`.
pub(super) const MAX_FOLDERS: usize = 500;
/// The most entries a listing looks at, so a folder of millions of files can't hold the request.
const MAX_ENTRIES_READ: usize = 20_000;

/// The folders a listing starts from. A caller allowed to browse at all holds the host permission, which already
/// lets it point the service at any path, so the roots are the host's filesystem roots.
fn folder_roots() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        (b'A'..=b'Z')
            .map(|letter| PathBuf::from(format!("{}:\\", letter as char)))
            .filter(|drive| drive.is_dir())
            .collect()
    }
    #[cfg(not(windows))]
    {
        vec![PathBuf::from("/")]
    }
}

/// Folders the Hub itself uses, offered as starting points: the servers folder, SteamCMD's folder, the folders
/// holding each install and its backups, and the service account's home. Only those that are folders now.
fn folder_places(engine: &Engine) -> Vec<(String, PathBuf)> {
    let (servers, steamcmd, installs) = {
        let config = engine.config();
        let servers = if config.servers_folder.trim().is_empty() {
            config.default_servers_folder()
        } else {
            PathBuf::from(config.servers_folder.trim())
        };
        let steamcmd = Path::new(config.steamcmd_path.trim()).parent().map(Path::to_path_buf);
        let installs: Vec<(String, PathBuf, PathBuf)> = config
            .servers
            .iter()
            .filter(|s| !s.folder.trim().is_empty())
            .map(|s| (s.name.clone(), PathBuf::from(s.folder.trim()), s.backups_dir()))
            .collect();
        (servers, steamcmd, installs)
    };
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let mut places = vec![("Servers folder".to_owned(), servers)];
    places.extend(steamcmd.map(|folder| ("SteamCMD".to_owned(), folder)));
    for (name, folder, backups) in installs {
        places.push((format!("{name} install"), folder));
        places.push((format!("{name} backups"), backups));
    }
    places.extend(home.map(|home| ("Home".to_owned(), home)));
    let mut seen = Vec::new();
    places.retain(|(_, path)| {
        let keep = path.is_absolute() && path.is_dir() && !seen.contains(path);
        if keep {
            seen.push(path.clone());
        }
        keep
    });
    places
}

/// Whether the service account may read (list) and write (create in) `folder`.
#[cfg(target_os = "linux")]
fn access(folder: &Path) -> (bool, bool) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(text) = std::ffi::CString::new(folder.as_os_str().as_bytes()) else {
        return (false, false);
    };
    // SAFETY: `text` is a NUL-terminated path that lives for both calls.
    let can = |mode| unsafe { libc::access(text.as_ptr(), mode) == 0 };
    (can(libc::R_OK | libc::X_OK), can(libc::W_OK | libc::X_OK))
}

#[cfg(not(target_os = "linux"))]
fn access(folder: &Path) -> (bool, bool) {
    let readable = std::fs::read_dir(folder).is_ok();
    let writable = std::fs::metadata(folder).is_ok_and(|meta| !meta.permissions().readonly());
    (readable, writable)
}

/// Canonical, and on Windows without the `\\?\` prefix canonicalize puts on a drive path, so it compares with the
/// drive roots and reads as typed.
fn resolved(path: &Path) -> std::io::Result<PathBuf> {
    let real = std::fs::canonicalize(path)?;
    #[cfg(windows)]
    if let Some(plain) = real
        .to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .filter(|text| text.as_bytes().get(1) == Some(&b':'))
    {
        return Ok(PathBuf::from(plain));
    }
    Ok(real)
}

fn within(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

/// The subfolders of `folder` (already resolved and inside `roots`), sorted by name, at most `MAX_FOLDERS`. A link
/// is listed only when it leads to a folder inside the roots; it is never followed anywhere else.
fn subfolders(folder: &Path, roots: &[PathBuf]) -> std::io::Result<(Vec<Value>, bool)> {
    let mut found = Vec::new();
    let mut truncated = false;
    for (read, entry) in std::fs::read_dir(folder)?.enumerate() {
        if read >= MAX_ENTRIES_READ {
            truncated = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(kind) = entry.file_type() else { continue };
        let path = folder.join(&name);
        let link = kind.is_symlink();
        let listed = if link {
            resolved(&path).is_ok_and(|target| target.is_dir() && within(&target, roots))
        } else {
            kind.is_dir()
        };
        if listed {
            found.push((name, path, link));
        }
    }
    found.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then_with(|| a.0.cmp(&b.0)));
    if found.len() > MAX_FOLDERS {
        found.truncate(MAX_FOLDERS);
        truncated = true;
    }
    let listed = found
        .into_iter()
        .map(|(name, path, link)| json!({"name": name, "path": path.to_string_lossy(), "link": link}))
        .collect();
    Ok((listed, truncated))
}

/// The host's name from the OS.
fn host_name() -> String {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|name| name.trim().to_owned())
            .unwrap_or_default()
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
}

/// A history time as the host keeps it (its local `%Y-%m-%d %H:%M`) in UTC, or null when it can't be read.
pub(super) fn utc_of_local(text: &str) -> Value {
    use chrono::TimeZone;
    chrono::NaiveDateTime::parse_from_str(text.trim(), "%Y-%m-%d %H:%M")
        .ok()
        .and_then(|naive| chrono::Local.from_local_datetime(&naive).earliest())
        .map_or(Value::Null, |local| {
            json!(local.with_timezone(&chrono::Utc).format("%Y-%m-%dT%H:%M:%SZ").to_string())
        })
}

fn level_name(level: checks::Level) -> &'static str {
    match level {
        checks::Level::Problem => "problem",
        checks::Level::Advice => "advice",
    }
}

fn fix_kind(fix: &Fix) -> &'static str {
    match fix {
        Fix::SetupSteamCmd => "setup_steamcmd",
        Fix::Install(_) => "install",
        Fix::NewPassword(_) => "new_password",
        Fix::NewPorts(_) => "new_ports",
        Fix::Update(_) => "update",
        Fix::Restart(_) => "restart",
        Fix::RestartNeeded(_) => "restart_needed",
        Fix::GetRuntime => "get_runtime",
        Fix::Start(_) => "start",
        Fix::UpdateAnyway(_) => "update_anyway",
        Fix::OpenLog(..) => "open_log",
        Fix::OpenBackups(_) => "open_backups",
        Fix::OpenBackupOptions(_) => "open_backup_options",
        Fix::OpenRemoteCopies => "open_remote_copies",
        Fix::OpenMods(_) => "open_mods",
        Fix::OpenWaiting(_) => "open_waiting",
        Fix::OpenAlerts(_) => "open_alerts",
    }
}

fn permission_name(permission: checks::Permission) -> &'static str {
    match permission {
        checks::Permission::Operate => "operate",
        checks::Permission::Configure => "configure",
        checks::Permission::ConfigureCredentials => "configure+credentials",
        checks::Permission::Host => "host",
    }
}

/// What the Server API page shows about a profile's install.
fn server_api_view(server: &crate::config::Server, state: State, latest: Option<String>, problem: Option<String>) -> Value {
    let installed = server.win64().join("AsaApiLoader.exe").is_file();
    json!({
        "profileId": server.endpoint,
        "name": server.name,
        "state": state.label().to_ascii_lowercase(),
        "installed": installed,
        "version": server.api_version,
        "latest": latest,
        "problem": problem,
        "useServerApi": server.use_server_api,
        "autoUpdateApi": server.auto_update_api,
    })
}

impl HostApi<'_> {
    /// Contract: `GET /api/host/1/folders[?path=<pct-encoded absolute host path>]`, operation `folders`, host set.
    /// Without a path: `{roots: [{name, path}], places: [{name, path}]}`, the roots this caller may browse and the
    /// Hub's own folders. With one: `{path, parent, folders: [{name, path, link}], truncated, readable, writable}`,
    /// folders only, sorted by name, at most 500. `..` components and NUL are refused before the disk is read, the
    /// path is resolved and must lie in a root, and a link is listed only when it leads to a folder in a root.
    pub(super) fn list_folders(&self, engine: &Engine, query: &str) -> Result<(u16, Value)> {
        let roots = folder_roots();
        let mut path = None;
        for part in query.split('&').filter(|part| !part.is_empty()) {
            match part.split_once('=') {
                Some(("path", value)) if path.is_none() => path = Some(crate::web::decoded(&value.replace('+', " "))),
                _ => return Err(error(ErrorCode::InvalidRequest, "Only path is supported on folder listings").with_fields(["path"])),
            }
        }
        let Some(path) = path.filter(|p| !p.trim().is_empty()) else {
            let places: Vec<Value> = folder_places(engine)
                .into_iter()
                .filter(|(_, folder)| within(folder, &roots))
                .map(|(name, folder)| json!({"name": name, "path": folder.to_string_lossy()}))
                .collect();
            let roots: Vec<Value> = roots
                .iter()
                .map(|root| json!({"name": root.to_string_lossy(), "path": root.to_string_lossy()}))
                .collect();
            return Ok((OK, json!({"roots": roots, "places": places})));
        };
        // Refused here, before anything on disk is looked at.
        validate_host_path_arg("path", &path)?;
        let typed = PathBuf::from(path.trim());
        if !typed.is_absolute() {
            return Err(invalid_field("path", "Path must be an absolute host path"));
        }
        let real = resolved(&typed).map_err(|_| invalid_field("path", "That folder isn't there or can't be reached"))?;
        if !within(&real, &roots) {
            return Err(invalid_field("path", "That folder is outside the folders this caller may browse"));
        }
        if !real.is_dir() {
            return Err(invalid_field("path", "That path is not a folder"));
        }
        let (readable, writable) = access(&real);
        let (folders, truncated) = if readable {
            subfolders(&real, &roots).map_err(|why| error(ErrorCode::OperationRefused, format!("The folder couldn't be listed: {why}")))?
        } else {
            (Vec::new(), false)
        };
        let parent = real
            .parent()
            .filter(|parent| within(parent, &roots))
            .map(|parent| parent.to_string_lossy().into_owned());
        Ok((
            OK,
            json!({
                "path": real.to_string_lossy(),
                "parent": parent,
                "folders": folders,
                "truncated": truncated,
                "readable": readable,
                "writable": writable,
            }),
        ))
    }

    /// Contract: `GET /api/host/1/facts`, operation `hostFacts`, read set. What the Launch page shows of the
    /// machine the servers run on: `{hostName, addresses: [IPv4 the game can bind to], publicAddress, cpuCores,
    /// cpus: [core numbers]}`.
    pub(super) fn host_facts(&self, engine: &Engine) -> Result<(u16, Value)> {
        let public = lock(&engine.public_ip).clone();
        let cpus: Vec<u32> = crate::process::cpus().iter().map(|cpu| cpu.index()).collect();
        Ok((
            OK,
            json!({
                "hostName": host_name(),
                "addresses": crate::net::server_addresses(),
                "publicAddress": public,
                "cpuCores": cpus.len(),
                "cpus": cpus,
            }),
        ))
    }

    /// Contract: `GET /api/host/1/profiles/{id}/checks`, operation `checks`, read set. The host's smart checks
    /// about this server and the app-wide ones: `{checks: [{id, level, text, appWide, fix: {kind, label,
    /// permission} | null, also: {kind, label} | null, later}]}`, where `also` is a second place to look and `later`
    /// names the quiet choice this host's own bell has. A caller under the per-server tool controls gets 404 for a hidden server and never
    /// hears of a check naming one.
    pub(super) fn list_checks(&self, engine: &Engine, id: &str, caller: &Caller) -> Result<(u16, Value)> {
        let id = crate::web::decoded(id);
        let issues = engine.check_issues();
        let (index, issues) = {
            let config = engine.config();
            let index = config
                .servers
                .iter()
                .position(|s| !id.is_empty() && s.endpoint == id && (!caller.tool_controls || crate::ipc::visible(s)))
                .ok_or_else(profiles::no_server)?;
            let heard = checks::heard_by(&config, &issues, caller.tool_controls).into_iter();
            (
                index,
                heard
                    .map(|issue| (checks::also(&config, &issue).filter(checks::Fix::opens), issue))
                    .collect::<Vec<_>>(),
            )
        };
        let listed: Vec<Value> = issues
            .iter()
            .filter(|(_, issue)| {
                let about_this = issue.servers.contains(&index)
                    || match &issue.fix {
                        Some(fix) => fix.group().contains(&id) || fix.endpoint() == Some(id.as_str()),
                        None => false,
                    };
                about_this || issue.servers.is_empty()
            })
            .map(|(also, issue)| {
                let fix = issue.fix.as_ref().map(|fix| {
                    json!({
                        "kind": fix_kind(fix),
                        "label": fix.label(),
                        "permission": fix.permission().map(permission_name),
                    })
                });
                json!({
                    "id": issue.id,
                    "level": level_name(issue.level),
                    "text": issue.text,
                    "appWide": issue.servers.is_empty(),
                    "fix": fix,
                    "also": also.as_ref().map(|fix| json!({"kind": fix_kind(fix), "label": fix.label()})),
                    "later": issue.later_label(),
                })
            })
            .collect();
        Ok((OK, json!({"profileId": id, "checks": listed})))
    }

    /// Contract: `POST /api/host/1/profiles/{id}/countdown/cancel` `{hostId, requestId}`, operation
    /// `cancelCountdown`, operate set, a safety action: never refused because the audit or host state can't be
    /// written. Calls off this server's running stop, restart or update countdown, or its queued restart, whoever
    /// started it (a schedule, another client, a job). `200 {result: "cancelled" | "none", profileId, jobId}`.
    pub(super) fn cancel_countdown(
        &self,
        engine: &Arc<Engine>,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &[])?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Safety(SafetyAction::CancelCountdown);
        let work = |event: &mut AuditEvent, precreated: Option<String>, recorded: bool| {
            let (_, name) = profiles::find(engine, &id)?;
            event.operation = "cancel_countdown".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            self.run_job(event, policy, precreated, recorded, || {
                let cancelled = engine.cancel_countdown_or_restart(&id);
                Ok(json!({"result": if cancelled { "cancelled" } else { "none" }, "profileId": id}))
            })
            .map_err(ApiFailure::from)
        };
        let (status, reply) = match unavailable {
            Some(why) => {
                self.check_host(&input)?;
                log::error!("Host state unavailable for a countdown cancel: {why}");
                let mut event = self.request_event(input.request_id()?, caller);
                match work(&mut event, None, false) {
                    Ok(value) => (ACCEPTED, value),
                    Err(failure) => failure.into_reply(),
                }
            }
            None => self.mutate_with_job(engine, &input, caller, path, policy, work)?,
        };
        Ok((if status == ACCEPTED { OK } else { status }, reply))
    }

    /// GET /api/host/1/profiles/{id}/stats/{live|1h|24h|7d|30d}, operation `serverStats`, read set.
    /// Keep the frequent live read independent of SQLite and bound all chart reads to the desktop's resolution.
    pub(super) fn server_stats(&self, engine: &Engine, id: &str, kind: &str, query: &str, caller: &Caller) -> Result<(u16, Value)> {
        use crate::history::{range_seconds, ServerStats, CHART_POINTS};

        if !query.is_empty() {
            return Err(error(ErrorCode::InvalidRequest, "Server stats take no query parameters"));
        }
        let id = crate::web::decoded(id);
        let visible = |server: &crate::config::Server| !caller.tool_controls || crate::ipc::visible(server);
        if matches!(kind, "startup" | "mod-review" | "mod-requirements") {
            let (server, _, _) = profiles::snapshot(engine, &id)?;
            if !visible(&server) {
                return Err(profiles::no_server());
            }
            let recheck = || {
                let (now, _, _) = profiles::snapshot(engine, &id)?;
                if !visible(&now) || server.map != now.map || server.folder != now.folder {
                    return Err(profiles::no_server());
                }
                Ok(now)
            };
            if kind == "startup" {
                let mut lines = engine.startup_comparison(&server);
                if lines.len() > 512 {
                    lines.truncate(511);
                    lines.push("Additional changes omitted. Review the host for full details.".into());
                }
                let current = recheck()?;
                let approval = if caller.allows_check_permission(crate::checks::Permission::Operate)
                    && caller.allows_check_permission(crate::checks::Permission::Configure)
                    && (!caller.tool_controls || crate::ipc::controls(&current))
                {
                    engine.empty_start_revision(&current)
                } else {
                    None
                };
                return Ok((OK, json!({"profileId": id, "data": lines, "emptyStartRevision": approval})));
            }
            let next = crate::launch::resolved_mods(&crate::launch::arguments(&server));
            let files = crate::mods::startup_file_ids(&server).map(|mut files| {
                let ids: std::collections::HashSet<_> = next.iter().map(|m| m.id).collect();
                files.retain(|id, file| *file != 0 && ids.contains(id));
                files
            });
            let ready = engine.last_ready_mods(&server);
            use crate::engine::ModFinding;
            let mut findings = engine.proposed_mod_findings(&server, &next, files.as_ref());
            let empty = findings.first().is_some_and(|f| f.code == "empty");
            if empty {
                findings[0] = if server.hold_empty_mods {
                    ModFinding::new(
                        "empty",
                        "problem",
                        "The host will hold the start because all active mods disappeared.",
                    )
                } else {
                    ModFinding::new("empty", "warning", "All active mods disappeared. This server warns and continues.")
                };
            }
            match &ready {
                None => findings.push(ModFinding::new(
                    "noBaseline",
                    "note",
                    "No successful start recorded for this map yet.",
                )),
                Some(previous) if previous == &next => findings.push(ModFinding::new(
                    "unchanged",
                    "note",
                    "Mod order and flags match the last successful start.",
                )),
                Some(_) => {}
            }
            if !next.is_empty() {
                let known = files.as_ref().map_or(0, |f| f.len());
                findings.push(ModFinding::new(
                    "installed",
                    "note",
                    format!("Installed file IDs available for {known} of {} mods.", next.len()),
                ));
            }
            if findings.len() > 250 {
                findings.truncate(250);
                findings.push(ModFinding::new(
                    "limited",
                    "warning",
                    "More findings omitted. Review these mods on the host.",
                ));
            }
            if kind == "mod-requirements" {
                let ids: Vec<_> = files.iter().flat_map(|f| f.values().copied()).collect();
                let related = if ids.is_empty() || ids.len() > 500 {
                    None
                } else {
                    let key = engine.config().curseforge_key.clone();
                    crate::mods::file_relations(&key, &ids).ok()
                };
                let mut checked = 0;
                let active: std::collections::HashSet<_> = next.iter().map(|m| m.id).collect();
                'mods: for m in &next {
                    let Some(file) = files.as_ref().and_then(|f| f.get(&m.id)) else {
                        continue;
                    };
                    let Some(edges) = related.as_ref().and_then(|r| r.get(file)) else {
                        continue;
                    };
                    checked += 1;
                    for edge in edges.iter().filter(|e| e.mod_id != m.id) {
                        if findings.len() >= 250 {
                            if findings.len() == 250 {
                                findings.push(ModFinding::new(
                                    "limited",
                                    "warning",
                                    "More findings omitted. Review these mods on the host.",
                                ));
                            }
                            break 'mods;
                        }
                        match (edge.kind, active.contains(&edge.mod_id)) {
                            (3, false) => findings.push(ModFinding::new(
                                "missing",
                                "problem",
                                format!("Mod {} requires missing mod {}.", m.id, edge.mod_id),
                            )),
                            (5, true) => findings.push(ModFinding::new(
                                "conflict",
                                "problem",
                                format!("Mod {} conflicts with mod {}.", m.id, edge.mod_id),
                            )),
                            _ => {}
                        }
                    }
                }
                findings.push(ModFinding::new(
                    "coverage",
                    "note",
                    format!(
                        "CurseForge requirements checked for {checked} mods. Unknown for {}.",
                        next.len() - checked
                    ),
                ));
            }
            let notes = findings.iter().map(|f| &f.message).collect::<Vec<_>>();
            recheck()?;
            return Ok((
                OK,
                json!({
                    "profileId": id, "notes": notes, "findings": findings, "nextMods": next,
                    "readyMods": ready, "installedFiles": files,
                    "emptyModRisk": empty, "holdEmptyMods": server.hold_empty_mods,
                }),
            ));
        }
        if kind == "live" {
            let stats = {
                let config = engine.config();
                let live = engine.live();
                let (server, entry) = config
                    .servers
                    .iter()
                    .zip(live.iter())
                    .find(|(server, _)| !id.is_empty() && server.endpoint == id && visible(server))
                    .ok_or_else(profiles::no_server)?;
                ServerStats::capture(server, entry)
            };
            return Ok((OK, json!({"profileId": id, "data": stats})));
        }

        let seconds = range_seconds(kind).ok_or_else(|| invalid_field("kind", "Choose live, 1h, 24h, 7d or 30d"))?;
        let check_access = || {
            engine
                .config()
                .servers
                .iter()
                .any(|s| !id.is_empty() && s.endpoint == id && visible(s))
                .then_some(())
                .ok_or_else(profiles::no_server)
        };
        check_access()?;
        let chart = engine.history.read(&id, seconds, CHART_POINTS, chrono::Utc::now().timestamp());
        // The profile can be removed while the database is being read. Never send its old data or a file error.
        check_access()?;
        let chart = chart.map_err(|_| error(ErrorCode::StateUnavailable, "Server history is unavailable. Try again in a minute."))?;
        Ok((OK, json!({"profileId": id, "data": chart})))
    }

    /// Contract: `GET /api/host/1/profiles/{id}/players/history`, operation `playerHistory`, read set. The
    /// players this server has seen, newest first, as the Players page's history: `{profileId, map,
    /// runningMap, clusterId, players: [{id, name, profile, firstSeen, lastSeen, sessions}]}`, times in
    /// UTC (`YYYY-MM-DDTHH:MM:SSZ`) or null when unreadable.
    pub(super) fn player_history(&self, engine: &Engine, id: &str, caller: &Caller) -> Result<(u16, Value)> {
        let id = crate::web::decoded(id);
        let (history, map, running_map, cluster_id) = {
            let config = engine.config();
            let live = engine.live();
            let (index, server) = config
                .servers
                .iter()
                .enumerate()
                .find(|(_, s)| !id.is_empty() && s.endpoint == id && (!caller.tool_controls || crate::ipc::visible(s)))
                .ok_or_else(profiles::no_server)?;
            let clean = crate::ipc::Redactor::with_live_secrets(config.secret_values(), &live);
            let (running_map, cluster_id) = super::active_search_membership(server, live.get(index), &clean);
            let map = running_map.clone().unwrap_or_else(|| clean.text(server.map.trim(), 256));
            (server.history.clone(), map, running_map, cluster_id)
        };
        let players: Vec<Value> = history
            .iter()
            .map(|h| {
                json!({
                    "id": h.id,
                    "name": h.name,
                    "profile": h.profile,
                    "firstSeen": utc_of_local(&h.first_seen),
                    "lastSeen": utc_of_local(&h.last_seen),
                    "sessions": h.sessions,
                })
            })
            .collect();
        Ok((
            OK,
            json!({
                "profileId": id,
                "map": map,
                "runningMap": running_map,
                "clusterId": cluster_id,
                "players": players,
            }),
        ))
    }

    /// Contract: `GET /api/host/1/profiles/{id}/server-api`, operation `serverApi`, read set. `{profileId, name,
    /// state, installed, version, latest, problem, useServerApi, autoUpdateApi}`. The two switches are profile
    /// settings and change through the profile edit.
    pub(super) fn server_api_status(&self, engine: &Engine, id: &str) -> Result<(u16, Value)> {
        let id = crate::web::decoded(id);
        let (server, state, latest, problem) = {
            let config = engine.config();
            let live = engine.live();
            let (server, entry) = config
                .servers
                .iter()
                .zip(live.iter())
                .find(|(s, _)| !id.is_empty() && s.endpoint == id)
                .ok_or_else(profiles::no_server)?;
            (server.clone(), entry.state, entry.api_latest.clone(), entry.api_problem.clone())
        };
        Ok((OK, json!({"serverApi": server_api_view(&server, state, latest, problem)})))
    }

    /// Contract: `POST /api/host/1/profiles/{id}/server-api/install` `{hostId, requestId}`, operation
    /// `serverApiInstall`, host set. Installs or updates the Ark Server API on a stopped server: `202 {jobId,
    /// profileId, result: "installing"}`; the job ends when the install did or failed.
    pub(super) fn server_api_install(
        &self,
        engine: &Arc<Engine>,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &[])?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            let (_, name) = profiles::find(engine, &id)?;
            event.operation = "server_api_install".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            self.run_reported_job(event, policy, precreated, recorded, |done| {
                engine
                    .install_api_as(&id, done)
                    .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                Ok(json!({"profileId": id, "result": "installing"}))
            })
            .map_err(ApiFailure::from)
        })
    }

    fn server_api_remove_snapshot(
        &self,
        engine: &Engine,
        id: &str,
    ) -> Result<(Value, std::collections::BTreeMap<String, String>, Vec<String>)> {
        let (server, state, players) = profiles::snapshot(engine, id)?;
        let installed = server.win64().join("AsaApiLoader.exe").is_file();
        if !installed {
            return Err(error(ErrorCode::OperationRefused, "ArkAPI is not installed on this server"));
        }
        if state != State::Stopped {
            return Err(error(ErrorCode::OperationRefused, "Stop the server first"));
        }
        let others: Vec<(String, String)> = {
            let config = engine.config();
            config
                .servers
                .iter()
                .filter(|s| s.endpoint != server.endpoint && !s.folder.trim().is_empty())
                .map(|s| (s.name.clone(), s.folder.clone()))
                .collect()
        };
        // Compared as the removal's own hold compares them (links and case included), once the settings are let go.
        let sharing: Vec<String> = others
            .into_iter()
            .filter(|(_, folder)| crate::engine::same_folder(Path::new(folder), Path::new(&server.folder)))
            .map(|(name, _)| name)
            .collect();
        let targets = json!({
            "profileId": server.endpoint,
            "name": server.name,
            "state": state.label().to_ascii_lowercase(),
            "playersOnline": players,
            "folder": server.folder,
            "version": server.api_version,
            "sharedWith": sharing,
        });
        let mut revisions = profiles::revisions(&self.revision_key, &server);
        revisions.insert(
            "serverApi".into(),
            canonical_digest(&json!([server.folder, server.api_version, installed, sharing])),
        );
        let mut warnings = vec![format!(
            "ArkAPI is removed from {}, and launching with it is switched off for every profile on this install",
            server.folder
        )];
        warnings.push("Plugin settings and data are backed up first. If the backup fails, nothing is removed.".into());
        warnings.push(crate::backup::PLUGIN_RECOVERY_WARNING.into());
        Ok((targets, revisions, warnings))
    }

    /// Contract: `POST /api/host/1/profiles/{id}/server-api/remove/preview` `{hostId}` → `200 {plan}` and
    /// `.../remove/execute` `{hostId, requestId, planId}` → `202 {jobId, result: "removing"}`, operation
    /// `serverApiRemove`, host set. The plan names the install, its version and the profiles sharing it.
    pub(super) fn server_api_remove_preview(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId"], &[])?;
        self.check_host(&input)?;
        let id = crate::web::decoded(id);
        let (targets, revisions, warnings) = self.server_api_remove_snapshot(engine, &id)?;
        let plan = lock(&self.plans).preview(&caller.id, &self.host_id, "server_api_remove", targets, revisions, warnings);
        Ok((OK, json!({"plan": plan})))
    }

    pub(super) fn server_api_remove_execute(
        &self,
        engine: &Arc<Engine>,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "server_api_remove")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let (targets, revisions, _) = self
                .server_api_remove_snapshot(engine, &id)
                .map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            if targets != preview.targets || revisions != preview.revisions {
                return Err(error(ErrorCode::PlanStale, "The server, its install or its ArkAPI changed since preview").into());
            }
            let (_, name) = profiles::find(engine, &id)?;
            event.operation = "server_api_remove".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            event.target = Some(plan_id.into());
            event.revisions = preview.revisions;
            self.run_reported_job(event, policy, precreated, recorded, |done| {
                engine
                    .remove_api_as(&id, done)
                    .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                Ok(json!({"profileId": id, "result": "removing"}))
            })
            .map_err(ApiFailure::from)
        })
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod player_history_tests {
    use super::super::{Authentication, HostApi};
    use crate::{
        config::{Config, HistoryEntry, Server},
        engine::{Engine, RunFiles, State},
        host::{TestClock, TestRandom},
        launch::Effective,
        paths::own_dir,
    };
    use serde_json::Value;
    use std::sync::Arc;

    const AUTH: &str = "Bearer synthetic-history-membership";

    fn with_api(servers: Vec<Server>, test: impl FnOnce(&HostApi<'_>, &Arc<Engine>)) {
        let dir = own_dir("host-admin-player-history");
        let clock = Arc::new(TestClock::new(15_000));
        let random = TestRandom::new(73);
        let api = HostApi::open_with_key(&dir, "history-host".into(), b"history-key", &clock, &random, 4).unwrap();
        let engine = Engine::new(
            Config {
                servers,
                no_save: true,
                ..Config::default()
            },
            false,
        );
        test(&api, &engine);
    }

    #[test]
    fn player_history_includes_active_map_and_cluster_obeys_visibility_and_redacts_secrets() {
        let running = Server {
            name: "Island".into(),
            endpoint: "island".into(),
            map: "TheIsland_WP".into(),
            cluster_id: "next-beta".into(),
            rcon_password: "VerySecretPassword99".into(),
            extra_args: "-ClusterID=extra-fallback ?ServerAdminPassword=VerySecretPassword99".into(),
            tool_access: crate::config::WATCH_ONLY,
            history: Arc::new(vec![HistoryEntry {
                name: "Rex".into(),
                profile: "Bob".into(),
                id: "000e11a3b2c4d5e6f708192a3b4c5d6e".into(),
                first_seen: "2026-11-20 10:00".into(),
                last_seen: "2026-11-24 12:00".into(),
                sessions: 2,
            }]),
            ..Server::default()
        };
        let hidden = Server {
            name: "Hidden".into(),
            endpoint: "hidden".into(),
            map: "Aberration_WP".into(),
            cluster_id: "private-cluster".into(),
            tool_access: 0,
            ..Server::default()
        };
        with_api(vec![running.clone(), hidden], |api, engine| {
            // Running with verified recovery_run reports active map & cluster rather than next-start config.
            {
                let mut live = engine.live();
                live[0].state = State::Running;
                live[0].recovery_run = RunFiles::capture(&running, "Ragnarok_WP?listen -clusterID=live-alpha");
            }
            let (status, body) = api.dispatch_authenticated(
                engine,
                "GET",
                "/api/host/1/profiles/island/players/history",
                "",
                Authentication::Legacy(AUTH),
                None,
            );
            assert_eq!(status, "200 OK");
            assert_eq!(body["map"], "Ragnarok_WP");
            assert_eq!(body["runningMap"], "Ragnarok_WP");
            assert_eq!(body["clusterId"], "live-alpha");
            assert!(!body.to_string().contains("VerySecretPassword99"));

            // Running with guessed/unverified binds returns null clusterId and null runningMap.
            {
                let mut live = engine.live();
                live[0].recovery_run = None;
                live[0].run_binds = Some(Effective {
                    guessed: true,
                    cluster_id: "guessed-cluster".into(),
                    ..Effective::default()
                });
            }
            let (status, guessed) = api.dispatch_authenticated(
                engine,
                "GET",
                "/api/host/1/profiles/island/players/history",
                "",
                Authentication::Legacy(AUTH),
                None,
            );
            assert_eq!(status, "200 OK");
            assert_eq!(guessed["map"], "TheIsland_WP");
            assert_eq!(guessed["runningMap"], Value::Null);
            assert_eq!(guessed["clusterId"], Value::Null);

            // Stopped falls back to effective configured launch cluster (respecting extra_args).
            {
                let mut live = engine.live();
                live[0].state = State::Stopped;
                live[0].run_binds = None;
            }
            let (status, stopped) = api.dispatch_authenticated(
                engine,
                "GET",
                "/api/host/1/profiles/island/players/history",
                "",
                Authentication::Legacy(AUTH),
                None,
            );
            assert_eq!(status, "200 OK");
            assert_eq!(stopped["map"], "TheIsland_WP");
            assert_eq!(stopped["runningMap"], Value::Null);
            assert_eq!(stopped["clusterId"], "extra-fallback");

            // Hidden profile returns 404 without disclosing clusterId or map.
            let (status, hidden_body) = api.dispatch_authenticated(
                engine,
                "GET",
                "/api/host/1/profiles/hidden/players/history",
                "",
                Authentication::Legacy(AUTH),
                None,
            );
            assert_eq!(status, "404 Not Found");
            assert!(hidden_body.get("clusterId").is_none());
            assert!(!hidden_body.to_string().contains("private-cluster"));
        });
    }
}
