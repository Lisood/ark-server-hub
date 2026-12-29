//! Linux operator credentials. The file contains hashes of raw tokens only.
use super::{error, ErrorCode, Result};
use chrono::{DateTime, Days, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::Mutex,
};

const FILE: &str = "operators.json";
const SCHEMA: u64 = 1;
static WRITER: Mutex<()> = Mutex::new(());
static ACTIVITY: Mutex<Activity> = Mutex::new(Activity { file: None, until: None });

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Set {
    Read,
    Operate,
    BackupList,
    BackupDownload,
    BackupVerify,
    BackupRestore,
    BackupPrune,
    BackupWipe,
    Configure,
    Files,
    Credentials,
    Host,
}

#[derive(Deserialize, Serialize)]
struct Store {
    schema: u64,
    keys: Vec<Key>,
    #[serde(flatten)]
    unknown: Map<String, Value>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Key {
    pub(super) id: String,
    sha256: String,
    sets: Vec<Set>,
    #[serde(with = "rfc3339")]
    expires: DateTime<Utc>,
    #[serde(with = "rfc3339")]
    created: DateTime<Utc>,
    label: String,
    #[serde(flatten)]
    unknown: Map<String, Value>,
}

mod rfc3339 {
    use super::{DateTime, Deserialize, SecondsFormat, Utc};
    use serde::{Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(value: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_rfc3339_opts(SecondsFormat::AutoSi, true))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<DateTime<Utc>, D::Error> {
        let value = String::deserialize(deserializer)?;
        DateTime::parse_from_rfc3339(&value)
            .map(|time| time.with_timezone(&Utc))
            .map_err(serde::de::Error::custom)
    }
}

/// A queued operation belongs to one token, even when its ID is later reused.
/// Keep this binding in memory only. Audit and job records use the public ID.
#[derive(Clone)]
pub(super) struct KeyBinding {
    id: String,
    sha256: String,
}

impl Key {
    pub(crate) fn dashboard_auth(&self) -> crate::engine::RestartAuth {
        let binding = self.binding();
        let dir = crate::config::Config::folder();
        crate::engine::RestartAuth::new(
            "operator",
            self.id.clone(),
            vec!["operate"],
            move || {
                if binding.verify(&dir, &[Set::Operate], Utc::now()) {
                    Ok(())
                } else {
                    Err("This access key is no longer authorized.".into())
                }
            },
            None,
        )
    }

    pub(super) fn binding(&self) -> KeyBinding {
        KeyBinding {
            id: self.id.clone(),
            sha256: self.sha256.clone(),
        }
    }

    pub(super) fn allows(&self, set: Set) -> bool {
        self.sets.contains(&set)
    }

    pub(super) fn sets(&self) -> &[Set] {
        &self.sets
    }

    pub(crate) fn label(&self) -> &str {
        &self.label
    }

    pub(crate) fn reads(&self) -> bool {
        self.allows(Set::Read)
    }

    pub(crate) fn downloads_backups(&self) -> bool {
        self.allows(Set::BackupDownload)
    }

    pub(crate) fn operates(&self) -> bool {
        self.allows(Set::Operate)
    }

    pub(crate) fn configures(&self) -> bool {
        self.allows(Set::Configure)
    }

    pub(super) fn reply(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "token": null,
            "sets": self.sets,
            "expires": self.expires.to_rfc3339_opts(SecondsFormat::AutoSi, true),
            "created": self.created.to_rfc3339_opts(SecondsFormat::AutoSi, true),
            "label": self.label,
        })
    }
}

fn unavailable(why: impl std::fmt::Display) -> super::HostError {
    error(ErrorCode::StateUnavailable, format!("Operator credentials: {why}"))
}

const MAX_STORE_BYTES: u64 = 4 * 1024 * 1024;

