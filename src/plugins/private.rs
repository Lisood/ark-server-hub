//! Create the store with an inheritable, protected DACL before writing data.
//! Refuse pre-existing stores whose access policy cannot be verified.
use super::*;
#[cfg(windows)]
pub(super) use windows::{can_move, create, create_new, verify};

#[cfg(unix)]
pub(super) fn create(path: &Path) -> io::Result<()> {
    if !path.try_exists()? {
        return create_new(path);
    }
    verify(path)
}
#[cfg(unix)]
pub(super) fn create_new(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path)?;
    verify(path)
}
#[cfg(unix)]
pub(super) fn verify(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("The plugin store is not private."));
    }
    Ok(())
}
#[cfg(windows)]
mod windows {
    use super::*;
    use crate::pipe_name::{user_sid, LocalMemory};
    use std::ffi::c_void;
    use std::ptr::null_mut;

    #[repr(C)]
    struct Attributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateDirectoryW(name: *const u16, security: *const Attributes) -> i32;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetFileSecurityW(name: *const u16, info: u32, sd: *mut c_void, size: u32, needed: *mut u32) -> i32;
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl: *const u16,
            revision: u32,
            out: *mut *mut c_void,
            bytes: *mut u32,
        ) -> i32;
        fn GetNamedSecurityInfoW(
            name: *const u16,
            kind: u32,
            info: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            descriptor: *mut *mut c_void,
        ) -> u32;
        fn GetSecurityDescriptorControl(sd: *mut c_void, control: *mut u16, revision: *mut u32) -> i32;
        fn GetSecurityDescriptorDacl(sd: *mut c_void, present: *mut i32, dacl: *mut *mut c_void, defaulted: *mut i32) -> i32;
    }
    // NTFS preserves security descriptors on a same-volume rename. A caller
    // that knows the destination can bypass directory traversal checks.
    // Compare owner and DACL to freshly inherited, private siblings. Anything
    // larger or different uses a new private copy instead of a rename.
    fn security(path: &Path) -> Option<Vec<u8>> {
        let name = paths::wide_path(path).ok()?;
        let mut data = vec![0_u8; 512];
        let mut needed = 0;
        // SAFETY: name is NUL-terminated, the buffer has the supplied size
        // and Windows writes a self-relative descriptor on success.
        if unsafe { GetFileSecurityW(name.as_ptr(), 1 | 4, data.as_mut_ptr().cast(), data.len() as u32, &mut needed) } == 0 {
            return None;
        }
        data.truncate(needed as usize);
        Some(data)
    }

    pub(in crate::plugins) fn can_move(src: &Path, stage: &Path, files: &BTreeMap<String, String>) -> bool {
        let Some(dir) = security(stage) else { return false };
        if security(src).as_ref() != Some(&dir) {
            return false;
        }
        let Some(file) = security(&stage.join("preparing")) else {
            return false;
        };
        files.iter().all(|(name, hash)| {
            let expected = if hash.is_empty() { &dir } else { &file };
            security(&src.join(name)).as_ref() == Some(expected)
        })
    }

    fn policy() -> io::Result<LocalMemory> {
        // Elevated tokens may otherwise default to the Administrators group as owner.
        let sid = user_sid()?;
        let text = paths::wide(&format!("O:{sid}D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)"));
        let mut ptr = null_mut();
        // SAFETY: NUL-terminated SDDL and valid output, released by LocalMemory.
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(text.as_ptr(), 1, &mut ptr, null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(LocalMemory(ptr))
    }
    fn dacl(sd: &LocalMemory) -> io::Result<&[u8]> {
        let (mut present, mut defaulted, mut control, mut revision) = (0, 0, 0, 0);
        let mut acl = null_mut();
        // SAFETY: sd owns a Windows descriptor and all output arguments live through both calls.
        if unsafe {
            GetSecurityDescriptorControl(sd.0, &mut control, &mut revision) == 0
                || GetSecurityDescriptorDacl(sd.0, &mut present, &mut acl, &mut defaulted) == 0
        } || control & 0x1000 == 0
            || present == 0
            || acl.is_null()
        {
            return Err(io::Error::other("Expected a protected plugin store DACL."));
        }
        // SAFETY: Windows returned a valid ACL, whose AclSize field at byte 2 covers the entire ACL.
        // The borrowed slice cannot outlive the owning security descriptor.
        unsafe {
            let size = acl.cast::<u16>().add(1).read_unaligned();
            Ok(std::slice::from_raw_parts(acl.cast::<u8>(), size as usize))
        }
    }
    pub(in crate::plugins) fn verify(path: &Path) -> io::Result<()> {
        let name = paths::wide_path(path)?;
        let mut ptr = null_mut();
        let mut acl = null_mut();
        // SAFETY: Name is NUL-terminated and the returned descriptor owns the ACL.
        let status = unsafe { GetNamedSecurityInfoW(name.as_ptr(), 1, 4, null_mut(), null_mut(), &mut acl, null_mut(), &mut ptr) };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let actual = LocalMemory(ptr);
        if dacl(&actual)? != dacl(&policy()?)? {
            return Err(io::Error::other("Use a private plugin store owned by this Hub account on NTFS."));
        }
        Ok(())
    }
    pub(in crate::plugins) fn create(path: &Path) -> io::Result<()> {
        if path.try_exists()? {
            return verify(path);
        }
        create_new(path)
    }
    pub(in crate::plugins) fn create_new(path: &Path) -> io::Result<()> {
        let sd = policy()?;
        let attributes = Attributes {
            length: size_of::<Attributes>() as u32,
            descriptor: sd.0,
            inherit: 0,
        };
        let name = paths::wide_path(path)?;
        // SAFETY: Security attributes and descriptor remain valid until creation completes.
        if unsafe { CreateDirectoryW(name.as_ptr(), &attributes) } == 0 {
            return Err(io::Error::last_os_error());
        }
        verify(path)
    }
}
