use super::*;

type Tree = BTreeMap<String, String>;

const MERGE_CHANGED: &str = "Settings changed since comparison. Review the update again.";
const OLDER_PACKAGE: &str = "This older package may not read the current database. Check compatibility with the publisher before you go back to the previous version, or recover a matching package and data backup together.";

/// Walk only regular files. Hash the original while copying into a private, new
/// directory so a snapshot never inherits the source's possibly shared ACL.
pub(super) fn tree(root: &Path, dest: Option<&Path>) -> Result<Tree> {
    walk_tree(root, dest).map(|(tree, _)| tree)
}
pub(super) fn walk_tree(root: &Path, dest: Option<&Path>) -> Result<(Tree, u64)> {
    let mut free = dest.map(space).transpose()?.unwrap_or(u64::MAX);
    let mut bytes = 0u64;
    let mut pending = vec![String::new()];
    let mut seen = BTreeSet::new();
    let mut result = Tree::new();
    while let Some(prefix) = pending.pop() {
        let dir = root.join(&prefix);
        root_id(&dir)?;
        for e in fs::read_dir(dir).map_err(err)? {
            let e = e.map_err(err)?;
            let leaf = e.file_name().into_string().map_err(|_| "Unsupported filename.")?;
            let name = format!("{prefix}{leaf}");
            if !valid(&leaf) || !seen.insert(name.to_ascii_lowercase()) || seen.len() > 65_536 || name.matches('/').count() > 32 {
                return Err(
                    "Check for duplicate or unsupported filenames. Each plugin can contain up to 65,536 entries and 32 subfolder levels."
                        .into(),
                );
            }
            let meta = fs::symlink_metadata(e.path()).map_err(err)?;
            if paths::is_reparse(&meta) {
                return Err("A link or junction prevents a safe snapshot.".into());
            }
            let lower = leaf.to_ascii_lowercase();
            if meta.is_file() && meta.len() != 0 && (lower.ends_with("-wal") || lower.ends_with("-journal")) {
                return Err(
                    "A database still has pending writes. Close its writer and complete a clean checkpoint before continuing.".into(),
                );
            }
            let target = dest.map(|d| d.join(&name));
            if meta.is_dir() {
                if let Some(path) = target {
                    fs::create_dir(path).map_err(err)?
                }
                result.insert(name.clone(), String::new());
                pending.push(format!("{name}/"));
            } else {
                let mut input = ordinary_file(&e.path())?;
                let (hash, len) = if let Some(path) = target {
                    free = free
                        .checked_sub(meta.len())
                        .ok_or("Not enough space for a private plugin snapshot and recovery journal.")?;
                    let mut out = File::create_new(path).map_err(err)?;
                    let stats = hashing::copy_hashed(&mut input, &mut out, u64::MAX, |_| {})
                        .map_err(|_| "Cannot create the private plugin copy. Check free space and permissions.")?;
                    out.sync_all().map_err(err)?;
                    stats
                } else {
                    hashing::sha256_of(&mut input).map_err(err)?
                };
                if len != meta.len() {
                    return Err("A file changed while the Hub copied it. Close any external editors or database writers and retry.".into());
                }
                bytes = bytes.saturating_add(len);
                result.insert(name, hash);
            }
        }
    }
    Ok((result, bytes))
}
fn digest(dir: &Path) -> Result<String> {
    Ok(sha(&encode(&tree(dir, None)?)?))
}
pub(super) fn verify(dir: &Path, expected: &str) -> Result<()> {
    if digest(dir)? != expected {
        return Err("Plugin contents changed. Keep all copies and review before continuing.".into());
    }
    Ok(())
}
pub(super) fn stage(root: &Path, id: &str) -> Result<PathBuf> {
    if id.len() != 16 || !id.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err("Invalid recovery identifier.".into());
    }
    let dir = root.join(STORE).join(id);
    check_path(root, &dir)?;
    Ok(dir)
}
fn save_intent(root: &Path, intent: &Intent) -> Result<()> {
    let bytes = encode(intent)?;
    if bytes.len() as u64 > MAX_MANIFEST * 2 + 65536 {
        return Err("The plugin journal would exceed its safety limit.".into());
    }
    config::atomic_write(&root.join(JOURNAL), &bytes).map_err(err)
}
#[derive(Serialize, Deserialize)]
struct Intent {
    members: Vec<Member>,
    old: Manifest,
    new: Manifest,
    old_present: bool,
    committed: bool,
}
#[derive(Serialize, Deserialize)]
struct Member {
    #[serde(default)]
    settings_file: Option<String>,
    // Older journals have a separate candidate even for toggles.
    #[serde(default)]
    move_only: bool,
    // Only older versions wrote this, to record a plugin without replacing its folder. Their journals can still need recovery.
    #[serde(default)]
    baseline_only: bool,
    id: String,
    name: String,
    source: Option<bool>,
    target: Option<bool>,
    before: String,
    after: String,
}
#[cfg(test)]
thread_local! { pub(super) static INTERRUPT:std::cell::Cell<u8> = const {std::cell::Cell::new(0)}; }
#[cfg(test)]
fn interrupt(step: u8) {
    INTERRUPT.with(|pending| {
        if pending.get() == step {
            pending.set(0);
            panic!("simulated loss of writer at step {step}");
        }
    });
}
impl Member {
    fn settings_path(&self, root: &Path, file: &str) -> Result<PathBuf> {
        if self.move_only || self.source.is_none() || self.source != self.target || !settings(file) {
            return Err("Invalid settings transaction. Keep the original files for recovery.".into());
        }
        let path = config_path(root, &self.name, file)?;
        if path != folder(root, &self.name, self.source.unwrap()).join(file) {
            return Err("The plugin moved during the settings change.".into());
        }
        Ok(path)
    }

    fn publish_settings(&self, root: &Path, file: &str, restore: bool) -> Result<()> {
        let path = self.settings_path(root, file)?;
        let (part, expected, next) = if restore {
            ("snapshot", &self.after, &self.before)
        } else {
            ("candidate", &self.before, &self.after)
        };
        let saved = stage(root, &self.id)?.join(part);
        let bytes = read(&saved, MAX_CONFIG)?;
        if sha(&bytes) != *next {
            return Err("The private settings copy changed. Keep all copies for repair.".into());
        }
        config::atomic_write_once(&path, &bytes, true, || {
            let current = self
                .settings_path(root, file)
                .and_then(|path| read(&path, MAX_CONFIG))
                .map_err(io::Error::other)?;
            if sha(&current) != *expected {
                return Err(io::Error::other(
                    "Settings changed before publication. Reopen the file and review your edits.",
                ));
            }
            Ok(())
        })
        .map_err(err)
    }
}

impl Intent {
    fn swap(&mut self, root: &Path, staging: &mut [Staging]) -> Result<()> {
        save_intent(root, self)?;
        // After the first durable intent, recovery alone owns all members.
        for guard in staging {
            guard.1 = false;
        }
        // The journal now owns every staged directory, including the adoption
        // baseline which is intentionally retained after its first commit.
        for member in &self.members {
            clear_preparing(&stage(root, &member.id)?)?;
        }
        #[cfg(test)]
        interrupt(1);
        for member in &self.members {
            let base = stage(root, &member.id)?;
            if let Some(file) = &member.settings_file {
                member.publish_settings(root, file, false)?;
                #[cfg(test)]
                interrupt(3);
                continue;
            }
            if let Some(enabled) = member.source {
                let src = folder(root, &member.name, enabled);
                check_path(root, &src)?;
                verify(&src, &member.before)?;
                if member.baseline_only {
                    continue;
                }
                paths::rename_new(&src, &base.join("outgoing")).map_err(err)?;
                #[cfg(test)]
                interrupt(2);
                #[cfg(test)]
                if self.members[0].id != member.id {
                    interrupt(9);
                }
                verify(&base.join("outgoing"), &member.before)?;
            }
            if let Some(enabled) = member.target {
                let dst = folder(root, &member.name, enabled);
                check_path(root, &dst)?;
                let from = if member.move_only { "outgoing" } else { "candidate" };
                paths::rename_new(&base.join(from), &dst).map_err(err)?;
                #[cfg(test)]
                interrupt(3);
                #[cfg(test)]
                if self.members[0].id != member.id {
                    interrupt(10);
                }
                verify(&dst, &member.after)?;
            }
        }
        publish(root, &self.new)?;
        #[cfg(test)]
        interrupt(4);
        self.committed = true;
        save_intent(root, self)?;
        #[cfg(test)]
        interrupt(5);
        Ok(())
    }

