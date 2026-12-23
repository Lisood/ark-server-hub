//! Guards for engine work that replaces, moves or deletes a whole installation.
//! They never finish, roll back or delete a plugin transaction, and never create a store.
use super::*;

/// The store as found under the installation lock, which is held until this drops.
#[derive(Debug)]
pub(crate) struct Lifecycle {
    /// Every plugin with a record. A removed one keeps data that can still be restored.
    pub managed: Vec<String>,
    /// The manifest and where each managed folder is. Equal after a same-volume move.
    pub state: String,
    _lock: InstallLock,
}

const PENDING: &str = "An unfinished plugin change is waiting in this installation. Open Server plugins and repair it first.";

fn store_exists(root: &Path) -> Result<bool> {
    match fs::symlink_metadata(root.join(STORE)) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("Cannot check the plugin store in Win64. {e}")),
    }
}

// A journal that exists but cannot be read is still an unfinished change.
fn pending(root: &Path) -> Result<()> {
    let journal = root.join(JOURNAL);
    check_path(root, &journal)?;
    match fs::symlink_metadata(&journal) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Cannot check for an unfinished plugin change. {e}")),
        Ok(_) => Err(PENDING.into()),
    }
}

fn state(root: &Path) -> Result<(Vec<String>, String)> {
    pending(root)?;
    // Verifies the private store and that every disabled folder has a record.
    managed_names(root)?;
    let m = manifest(root)?;
    let mut seen = encode(&m)?;
    for name in m.managed.keys() {
        for enabled in [true, false] {
            let dir = folder(root, name, enabled);
            check_path(root, &dir)?;
            seen.push(u8::from(dir.try_exists().map_err(err)?));
        }
    }
    Ok((m.managed.into_keys().collect(), sha(&seen)))
}

/// None when this installation has no plugin store, which takes no lock and needs no Win64.
/// Otherwise the store is locked and verified. Any doubt is an error and changes nothing.
pub(crate) fn lifecycle_guard(root: &Path) -> Result<Option<Lifecycle>> {
    if !store_exists(root)? {
        return Ok(None);
    }
    let lock = lock(root)?;
    let (managed, state) = state(root)?;
    Ok(Some(Lifecycle {
        managed,
        state,
        _lock: lock,
    }))
}

impl Lifecycle {
    /// Call with the guard still held, once the installation's files are at rest.
    pub(crate) fn rescan(&self, root: &Path) -> Result<()> {
        if state(root)?.1 == self.state {
            Ok(())
        } else {
            Err("The plugin store changed during this operation. Review Server plugins before starting ArkAPI.".into())
        }
    }
}

/// For removing a profile while keeping its files. True when a store stays behind in Win64.
/// Refuses only a journal it can see: an offline or damaged install must not trap the profile
/// in the list, and removing a profile changes no file.
pub(crate) fn retained_store(root: &Path) -> Result<bool> {
    if fs::symlink_metadata(root.join(JOURNAL)).is_ok() {
        return Err(PENDING.into());
    }
    Ok(fs::symlink_metadata(root.join(STORE)).is_ok())
}

/// A verified copy of a removed plugin's recovery data, outside the installation.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
#[derive(Debug)]
pub(crate) struct Exported {
    pub folder: PathBuf,
    pub files: usize,
    pub bytes: u64,
}

