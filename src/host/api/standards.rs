//! Explicitly published cluster comparisons. Only values reproduced from the host are accepted.
use super::*;
use crate::{
    catalog::Kind,
    config::Server,
    host::{canonical_digest, state::state_sql},
    settings_file,
};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const FILES: [&str; 2] = ["Game.ini", "GameUserSettings.ini"];
const LIMIT: usize = 512 * 1024;

#[derive(Serialize, Deserialize, Clone, Eq, PartialEq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct Key {
    file: usize,
    section: String,
    name: String,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    membership: String,
    version: u64,
    standard: Option<Value>,
    setting_exceptions: Vec<Value>,
    mod_exceptions: Vec<Value>,
}
struct Group {
    scope: String,
    membership: String,
    members: BTreeMap<String, Server>,
    writable: bool,
}
fn stale() -> HostError {
    error(
        ErrorCode::RevisionConflict,
        "The cluster, values or shared review changed. Refresh and review again.",
    )
}
fn invalid() -> HostError {
    invalid_field(
        "standard",
        "Choose unique, non-sensitive catalogue values or the host's current mod order.",
    )
}

impl Group {
    fn capture(engine: &Engine, host: &str, id: &str, caller: &Caller) -> Result<Self> {
        let servers = engine.config().servers.clone();
        let server = servers
            .iter()
            .find(|s| s.endpoint == id && !id.is_empty())
            .ok_or_else(profiles::no_server)?;
        caller.access(server, Access::Visible)?;
        let (cluster, base) = crate::launch::cluster_place(server);
        if cluster.trim().is_empty() {
            return Err(error(ErrorCode::OperationRefused, "Choose a clustered server to share a standard."));
        }
        let root = crate::paths::Real::of(&base).map_err(|_| stale())?;
        let scope = canonical_digest(&json!([host, cluster.to_ascii_lowercase(), format!("{root:?}")]));
        let mut writable = caller.allows_check_permission(crate::checks::Permission::Configure);
        let mut members = BTreeMap::new();
        let mut identities = BTreeMap::new();
        for s in servers {
            let (name, folder) = crate::launch::cluster_place(&s);
            if !name.eq_ignore_ascii_case(&cluster) || crate::paths::Real::of(&folder).map_err(|_| stale())? != root {
                continue;
            }
            if caller.access(&s, Access::Visible).is_err() {
                return Err(error(
                    ErrorCode::ServerNotFound,
                    "Another server in this cluster is hidden from tools, so shared settings are not available here. On the server PC, change that in App settings, CLI and MCP.",
                )
                .with_fields(["profileId"]));
            }
            writable &= caller.access(&s, Access::Control).is_ok();
            let identity = crate::paths::FileId::directory(std::path::Path::new(&s.folder)).map_err(|_| stale())?;
            identities.insert(s.endpoint.clone(), json!([s.map, format!("{identity:?}")]));
            if s.endpoint.is_empty() || members.insert(s.endpoint.clone(), s).is_some() {
                return Err(stale());
            }
        }
        let membership = canonical_digest(&json!([scope, identities]));
        Ok(Self {
            scope,
            membership,
            members,
            writable,
        })
    }

    fn mods(&self, id: &str) -> Result<Value> {
        let server = self.members.get(id).ok_or_else(stale)?;
        let mods = crate::launch::resolved_mods(&crate::launch::arguments(server));
        if mods.iter().any(|m| m.id == 0) {
            return Err(invalid());
        }
        Ok(json!(mods))
    }

