use super::*;

type Tree = BTreeMap<String, String>;

/// Walk only regular files. Hash the original while copying into a private, new
/// directory so a snapshot never inherits the source's possibly shared ACL.
fn tree(root: &Path, dest: Option<&Path>) -> Result<Tree> {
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
    // Adoption snapshots the original folder without replacing its permissions.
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
}
/// The durable intent is the authority, never an inferred success based on names.
/// A recovery interrupted after either rename can run again.
pub(crate) fn recover(root: &Path) -> Result<()> {
    recover_inner(root).map_err(|error|format!("Plugin recovery paused. {error} Keep the servers stopped and preserve Win64/ArkApi/Plugins and Win64/.hub-plugins. Resolve any file locks or permissions before retrying."))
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
            let marker = root.join(STORE).join("managed");
            check_path(root, &marker)?;
            if !marker.try_exists().map_err(err)? {
                config::atomic_write(&marker, b"1").map_err(err)?;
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
    if !intent.committed {
        if intent.old_present {
            publish(root, &intent.old)?;
            #[cfg(test)]
            interrupt(8);
        } else if root.join(MANIFEST).try_exists().map_err(err)? {
            fs::remove_file(root.join(MANIFEST)).map_err(err)?;
        }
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
    r.as_mut().ok_or_else(|| "Adopt this plugin before managing it.".into())
}
fn add_history(m: &mut Manifest, request: String, description: &str) {
    m.receipts.insert(0, (request, description.to_owned()));
    m.receipts.truncate(64);
    m.history
        .insert(0, format!("{}  {description}", chrono::Local::now().format("%Y-%m-%d %H:%M")));
    m.history.truncate(250);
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
            return Err("Settings changed since comparison. Review the update again.".into());
        }
        let old = read_defaults(root, name, file)?;
        let local = crate::ini::decode_checked(&bytes).map_err(err)?;
        let new = crate::ini::decode_checked(&read(&package.join(file), MAX_CONFIG)?).map_err(err)?;
        let proposal = crate::plugin_merge::propose(&old.text, &local, &new)?;
        if proposal.applied.is_empty() || sha(proposal.text.as_bytes()) != choice.result {
            return Err("The settings proposal no longer matches the review.".into());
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
    if root.join(JOURNAL).try_exists().map_err(err)? {
        return Err(
            "A previous plugin change was interrupted. Stop all profiles sharing this installation and retry a change during maintenance."
                .into(),
        );
    }
    let old = manifest(root)?;
    let request = sha(&encode(&(&old.install, api, revision, action))?);
    if let Some((_, message)) = old.receipts.iter().find(|(key, _)| key == &request) {
        return Ok(message.clone());
    }
    let inv = inventory(root)?;
    if !current(&inv.revision, revision) {
        return Err("Review expired or the installation changed. Refresh and try again.".into());
    }
    if let Some(warning) = inv.warnings.first() {
        return Err(warning.clone());
    }
    if let Action::SwitchGroup { name, names, enabled } = action {
        if names.is_empty() || switch_group(&inv, name, *enabled)? != *names {
            return Err("The group changed. Review all affected plugins again.".into());
        }
        return switch(root, api, &inv, old, request, names, *enabled);
    }
    if let Action::SetEnabled { name, enabled } = action {
        let names = switch_group(&inv, name, *enabled)?;
        if names.as_slice() != std::slice::from_ref(name) {
            return Err(format!(
                "Review the switch and its dependencies first. Affected plugins: {}",
                names.join(", ")
            ));
        }
        return switch(root, api, &inv, old, request, &names, *enabled);
    }
    let mut new = old.clone();
    if let Action::Readopt {
        name,
        dll,
        metadata,
        symbols,
    } = action
    {
        let Action::Readopt {
            dll: current_dll,
            metadata: current_metadata,
            symbols: current_symbols,
            ..
        } = review_local_files(root, name)?
        else {
            unreachable!();
        };
        if (&current_dll, &current_metadata, &current_symbols) != (dll, metadata, symbols) {
            return Err("Local plugin files changed after review. Review the new fingerprints.".into());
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
        if !changed {
            return Err("The files still match the managed version.".into());
        }
        let checked = scan(&dir, name, r.enabled)?;
        if !checked.warnings.is_empty() || checked.version != p.version {
            return Err("Refresh and review the current plugin files again.".into());
        }
        if r.enabled {
            let mut proposed = inv.plugins.clone();
            proposed.retain(|other| other.name != *name);
            proposed.push(checked);
            metadata::graph(&proposed, api)?;
        }
        r.version.clone_from(&p.version);
        r.package_hash = None;
        r.defaults = None;
        if let Some(b) = &mut r.backup {
            b.used = true;
        }
        let message = format!("Re-adopted {name} {}", p.version);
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
            prepared.push(prepare(root, &inv, &mut new, &mut proposed, &install, Some(package))?);
        }
    } else {
        prepared.push(prepare(root, &inv, &mut new, &mut proposed, action, None)?);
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
    let mut intent = Intent {
        members,
        old,
        new,
        old_present: root.join(MANIFEST).try_exists().map_err(err)?,
        committed: false,
    };
    let result = intent.swap(root, &mut staging);
    recover(root)?;
    result?;
    Ok(message)
}

struct Prepared {
    message: String,
    swap: Option<(Member, Staging)>,
}

fn prepare(
    root: &Path,
    inv: &Inventory,
    new: &mut Manifest,
    proposed: &mut Vec<Plugin>,
    action: &Action,
    update: Option<&Update>,
) -> Result<Prepared> {
    let id = config::new_id();
    private::create(&root.join(STORE)).map_err(err)?;
    let dir = stage(root, &id)?;
    fs::create_dir(&dir).map_err(err)?;
    let stage_guard = Staging(dir.clone(), true);
    config::atomic_write(&dir.join("preparing"), id.as_bytes()).map_err(err)?;
    let package = dir.join("package");
    let name = match action {
        Action::SwitchGroup { .. } | Action::UpdateSelected { .. } | Action::Readopt { .. } | Action::SetEnabled { .. } => unreachable!(),
        Action::Install { path, sha256 } => {
            crate::plugin_feed::allow_digest(sha256)?;
            fs::create_dir(&package).map_err(err)?;
            archive::unpack(path, Some(&package), Some(sha256))?.name
        }
        Action::Adopt { name }
        | Action::SaveConfig { name, .. }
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
            return Err("The plugin is present again. Refresh before continuing.".into());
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
    if !matches!(action, Action::Adopt { .. } | Action::Install { .. }) && record.is_none() {
        return Err("Adopt this plugin after reviewing its files.".into());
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
        return Err("Apply or discard staged settings before changing this plugin.".into());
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
            managed(&mut record)?.staged.remove(file).ok_or("No staged settings.")?;
        }
        _ => {}
    }
    if matches!(action, Action::StageConfig { .. } | Action::DiscardConfig { .. }) {
        let message = if matches!(action, Action::StageConfig { .. }) {
            format!("Staged settings for {name}")
        } else {
            format!("Discarded staged settings for {name}")
        };
        new.managed.insert(name, managed(&mut record)?.clone());
        return Ok(Prepared { message, swap: None });
    }
    let source = plugin.filter(|p| !p.removed).map(|p| p.enabled);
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
            Some((file.clone(), proposal.revision, bytes, "Applied staged settings for"))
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
    if let Some((file, before, bytes, description)) = edit {
        let r = managed(&mut record)?;
        let live = read(&config_path(root, &name, &file)?, MAX_CONFIG)?;
        if sha(&live) != before {
            return Err("Settings changed. Reopen the file and review your edits.".into());
        }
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
            if r.owned.iter().any(|(name, hash)| prior.get(name) != Some(hash)) {
                return Err(
                    "Managed files changed outside the Hub. Back up local data and restore the last managed package before retrying."
                        .into(),
                );
            }
        }
    }
    let baseline_only = matches!(action, Action::Adopt { .. });
    if !baseline_only {
        fs::create_dir(&candidate).map_err(err)?;
    }
    if !baseline_only && source.is_some() && !matches!(action, Action::Rollback { .. } | Action::Remove { .. }) {
        tree(&snapshot, Some(&candidate))?;
    }
    let description = match action {
        Action::Adopt { .. } => {
            if record.is_some() {
                return Err("Plugin already managed.".into());
            }
            let p = plugin.ok_or("Plugin missing.")?;
            let owned = prior
                .iter()
                .filter(|(n, _)| {
                    n.eq_ignore_ascii_case("PluginInfo.json")
                        || n.eq_ignore_ascii_case(&format!("{name}.dll"))
                        || n.eq_ignore_ascii_case(&format!("{name}.pdb"))
                })
                .map(|(n, h)| (n.clone(), h.clone()))
                .collect();
            record = Some(Record {
                defaults: None,
                package_hash: None,
                version: p.version.clone(),
                enabled: p.enabled,
                removed: false,
                owned,
                backup: None,
                previous_package: None,
                staged: BTreeMap::new(),
            });
            "Adopted"
        }
        Action::SetEnabled { .. } | Action::Readopt { .. } => unreachable!(),
        Action::Install { sha256, .. } => {
            if source.is_some() && record.is_none() {
                return Err("Adopt the existing plugin before updating.".into());
            }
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
            r.owned = overlay(&package, &candidate, &prior, &r.owned)?;
            if let Some(update) = update {
                merge_choices(root, &name, &candidate, &package, &update.merges)?;
            }
            if let Some(schema) = schema_at(&candidate, &name, "config.json")? {
                let bytes = read(&candidate.join("config.json"), MAX_CONFIG)?;
                let text = crate::ini::decode_checked(&bytes).map_err(err)?;
                metadata::check_config("config.json", &text)?;
                schema.validate(&text)?;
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
                if settings(&key) && entry.file_type().map_err(err)?.is_file() {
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
            if !compatibility_confirmed {
                return Err("Confirm publisher compatibility and external data recovery before restoring package files.".into());
            }
            let r = managed(&mut record)?;
            let backup = r.previous_package.take().ok_or("No earlier package available.")?;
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
            r.owned = overlay(&package, &candidate, &prior, &r.owned)?;
            if r.owned != backup.owned {
                return Err("Cannot safely separate package files from user data.".into());
            }
            r.version = backup.version;
            r.defaults = backup.defaults;
            r.package_hash = backup.package_hash;
            r.backup = None;
            "Restored package files for"
        }
        Action::Rollback { .. } => {
            let r = managed(&mut record)?;
            let backup = r.backup.take().ok_or("This plugin has no recoverable predecessor.")?;
            if backup.used || before != backup.after {
                return Err(if r.previous_package.is_some() {
                    "The plugin may have run or its files changed. In Versions, restore only the previous package after checking compatibility. Current settings and player data will stay in place.".into()
                } else {
                    "The plugin may have run or its data changed. Restoring this snapshot could erase progress. Review the latest settings and use a separate verified backup for recovery.".into()
                });
            }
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
                "The destination already contains a plugin. Keep both copies, refresh, and compare the active and disabled folders.".into(),
            );
        }
        fs::create_dir_all(dst.parent().unwrap()).map_err(err)?;
        let p = scan(if baseline_only { &dst } else { &candidate }, &name, enabled)?;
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
                let mut header = Vec::with_capacity(16);
                ordinary_file(&original.join(leaf))?
                    .take(16)
                    .read_to_end(&mut header)
                    .map_err(err)?;
                if header == b"SQLite format 3\0" {
                    return Err("This older package may not read the current database. Check compatibility with the publisher before using Versions to roll back the program, or recover a matching package and data backup together.".into());
                }
            }
        }
        r.version = p.version.clone();
        r.enabled = enabled;
        proposed.push(p);
        after = if baseline_only { before.clone() } else { digest(&candidate)? };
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
                baseline_only,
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

fn switch(root: &Path, api: &str, inv: &Inventory, old: Manifest, request: String, names: &[String], enabled: bool) -> Result<String> {
    let mut proposed = inv.plugins.clone();
    for p in &mut proposed {
        if names.binary_search(&p.name).is_ok() {
            p.enabled = enabled;
        }
    }
    metadata::graph(&proposed, api)?;
    let mut new = old.clone();
    let mut members = Vec::new();
    let mut staging = Vec::new();
    for name in names {
        let r = new.managed.get_mut(name).ok_or("Missing plugin ownership.")?;
        if enabled {
            if let Some(hash) = &r.package_hash {
                crate::plugin_feed::allow_digest(hash)?;
            }
        }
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
        if r.owned.iter().any(|(leaf, hash)| files.get(leaf) != Some(hash)) {
            return Err(format!(
                "Managed files in {name} changed outside the Hub. Restore its last managed package before switching."
            ));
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
    let message = format!("{} {}", if enabled { "Enabled" } else { "Disabled" }, names.join(", "));
    add_history(&mut new, request, &message);
    if !current(&inventory(root)?.revision, &inv.revision) {
        return Err("The plugin group changed while preparing.".into());
    }
    let mut intent = Intent {
        members,
        old,
        new,
        old_present: true,
        committed: false,
    };
    let result = intent.swap(root, &mut staging);
    recover(root)?;
    result?;
    Ok(message)
}