// Use the resolved path throughout. A junction in the picker path must not
// redirect an export into the installation after the containment check.
pub(super) fn export_location(root: &Path, selected: &Path) -> Result<PathBuf> {
    if !selected.is_absolute() || !fs::metadata(selected).is_ok_and(|m| m.is_dir()) {
        return Err("Choose an existing local folder for the export.".into());
    }
    let resolved = fs::canonicalize(selected).map_err(err)?;
    let install = root
        .ancestors()
        .nth(3)
        .filter(|base| {
            let suffix = root.strip_prefix(base).unwrap_or(root);
            suffix
                .to_string_lossy()
                .replace('\\', "/")
                .eq_ignore_ascii_case("ShooterGame/Binaries/Win64")
        })
        .unwrap_or(root);
    if paths::Real::from_resolved(&resolved).within(&paths::Real::of(install).map_err(err)?) {
        return Err("Choose a folder outside the server installation so deleting the installation cannot remove your export.".into());
    }
    #[cfg(windows)]
    {
        let text = resolved.to_str().ok_or("Unsupported export folder name.")?;
        let disk = text.strip_prefix(r"\\?\").unwrap_or(text);
        if disk.as_bytes().get(1) != Some(&b':') || crate::process::on_network_drive(disk) {
            return Err("Choose a local Windows drive for the export.".into());
        }
    }
    Ok(resolved)
}

/// Copies a removed plugin's recovery snapshot into a new private folder under `parent`.
/// Reads the store under the installation lock and changes no plugin, manifest or journal file.
/// Succeeds only when the copied bytes match the fingerprint saved at removal.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn export_retained(root: &Path, name: &str, parent: &Path) -> Result<Exported> {
    if !valid(name) || name.contains('.') {
        return Err("Unsupported plugin name.".into());
    }
    let guard = lifecycle_guard(root)?.ok_or("This installation has no plugin store to export from.")?;
    let m = manifest(root)?;
    let backup = m
        .managed
        .get(name)
        .filter(|r| r.removed)
        .and_then(|r| r.backup.as_ref())
        .filter(|b| b.settings_file.is_none())
        .ok_or("Only a removed plugin keeps a recovery copy to export. Active and disabled plugins stay in their own folders.")?;
    let src = transaction::stage(root, &backup.id)?.join("snapshot");
    check_path(root, &src)?;
    if !fs::symlink_metadata(&src).is_ok_and(|meta| meta.is_dir() && !paths::is_reparse(&meta)) {
        return Err("The recovery copy is missing from the plugin store. Nothing was changed.".into());
    }
    let parent = export_location(root, parent)?;
    // Never the bare plugin name: the loader must not accept this folder if it is moved back.
    let leaf = format!("{name}-plugin-export-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"));
    let dest = parent.join(&leaf);
    // The final name appears only after verification. A failed or interrupted copy keeps this one.
    let work = parent.join(format!("{leaf}-incomplete"));
    for path in [&dest, &work] {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Cannot check the export folder. {e}")),
            Ok(_) => return Err("The export folder already exists. Nothing was overwritten. Retry in a moment.".into()),
        }
    }
    if let Err(e) = private::create_new(&work) {
        return Err(format!(
            "Cannot create a private export folder there. On Windows, choose a folder on an NTFS drive. {e}"
        ));
    }
    let copied = (|| {
        if fs::read_dir(&work).map_err(err)?.next().is_some() {
            return Err("The export folder is not empty. Nothing was overwritten.".to_owned());
        }
        let copied = copy_out(&src, &work, &backup.hash)?;
        private::verify(&work).map_err(err)?;
        transaction::verify(&work, &backup.hash)?;
        guard.rescan(root)?;
        // Refuses an occupied name, and a same-volume rename keeps the private permissions.
        paths::rename_new(&work, &dest).map_err(|e| format!("Cannot give the verified copy its final name. {e}"))?;
        Ok(copied)
    })();
    let (files, bytes) = copied.map_err(|e| {
        format!(
            "{e} The Hub changed nothing in the plugin store. An incomplete, unverified copy may remain at {}.",
            work.display()
        )
    })?;
    Ok(Exported {
        folder: dest,
        files,
        bytes,
    })
}

// Keep the export and transaction walks identical, including database and link checks.
fn copy_out(src: &Path, dest: &Path, expected: &str) -> Result<(usize, u64)> {
    let (tree, bytes) = transaction::walk_tree(src, Some(dest))?;
    if sha(&encode(&tree)?) != expected {
        return Err("The recovery copy does not match the fingerprint saved when the plugin was removed.".into());
    }
    let files = tree.values().filter(|hash| !hash.is_empty()).count();
    Ok((files, bytes))
}