    fn scalars(&self, id: &str, files: BTreeSet<usize>) -> Result<BTreeMap<Key, Option<String>>> {
        let mut result = BTreeMap::new();
        let server = self.members.get(id).ok_or_else(stale)?;
        for file in files {
            let name = *FILES.get(file).ok_or_else(invalid)?;
            let (bytes, _, _) = files::served_ini(server, name)?;
            let text = crate::ini::decode_checked(&bytes).map_err(|_| stale())?;
            let known: BTreeMap<_, _> = crate::catalog::all()
                .iter()
                .filter(|s| s.file == name && s.kind != Kind::Text && !settings_file::is_secret(s.key, ""))
                .map(|s| ((Some(s.section.to_lowercase()), s.key.to_lowercase()), s))
                .collect();
            for (_, pair, raw) in settings_file::ini_values(&text) {
                let Some(setting) = known.get(&pair) else { continue };
                let key = Key {
                    file,
                    section: setting.section.to_lowercase(),
                    name: setting.key.to_lowercase(),
                };
                let value = raw.trim();
                let normalized = if settings_file::is_secret(setting.key, value) {
                    None
                } else {
                    match setting.kind {
                        Kind::Bool => match value.to_ascii_lowercase().as_str() {
                            "true" | "yes" | "1" => Some("True".to_owned()),
                            "false" | "no" | "0" => Some("False".to_owned()),
                            _ => None,
                        },
                        Kind::Float => value.parse::<f64>().ok().filter(|n| n.is_finite()).map(|n| n.to_string()),
                        Kind::Int => value.parse::<i64>().ok().map(|n| n.to_string()),
                        Kind::Text => None,
                    }
                };
                result.entry(key).and_modify(|prev| *prev = None).or_insert(normalized);
            }
        }
        Ok(result)
    }

    fn validate(&self, id: &str, action: &str, data: &Value) -> Result<()> {
        if action == "publish" {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Standard {
                fields: Vec<(Key, String)>,
                mods: Option<Value>,
            }
            let Standard { fields, mods } = serde_json::from_value(data.clone()).map_err(|_| invalid())?;
            if fields.is_empty() && mods.is_none() {
                return Err(invalid());
            }
            let mut current = self.scalars(id, fields.iter().map(|(k, _)| k.file).collect())?;
            for (key, value) in fields {
                if current.remove(&key).flatten() != Some(value) {
                    return Err(stale());
                }
            }
            if let Some(mods) = mods {
                if self.mods(id)? != mods {
                    return Err(stale());
                }
            }
            return Ok(());
        }
        let target = data["target"].as_str().ok_or_else(invalid)?;
        let reference = data["reference"].as_str().ok_or_else(invalid)?;
        if reference == target
            || !self.members.contains_key(reference)
            || !self.members.contains_key(target)
            || (reference != id && !action.starts_with("forget"))
        {
            return Err(invalid());
        }
        let setting = match action {
            "forgetSetting" | "acceptSetting" => true,
            "forgetMods" | "acceptMods" => false,
            _ => return Err(invalid()),
        };
        if data.as_object().is_none_or(|m| m.len() != if setting { 4 } else { 3 }) || data["values"][0] == data["values"][1] {
            return Err(invalid());
        }
        // A stored exception can be withdrawn even after the live values change.
        // shared_record checks the exact saved pair and revision under the database lock.
        if action.starts_with("forget") {
            return Ok(());
        }
        let expected = if setting {
            let key: Key = serde_json::from_value(data["key"].clone()).map_err(|_| invalid())?;
            let get = |who| {
                self.scalars(who, BTreeSet::from([key.file]))?
                    .remove(&key)
                    .flatten()
                    .ok_or_else(stale)
            };
            json!([[get(id)?], [get(target)?]])
        } else {
            json!([self.mods(id)?, self.mods(target)?])
        };
        if data["values"] != expected {
            return Err(stale());
        }
        Ok(())
    }
}