    fn commit(mut self, root: &Path, staging: &mut [Staging], message: String) -> Result<String> {
        let result = self.swap(root, staging);
        // Once swap has saved the committed intent, cleanup cannot turn it into a refusal.
        match (result, recover(root)) {
            (Ok(()), Ok(())) => Ok(message),
            (Ok(()), Err(error)) => Ok(format!(
                "{message}. The change was made, but the Hub has not finished tidying up. {error}"
            )),
            (_, Err(error)) | (Err(error), Ok(())) => Err(error),
        }
    }
}
/// The durable intent is the authority, never an inferred success based on names.
/// A recovery interrupted after either rename can run again.
pub(crate) fn recover(root: &Path) -> Result<()> {
    recover_inner(root).map_err(recovery_problem)
}
fn file_in_use(error: &str) -> bool {
    cfg!(windows) && (error.contains("(os error 32)") || error.contains("(os error 33)"))
}
pub(super) fn recovery_problem(error: String) -> String {
    log::warn!("Plugin recovery paused: {error}");
    let reason = if file_in_use(&error) {
        "It looks like another program is using a plugin file. Close it and try again."
    } else if error.contains("intent.json") {
        "The Hub could not read its change record (intent.json). Keep that file and check the Hub log."
    } else {
        "The Hub could not finish checking the plugin files. Keep all copies and check the Hub log."
    };
    format!("Plugin recovery paused. {reason} Keep the servers stopped.")
}
fn recover_inner(root: &Path) -> Result<()> {
    let path = root.join(JOURNAL);
    check_path(root, &path)?;
    if !path.try_exists().map_err(err)? {
        return discard_interrupted_preparations(root);
    }
    private::verify(&root.join(STORE)).map_err(err)?;
    let intent: Intent = serde_json::from_slice(&read(&path, MAX_MANIFEST * 2 + 65536)?)
        .map_err(|_| "The Hub cannot read .hub-plugins/intent.json. Do not delete the journal.")?;
    let current = manifest(root)?;
    if intent.members.is_empty()
        || intent.members.iter().any(|m| !valid(&m.name))
        || intent.old.install != root_id(root)?
        || intent.new.install != intent.old.install
        || (current != intent.old && current != intent.new)
    {
        return Err("The journal no longer matches this installation. Check the original server folder and manifest.".into());
    }
    for member in intent.members.iter().rev() {
        let dir = stage(root, &member.id)?;
        clear_preparing(&dir)?;
        if let Some(file) = &member.settings_file {
            let path = member.settings_path(root, file)?;
            let live = sha(&read(&path, MAX_CONFIG)?);
            if intent.committed {
                if current != intent.new || live != member.after {
                    return Err("The committed settings or manifest changed. Preserve all copies for repair.".into());
                }
            } else if live != member.before {
                if live != member.after {
                    return Err("An external edit conflicts with settings recovery. Preserve all copies.".into());
                }
                member.publish_settings(root, file, true)?;
                #[cfg(test)]
                interrupt(6);
            }
            continue;
        }
        let outgoing = dir.join("outgoing");
        let candidate = dir.join("candidate");
        let source = member.source.map(|e| folder(root, &member.name, e));
        let target = member.target.map(|e| folder(root, &member.name, e));
        for p in [Some(&candidate), Some(&outgoing), source.as_ref(), target.as_ref()]
            .into_iter()
            .flatten()
        {
            check_path(root, p)?
        }
        if member.move_only && (source.is_none() || target.is_none() || source == target || member.before != member.after) {
            return Err("Invalid plugin move journal. Preserve both folders for repair.".into());
        }
        if intent.committed {
            if current != intent.new {
                return Err("The committed plugin manifest is missing. Preserve all copies for repair.".into());
            }
            if let Some(dst) = &target {
                verify(dst, &member.after)?;
            }
            if let Some(src) = &source {
                if Some(src) != target.as_ref() && src.try_exists().map_err(err)? {
                    return Err("The previous location still contains a plugin. Check both folders against the manifest.".into());
                }
            }
            if source.is_none() && target.is_none() {
                finish_retained_cleanup(root, &intent, member)?;
            }
        } else if member.baseline_only {
            // No live files were published. Only the manifest needs undoing.
            if source.is_none() || source != target || member.move_only || member.before != member.after {
                return Err("Invalid adoption journal. Preserve the original plugin for repair.".into());
            }
        } else {
            if let Some(dst) = &target {
                if member.move_only {
                    if dst.try_exists().map_err(err)? {
                        if outgoing.try_exists().map_err(err)? || source.as_ref().unwrap().try_exists().map_err(err)? {
                            return Err("Conflicting plugin copies during switch recovery.".into());
                        }
                        verify(dst, &member.after)?;
                        paths::rename_new(dst, &outgoing).map_err(err)?;
                        #[cfg(test)]
                        interrupt(6);
                    }
                } else if !candidate.try_exists().map_err(err)? {
                    verify(dst, &member.after)?;
                    paths::rename_new(dst, &candidate).map_err(err)?;
                    #[cfg(test)]
                    interrupt(6);
                } else if Some(dst) != source.as_ref() && dst.try_exists().map_err(err)? {
                    return Err("Unexpected plugin destination during recovery.".into());
                }
            }
            if let Some(src) = &source {
                if outgoing.try_exists().map_err(err)? {
                    verify(&outgoing, &member.before)?;
                    paths::rename_new(&outgoing, src).map_err(err)?;
                    #[cfg(test)]
                    interrupt(7);
                }
                verify(src, &member.before)?;
            }
        }
    }
    if intent.committed {
        // Any first change, settings included, must make a later loss of the manifest visible.
        let marker = root.join(STORE).join("managed");
        check_path(root, &marker)?;
        if !marker.try_exists().map_err(err)? {
            config::atomic_write(&marker, b"1").map_err(err)?;
        }
    } else {
        if intent.old_present {
            publish(root, &intent.old)?;
            #[cfg(test)]
            interrupt(8);
        } else if root.join(MANIFEST).try_exists().map_err(err)? {
            fs::remove_file(root.join(MANIFEST)).map_err(err)?;
        }
    }
    #[cfg(test)]
    if INTERRUPT.with(|p| p.get() == 13) {
        INTERRUPT.with(|p| p.set(0));
        return Err("Simulated lock on the journal.".into());
    }
    fs::remove_file(path).map_err(err)?;
    for member in &intent.members {
        let dir = stage(root, &member.id)?;
        let outgoing = dir.join("outgoing");
        if intent.committed {
            if outgoing.exists() && verify(&outgoing, &member.before).is_ok() {
                let _ = fs::remove_dir_all(&outgoing);
            }
            // Staging is disposable. Preserve the initial adoption baseline and
            // all snapshots / defaults referenced by either recovery option.
            let _ = fs::remove_dir_all(dir.join("package"));
            if member.settings_file.is_some() {
                let _ = fs::remove_file(dir.join("candidate"));
            } else {
                let _ = fs::remove_dir(dir.join("candidate"));
            }
            if let Some(old) = intent.old.managed.get(&member.name) {
                prune_snapshot(root, &intent.new, &member.id, &member.before);
                for previous in old.backup.iter().chain(&old.previous_package) {
                    prune_snapshot(root, &intent.new, &previous.id, &previous.hash);
                }
                for defaults in originals(old) {
                    if intent.new.managed.values().flat_map(originals).any(|other| other.id == defaults.id) {
                        continue;
                    }
                    if let Ok(parent) = stage(root, &defaults.id) {
                        let path = parent.join("defaults");
                        if tree(&path, None).is_ok_and(|data| data == defaults.hashes) {
                            let _ = fs::remove_dir_all(path);
                            let _ = fs::remove_dir(parent);
                        }
                    }
                }
            }
            let _ = fs::remove_dir(&dir);
        } else {
            let _ = fs::remove_dir_all(dir);
        }
    }
    Ok(())
}
// Move verified items under this committed transaction before deleting.
// If deletion stops midway, replay can finish it without accepting a
// partial tree as a valid snapshot. Leave the journal until then.
fn finish_retained_cleanup(root: &Path, intent: &Intent, member: &Member) -> Result<()> {
    let old = intent
        .old
        .managed
        .get(&member.name)
        .filter(|p| p.removed && p.staged.is_empty() && p.backup.is_some())
        .filter(|_| !intent.new.managed.contains_key(&member.name))
        .ok_or("Invalid retained data cleanup. Preserve the original plugin store.")?;
    let dir = stage(root, &member.id)?;
    let discard = |id: &str, leaf: &str, file: bool, expected: &str| -> Result<()> {
        if id == member.id {
            return Err("The cleanup folder overlaps retained plugin data.".into());
        }
        let parent = stage(root, id)?;
        let src = parent.join(leaf);
        let pending = dir.join(format!("removing-{id}-{leaf}"));
        check_path(root, &src)?;
        check_path(root, &pending)?;
        if src.try_exists().map_err(err)? {
            if file {
                if sha(&read(&src, MAX_CONFIG)?) != expected {
                    return Err("Saved plugin settings changed before cleanup.".into());
                }
            } else {
                verify(&src, expected)?;
            }
            paths::rename_new(&src, &pending).map_err(err)?;
            #[cfg(test)]
            interrupt(11);
        }
        if pending.try_exists().map_err(err)? {
            if file {
                fs::remove_file(&pending).map_err(err)?;
            } else {
                fs::remove_dir_all(&pending).map_err(err)?;
            }
            #[cfg(test)]
            interrupt(12);
        }
        let _ = fs::remove_dir(parent);
        Ok(())
    };
    for backup in old.backup.iter().chain(&old.previous_package) {
        if !intent
            .new
            .managed
            .values()
            .flat_map(|p| p.backup.iter().chain(&p.previous_package))
            .any(|b| b.id == backup.id)
        {
            discard(&backup.id, "snapshot", backup.settings_file.is_some(), &backup.hash)?;
        }
    }
    for defaults in originals(old) {
        if !intent.new.managed.values().flat_map(originals).any(|d| d.id == defaults.id) {
            discard(&defaults.id, "defaults", false, &sha(&encode(&defaults.hashes)?))?;
        }
    }
    Ok(())
}