fn load(dir: &Path, check_permissions: bool) -> Result<Option<Store>> {
    let open = || {
        let dir = File::open(dir)?;
        crate::linux::fs::open_regular(dir.as_fd(), Path::new(FILE))
    };
    let file = match open() {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unavailable(error)),
    };
    let meta = file.metadata().map_err(unavailable)?;
    if check_permissions {
        // SAFETY: geteuid has no pointer arguments.
        if meta.mode() & 0o777 != 0o600 || meta.uid() != unsafe { libc::geteuid() } {
            return Err(unavailable(
                "operators.json must have mode 0600 and be owned by the service account",
            ));
        }
    }
    if meta.len() > MAX_STORE_BYTES {
        return Err(unavailable("operators.json exceeds maximum allowed size"));
    }
    let mut json = Vec::new();
    file.take(MAX_STORE_BYTES + 1).read_to_end(&mut json).map_err(unavailable)?;
    if json.len() as u64 > MAX_STORE_BYTES {
        return Err(unavailable("operators.json exceeds maximum allowed size"));
    }
    let doc: Value = serde_json::from_slice(&json).map_err(unavailable)?;
    if doc["schema"].as_u64().is_some_and(|schema| schema > SCHEMA) {
        return Err(error(ErrorCode::SchemaTooNew, "Operator credentials were written by a newer Hub"));
    }
    let store: Store = serde_json::from_value(doc).map_err(unavailable)?;
    if store.schema != SCHEMA {
        return Err(unavailable("operators.json has an invalid schema"));
    }
    Ok(Some(store))
}

#[cfg(feature = "headless")]
pub(super) fn check_version(dir: &Path) -> Result<()> {
    load(dir, false).map(|_| ())
}

#[derive(PartialEq, Eq)]
struct FileRevision {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[derive(Default)]
struct Activity {
    file: Option<(PathBuf, FileRevision)>,
    until: Option<DateTime<Utc>>,
}

impl Activity {
    fn check(&mut self, path: PathBuf, now: DateTime<Utc>, read_latest_expiry: impl FnOnce() -> Option<DateTime<Utc>>) -> bool {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            *self = Self::default();
            return false;
        };
        let file = Some((
            path,
            FileRevision {
                device: meta.dev(),
                inode: meta.ino(),
                size: meta.len(),
                modified: (meta.mtime(), meta.mtime_nsec()),
                // Ownership and mode changes must also invalidate the cache.
                changed: (meta.ctime(), meta.ctime_nsec()),
            },
        ));
        if self.file != file {
            self.until = read_latest_expiry();
            self.file = file;
        }
        self.until.is_some_and(|until| until > now)
    }
}

pub(crate) fn has_active(dir: &Path) -> bool {
    crate::engine::lock(&ACTIVITY).check(dir.join(FILE), Utc::now(), || {
        load(dir, true)
            .ok()
            .flatten()?
            .keys
            .into_iter()
            .filter(|key| is_token_hex(&key.sha256))
            .map(|key| key.expires)
            .max()
    })
}

fn is_token_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

pub(crate) fn bearer(header: Option<&str>) -> Option<&str> {
    let token = header?.strip_prefix("Bearer ")?;
    is_token_hex(token).then_some(token)
}

fn digest_eq(a: &str, b: &str) -> bool {
    match (<[u8; 64]>::try_from(a.as_bytes()), <[u8; 64]>::try_from(b.as_bytes())) {
        (Ok(a), Ok(b)) => constant_time_eq::constant_time_eq_n(&a, &b),
        _ => false,
    }
}

pub(crate) fn authenticate(dir: &Path, header: Option<&str>, now: DateTime<Utc>) -> Option<Key> {
    let token = bearer(header)?;
    let token: Vec<u8> = (0..token.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&token[i..i + 2], 16).unwrap())
        .collect();
    let digest = crate::host::sha256_hex(&token);
    let mut found = None;
    for key in load(dir, true).ok()??.keys {
        // Compare every stored digest, even an expired one or one after a matching entry.
        if digest_eq(&key.sha256, &digest) & (key.expires > now) {
            found = Some(key);
        }
    }
    found
}

