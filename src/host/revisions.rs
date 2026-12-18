//! Group revisions and three-way settings commits (host interface contract).

use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Map, Value};

use super::{
    canonical_digest,
    error::{ErrorCode, HostError},
    sha256_hex, Clock,
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileGroup {
    IdentityAndNetwork,
    Passwords,
    LaunchAndMap,
    Mods,
    Schedule,
    Messages,
    Backups,
    Alerts,
    LiveSettings,
    AdminLists,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum SettingsGroup {
    App,
    #[serde(rename = "secrets")]
    AppSecrets,
    Profile {
        profile_id: String,
        group: ProfileGroup,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IniFile {
    pub profile_id: String,
    pub name: String,
}

#[derive(Debug)]
pub struct FieldEdit {
    /// An absent value is distinct from JSON null.
    pub base: Option<Value>,
    /// Absence deletes the field.
    pub value: Option<Value>,
}

#[derive(Debug)]
pub struct GroupEdit {
    pub base_revision: String,
    pub fields: BTreeMap<String, FieldEdit>,
}

#[derive(Debug)]
pub struct IniEdit {
    pub base_revision: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct Commit {
    pub groups: BTreeMap<SettingsGroup, GroupEdit>,
    pub ini_files: BTreeMap<IniFile, IniEdit>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub operator: String,
    pub at_ms: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldConflict {
    pub field: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<Value>,
    pub last_change: Option<Change>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupConflict {
    pub group: SettingsGroup,
    pub base_revision: String,
    pub current_revision: String,
    pub fields: Vec<FieldConflict>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IniConflict {
    pub file: IniFile,
    pub base_revision: String,
    pub current_revision: String,
    pub last_change: Option<Change>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RevisionConflict {
    #[serde(flatten)]
    pub error: HostError,
    pub groups: Vec<GroupConflict>,
    pub ini_files: Vec<IniConflict>,
}

#[derive(Debug)]
pub enum CommitError {
    Invalid(HostError),
    Conflict(RevisionConflict),
}

struct GroupState {
    editable: BTreeSet<String>,
    values: Map<String, Value>,
    last_changes: BTreeMap<String, Change>,
    secret_last_changes: BTreeMap<String, Change>,
}

pub struct Revisions<'a> {
    clock: &'a dyn Clock,
    groups: BTreeMap<SettingsGroup, GroupState>,
    /// Bytes as read, and who last saved them through `commit`.
    ini_files: BTreeMap<IniFile, (Vec<u8>, Option<Change>)>,
}

impl<'a> Revisions<'a> {
    pub fn new(clock: &'a dyn Clock) -> Self {
        Self {
            clock,
            groups: BTreeMap::new(),
            ini_files: BTreeMap::new(),
        }
    }

    pub fn add_group(
        &mut self,
        group: SettingsGroup,
        editable: impl IntoIterator<Item = impl Into<String>>,
        mut settings: Map<String, Value>,
    ) -> bool {
        let Entry::Vacant(entry) = self.groups.entry(group) else {
            return false;
        };
        let editable: BTreeSet<String> = editable.into_iter().map(Into::into).collect();
        settings.retain(|field, _| editable.contains(field));
        entry.insert(GroupState {
            editable,
            values: settings,
            last_changes: BTreeMap::new(),
            secret_last_changes: BTreeMap::new(),
        });
        true
    }

    /// Synchronize a group's live values from authoritative storage, keeping `last_changes` for unchanged fields.
    pub fn sync_group(
        &mut self,
        group: SettingsGroup,
        editable: impl IntoIterator<Item = impl Into<String>>,
        mut settings: Map<String, Value>,
    ) {
        let editable: BTreeSet<String> = editable.into_iter().map(Into::into).collect();
        settings.retain(|field, _| editable.contains(field));
        match self.groups.entry(group) {
            Entry::Vacant(entry) => {
                entry.insert(GroupState {
                    editable,
                    values: settings,
                    last_changes: BTreeMap::new(),
                    secret_last_changes: BTreeMap::new(),
                });
            }
            Entry::Occupied(mut entry) => {
                let state = entry.get_mut();
                state
                    .last_changes
                    .retain(|field, _| editable.contains(field) && state.values.get(field) == settings.get(field));
                state.editable = editable;
                state.values = settings;
            }
        }
    }

    /// Synchronize a group's live values and record attribution for the specific fields just mutated by `operator`.
    pub fn sync_and_record_changes(
        &mut self,
        group: SettingsGroup,
        editable: impl IntoIterator<Item = impl Into<String>>,
        settings: Map<String, Value>,
        changed_fields: impl IntoIterator<Item = String>,
        operator: &str,
    ) {
        self.sync_group(group.clone(), editable, settings);
        let Some(state) = self.groups.get_mut(&group) else {
            return;
        };
        let at_ms = self.clock.now_ms();
        for field in changed_fields {
            if state.editable.contains(&field) {
                state.last_changes.insert(
                    field,
                    Change {
                        operator: operator.into(),
                        at_ms,
                    },
                );
            }
        }
    }

    /// Record change attribution for write-only secret fields without storing secret values.
    pub fn record_secret_changes(
        &mut self,
        group: SettingsGroup,
        editable: impl IntoIterator<Item = impl Into<String>>,
        changed_fields: impl IntoIterator<Item = String>,
        operator: &str,
    ) {
        let allowed: BTreeSet<String> = editable.into_iter().map(Into::into).collect();
        let state = self.groups.entry(group).or_insert_with(|| GroupState {
            editable: allowed.clone(),
            values: Map::new(),
            last_changes: BTreeMap::new(),
            secret_last_changes: BTreeMap::new(),
        });
        let at_ms = self.clock.now_ms();
        for field in changed_fields {
            if allowed.contains(&field) {
                state.secret_last_changes.insert(
                    field,
                    Change {
                        operator: operator.into(),
                        at_ms,
                    },
                );
            }
        }
    }

    pub fn last_change(&self, group: &SettingsGroup, field: &str) -> Option<&Change> {
        let state = self.groups.get(group)?;
        state.last_changes.get(field).or_else(|| state.secret_last_changes.get(field))
    }

    pub fn add_ini(&mut self, file: IniFile, bytes: Vec<u8>) -> bool {
        let Entry::Vacant(entry) = self.ini_files.entry(file) else {
            return false;
        };
        entry.insert((bytes, None));
        true
    }

    pub fn values(&self, group: &SettingsGroup) -> Option<&Map<String, Value>> {
        self.groups.get(group).map(|state| &state.values)
    }

    pub fn group_revision(&self, group: &SettingsGroup) -> Option<String> {
        self.values(group).map(|values| canonical_digest(&Value::Object(values.clone())))
    }

    pub fn ini_bytes(&self, file: &IniFile) -> Option<&[u8]> {
        self.ini_files.get(file).map(|(bytes, _)| bytes.as_slice())
    }

    pub fn ini_revision(&self, file: &IniFile) -> Option<String> {
        self.ini_bytes(file).map(sha256_hex)
    }

    pub fn check_commit(&self, request: &Commit) -> Result<(), CommitError> {
        let mut groups = Vec::new();
        let mut ini_files = Vec::new();
        for (group, edit) in &request.groups {
            let state = self.groups.get(group).ok_or_else(|| {
                CommitError::Invalid(HostError::new(ErrorCode::UnknownField, "Unknown settings group").with_fields(["group"]))
            })?;
            let unknown: Vec<_> = edit.fields.keys().filter(|field| !state.editable.contains(*field)).collect();
            if !unknown.is_empty() {
                return Err(CommitError::Invalid(
                    HostError::new(ErrorCode::UnknownField, "Fields are outside the settings group").with_fields(unknown),
                ));
            }
            let fields: Vec<_> = edit
                .fields
                .iter()
                .filter_map(|(field, change)| {
                    let current = state.values.get(field);
                    (current != change.base.as_ref()).then(|| FieldConflict {
                        field: field.clone(),
                        current: current.cloned(),
                        last_change: state.last_changes.get(field).cloned(),
                    })
                })
                .collect();
            // Other fields can move without invalidating the edited fields' base values.
            if !fields.is_empty() {
                groups.push(GroupConflict {
                    group: group.clone(),
                    base_revision: edit.base_revision.clone(),
                    current_revision: canonical_digest(&Value::Object(state.values.clone())),
                    fields,
                });
            }
        }
        for (file, edit) in &request.ini_files {
            let current_revision = self.ini_revision(file).ok_or_else(|| {
                CommitError::Invalid(HostError::new(ErrorCode::UnknownField, "Unknown INI file").with_fields(["ini_file"]))
            })?;
            if current_revision != edit.base_revision {
                ini_files.push(IniConflict {
                    file: file.clone(),
                    base_revision: edit.base_revision.clone(),
                    current_revision,
                    last_change: self.ini_files[file].1.clone(),
                });
            }
        }
        if !groups.is_empty() || !ini_files.is_empty() {
            let fields: BTreeSet<_> = groups
                .iter()
                .flat_map(|group| &group.fields)
                .map(|field| &field.field)
                .chain(ini_files.iter().map(|conflict| &conflict.file.name))
                .collect();
            return Err(CommitError::Conflict(RevisionConflict {
                error: HostError::new(ErrorCode::RevisionConflict, "Settings changed since editing began").with_fields(fields),
                groups,
                ini_files,
            }));
        }
        Ok(())
    }

    pub fn commit(&mut self, operator: &str, request: Commit) -> Result<(), CommitError> {
        self.check_commit(&request)?;

        let at_ms = self.clock.now_ms();
        for (group, edit) in request.groups {
            let state = self.groups.get_mut(&group).expect("group was validated");
            for (field, change) in edit.fields {
                if change.base == change.value {
                    continue;
                }
                state.last_changes.insert(
                    field.clone(),
                    Change {
                        operator: operator.into(),
                        at_ms,
                    },
                );
                if let Some(value) = change.value {
                    state.values.insert(field, value);
                } else {
                    state.values.remove(&field);
                }
            }
        }
        for (file, edit) in request.ini_files {
            let stored = self.ini_files.get_mut(&file).expect("INI file was validated");
            if stored.0 != edit.bytes {
                *stored = (
                    edit.bytes,
                    Some(Change {
                        operator: operator.into(),
                        at_ms,
                    }),
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{canonical_digest, error::ErrorCode, sha256_hex, TestClock};
    use serde_json::json;

    fn object(value: Value) -> Map<String, Value> {
        serde_json::from_value(value).unwrap()
    }

    fn profile(group: ProfileGroup) -> SettingsGroup {
        SettingsGroup::Profile {
            profile_id: "server-1".into(),
            group,
        }
    }

    fn settings(clock: &TestClock) -> Revisions<'_> {
        let mut store = Revisions::new(clock);
        store.add_group(
            profile(ProfileGroup::IdentityAndNetwork),
            ["name", "port", "description"],
            object(json!({"name":"Island", "port":7777, "player_history":[1]})),
        );
        store.add_group(SettingsGroup::App, ["theme"], object(json!({"theme":"light"})));
        store
    }

    fn edit(base_revision: &str, field: &str, base: Option<Value>, value: Option<Value>) -> GroupEdit {
        GroupEdit {
            base_revision: base_revision.into(),
            fields: BTreeMap::from([(field.into(), FieldEdit { base, value })]),
        }
    }

    fn commit(group: SettingsGroup, edit: GroupEdit) -> Commit {
        Commit {
            groups: BTreeMap::from([(group, edit)]),
            ..Commit::default()
        }
    }

    fn conflict(error: CommitError) -> RevisionConflict {
        match error {
            CommitError::Conflict(details) => details,
            other => panic!("expected conflict, got {other:?}"),
        }
    }

    #[test]
    fn revisions_hash_only_operator_editable_fields() {
        let clock = TestClock::new(0);
        let group = profile(ProfileGroup::Schedule);
        let editable = ["countdown"];
        let mut a = Revisions::new(&clock);
        let mut b = Revisions::new(&clock);
        a.add_group(
            group.clone(),
            editable,
            object(json!({
                "countdown": 10, "player_history": [], "versions": "v1",
                "next_wipe_date": "today", "handled_restarts": [], "one_shot_switch": true,
                "key_last_used": 5
            })),
        );
        b.add_group(
            group.clone(),
            editable,
            object(json!({
                "countdown": 10, "player_history": [1], "versions": "v2",
                "next_wipe_date": "tomorrow", "handled_restarts": [2], "one_shot_switch": false,
                "key_last_used": 10
            })),
        );
        let expected = canonical_digest(&json!({"countdown":10}));
        assert_eq!(a.group_revision(&group), Some(expected.clone()));
        assert_eq!(b.group_revision(&group), Some(expected));
    }

    #[test]
    fn three_way_commit_applies_unchanged_fields_when_other_fields_moved() {
        let clock = TestClock::new(100);
        let mut store = settings(&clock);
        let group = profile(ProfileGroup::IdentityAndNetwork);
        let base = store.group_revision(&group).unwrap();
        let app_revision = store.group_revision(&SettingsGroup::App);
        store
            .commit(
                "alice",
                commit(group.clone(), edit(&base, "port", Some(json!(7777)), Some(json!(7778)))),
            )
            .unwrap();
        assert_ne!(store.group_revision(&group).as_ref(), Some(&base));
        store
            .commit(
                "bob",
                commit(group.clone(), edit(&base, "name", Some(json!("Island")), Some(json!("Center")))),
            )
            .unwrap();
        assert_eq!(store.values(&group), Some(&object(json!({"name":"Center","port":7778}))));
        assert_eq!(store.group_revision(&SettingsGroup::App), app_revision);
    }

    #[test]
    fn conflicting_edit_reports_current_value_operator_and_time() {
        let clock = TestClock::new(100);
        let mut store = settings(&clock);
        let group = profile(ProfileGroup::IdentityAndNetwork);
        let base = store.group_revision(&group).unwrap();
        store
            .commit(
                "alice",
                commit(group.clone(), edit(&base, "port", Some(json!(7777)), Some(json!(7778)))),
            )
            .unwrap();
        let current = store.group_revision(&group).unwrap();
        clock.set(200);
        let details = conflict(
            store
                .commit(
                    "bob",
                    commit(group.clone(), edit(&base, "port", Some(json!(7777)), Some(json!(7779)))),
                )
                .unwrap_err(),
        );
        assert_eq!(details.error.code, ErrorCode::RevisionConflict);
        assert_eq!(details.error.fields, ["port"]);
        assert_eq!(details.groups[0].group, group);
        assert_eq!(details.groups[0].base_revision, base);
        assert_eq!(details.groups[0].current_revision, current);
        let field = &details.groups[0].fields[0];
        assert_eq!(field.current, Some(json!(7778)));
        assert_eq!(
            field.last_change,
            Some(Change {
                operator: "alice".into(),
                at_ms: 100
            })
        );
        assert_eq!(store.values(&group).unwrap()["port"], 7778);
    }

    #[test]
    fn missing_and_null_are_distinct_even_with_matching_revision() {
        let clock = TestClock::new(100);
        let mut store = settings(&clock);
        let group = profile(ProfileGroup::IdentityAndNetwork);
        let base = store.group_revision(&group).unwrap();
        store
            .commit("alice", commit(group.clone(), edit(&base, "description", None, Some(Value::Null))))
            .unwrap();
        let current = store.group_revision(&group).unwrap();
        let details = conflict(
            store
                .commit(
                    "bob",
                    commit(group.clone(), edit(&current, "description", None, Some(json!("new")))),
                )
                .unwrap_err(),
        );
        assert_eq!(details.groups[0].fields[0].current, Some(Value::Null));
        store
            .commit(
                "alice",
                commit(group.clone(), edit(&current, "description", Some(Value::Null), None)),
            )
            .unwrap();
        assert_eq!(store.group_revision(&group).unwrap(), base);
        let details = conflict(
            store
                .commit(
                    "bob",
                    commit(group, edit(&current, "description", Some(Value::Null), Some(json!("new")))),
                )
                .unwrap_err(),
        );
        assert_eq!(details.groups[0].fields[0].current, None);
        assert!(serde_json::to_value(&details.groups[0].fields[0]).unwrap().get("current").is_none());
    }

    #[test]
    fn operator_commit_refuses_fields_outside_group_mapping() {
        let clock = TestClock::new(100);
        let mut store = settings(&clock);
        let group = profile(ProfileGroup::IdentityAndNetwork);
        let base = store.group_revision(&group).unwrap();
        let error = store
            .commit("alice", commit(group.clone(), edit(&base, "player_history", None, Some(json!([])))))
            .unwrap_err();
        let CommitError::Invalid(error) = error else {
            panic!("expected invalid field")
        };
        assert_eq!(error.code, ErrorCode::UnknownField);
        assert_eq!(error.fields, ["player_history"]);
        assert_eq!(store.group_revision(&group).unwrap(), base);
    }

    #[test]
    fn ini_revision_compares_exact_bytes_and_tracks_each_file() {
        let clock = TestClock::new(100);
        let mut store = settings(&clock);
        let file = IniFile {
            profile_id: "server-1".into(),
            name: "Game.ini".into(),
        };
        let other = IniFile {
            name: "GameUserSettings.ini".into(),
            ..file.clone()
        };
        store.add_ini(file.clone(), b"[Game]\r\n".to_vec());
        store.add_ini(other.clone(), b"[Game]\r\n".to_vec());
        let base = sha256_hex(b"[Game]\r\n");
        assert_eq!(store.ini_revision(&file), Some(base.clone()));
        let request = |bytes: &[u8]| Commit {
            ini_files: BTreeMap::from([(
                file.clone(),
                IniEdit {
                    base_revision: base.clone(),
                    bytes: bytes.to_vec(),
                },
            )]),
            ..Commit::default()
        };
        store.commit("alice", request(b"[Game]\n")).unwrap();
        let details = conflict(store.commit("bob", request(b"")).unwrap_err());
        assert_eq!(details.error.code, ErrorCode::RevisionConflict);
        assert_eq!(details.ini_files[0].file, file);
        assert_eq!(details.ini_files[0].current_revision, sha256_hex(b"[Game]\n"));
        assert_eq!(
            details.ini_files[0].last_change,
            Some(Change {
                operator: "alice".into(),
                at_ms: 100
            })
        );
        assert_eq!(store.ini_bytes(&file), Some(b"[Game]\n".as_slice()));
        assert_eq!(store.ini_revision(&other), Some(base));
    }

    #[test]
    fn multi_revision_commit_applies_all_groups_and_ini_or_none() {
        let clock = TestClock::new(100);
        let mut store = settings(&clock);
        let group = profile(ProfileGroup::IdentityAndNetwork);
        let file = IniFile {
            profile_id: "server-1".into(),
            name: "Game.ini".into(),
        };
        store.add_ini(file.clone(), b"old".to_vec());
        let group_base = store.group_revision(&group).unwrap();
        let app_base = store.group_revision(&SettingsGroup::App).unwrap();
        let ini_base = store.ini_revision(&file).unwrap();
        let request = |ini_revision: &str| Commit {
            groups: BTreeMap::from([
                (
                    SettingsGroup::App,
                    edit(&app_base, "theme", Some(json!("light")), Some(json!("dark"))),
                ),
                (
                    group.clone(),
                    edit(&group_base, "name", Some(json!("Island")), Some(json!("Center"))),
                ),
            ]),
            ini_files: BTreeMap::from([(
                file.clone(),
                IniEdit {
                    base_revision: ini_revision.into(),
                    bytes: b"new".to_vec(),
                },
            )]),
        };
        assert!(store.commit("alice", request("stale")).is_err());
        assert_eq!(store.group_revision(&group).as_deref(), Some(group_base.as_str()));
        assert_eq!(store.group_revision(&SettingsGroup::App).as_deref(), Some(app_base.as_str()));
        assert_eq!(store.ini_revision(&file).as_deref(), Some(ini_base.as_str()));
        store.commit("alice", request(&ini_base)).unwrap();
        assert_eq!(store.values(&group).unwrap()["name"], "Center");
        assert_eq!(store.values(&SettingsGroup::App).unwrap()["theme"], "dark");
        assert_eq!(store.ini_bytes(&file), Some(b"new".as_slice()));
    }
}