fn originals(record: &Record) -> impl Iterator<Item = &Defaults> {
    record.defaults.iter().chain(
        record
            .backup
            .iter()
            .chain(&record.previous_package)
            .filter_map(|b| b.defaults.as_ref()),
    )
}
fn prune_snapshot(root: &Path, new: &Manifest, id: &str, hash: &str) {
    if new
        .managed
        .values()
        .flat_map(|p| p.backup.iter().chain(&p.previous_package))
        .any(|b| b.id == id)
    {
        return;
    }
    if let Ok(parent) = stage(root, id) {
        let snapshot = parent.join("snapshot");
        if snapshot.is_file() && read(&snapshot, MAX_CONFIG).is_ok_and(|bytes| sha(&bytes) == hash) {
            let _ = fs::remove_file(snapshot);
            let _ = fs::remove_dir(parent);
        } else if verify(&snapshot, hash).is_ok() {
            let _ = fs::remove_dir_all(snapshot);
            let _ = fs::remove_dir(parent);
        }
    }
}
struct Staging(PathBuf, bool);
fn clear_preparing(dir: &Path) -> Result<()> {
    match fs::remove_file(dir.join("preparing")) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(err(e)),
    }
}

// Only an explicitly marked scratch directory may be discarded. Unknown
// backups, old adoption baselines and anything with a moved source survive.
fn discard_interrupted_preparations(root: &Path) -> Result<()> {
    let store = root.join(STORE);
    if !store.try_exists().map_err(err)? {
        return Ok(());
    }
    private::verify(&store).map_err(err)?;
    let mut published = None;
    for entry in fs::read_dir(&store).map_err(err)? {
        let entry = entry.map_err(err)?;
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(dir) = stage(root, &id) else { continue };
        if !entry.file_type().map_err(err)?.is_dir() {
            continue;
        }
        let marker = dir.join("preparing");
        if !marker.try_exists().map_err(err)? || !read(&marker, 16).is_ok_and(|bytes| bytes == id.as_bytes()) {
            continue;
        }
        if published.is_none() {
            published = Some(manifest(root)?);
        }
        if published
            .as_ref()
            .unwrap()
            .managed
            .values()
            .any(|r| r.backup.iter().chain(&r.previous_package).any(|b| b.id == id) || originals(r).any(|b| b.id == id))
        {
            continue;
        }
        if fs::read_dir(&dir).map_err(err)?.any(|e| {
            !e.is_ok_and(|e| {
                matches!(
                    e.file_name().to_str(),
                    Some("preparing" | "package" | "snapshot" | "candidate" | "defaults")
                )
            })
        }) {
            continue;
        }
        fs::remove_dir_all(dir).map_err(err)?;
    }
    Ok(())
}
impl Drop for Staging {
    fn drop(&mut self) {
        if self.1 {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn checked_settings(root: &Path, name: &str, file: &str, text: &str, revision: &str) -> Result<Vec<u8>> {
    metadata::check_config(file, text)?;
    let path = config_path(root, name, file)?;
    if let Some(schema) = schema_at(path.parent().unwrap(), name, file)? {
        schema.validate(text)?;
    }
    let bytes = read(&path, MAX_CONFIG)?;
    if sha(&bytes) != revision {
        return Err("The settings file changed. Reopen it and review your edits.".into());
    }
    let output = crate::ini::encode_like(&bytes, text);
    if output.len() as u64 > MAX_CONFIG {
        return Err("Encoded settings exceed 4 MiB.".into());
    }
    Ok(output)
}
fn managed(r: &mut Option<Record>) -> Result<&mut Record> {
    r.as_mut().ok_or_else(|| {
        "The Hub isn't keeping track of this plugin's files yet. Save the settings now instead, with the server stopped.".into()
    })
}
fn add_history(m: &mut Manifest, request: String, description: &str) {
    m.receipts.insert(0, (request, description.to_owned()));
    m.receipts.truncate(64);
    m.history
        .insert(0, format!("{}  {description}", chrono::Local::now().format("%Y-%m-%d %H:%M")));
    m.history.truncate(250);
}
/// A hand install can leave a copy of the old DLL here, which ArkAPI would put back over the new one.
fn drop_reload_copy(candidate: &Path, name: &str) -> Result<()> {
    if reload_copy(candidate, name).map_err(err)? {
        fs::remove_file(candidate.join(format!("{name}.dll.ArkApi"))).map_err(err)?;
    }
    Ok(())
}
fn overlay(package: &Path, candidate: &Path, prior: &Tree, owned: &Tree) -> Result<Tree> {
    let mut new_owned = Tree::new();
    let files = tree(package, None)?;
    for (name, hash) in &files {
        if hash.is_empty() {
            continue;
        }
        let target = candidate.join(name);
        let mutable = settings(name)
            || matches!(
                name.to_ascii_lowercase().rsplit('.').next(),
                Some("ini" | "json" | "toml" | "yaml" | "yml" | "xml" | "dat" | "bin")
            ) && !name.eq_ignore_ascii_case("PluginInfo.json");
        if target.try_exists().map_err(err)? {
            if mutable {
                continue;
            }
            // A shared README or licence may predate adoption. Leave an
            // identical local copy unowned so a future ZIP cannot remove it.
            if !owned.contains_key(name) && prior.get(name) == Some(hash) {
                continue;
            }
            if prior.get(name) != owned.get(name) || !owned.contains_key(name) {
                // A README or notes file that differs from ours stays as it is, so it neither blocks the update nor is lost.
                let lower = name.to_ascii_lowercase();
                if !lower.ends_with(".dll") && !lower.ends_with(".pdb") && lower != "plugininfo.json" {
                    continue;
                }
                return Err(format!(
                    "The package would replace the local file {name}. Back it up and compare it with the publisher’s copy before retrying."
                ));
            }
            fs::remove_file(&target).map_err(err)?;
        }
        fs::create_dir_all(target.parent().unwrap()).map_err(err)?;
        let mut out = File::create_new(&target).map_err(err)?;
        io::copy(&mut ordinary_file(&package.join(name))?, &mut out).map_err(err)?;
        out.sync_all().map_err(err)?;
        if !mutable {
            new_owned.insert(name.clone(), hash.clone());
        }
    }
    for (name, hash) in owned {
        if !files.contains_key(name) && prior.get(name) == Some(hash) {
            fs::remove_file(candidate.join(name)).map_err(err)?;
        }
    }
    Ok(new_owned)
}

fn merge_choices(root: &Path, name: &str, candidate: &Path, package: &Path, choices: &BTreeMap<String, MergeChoice>) -> Result<()> {
    let mut seen = BTreeSet::new();
    for (file, choice) in choices {
        let lower = file.to_ascii_lowercase();
        if !settings(file) || !lower.ends_with(".json") || !seen.insert(lower) {
            return Err("Select each local JSON file only once.".into());
        }
        let path = candidate.join(file);
        let bytes = read(&path, MAX_CONFIG)?;
        if sha(&bytes) != choice.revision {
            return Err(MERGE_CHANGED.into());
        }
        let old = read_defaults(root, name, file)?;
        let local = crate::ini::decode_checked(&bytes).map_err(err)?;
        let new = crate::ini::decode_checked(&read(&package.join(file), MAX_CONFIG)?).map_err(err)?;
        let proposal = crate::plugin_merge::propose(&old.text, &local, &new)?;
        if proposal.applied.is_empty() || sha(proposal.text.as_bytes()) != choice.result {
            return Err("The settings changed since you reviewed them.".into());
        }
        metadata::check_config(file, &proposal.text)?;
        let output = crate::ini::encode_like(&bytes, &proposal.text);
        if output.len() as u64 > MAX_CONFIG || crate::ini::decode_checked(&output).map_err(err)? != proposal.text {
            return Err("Cannot preserve the original settings encoding or size. Keep the local file.".into());
        }
        config::atomic_write(&path, &output).map_err(err)?;
    }
    Ok(())
}

pub(crate) fn current(fresh: &str, reviewed: &str) -> bool {
    let Some((when, digest)) = reviewed.split_once(':') else {
        return false;
    };
    let Some((_, actual)) = fresh.split_once(':') else { return false };
    digest == actual
        && when
            .parse::<i64>()
            .is_ok_and(|t| (0..=900).contains(&chrono::Utc::now().timestamp().saturating_sub(t)))
}
pub(crate) fn apply(root: &Path, api: &str, revision: &str, action: &Action) -> Result<String> {
    change(root, api, revision, action, None)
}

/// Reuse the transaction's checks with the inspected, pinned ZIPs. Nothing is staged or written.
#[cfg(feature = "desktop")]
pub(crate) fn check_before_stop(root: &Path, api: &str, inv: &Inventory, action: &Action, packages: &[Package]) -> Result<()> {
    match change(root, api, &inv.revision, action, Some((inv, packages))) {
        // A plugin can hold its settings file exclusively until shutdown. Check again at commit.
        Err(e) if matches!(action, Action::SaveConfig { .. } | Action::ApplyConfig { .. }) && file_in_use(&e) => Ok(()),
        result => result.map(|_| ()),
    }
}

fn change(root: &Path, api: &str, revision: &str, action: &Action, preview: Option<(&Inventory, &[Package])>) -> Result<String> {
    if root.join(JOURNAL).try_exists().map_err(err)? {
        return Err(
            "A previous plugin change was interrupted. Stop all profiles sharing this installation and retry a change during maintenance."
                .into(),
        );
    }
    let old = manifest(root)?;
    let old_present = root.join(MANIFEST).try_exists().map_err(err)?;
    let request = sha(&encode(&(&old.install, api, revision, action))?);
    if let Some((_, message)) = old.receipts.iter().find(|(key, _)| key == &request) {
        return Ok(message.clone());
    }
    let mut inv = match preview {
        Some((inv, _)) => inv.clone(),
        None => inventory(root)?,
    };
    let packages_before_stop = preview.map(|(_, packages)| packages);
    if !current(&inv.revision, revision) {
        return Err("Something changed since this was opened, or it was open too long. Check it, then try again.".into());
    }
    if let Some(warning) = inv.warnings.first() {
        return Err(warning.clone());
    }
    let mut new = old.clone();
    // The first change to a plugin installed by hand also records its files. Both are published together or not at all.
    for name in untracked(&inv, action) {
        let Some(p) = inv.plugins.iter_mut().find(|p| p.name == name) else {
            continue;
        };
        if let Some(problem) = p.warnings.first() {
            return Err(problem.clone());
        }
        // A running plugin may still have a database or log open. Ownership is recorded only at commit.
        let files = if preview.is_some() {
            Tree::new()
        } else {
            tree(&folder(root, &name, p.enabled), None)?
        };
        new.managed.insert(name, first_record(p, &files));
        p.managed = true;
    }
    let switch_set = match action {
        Action::SwitchGroup { name, names, enabled } => {
            if names.is_empty() || switch_group(&inv, name, *enabled)? != *names {
                return Err("The group changed. Review all affected plugins again.".into());
            }
            Some((names.clone(), *enabled))
        }
        Action::SetEnabled { name, enabled } => {
            let names = switch_group(&inv, name, *enabled)?;
            if names.as_slice() != std::slice::from_ref(name) {
                return Err(format!(
                    "Review the switch and its dependencies first. Affected plugins: {}",
                    names.join(", ")
                ));
            }
            Some((names, *enabled))
        }
        _ => None,
    };
    if let Some((names, enabled)) = switch_set {
        let mut proposed = inv.plugins;
        for p in &mut proposed {
            if names.binary_search(&p.name).is_ok() {
                p.enabled = enabled;
            }
        }
        metadata::graph(&proposed, api)?;
        if enabled {
            for name in &names {
                if let Some(hash) = new.managed.get(name).and_then(|r| r.package_hash.as_deref()) {
                    crate::plugin_feed::allow_digest(hash)?;
                }
            }
        }
        if preview.is_some() {
            for name in &names {
                if let Some(r) = new.managed.get(name) {
                    check_owned(name, &r.owned, &folder(root, name, !enabled))?;
                }
            }
            return Ok(String::new());
        }
        return switch(root, &inv.revision, (old, old_present), new, request, &names, enabled);
    }
    if let Action::Readopt {
        name,
        dll,
        metadata,
        symbols,
        other_files,
        ..
    } = action
    {
        let Action::Readopt {
            dll: current_dll,
            metadata: current_metadata,
            symbols: current_symbols,
            other_files: current_files,
            ..
        } = review_local_files(root, name)?
        else {
            unreachable!();
        };
        if (&current_dll, &current_metadata, &current_symbols, &current_files) != (dll, metadata, symbols, other_files) {
            return Err("The files changed again while you were checking them. Choose Cancel, then choose Use these files again.".into());
        }
        let r = new.managed.get_mut(name).ok_or("Plugin is not managed.")?;
        let p = inv
            .plugins
            .iter()
            .find(|p| p.name == *name && p.enabled == r.enabled)
            .ok_or("Check the plugin location.")?;
        let dir = folder(root, name, r.enabled);
        let mut changed = false;
        for (leaf, hash) in &mut r.owned {
            let replacement = if leaf.eq_ignore_ascii_case(&format!("{name}.dll")) {
                dll
            } else if leaf.eq_ignore_ascii_case("PluginInfo.json") {
                metadata
            } else {
                continue;
            };
            changed |= hash != replacement;
            hash.clone_from(replacement);
        }
        let pdb = format!("{name}.pdb");
        let previous = r
            .owned
            .keys()
            .find(|leaf| leaf.eq_ignore_ascii_case(&pdb))
            .cloned()
            .and_then(|key| r.owned.remove_entry(&key));
        changed |= &previous != symbols;
        if let Some((leaf, hash)) = symbols {
            r.owned.insert(leaf.clone(), hash.clone());
        }
        let program_changed = changed;
        for (leaf, hash) in current_files {
            match hash {
                Some(hash) => {
                    changed |= r.owned.get(&leaf) != Some(&hash);
                    r.owned.insert(leaf, hash);
                }
                None => changed |= r.owned.remove(&leaf).is_some(),
            }
        }
        if !changed {
            return Err("The files still match the managed version.".into());
        }
        let checked = scan(&dir, name, r.enabled)?;
        if !checked.warnings.is_empty() || checked.version != p.version {
            return Err("Scan again and review the current plugin files.".into());
        }
        if r.enabled {
            let mut proposed = inv.plugins.clone();
            proposed.retain(|other| other.name != *name);
            proposed.push(checked);
            metadata::graph(&proposed, api)?;
        }
        if preview.is_some() {
            return Ok(String::new());
        }
        r.version.clone_from(&p.version);
        // With only its documents changed, the program is still the one the block list and the default settings are about.
        if program_changed {
            r.package_hash = None;
            r.defaults = None;
        }
        if let Some(b) = &mut r.backup {
            b.used = true;
        }
        let message = format!("Now using the current files of {name} {}", p.version);
        add_history(&mut new, request, &message);
        publish(root, &new)?;
        return Ok(message);
    }
    let mut proposed = inv.plugins.clone();
    let mut prepared = Vec::new();
    if let Action::UpdateSelected { packages } = action {
        if packages.is_empty() || packages.len() > MAX_UPDATES {
            return Err(format!("Select between 1 and {MAX_UPDATES} packages."));
        }
        let mut seen = BTreeSet::new();
        for package in packages {
            if !seen.insert(package.name.to_ascii_lowercase()) {
                return Err("Select only one ZIP per plugin.".into());
            }
            let install = Action::Install {
                path: package.path.clone(),
                sha256: package.sha256.clone(),
            };
            prepared.push(prepare(
                root,
                &inv,
                &mut new,
                &mut proposed,
                &install,
                Some(package),
                packages_before_stop,
            )?);
        }
    } else {
        prepared.push(prepare(root, &inv, &mut new, &mut proposed, action, None, packages_before_stop)?);
    }
    // Check dependencies once against the complete proposed installation.
    // No member is published if any later ZIP, choice or dependency fails.
    if matches!(
        action,
        Action::Remove { .. }
            | Action::Install { .. }
            | Action::UpdateSelected { .. }
            | Action::Rollback { .. }
            | Action::RollbackBinaries { .. }
    ) {
        metadata::graph(&proposed, api)?;
    }
    if preview.is_some() {
        return Ok(String::new());
    }
    let message = prepared.iter().map(|p| p.message.as_str()).collect::<Vec<_>>().join(", ");
    add_history(&mut new, request, &message);
    if !current(&inventory(root)?.revision, revision) {
        return Err("Plugin inventory changed while preparing the transaction.".into());
    }
    if matches!(action, Action::StageConfig { .. } | Action::DiscardConfig { .. }) {
        publish(root, &new)?;
        return Ok(message);
    }
    let (members, mut staging): (Vec<_>, Vec<_>) = prepared
        .into_iter()
        .map(|p| p.swap.ok_or("Missing prepared plugin folder."))
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .unzip();
    let intent = Intent {
        members,
        old,
        new,
        old_present,
        committed: false,
    };
    intent.commit(root, &mut staging, message)
}

/// The record of a plugin installed by hand. Only its program files belong to the package.
pub(super) fn first_record(p: &Plugin, files: &Tree) -> Record {
    let name = &p.name;
    let owned = files
        .iter()
        .filter(|(n, _)| {
            n.eq_ignore_ascii_case("PluginInfo.json")
                || n.eq_ignore_ascii_case(&format!("{name}.dll"))
                || n.eq_ignore_ascii_case(&format!("{name}.pdb"))
        })
        .map(|(n, h)| (n.clone(), h.clone()))
        .collect();
    Record {
        defaults: None,
        package_hash: None,
        version: p.version.clone(),
        enabled: p.enabled,
        removed: false,
        owned,
        backup: None,
        previous_package: None,
        staged: BTreeMap::new(),
    }
}

struct Prepared {
    message: String,
    swap: Option<(Member, Staging)>,
}

fn check_revision(root: &Path, name: &str, file: &str, before: &str) -> Result<Vec<u8>> {
    let live = read(&config_path(root, name, file)?, MAX_CONFIG)?;
    if sha(&live) != before {
        return Err("Settings changed. Reopen the file and review your edits.".into());
    }
    Ok(live)
}

// A running plugin can hold its settings file open. Commit always rechecks after shutdown.
pub(crate) fn check_draft_revision(root: &Path, name: &str, file: &str, before: &str) -> Result<()> {
    match check_revision(root, name, file, before) {
        Err(error) if file_in_use(&error) => Ok(()),
        result => result.map(|_| ()),
    }
}

fn files_changed(name: &str, leaf: &str) -> String {
    format!("{leaf} in {name} changed or was deleted outside the Hub. If you did this yourself, open {name} in Server plugins and choose Use these files from its menu. If you didn't, put the original file back.")
}

/// A file that can't be read while the server is running waits for the commit.
fn check_owned(name: &str, owned: &Tree, dir: &Path) -> Result<()> {
    for (leaf, hash) in owned {
        if owned_fingerprint(dir, leaf).is_ok_and(|now| now.as_ref() != Some(hash)) {
            return Err(files_changed(name, leaf));
        }
    }
    Ok(())
}

fn is_database(path: &Path) -> Result<bool> {
    let mut header = Vec::with_capacity(16);
    ordinary_file(path)?.take(16).read_to_end(&mut header).map_err(err)?;
    Ok(header == b"SQLite format 3\0")
}

/// Looks past anything that can't be read now. The commit checks every file.
fn holds_database(dir: &Path) -> bool {
    fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
        let kind = e.file_type();
        kind.as_ref().is_ok_and(|t| t.is_dir()) && holds_database(&e.path()) || is_database(&e.path()).unwrap_or(false)
    })
}

fn check_schema(schema: crate::plugin_schema::Schema, bytes: &[u8]) -> Result<()> {
    let text = crate::ini::decode_checked(bytes).map_err(err)?;
    metadata::check_config("config.json", &text)?;
    schema.validate(&text)
}

/// What an install refuses because of the settings and data it would keep.
fn check_kept_data(root: &Path, name: &str, r: &Record, package: &Package, update: Option<&Update>) -> Result<()> {
    let dir = if r.removed {
        let backup = r.backup.as_ref().ok_or("No removal snapshot available.")?;
        stage(root, &backup.id)?.join("snapshot")
    } else {
        folder(root, name, r.enabled)
    };
    let merges = update.map(|u| &u.merges).into_iter().flatten();
    for (file, choice) in merges.clone() {
        if read(&dir.join(file), MAX_CONFIG).is_ok_and(|bytes| sha(&bytes) != choice.revision) {
            return Err(MERGE_CHANGED.into());
        }
    }
    // A merge can change the settings that stay, so only the commit can check those.
    if let (0, Some(schema), Ok(bytes)) = (merges.count(), package.schema, read(&dir.join("config.json"), MAX_CONFIG)) {
        check_schema(schema, &bytes)?;
    }
    if crate::plugin_feed::may_downgrade(&r.version, &package.version) && holds_database(&dir) {
        return Err(OLDER_PACKAGE.into());
    }
    Ok(())
}

/// Only the program metadata affects the proposed dependency graph. Never copy or hash
/// a running plugin's data. The stopped transaction checks the actual candidate again.
fn project(
    root: &Path,
    proposed: &mut Vec<Plugin>,
    action: &Action,
    name: &str,
    record: &mut Option<Record>,
    inspected: Option<&Package>,
) -> Result<()> {
    let next = match action {
        Action::Install { .. } => {
            let pkg = inspected.ok_or("Missing inspected package.")?;
            Plugin {
                name: name.into(),
                version: pkg.version.clone(),
                enabled: record.as_ref().is_none_or(|r| r.enabled),
                dependencies: pkg.dependencies.clone(),
                min_api_version: pkg.min_api_version.clone(),
                ..Default::default()
            }
        }
        Action::Remove { .. } => {
            proposed.retain(|p| p.name != name);
            return Ok(());
        }
        Action::Rollback { .. } | Action::RollbackBinaries { .. } => {
            let r = managed(record)?;
            let backup = if let Action::RollbackBinaries {
                compatibility_confirmed, ..
            } = action
            {
                previous_package(r, *compatibility_confirmed)?
            } else {
                undo_snapshot(r, None)?
            };
            if let Some(hash) = &backup.package_hash {
                crate::plugin_feed::allow_digest(hash)?;
            }
            let path = stage(root, &backup.id)?.join("snapshot/PluginInfo.json");
            check_path(root, &path)?;
            let mut p = Plugin {
                name: name.into(),
                enabled: if r.removed { backup.enabled } else { r.enabled },
                ..Default::default()
            };
            metadata::parse(&read(&path, MAX_META)?, &mut p)?;
            p
        }
        _ => return Ok(()),
    };
    proposed.retain(|p| p.name != name);
    proposed.push(next);
    Ok(())
}
fn undo_snapshot(record: &mut Record, before: Option<&str>) -> Result<Backup> {
    let backup = record.backup.take().ok_or("This plugin has no recoverable predecessor.")?;
    if backup.used || before.is_some_and(|hash| hash != backup.after) {
        return Err(if record.previous_package.is_some() {
            "The plugin may have run or its files changed. Go back to the previous version instead, after checking compatibility. Current settings and player data will stay in place.".into()
        } else {
            "The plugin may have run or its data changed. Restoring this snapshot could erase progress. Review the latest settings and use a separate verified backup for recovery.".into()
        });
    }
    Ok(backup)
}

fn previous_package(record: &mut Record, confirmed: bool) -> Result<Backup> {
    if !confirmed {
        return Err("Confirm publisher compatibility and external data recovery before restoring package files.".into());
    }
    record.previous_package.take().ok_or_else(|| "No earlier package available.".into())
}

fn prepare(
    root: &Path,
    inv: &Inventory,
    new: &mut Manifest,
    proposed: &mut Vec<Plugin>,
    action: &Action,
    update: Option<&Update>,
    preview: Option<&[Package]>,
) -> Result<Prepared> {
    let id = config::new_id();
    let dir = stage(root, &id)?;
    let package = dir.join("package");
    let staging = if preview.is_none() {
        private::create(&root.join(STORE)).map_err(err)?;
        fs::create_dir(&dir).map_err(err)?;
        let guard = Staging(dir.clone(), true);
        config::atomic_write(&dir.join("preparing"), id.as_bytes()).map_err(err)?;
        Some(guard)
    } else {
        None
    };
    let mut inspected = None;
    let name = match action {
        Action::SwitchGroup { .. } | Action::UpdateSelected { .. } | Action::Readopt { .. } | Action::SetEnabled { .. } => unreachable!(),
        Action::Install { path, sha256 } => {
            crate::plugin_feed::allow_digest(sha256)?;
            if let Some(packages) = preview {
                let pkg = packages
                    .iter()
                    .find(|p| p.sha256 == *sha256)
                    .ok_or("The package changed after review. Select it again.")?;
                inspected = Some(pkg);
                pkg.name.clone()
            } else {
                fs::create_dir(&package).map_err(err)?;
                archive::unpack(path, Some(&package), Some(sha256))?.name
            }
        }
        Action::SaveConfig { name, .. }
        | Action::StageConfig { name, .. }
        | Action::ApplyConfig { name, .. }
        | Action::DiscardConfig { name, .. }
        | Action::Remove { name }
        | Action::DeleteRetained { name, .. }
        | Action::RollbackBinaries { name, .. }
        | Action::Rollback { name } => name.clone(),
    };
    if !valid(&name) {
        return Err("Unsupported plugin folder.".into());
    }
    let plugin = inv.plugins.iter().find(|p| p.name.eq_ignore_ascii_case(&name));
    if plugin.is_some_and(|p| p.name != name) {
        return Err("The plugin name differs in case from the installation.".into());
    }
    // Discard only removes a proposal from the manifest. A manual version
    // change otherwise blocks both discarding it and reviewing the new files.
    if !matches!(action, Action::DiscardConfig { .. }) {
        if let Some(problem) = plugin.and_then(|p| p.warnings.first()) {
            return Err(problem.clone());
        }
    }
    let mut record = new.managed.get(&name).cloned();
    if let Action::DeleteRetained { export, .. } = action {
        let stage_guard = staging.ok_or("Stop the servers before deleting a backup.")?;
        let removed = record
            .as_ref()
            .filter(|p| p.removed && p.staged.is_empty())
            .ok_or("Only a removed plugin with no pending edits can be cleaned up.")?;
        let backup = removed
            .backup
            .as_ref()
            .filter(|b| b.settings_file.is_none())
            .ok_or("This plugin has no removal snapshot.")?;
        if !plugin.is_some_and(|p| p.removed)
            || folder(root, &name, true).try_exists().map_err(err)?
            || folder(root, &name, false).try_exists().map_err(err)?
        {
            return Err("The plugin is present again. Scan again before continuing.".into());
        }
        let saved = stage(root, &backup.id)?.join("snapshot");
        check_path(root, &saved)?;
        verify(&saved, &backup.hash)?;
        if !fs::symlink_metadata(export).is_ok_and(|m| m.is_dir() && !paths::is_reparse(&m)) {
            return Err("Choose the verified export folder outside the server installation.".into());
        }
        let export = lifecycle::export_location(root, export)?;
        private::verify(&export).map_err(err)?;
        verify(&export, &backup.hash).map_err(|_| "The export does not match the removal snapshot. Export a fresh copy before cleanup.")?;
        // A manifest-only transaction. There is no live source or destination.
        // Recovery prunes only unreferenced, matching snapshots after durable commit.
        new.managed.remove(&name);
        return Ok(Prepared {
            message: format!("Removed {name} from recovery history. The verified export and any original adoption baseline are unchanged."),
            swap: Some((
                Member {
                    settings_file: None,
                    move_only: false,
                    baseline_only: false,
                    id,
                    name,
                    source: None,
                    target: None,
                    before: String::new(),
                    after: String::new(),
                },
                stage_guard,
            )),
        });
    }
    if update.is_some_and(|u| u.name != name || record.is_none() || plugin.is_none()) {
        return Err("A selected update does not match an installed, managed plugin.".into());
    }
    if !matches!(action, Action::Install { .. }) && record.is_none() {
        return Err(
            "The Hub isn't keeping track of this plugin's files yet. Make another change to it first, with the server stopped.".into(),
        );
    }
    if plugin.is_some_and(|p| p.removed)
        && !(matches!(action, Action::Rollback { .. }) || (matches!(action, Action::Install { .. }) && update.is_none()))
    {
        return Err("Restore the removed plugin before making other changes.".into());
    }
    if plugin.is_some_and(|p| p.essential) && matches!(action, Action::Remove { .. }) {
        return Err(
            "This plugin is required by EssentialPlugins in Win64/config.json. Keep it enabled while that policy is active.".into(),
        );
    }
    if record.as_ref().is_some_and(|r| !r.staged.is_empty())
        && !matches!(
            action,
            Action::StageConfig { .. } | Action::DiscardConfig { .. } | Action::ApplyConfig { .. }
        )
    {
        return Err("Apply or discard the settings saved for later before changing this plugin.".into());
    }
    match action {
        Action::StageConfig { file, text, revision, .. } => {
            let r = managed(&mut record)?;
            checked_settings(root, &name, file, text, revision)?;
            let proposal = Proposal {
                install: new.install.clone(),
                name: name.clone(),
                file: file.clone(),
                version: r.version.clone(),
                config: Config {
                    schema: None,
                    text: text.clone(),
                    revision: revision.clone(),
                },
            };
            let plain = serde_json::to_string(&proposal).map_err(err)?;
            let sealed = crate::secure::seal_at(Some(&name), "plugin_settings", &plain)
                .ok_or("Encryption failed. Keep the editor open and retry using the original Hub account.")?;
            r.staged.insert(file.clone(), sealed);
        }
        Action::DiscardConfig { file, .. } => {
            managed(&mut record)?
                .staged
                .remove(file)
                .ok_or("There are no settings saved for later.")?;
        }
        _ => {}
    }
    if matches!(action, Action::StageConfig { .. } | Action::DiscardConfig { .. }) {
        let message = if matches!(action, Action::StageConfig { .. }) {
            format!("Saved settings for later for {name}")
        } else {
            format!("Discarded settings saved for later for {name}")
        };
        new.managed.insert(name, managed(&mut record)?.clone());
        return Ok(Prepared { message, swap: None });
    }
    let source = plugin.filter(|p| !p.removed).map(|p| p.enabled);
    if source.is_some() && record.is_none() {
        return Err("This plugin is already installed, and the Hub isn't keeping track of its files yet. Scan again, then add the ZIP as an update.".into());
    }
    // A settings edit never traverses the database, logs or unrelated configs.
    // Keep its undo record separate from any previous package rollback.
    let edit = match action {
        Action::SaveConfig { file, text, revision, .. } => {
            let bytes = checked_settings(root, &name, file, text, revision)?;
            Some((file.clone(), revision.clone(), bytes, "Saved settings for"))
        }
        Action::ApplyConfig { file, .. } => {
            let proposal = read_staged(root, &name, file)?;
            let bytes = checked_settings(root, &name, file, &proposal.text, &proposal.revision)?;
            managed(&mut record)?.staged.remove(file);
            Some((file.clone(), proposal.revision, bytes, "Applied your saved settings for"))
        }
        Action::Rollback { .. } => {
            let backup = managed(&mut record)?.backup.as_ref();
            if let Some((b, file)) = backup.and_then(|b| b.settings_file.as_ref().map(|file| (b, file))) {
                if b.used {
                    return Err("The plugin may have run since the edit. Review the current settings first.".into());
                }
                let bytes = read(&stage(root, &b.id)?.join("snapshot"), MAX_CONFIG)?;
                if sha(&bytes) != b.hash {
                    return Err("The settings snapshot changed.".into());
                }
                Some((file.clone(), b.after.clone(), bytes, "Restored settings for"))
            } else {
                None
            }
        }
        _ => None,
    };
    if preview.is_some() {
        if let Some((file, before, _, _)) = &edit {
            // Save and Apply checked this revision in checked_settings. Undo also needs a graph
            // check below, even when the running plugin still has its settings file open.
            if matches!(action, Action::Rollback { .. }) {
                check_draft_revision(root, &name, file, before)?;
            }
        } else {
            if let (Some(enabled), Some(r)) = (source, &record) {
                check_owned(&name, &r.owned, &folder(root, &name, enabled))?;
            }
            if let (Some(r), Some(package)) = (&record, inspected) {
                check_kept_data(root, &name, r, package, update)?;
            }
            project(root, proposed, action, &name, &mut record, inspected)?;
        }
        return Ok(Prepared {
            message: String::new(),
            swap: None,
        });
    }
    let stage_guard = staging.ok_or("Missing prepared plugin folder.")?;
    if let Some((file, before, bytes, description)) = edit {
        let r = managed(&mut record)?;
        let live = check_revision(root, &name, &file, &before)?;
        let after = sha(&bytes);
        config::atomic_write(&dir.join("snapshot"), &live).map_err(err)?;
        config::atomic_write(&dir.join("candidate"), &bytes).map_err(err)?;
        r.backup = (!matches!(action, Action::Rollback { .. })).then(|| Backup {
            settings_file: Some(file.clone()),
            id: id.clone(),
            hash: before.clone(),
            after: after.clone(),
            used: false,
            enabled: r.enabled,
            version: r.version.clone(),
            defaults: None,
            package_hash: None,
            owned: Tree::new(),
        });
        let message = format!("{description} {name} {}", r.version);
        new.managed.insert(name.clone(), r.clone());
        let member = Member {
            id,
            name,
            source,
            target: source,
            before,
            after,
            move_only: false,
            baseline_only: false,
            settings_file: Some(file),
        };
        return Ok(Prepared {
            message,
            swap: Some((member, stage_guard)),
        });
    }
    let mut target = source;
    let mut before = String::new();
    let mut after = String::new();
    let mut prior = Tree::new();
    let snapshot = dir.join("snapshot");
    let candidate = dir.join("candidate");
    if let Some(enabled) = source {
        fs::create_dir(&snapshot).map_err(err)?;
        prior = tree(&folder(root, &name, enabled), Some(&snapshot))?;
        before = sha(&encode(&prior)?);
        verify(&snapshot, &before)?;
        if let Some(r) = &record {
            if let Some((leaf, _)) = r.owned.iter().find(|(leaf, hash)| prior.get(*leaf) != Some(*hash)) {
                return Err(files_changed(&name, leaf));
            }
        }
    }
    fs::create_dir(&candidate).map_err(err)?;
    if source.is_some() && !matches!(action, Action::Rollback { .. } | Action::Remove { .. }) {
        tree(&snapshot, Some(&candidate))?;
    }
    let description = match action {
        Action::SetEnabled { .. } | Action::Readopt { .. } => unreachable!(),
        Action::Install { sha256, .. } => {
            let r = record.get_or_insert_with(|| Record {
                defaults: None,
                package_hash: None,
                version: String::new(),
                enabled: true,
                removed: false,
                owned: Tree::new(),
                backup: None,
                previous_package: None,
                staged: BTreeMap::new(),
            });
            if r.removed {
                // Reinstall uses the verified removal snapshot as its local base.
                // The source stays absent until commit, so recovery cannot overwrite
                // a newly created live folder.
                let backup = r.backup.as_ref().ok_or("No removal snapshot available.")?;
                let saved = stage(root, &backup.id)?.join("snapshot");
                check_path(root, &saved)?;
                prior = tree(&saved, Some(&candidate))?;
                if sha(&encode(&prior)?) != backup.hash {
                    return Err("The removal snapshot changed. Preserve it and review the backup.".into());
                }
            }
            drop_reload_copy(&candidate, &name)?;
            r.owned = overlay(&package, &candidate, &prior, &r.owned)?;
            if let Some(update) = update {
                merge_choices(root, &name, &candidate, &package, &update.merges)?;
            }
            if let Some(schema) = schema_at(&candidate, &name, "config.json")? {
                check_schema(schema, &read(&candidate.join("config.json"), MAX_CONFIG)?)?;
            }
            let mut defaults = Defaults {
                id: id.clone(),
                hashes: BTreeMap::new(),
            };
            let originals = dir.join("defaults");
            fs::create_dir(&originals).map_err(err)?;
            for entry in fs::read_dir(&package).map_err(err)? {
                let entry = entry.map_err(err)?;
                let key = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| "Unsupported default settings filename.")?;
                if listed_settings(&key) && entry.file_type().map_err(err)?.is_file() {
                    let bytes = read(&entry.path(), MAX_CONFIG)?;
                    config::atomic_write(&originals.join(&key), &bytes).map_err(err)?;
                    defaults.hashes.insert(key, sha(&bytes));
                }
            }
            r.defaults = Some(defaults);
            r.package_hash = Some(sha256.clone());
            target = Some(r.enabled);
            if source.is_some() {
                "Updated"
            } else {
                "Installed"
            }
        }
        Action::SaveConfig { .. } | Action::ApplyConfig { .. } => unreachable!(),
        Action::RollbackBinaries {
            compatibility_confirmed, ..
        } => {
            let r = managed(&mut record)?;
            let backup = previous_package(r, *compatibility_confirmed)?;
            let src = stage(root, &backup.id)?.join("snapshot");
            check_path(root, &src)?;
            verify(&src, &backup.hash)?;
            // Use the same collision rules as upgrade, but present only the
            // previous package's immutable assets. No old user files enter the overlay.
            fs::create_dir(&package).map_err(err)?;
            for (leaf, expected) in &backup.owned {
                if leaf.split('/').any(|component| !valid(component)) {
                    return Err("Unrecognised package path in recovery data.".into());
                }
                let to = package.join(leaf);
                fs::create_dir_all(to.parent().unwrap()).map_err(err)?;
                let mut out = File::create_new(&to).map_err(err)?;
                let (hash, _) = hashing::copy_hashed(&mut ordinary_file(&src.join(leaf))?, &mut out, u64::MAX, |_| {})
                    .map_err(|_| "Unable to stage recovery files.")?;
                if &hash != expected {
                    return Err("The old package snapshot has changed.".into());
                }
            }
            drop_reload_copy(&candidate, &name)?;
            r.owned = overlay(&package, &candidate, &prior, &r.owned)?;
            if r.owned != backup.owned {
                return Err("Cannot safely separate package files from user data.".into());
            }
            r.version = backup.version;
            r.defaults = backup.defaults;
            r.package_hash = backup.package_hash;
            r.backup = None;
            "Went back to"
        }
        Action::Rollback { .. } => {
            let r = managed(&mut record)?;
            let backup = undo_snapshot(r, Some(&before))?;
            let src = stage(root, &backup.id)?.join("snapshot");
            check_path(root, &src)?;
            verify(&src, &backup.hash)?;
            tree(&src, Some(&candidate))?;
            verify(&candidate, &backup.hash)?;
            r.package_hash = backup.package_hash;
            r.defaults = backup.defaults;
            if r.previous_package.as_ref().is_some_and(|p| p.id == backup.id) {
                r.previous_package = None;
            }
            r.owned = backup.owned;
            r.version = backup.version;
            target = Some(if r.removed { backup.enabled } else { r.enabled });
            "Restored"
        }
        Action::Remove { .. } => {
            target = None;
            "Removed"
        }
        Action::DeleteRetained { .. }
        | Action::StageConfig { .. }
        | Action::DiscardConfig { .. }
        | Action::SwitchGroup { .. }
        | Action::UpdateSelected { .. } => {
            unreachable!()
        }
    };
    let r = managed(&mut record)?;
    proposed.retain(|p| p.name != name);
    if let Some(enabled) = target {
        if let Some(hash) = r.package_hash.as_deref() {
            crate::plugin_feed::allow_digest(hash)?;
        }
        let dst = folder(root, &name, enabled);
        check_path(root, &dst)?;
        if source != target && dst.try_exists().map_err(err)? {
            return Err(
                "The destination already contains a plugin. Keep both copies, scan again, and compare the active and disabled folders."
                    .into(),
            );
        }
        fs::create_dir_all(dst.parent().unwrap()).map_err(err)?;
        let p = scan(&candidate, &name, enabled)?;
        if let Some(warning) = p.warnings.first() {
            return Err(warning.clone());
        }
        // A local ZIP bypasses the Versions compatibility confirmation. Check the
        // pre-overlay snapshot, including files the package drops or replaces.
        if matches!(action, Action::Install { .. }) && crate::plugin_feed::may_downgrade(&r.version, &p.version) {
            let original = if r.removed {
                let backup = r.backup.as_ref().ok_or("No removal snapshot available.")?;
                stage(root, &backup.id)?.join("snapshot")
            } else {
                snapshot.clone()
            };
            for (leaf, hash) in &prior {
                if hash.is_empty() {
                    continue;
                }
                if is_database(&original.join(leaf))? {
                    return Err(OLDER_PACKAGE.into());
                }
            }
        }
        r.version = p.version.clone();
        r.enabled = enabled;
        proposed.push(p);
        after = digest(&candidate)?;
    }
    r.removed = target.is_none();
    if let Some(prev) = new.managed.get(&name) {
        if prev.removed && matches!(action, Action::Install { .. }) {
            if let Some(backup) = &mut r.backup {
                backup.after.clone_from(&after);
            }
            r.previous_package = r.backup.clone();
        } else if matches!(action, Action::Install { .. } | Action::Remove { .. }) {
            r.backup = Some(Backup {
                settings_file: None,
                defaults: prev.defaults.clone(),
                package_hash: prev.package_hash.clone(),
                id: id.clone(),
                version: prev.version.clone(),
                enabled: prev.enabled,
                owned: prev.owned.clone(),
                hash: before.clone(),
                after: after.clone(),
                used: false,
            });
            if matches!(action, Action::Install { .. }) {
                r.previous_package = r.backup.clone();
            }
        }
    }
    let message = format!("{description} {name} {}", r.version);
    new.managed.insert(name.clone(), r.clone());
    Ok(Prepared {
        message,
        swap: Some((
            Member {
                settings_file: None,
                move_only: false,
                baseline_only: false,
                id,
                name,
                source,
                target,
                before,
                after,
            },
            stage_guard,
        )),
    })
}