fn invalidate_activity() {
    *crate::engine::lock(&ACTIVITY) = Activity::default();
}

fn check_no_unknown(store: &Store) -> Result<()> {
    if !store.unknown.is_empty() || store.keys.iter().any(|key| !key.unknown.is_empty()) {
        return Err(unavailable("operators.json contains unknown fields and was kept"));
    }
    Ok(())
}

fn write_store(dir: &Path, store: &Store, replace: bool) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(store).map_err(unavailable)?;
    let dir = File::open(dir).map_err(unavailable)?;
    let name = OsStr::new(FILE);
    if replace {
        crate::linux::fs::replace_file(dir.as_fd(), name, &bytes, 0o600, &[]).map_err(unavailable)?;
    } else {
        crate::linux::fs::create_file(dir.as_fd(), name, &bytes, 0o600).map_err(unavailable)?;
    }
    invalidate_activity();
    Ok(())
}

pub(super) fn list(dir: &Path) -> Result<Vec<Value>> {
    let Some(store) = load(dir, true)? else {
        return Ok(Vec::new());
    };
    Ok(store.keys.iter().map(Key::reply).collect())
}

pub(super) fn mint(dir: &Path, id: String, sets: Vec<Set>, days: u64, label: String, now: DateTime<Utc>) -> Result<(Value, String)> {
    let _writer = crate::engine::lock(&WRITER);
    let existing = load(dir, true)?;
    let replace = existing.is_some();
    let mut store = existing.unwrap_or(Store {
        schema: SCHEMA,
        keys: Vec::new(),
        unknown: Map::new(),
    });
    check_no_unknown(&store)?;
    if store.keys.iter().any(|existing| existing.id == id) {
        return Err(error(ErrorCode::OperationRefused, "An access key with that id already exists").with_fields(["id"]));
    }
    let token = crate::secure::random_bytes(32);
    let key = Key {
        id,
        sha256: crate::host::sha256_hex(&token),
        sets,
        expires: now
            .checked_add_days(Days::new(days))
            .ok_or_else(|| unavailable("expiry is out of range"))?,
        created: now,
        label,
        unknown: Map::new(),
    };
    let reply = key.reply();
    store.keys.push(key);
    write_store(dir, &store, replace)?;
    Ok((reply, crate::secure::to_hex(&token)))
}

pub(super) fn revoke(dir: &Path, id: &str) -> Result<Value> {
    let _writer = crate::engine::lock(&WRITER);
    let mut store = load(dir, true)?.ok_or_else(|| error(ErrorCode::OperationRefused, "No access key has that id").with_fields(["id"]))?;
    check_no_unknown(&store)?;
    let Some(pos) = store.keys.iter().position(|key| key.id == id) else {
        return Err(error(ErrorCode::OperationRefused, "No access key has that id").with_fields(["id"]));
    };
    let removed = store.keys.remove(pos);
    let mut reply = removed.reply();
    reply["revoked"] = Value::Bool(true);
    write_store(dir, &store, true)?;
    Ok(reply)
}

pub(super) fn rotate(
    dir: &Path,
    id: &str,
    days: Option<u64>,
    sets: Option<Vec<Set>>,
    label: Option<String>,
    now: DateTime<Utc>,
) -> Result<(Value, String)> {
    let _writer = crate::engine::lock(&WRITER);
    let mut store = load(dir, true)?.ok_or_else(|| error(ErrorCode::OperationRefused, "No access key has that id").with_fields(["id"]))?;
    check_no_unknown(&store)?;
    let Some(key) = store.keys.iter_mut().find(|key| key.id == id) else {
        return Err(error(ErrorCode::OperationRefused, "No access key has that id").with_fields(["id"]));
    };
    let token = crate::secure::random_bytes(32);
    key.sha256 = crate::host::sha256_hex(&token);
    if let Some(days) = days {
        key.expires = now
            .checked_add_days(Days::new(days))
            .ok_or_else(|| unavailable("expiry is out of range"))?;
    }
    if let Some(sets) = sets {
        key.sets = sets;
    }
    if let Some(label) = label {
        key.label = label;
    }
    let reply = key.reply();
    write_store(dir, &store, true)?;
    Ok((reply, crate::secure::to_hex(&token)))
}

