//! Keep plugin recovery data private from the first write, even in a shared backup folder.

use crate::pipe_name::{owned, user_sid, LocalMemory};
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::path::Path;
use std::ptr::null_mut;

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit: i32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *const c_void,
        mode: u32,
        flags: u32,
        template: RawHandle,
    ) -> RawHandle;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl: *const u16, revision: u32, out: *mut *mut c_void, bytes: *mut u32)
        -> i32;
    fn GetSecurityInfo(
        handle: RawHandle,
        kind: i32,
        info: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        descriptor: *mut *mut c_void,
    ) -> u32;
    fn GetSecurityDescriptorControl(descriptor: *mut c_void, control: *mut u16, revision: *mut u32) -> i32;
}

pub(super) fn create(path: &Path) -> io::Result<File> {
    create_with(path, false)
}

#[cfg(feature = "desktop")]
pub(crate) fn temporary(path: &Path) -> io::Result<File> {
    create_with(path, true)
}

fn create_with(path: &Path, temporary: bool) -> io::Result<File> {
    const GENERIC_READ_WRITE: u32 = 0xc000_0000;
    const DELETE: u32 = 0x0001_0000;
    const DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const CREATE_NEW: u32 = 1;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    let name = crate::paths::wide_path(&crate::paths::resolved_name(path)?)?;
    // Protected DACL grants full access to the Hub account and Local System only.
    let sid = user_sid()?;
    let sddl = crate::paths::wide(&format!("O:{sid}D:P(A;;FA;;;{sid})(A;;FA;;;SY)"));
    let mut descriptor = null_mut();
    // SAFETY: NUL-terminated SDDL and writable output. LocalMemory owns the returned allocation.
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut descriptor, null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let descriptor = LocalMemory(descriptor);
    let security = SecurityAttributes {
        length: size_of::<SecurityAttributes>() as u32,
        descriptor: descriptor.0,
        inherit: 0,
    };
    // SAFETY: Name and SECURITY_ATTRIBUTES (including the descriptor) live through the call.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ_WRITE | if temporary { DELETE } else { 0 },
            0,
            std::ptr::from_ref(&security).cast(),
            CREATE_NEW,
            if temporary { DELETE_ON_CLOSE } else { FILE_ATTRIBUTE_NORMAL },
            null_mut(),
        )
    };
    let file = File::from(owned(handle)?);
    if let Err(error) = verify(&file) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(file)
}

/// Some filesystems accept the descriptor on creation without storing permissions.
pub(crate) fn verify(file: &File) -> io::Result<()> {
    const SE_FILE_OBJECT: i32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 4;
    const SE_DACL_PROTECTED: u16 = 0x1000;
    let mut descriptor = null_mut();
    let mut dacl = null_mut();
    // SAFETY: The file remains open, both requested outputs are writable and the rest are optional.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let descriptor = LocalMemory(descriptor);
    let (mut control, mut revision) = (0, 0);
    // SAFETY: GetSecurityInfo returned the owned descriptor above and both outputs are writable.
    if unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if dacl.is_null() || control & SE_DACL_PROTECTED == 0 {
        return Err(io::Error::other(
            "Choose a backup drive that supports private Windows file permissions, such as NTFS",
        ));
    }
    Ok(())
}