fn switch(
    root: &Path,
    revision: &str,
    (old, old_present): (Manifest, bool),
    mut new: Manifest,
    request: String,
    names: &[String],
    enabled: bool,
) -> Result<String> {
    private::create(&root.join(STORE)).map_err(err)?;
    let mut members = Vec::new();
    let mut staging = Vec::new();
    for name in names {
        let r = new.managed.get_mut(name).ok_or("Missing plugin ownership.")?;
        let src = folder(root, name, !enabled);
        let dst = folder(root, name, enabled);
        check_path(root, &src)?;
        check_path(root, &dst)?;
        if dst.try_exists().map_err(err)? {
            return Err(format!("The destination for {name} is occupied."));
        }
        fs::create_dir_all(dst.parent().unwrap()).map_err(err)?;
        let id = config::new_id();
        let dir = stage(root, &id)?;
        fs::create_dir(&dir).map_err(err)?;
        staging.push(Staging(dir.clone(), true));
        config::atomic_write(&dir.join("preparing"), id.as_bytes()).map_err(err)?;
        let files = tree(&src, None)?;
        if let Some((leaf, _)) = r.owned.iter().find(|(leaf, hash)| files.get(*leaf) != Some(*hash)) {
            return Err(files_changed(name, leaf));
        }
        let before = sha(&encode(&files)?);
        #[cfg(windows)]
        let move_only = private::can_move(&src, &dir, &files);
        #[cfg(not(windows))]
        let move_only = true;
        if !move_only {
            let candidate = dir.join("candidate");
            fs::create_dir(&candidate).map_err(err)?;
            if tree(&src, Some(&candidate))? != files {
                return Err(format!("{name} changed while making a private copy. Review its files and retry."));
            }
        }
        r.enabled = enabled;
        members.push(Member {
            settings_file: None,
            move_only,
            baseline_only: false,
            id,
            name: name.clone(),
            source: Some(!enabled),
            target: Some(enabled),
            before: before.clone(),
            after: before,
        });
    }
    let message = format!("{} {}", if enabled { "Turned on" } else { "Turned off" }, names.join(", "));
    add_history(&mut new, request, &message);
    if !current(&inventory(root)?.revision, revision) {
        return Err("The plugin group changed while preparing.".into());
    }
    let intent = Intent {
        members,
        old,
        new,
        old_present,
        committed: false,
    };
    intent.commit(root, &mut staging, message)
}