impl KeyBinding {
    pub(super) fn bind_ticket(&self, mac: &mut ring::hmac::Context) {
        mac.update(self.sha256.as_bytes());
    }

    pub(super) fn verify(&self, dir: &Path, required: &[Set], now: DateTime<Utc>) -> bool {
        let Ok(Some(store)) = load(dir, true) else {
            return false;
        };
        store.keys.iter().any(|key| {
            key.id == self.id && digest_eq(&key.sha256, &self.sha256) && key.expires > now && required.iter().all(|set| key.allows(*set))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Directory(std::path::PathBuf);

    impl Directory {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ash-operators-{}", crate::config::new_id()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn bearer_uses_raw_token_hash_fixed_width_matches_expiry_and_sets() {
        let dir = Directory::new();
        let now = Utc::now();
        let (read, token) = mint(&dir.0, "read-id".into(), vec![Set::Read], 1, "Reader".into(), now).unwrap();
        mint(&dir.0, "other-id".into(), vec![Set::Operate], 1, "Operator".into(), now).unwrap();
        let text = fs::read_to_string(dir.0.join(FILE)).unwrap();
        assert!(!text.contains(&token));
        assert_eq!(read["token"], Value::Null);
        assert_eq!(token.len(), 64);
        let header = format!("Bearer {token}");
        let key = authenticate(&dir.0, Some(&header), now).unwrap();
        assert_eq!(key.id, "read-id");
        assert!(key.allows(Set::Read));
        assert!(!key.allows(Set::Operate));
        assert!(authenticate(&dir.0, Some(&header), now + Days::new(1)).is_none());
        assert!(authenticate(&dir.0, Some(&format!("Bearer {}", "0".repeat(64))), now).is_none());
        assert!(bearer(Some(&format!("Bearer {}", "A".repeat(64)))).is_none());
        assert_eq!(fs::metadata(dir.0.join(FILE)).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn operator_store_reads_unknown_fields_and_refuses_to_rewrite_them() {
        let dir = Directory::new();
        let now = Utc::now();
        let (_, token) = mint(&dir.0, "one".into(), vec![Set::Read], 1, "One".into(), now).unwrap();
        let path = dir.0.join(FILE);
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["keys"][0]["futureField"] = Value::Bool(true);
        let text = doc.to_string();
        fs::write(&path, &text).unwrap();
        assert!(authenticate(&dir.0, Some(&format!("Bearer {token}")), now).is_some());
        assert!(mint(&dir.0, "two".into(), vec![Set::Read], 1, "Two".into(), now).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn listener_activity_reuses_an_unchanged_file_and_still_expires() {
        let dir = Directory::new();
        let path = dir.0.join(FILE);
        let now = Utc::now();
        fs::write(&path, b"first").unwrap();
        let mut activity = Activity::default();
        let until = now + Days::new(1);
        assert!(activity.check(path.clone(), now, || Some(until)));
        assert!(activity.check(path.clone(), now, || panic!("reparsed an unchanged file")));
        assert!(!activity.check(path.clone(), until, || panic!("reparsed an expired file")));
        fs::write(&path, b"changed length").unwrap();
        assert!(activity.check(path.clone(), until, || Some(until + Days::new(1))));
        fs::remove_file(&path).unwrap();
        assert!(!activity.check(path, until, || panic!("read a missing file")));
    }

    #[test]
    fn list_rotate_and_revoke_change_only_the_named_key() {
        let dir = Directory::new();
        let now = Utc::now();
        let (_, first) = mint(&dir.0, "one".into(), vec![Set::Read], 1, "One".into(), now).unwrap();
        let (_, second) = mint(&dir.0, "two".into(), vec![Set::Operate], 1, "Two".into(), now).unwrap();
        let bearer = |token: &str| format!("Bearer {token}");
        let first_binding = authenticate(&dir.0, Some(&bearer(&first)), now).unwrap().binding();
        let second_binding = authenticate(&dir.0, Some(&bearer(&second)), now).unwrap().binding();
        let listed = list(&dir.0).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["label"], "One");
        assert_eq!(listed[1]["sets"], serde_json::json!(["operate"]));
        assert!(listed.iter().all(|key| key["token"].is_null() && key["created"].is_string()));
        let text = Value::Array(listed).to_string();
        assert!(!text.contains(&first) && !text.contains(&second));

        let (reply, rotated) = rotate(&dir.0, "one", Some(3), None, None, now).unwrap();
        assert_eq!(reply["id"], "one");
        assert!(reply["token"].is_null());
        assert_ne!(rotated, first);
        assert!(
            authenticate(&dir.0, Some(&bearer(&first)), now).is_none(),
            "the old token stops at once"
        );
        assert!(!first_binding.verify(&dir.0, &[Set::Read], now), "rotation invalidates queued work");
        let fresh = authenticate(&dir.0, Some(&bearer(&rotated)), now).unwrap();
        assert_eq!(fresh.id, "one");
        assert!(
            fresh.binding().verify(&dir.0, &[Set::Read], now + Days::new(2)),
            "the new expiry applies"
        );
        assert!(
            authenticate(&dir.0, Some(&bearer(&second)), now).is_some(),
            "other keys are untouched"
        );
        assert!(!fs::read_to_string(dir.0.join(FILE)).unwrap().contains(&rotated));

        let revoked = revoke(&dir.0, "two").unwrap();
        assert_eq!(revoked["id"], "two");
        assert_eq!(revoked["revoked"], true);
        assert!(authenticate(&dir.0, Some(&bearer(&second)), now).is_none());
        assert!(!second_binding.verify(&dir.0, &[Set::Operate], now));
        assert_eq!(list(&dir.0).unwrap().len(), 1);
        assert_eq!(revoke(&dir.0, "two").unwrap_err().code, ErrorCode::OperationRefused);
        assert_eq!(
            rotate(&dir.0, "two", None, None, None, now).unwrap_err().code,
            ErrorCode::OperationRefused
        );
        revoke(&dir.0, "one").unwrap();
        assert!(!has_active(&dir.0), "no key is left to open the listener");
        assert_eq!(fs::metadata(dir.0.join(FILE)).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn verify_key_checks_presence_expiry_and_required_permissions() {
        let dir = Directory::new();
        let now = Utc::now();
        let issue = || {
            let (_, token) = mint(&dir.0, "op-1".into(), vec![Set::Read, Set::Operate], 1, "Op".into(), now).unwrap();
            authenticate(&dir.0, Some(&format!("Bearer {token}")), now).unwrap().binding()
        };
        let original = issue();
        assert!(original.verify(&dir.0, &[Set::Operate], now));
        assert!(original.verify(&dir.0, &[Set::Read, Set::Operate], now));
        assert!(!original.verify(&dir.0, &[Set::Configure], now));
        assert!(!original.verify(&dir.0, &[Set::Operate], now + Days::new(1)));
        revoke(&dir.0, "op-1").unwrap();
        assert!(!original.verify(&dir.0, &[Set::Operate], now));
        let replacement = issue();
        assert!(replacement.verify(&dir.0, &[Set::Operate], now));
        assert!(
            !original.verify(&dir.0, &[Set::Operate], now),
            "reusing an ID must not revive queued work"
        );
    }
}
