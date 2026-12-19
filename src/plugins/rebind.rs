//! Explicit same-account recovery after a restore assigned Win64 a new directory ID.
//! The engine holds the installation lock and every affected profile for both passes.
use super::*;

#[derive(PartialEq, Eq)]
pub(crate) struct Review {
    pub profiles: Vec<(String, String, String)>,
    pub plugins: Vec<String>,
    pub fingerprint: String,
    destination: paths::FileId,
    store: paths::FileId,
}

pub(crate) struct Plan {
    review: Review,
    manifest: Manifest,
}

// A protected DACL tied to our SID is necessary but a foreign owner could
// replace it. Reject that case as well, including administrator-group owners.
#[cfg(windows)]
fn verify_owner(path: &Path) -> Result<()> {
    use crate::pipe_name::{user_sid, LocalMemory};
    use std::{ffi::c_void, ptr::null_mut};
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetNamedSecurityInfoW(
            name: *const u16,
            kind: u32,
            info: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            acl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            descriptor: *mut *mut c_void,
        ) -> u32;
        fn ConvertStringSidToSidW(text: *const u16, out: *mut *mut c_void) -> i32;
        fn EqualSid(a: *const c_void, b: *const c_void) -> i32;
    }
    let name = paths::wide_path(path).map_err(err)?;
    let sid = paths::wide(&user_sid().map_err(err)?);
    let (mut owner, mut descriptor, mut current) = (null_mut(), null_mut(), null_mut());
    // SAFETY: Both strings are NUL-terminated. The returned descriptor owns
    // the owner pointer and remains live through the SID comparison.
    unsafe {
        let status = GetNamedSecurityInfoW(name.as_ptr(), 1, 1, &mut owner, null_mut(), null_mut(), null_mut(), &mut descriptor);
        if status != 0 {
            return Err(err(io::Error::from_raw_os_error(status as i32)));
        }
        let _descriptor = LocalMemory(descriptor);
        if ConvertStringSidToSidW(sid.as_ptr(), &mut current) == 0 {
            return Err(err(io::Error::last_os_error()));
        }
        let _sid = LocalMemory(current);
        if owner.is_null() || EqualSid(owner, current) == 0 {
            return Err("The original Windows account must own both the plugin store and its manifest. Restore the original backup and permissions.".into());
        }
    }
    Ok(())
}

fn checked_store(root: &Path) -> Result<(paths::FileId, Vec<u8>)> {
    let store = root.join(STORE);
    let path = root.join(MANIFEST);
    check_path(root, &path)?;
    let id = root_id(&store)?;
    private::verify(&store).map_err(|_| "Restore the private store with its original Windows account and protected permissions.")?;
    #[cfg(windows)]
    {
        verify_owner(&store)?;
        verify_owner(&path)?;
    }
    if pending_recovery(root)?.is_some() {
        return Err("Recover the interrupted plugin change in the original installation before moving the store.".into());
    }
    for entry in fs::read_dir(root).map_err(err)? {
        if entry
            .map_err(err)?
            .file_name()
            .to_string_lossy()
            .to_ascii_lowercase()
            .starts_with(".hub-api-")
        {
            return Err("Finish ArkAPI recovery in the original installation first.".into());
        }
    }
    let marker = store.join("managed");
    if read(&marker, 1)? != b"1" {
        return Err("Missing or damaged plugin store marker. Restore the complete store.".into());
    }
    Ok((id, read(&path, MAX_MANIFEST)?))
}

pub(crate) fn inspect(root: &Path, profiles: Vec<(String, String, String)>) -> Result<Plan> {
    let destination = root_id(root)?;
    let (store, bytes) = checked_store(root)?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| "Cannot verify the restored plugin manifest.")?;
    if manifest.schema != 1 || manifest.managed.is_empty() || manifest.install == destination || encode(&manifest)? != bytes {
        return Err("Recovery requires an intact Hub manifest from a different Win64 folder ID, saved by this version.".into());
    }
    let mut plugins = Vec::new();
    for (name, record) in &manifest.managed {
        if !valid(name) || name.contains('.') || record.removed || !record.staged.is_empty() {
            return Err("Resolve removed plugins and staged drafts in the original installation before moving this store.".into());
        }
        let dir = folder(root, name, record.enabled);
        check_path(root, &dir)?;
        let p = scan(&dir, name, record.enabled)?;
        if !p.warnings.is_empty() || p.version != record.version {
            return Err(format!(
                "Check {name} for a pending DLL, unexpected binaries or a version mismatch."
            ));
        }
        if let Some(hash) = &record.package_hash {
            crate::plugin_feed::allow_digest(hash)?;
        }
        let dll = format!("{name}.dll");
        for expected in [dll.as_str(), "PluginInfo.json"] {
            let mut candidates = record.owned.iter().filter(|(leaf, _)| leaf.eq_ignore_ascii_case(expected));
            let Some((leaf, digest)) = candidates.next() else {
                return Err(format!("No saved identity for {expected}."));
            };
            if candidates.next().is_some() || hashing::sha256_of(&mut ordinary_file(&dir.join(leaf))?).map_err(err)?.0 != *digest {
                return Err(format!(
                    "The restored {name}/{expected} does not match the saved identity. Keep both copies and check the backup."
                ));
            }
            if expected == dll {
                plugins.push(format!(
                    "{name} {} ({})  SHA-256 {digest}",
                    p.version,
                    if p.enabled { "enabled" } else { "disabled" }
                ));
            }
        }
    }
    // Do not silently adopt, omit, or trust additional loader candidates.
    for (base, enabled) in [(ACTIVE, true), (DISABLED, false)] {
        let dir = root.join(base);
        check_path(root, &dir)?;
        if !dir.try_exists().map_err(err)? {
            continue;
        }
        for entry in fs::read_dir(dir).map_err(err)? {
            let entry = entry.map_err(err)?;
            let name = entry.file_name().into_string().map_err(|_| "Unsupported plugin folder name.")?;
            if !entry.file_type().map_err(err)?.is_dir() || manifest.managed.get(&name).is_none_or(|r| r.enabled != enabled) {
                return Err(format!(
                    "Unexpected entry in {base}. Restore only the matching managed plugins before reconnecting."
                ));
            }
        }
    }
    Ok(Plan {
        review: Review {
            profiles,
            plugins,
            fingerprint: sha(&bytes),
            destination,
            store,
        },
        manifest,
    })
}