impl HostApi<'_> {
    fn shared_record(&self, group: &Group, id: &str, edit: Option<(&str, &str, &Value)>) -> Result<Value> {
        let state = lock(&self.state);
        let db = &state.db().db;
        let raw: Option<String> = db
            .query_row("SELECT record FROM cluster_standards WHERE scope=?1", [&group.scope], |row| {
                row.get(0)
            })
            .optional()
            .map_err(state_sql)?;
        let mut record: Record = match raw.as_deref() {
            Some(text) => serde_json::from_str(text).map_err(|_| stale())?,
            None => Record::default(),
        };
        if record.membership != group.membership {
            record = Record {
                version: record.version,
                membership: group.membership.clone(),
                ..Default::default()
            };
        }
        let revision = canonical_digest(&json!([group.membership, record.version]));
        if let Some((base, action, data)) = edit {
            if base != revision {
                return Err(stale());
            }
            if action == "publish" {
                record.standard = Some(data.clone());
                record.setting_exceptions.clear();
                record.mod_exceptions.clear();
            } else {
                let list = if action.ends_with("Setting") {
                    &mut record.setting_exceptions
                } else {
                    &mut record.mod_exceptions
                };
                if action.starts_with("forget") && !list.contains(data) {
                    return Err(stale());
                }
                list.retain(|e| {
                    let same_pair = (e["reference"] == data["reference"] && e["target"] == data["target"])
                        || (e["reference"] == data["target"] && e["target"] == data["reference"]);
                    !same_pair || e["key"] != data["key"]
                });
                if action.starts_with("accept") {
                    list.push(data.clone());
                }
            }
            record.version = record.version.checked_add(1).ok_or_else(stale)?;
            let text = serde_json::to_string(&record).map_err(|_| invalid())?;
            if text.len() > LIMIT {
                return Err(invalid());
            }
            // Protect against another process sharing this state directory too.
            let changed = if let Some(old) = raw {
                db.execute(
                    "UPDATE cluster_standards SET record=?2 WHERE scope=?1 AND record=?3",
                    rusqlite::params![group.scope, text, old],
                )
            } else {
                db.execute(
                    "INSERT OR IGNORE INTO cluster_standards(scope,record) VALUES (?1,?2)",
                    rusqlite::params![group.scope, text],
                )
            }
            .map_err(state_sql)?;
            if changed != 1 {
                return Err(stale());
            }
            return Ok(json!({"profileId":id,"version":record.version}));
        }
        let catalogue: Vec<_> = crate::catalog::all()
            .iter()
            .filter(|s| s.kind != Kind::Text && !settings_file::is_secret(s.key, ""))
            .filter_map(|s| {
                let file = FILES.iter().position(|name| *name == s.file)?;
                let kind = match s.kind {
                    Kind::Bool => "bool",
                    Kind::Float => "float",
                    Kind::Int => "int",
                    Kind::Text => return None,
                };
                Some((file, s.section.to_lowercase(), s.key.to_lowercase(), kind))
            })
            .collect();
        Ok(
            json!({"profileId":id,"revision":revision,"version":record.version,"writable":group.writable,
            "members":group.members.keys().collect::<Vec<_>>(),"catalogue":catalogue,
            "standard":record.standard,"settingExceptions":record.setting_exceptions,"modExceptions":record.mod_exceptions}),
        )
    }

    pub(super) fn standard_read(&self, engine: &Arc<Engine>, id: &str, caller: &Caller) -> Result<(u16, Value)> {
        let id = crate::web::decoded(id);
        let group = Group::capture(engine, &self.host_id, &id, caller)?;
        self.recheck_backup_operator(caller)?;
        Ok((200, self.shared_record(&group, &id, None)?))
    }
    pub(super) fn standard_save(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        #[cfg(target_os = "linux")]
        if !caller.allows(operators::Set::Read) {
            return Err(error(
                ErrorCode::PermissionRequired,
                "Read and Configure are required to share standards.",
            ));
        }
        let input = Input::read(body, &["hostId", "requestId", "baseRevision", "action"], &["standard", "exception"])?;
        let action = input.text("action")?;
        let base = input.text("baseRevision")?;
        let data = input
            .0
            .get(if action == "publish" { "standard" } else { "exception" })
            .ok_or_else(invalid)?;
        if input.0.len() != 5 || body.len() > LIMIT {
            return Err(invalid());
        }
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, job, recorded| {
            event.operation = "share_standard".into();
            event.profile_id = Some(id.clone());
            self.run_job_with_failure(event, policy, job, recorded, |_| {
                let _turn = engine.files_turn();
                let group = Group::capture(engine, &self.host_id, &id, caller)?;
                if !group.writable {
                    return Err(error(ErrorCode::PermissionRequired, "Control of the cluster is required.").into());
                }
                group.validate(&id, action, data)?;
                let current = Group::capture(engine, &self.host_id, &id, caller)?;
                if !current.writable || group.membership != current.membership {
                    return Err(stale().into());
                }
                self.recheck_backup_operator(caller)?;
                Ok(self.shared_record(&current, &id, Some((base, action, data)))?)
            })
        })
    }
}
