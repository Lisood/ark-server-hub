use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::ptr::null_mut;

pub(crate) const PIPE_PREFIX: &str = r"\\.\pipe\ArkServerHub-";

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> RawHandle;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
    fn GetTokenInformation(token: RawHandle, class: i32, info: *mut c_void, bytes: u32, needed: *mut u32) -> i32;
    fn ConvertSidToStringSidW(sid: *const c_void, out: *mut *mut u16) -> i32;
}

pub(crate) fn owned(handle: RawHandle) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle as isize == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: All callers pass a new handle created by Win32, owned by the caller.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

pub(crate) struct LocalMemory(pub(crate) *mut c_void);

impl Drop for LocalMemory {
    fn drop(&mut self) {
        // SAFETY: SID strings and security descriptors are allocated with LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

pub(crate) fn user_sid() -> io::Result<String> {
    const TOKEN_QUERY: u32 = 8;
    const TOKEN_USER: i32 = 1;
    let mut token = null_mut();
    // SAFETY: The current process is valid and token is writable. The returned handle is owned.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = owned(token)?;
    let mut bytes = 0;
    // SAFETY: A zero-sized buffer asks for the required size.
    unsafe { GetTokenInformation(token.as_raw_handle(), TOKEN_USER, null_mut(), 0, &mut bytes) };
    if bytes == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut info = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    // SAFETY: The buffer is pointer-aligned and at least bytes long. TOKEN_USER starts with a SID pointer.
    let sid = unsafe {
        if GetTokenInformation(token.as_raw_handle(), TOKEN_USER, info.as_mut_ptr().cast(), bytes, &mut bytes) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut text = null_mut();
        if ConvertSidToStringSidW(info[0] as *const c_void, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let _allocation = LocalMemory(text.cast());
        let len = (0..).find(|&at| *text.add(at) == 0).unwrap_or_default();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    };
    Ok(sid)
}

pub(crate) fn pipe_name() -> io::Result<String> {
    Ok(format!("{PIPE_PREFIX}{}", user_sid()?))
}