impl Plan {
    pub(crate) fn finish(mut self, root: &Path, approved: Option<&Review>) -> Result<Review> {
        if let Some(expected) = approved {
            let (store, bytes) = checked_store(root)?;
            if expected != &self.review
                || store != expected.store
                || root_id(root)? != expected.destination
                || sha(&bytes) != expected.fingerprint
            {
                return Err("The installation changed. Review the plugin store again.".into());
            }
            self.manifest.install = expected.destination.clone();
            self.manifest.history.insert(
                0,
                format!(
                    "{}  Reconnected restored plugin store {}",
                    chrono::Local::now().format("%Y-%m-%d %H:%M"),
                    expected.fingerprint
                ),
            );
            self.manifest.history.truncate(250);
            publish(root, &self.manifest)?;
        }
        Ok(self.review)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restored() -> paths::TestDir {
        let root = paths::TestDir::new("plugin-store-reconnect");
        let dir = folder(&root, "Shop", true);
        fs::create_dir_all(&dir).unwrap();
        let mut bytes = vec![0u8; 90];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60] = 64;
        bytes[64..70].copy_from_slice(b"PE\0\0\x64\x86");
        bytes[87] = 0x20;
        bytes[88] = 11;
        bytes[89] = 2;
        fs::write(dir.join("Shop.dll"), bytes).unwrap();
        fs::write(
            dir.join("PluginInfo.json"),
            br#"{"Version":1.20,"MinApiVersion":2.10,"Dependencies":[]}"#,
        )
        .unwrap();
        let revision = inventory(&root).unwrap().revision;
        apply(&root, "2.11", &revision, &Action::Adopt { name: "Shop".into() }).unwrap();
        let mut m = manifest(&root).unwrap();
        m.install = root_id(&dir).unwrap();
        publish(&root, &m).unwrap();
        root
    }

    #[test]
    fn reconnect_requires_a_matching_review_and_changes_only_the_manifest() {
        let root = restored();
        let dll = folder(&root, "Shop", true).join("Shop.dll");
        let before = fs::read(&dll).unwrap();
        let original = fs::read(root.join(MANIFEST)).unwrap();
        assert!(manifest(&root).is_err());
        let review = inspect(&root, vec![]).unwrap().finish(&root, None).unwrap();
        let changed = vec![("id".into(), "Other".into(), "path".into())];
        assert!(inspect(&root, changed).unwrap().finish(&root, Some(&review)).is_err());
        assert_eq!(fs::read(root.join(MANIFEST)).unwrap(), original);
        inspect(&root, vec![]).unwrap().finish(&root, Some(&review)).unwrap();
        #[cfg(windows)]
        verify_owner(&root.join(MANIFEST)).unwrap();
        assert_eq!(manifest(&root).unwrap().install, root_id(&root).unwrap());
        assert_eq!(fs::read(dll).unwrap(), before);
        assert!(inspect(&root, vec![]).is_err());
    }

    #[test]
    fn reconnect_rejects_pending_recovery_and_program_drift() {
        let root = restored();
        let original = fs::read(root.join(MANIFEST)).unwrap();
        fs::write(root.join(JOURNAL), b"interrupted").unwrap();
        assert!(inspect(&root, vec![]).is_err());
        fs::remove_file(root.join(JOURNAL)).unwrap();
        let dll = folder(&root, "Shop", true).join("Shop.dll");
        let mut changed = fs::read(&dll).unwrap();
        changed.push(1);
        fs::write(dll, changed).unwrap();
        assert!(inspect(&root, vec![]).is_err());
        assert_eq!(fs::read(root.join(MANIFEST)).unwrap(), original);
    }
}
