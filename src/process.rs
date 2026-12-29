//! Windows process control: find, watch and stop servers, and read their CPU and memory use.
#[cfg(feature = "desktop")]
pub(crate) use crate::mesa::mesa_beside_exe;
use crate::paths::wide;
use std::ffi::{c_void, OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::Arc;

mod common;
pub use common::*;

type Handle = *mut c_void;

#[link(name = "advapi32")]
extern "system" {
    fn RegSetKeyValueW(key: isize, path: *const u16, name: *const u16, kind: u32, data: *const u16, size: u32) -> i32;
    fn RegDeleteKeyValueW(key: isize, path: *const u16, name: *const u16) -> i32;
    fn RegGetValueW(key: isize, path: *const u16, name: *const u16, flags: u32, kind: *mut u32, data: *mut u16, size: *mut u32) -> i32;
    #[cfg(test)]
    fn RegDeleteKeyW(key: isize, path: *const u16) -> i32;
}

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryInformationProcess(process: Handle, class: u32, data: *mut c_void, size: u32, needed: *mut u32) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn SystemParametersInfoW(action: u32, value: u32, out: Handle, update: u32) -> i32;
    fn EnumDisplayMonitors(
        dc: Handle,
        clip: *const Rect,
        each: extern "system" fn(Handle, Handle, *mut Rect, isize) -> i32,
        data: isize,
    ) -> i32;
    fn GetMonitorInfoW(monitor: Handle, info: *mut MonitorInfo) -> i32;
    fn MonitorFromPoint(point: Point, flags: u32) -> Handle;
    fn EnumDisplayDevicesW(device: *const u16, index: u32, info: *mut DisplayDevice, flags: u32) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn IsIconic(window: Handle) -> i32;
    fn IsWindowVisible(window: Handle) -> i32;
    fn ShowWindow(window: Handle, command: i32) -> i32;
    fn SetForegroundWindow(window: Handle) -> i32;
    fn EnumWindows(callback: unsafe extern "system" fn(Handle, isize) -> i32, data: isize) -> i32;
    fn GetClassNameW(window: Handle, text: *mut u16, size: i32) -> i32;
    fn GetWindowTextW(window: Handle, text: *mut u16, size: i32) -> i32;
}

#[link(name = "shcore")]
extern "system" {
    fn GetDpiForMonitor(monitor: Handle, kind: u32, x: *mut u32, y: *mut u32) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn IsUserAnAdmin() -> i32;
    fn ShellExecuteW(window: Handle, verb: *const u16, file: *const u16, args: *const u16, folder: *const u16, show: i32) -> Handle;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    fn GetSystemWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
    fn GetTickCount64() -> u64;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn CloseHandle(handle: Handle) -> i32;
    fn TerminateProcess(handle: Handle, code: u32) -> i32;
    fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
    fn SetPriorityClass(handle: Handle, class: u32) -> i32;
    fn SetProcessAffinityMask(handle: Handle, mask: usize) -> i32;
    fn GetProcessAffinityMask(handle: Handle, process: *mut usize, system: *mut usize) -> i32;
    fn GetLogicalProcessorInformation(buffer: *mut u8, length: *mut u32) -> i32;
    fn GetSystemCpuSetInformation(information: *mut c_void, length: u32, returned: *mut u32, process: Handle, flags: u32) -> i32;
    fn SetProcessDefaultCpuSets(handle: Handle, ids: *const u32, count: u32) -> i32;
    fn SetThreadSelectedCpuSets(handle: Handle, ids: *const u32, count: u32) -> i32;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> Handle;
    fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
    #[cfg(test)]
    fn GetThreadSelectedCpuSets(handle: Handle, ids: *mut u32, count: u32, required: *mut u32) -> i32;
    #[cfg(test)]
    fn GetProcessDefaultCpuSets(handle: Handle, ids: *mut u32, count: u32, required: *mut u32) -> i32;
    fn GetProcessTimes(handle: Handle, created: *mut u64, exited: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    fn K32GetProcessMemoryInfo(handle: Handle, counters: *mut MemoryCounters, size: u32) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn GetCurrentThread() -> Handle;
    fn SetThreadPriority(thread: Handle, priority: i32) -> i32;
    fn GetProcessHeap() -> Handle;
    fn HeapCompact(heap: Handle, flags: u32) -> usize;
    fn SetProcessWorkingSetSize(handle: Handle, min: usize, max: usize) -> i32;
    fn QueryFullProcessImageNameW(handle: Handle, flags: u32, name: *mut u16, size: *mut u32) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
    fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry) -> i32;
    fn GetDiskFreeSpaceExW(path: *const u16, free: *mut u64, total: *mut u64, all_free: *mut u64) -> i32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn LoadLibraryExW(name: *const u16, file: Handle, flags: u32) -> Handle;
    fn GetProcAddress(module: Handle, name: *const u8) -> *const c_void;
    fn CreateMutexW(attributes: *const c_void, owner: i32, name: *const u16) -> Handle;
    fn OpenMutexW(access: u32, inherit: i32, name: *const u16) -> Handle;
}

#[link(name = "dxgi")]
extern "system" {
    fn CreateDXGIFactory1(interface: *const Guid, factory: *mut *mut c_void) -> i32;
}

#[link(name = "rstrtmgr")]
extern "system" {
    fn RmStartSession(session: *mut u32, flags: u32, key: *mut u16) -> u32;
    fn RmRegisterResources(
        session: u32,
        files: u32,
        names: *const *const u16,
        apps: u32,
        unique: *const c_void,
        services: u32,
        service_names: *const *const u16,
    ) -> u32;
    fn RmGetList(session: u32, needed: *mut u32, count: *mut u32, info: *mut RmProcessInfo, reasons: *mut u32) -> u32;
    fn RmEndSession(session: u32) -> u32;
}

#[link(name = "iphlpapi")]
extern "system" {
    fn GetExtendedTcpTable(table: *mut u32, size: *mut u32, sorted: i32, family: u32, class: i32, reserved: u32) -> u32;
}

const QUERY: u32 = 0x1000;
const TERMINATE: u32 = 0x0001;
const SYNCHRONIZE: u32 = 0x0010_0000;
const SET_INFORMATION: u32 = 0x0200;
const SET_LIMITED_INFORMATION: u32 = 0x2000;
const VM_READ: u32 = 0x0010;
const SNAPSHOT_PROCESSES: u32 = 2;
const SNAPSHOT_THREADS: u32 = 4;
const THREAD_SET: u32 = 1056;
const COMMAND_LINE_CLASS: u32 = 60;
const WAIT_TIMEOUT: u32 = 258;
const INVALID: Handle = usize::MAX as Handle;
const PRIORITIES: [u32; 6] = [0x20, 0x8000, 0x80, 0x100, 0x4000, 0x40];
const NO_WINDOW: u32 = 0x0800_0000;
const SHOW_NORMAL: i32 = 1;
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
const TEXT_VALUE: u32 = 1;
const ONLY_TEXT: u32 = 2;
const RUN_NAME: &str = "ArkServerHub";
#[repr(C)]
struct ProcessEntry {
    size: u32,
    usage: u32,
    pid: u32,
    heap: usize,
    module: u32,
    threads: u32,
    parent: u32,
    base_priority: i32,
    flags: u32,
    name: [u16; 260],
}

#[repr(C)]
#[derive(Default)]
struct MemoryCounters {
    size: u32,
    faults: u32,
    peak_working_set: usize,
    working_set: usize,
    quota: [usize; 4],
    page_file: usize,
    peak_page_file: usize,
}

/// Windows' counted text: sizes in bytes, then where the characters are.
#[repr(C)]
struct CountedText {
    length: u16,
    capacity: u16,
    text: *const u16,
}

/// True when the person has turned off animations in Windows.
pub fn animations_off() -> bool {
    const SPI_GETCLIENTAREAANIMATION: u32 = 0x1042;
    let mut on = 1_i32;
    // SAFETY: `on` outlives the call and is the BOOL this setting writes.
    let read = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut on).cast(), 0) };
    read != 0 && on == 0
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct MonitorInfo {
    size: u32,
    monitor: Rect,
    work: Rect,
    flags: u32,
}

/// Asks `MonitorFromPoint` for the main screen when the point is on none.
const MONITOR_DEFAULTTOPRIMARY: u32 = 1;

/// The main screen's scale (1.0 at 100%). A new window starts there, so its place is given in
/// this screen's units.
pub fn main_screen_scale() -> f32 {
    let (mut dpi, mut unused) = (96_u32, 0_u32);
    // SAFETY: takes plain values; the out values outlive the call; 0 asks for the effective DPI.
    let read = unsafe {
        GetDpiForMonitor(
            MonitorFromPoint(Point { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY),
            0,
            &raw mut dpi,
            &raw mut unused,
        )
    };
    if read == 0 && dpi > 0 {
        dpi as f32 / 96.0
    } else {
        1.0
    }
}

/// The main screen's work area (without the taskbar) in its own units, which a new window's size is
/// given in.
pub fn main_work_area() -> Option<[f32; 2]> {
    let mut info = MonitorInfo {
        size: std::mem::size_of::<MonitorInfo>() as u32,
        monitor: Rect::default(),
        work: Rect::default(),
        flags: 0,
    };
    // SAFETY: `info` is sized as Windows expects and outlives the call; the monitor handle needs no closing.
    if unsafe { GetMonitorInfoW(MonitorFromPoint(Point { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY), &raw mut info) } == 0 {
        return None;
    }
    let (work, scale) = (info.work, main_screen_scale());
    Some([(work.right - work.left) as f32 / scale, (work.bottom - work.top) as f32 / scale]).filter(|[w, h]| *w > 0.0 && *h > 0.0)
}

/// Each screen's work area (without the taskbar), in screen pixels.
fn work_areas() -> Vec<[f32; 4]> {
    extern "system" fn each(monitor: Handle, _: Handle, _: *mut Rect, data: isize) -> i32 {
        let mut info = MonitorInfo {
            size: std::mem::size_of::<MonitorInfo>() as u32,
            monitor: Rect::default(),
            work: Rect::default(),
            flags: 0,
        };
        // SAFETY: `info` is sized as Windows expects and outlives the call.
        if unsafe { GetMonitorInfoW(monitor, &raw mut info) } != 0 {
            let work = info.work;
            // SAFETY: `data` is the Vec passed in below, alive for the whole enumeration.
            let areas = unsafe { &mut *(data as *mut Vec<[f32; 4]>) };
            areas.push([work.left as f32, work.top as f32, work.right as f32, work.bottom as f32]);
        }
        1
    }
    let mut areas: Vec<[f32; 4]> = Vec::new();
    // SAFETY: the callback only touches `areas`, which outlives the call.
    unsafe { EnumDisplayMonitors(null_mut(), null(), each, (&raw mut areas) as isize) };
    areas
}

/// A saved window place is only used if it
/// still overlaps a screen's work area, so a window left on an unplugged screen isn't lost. Both
/// are in screen pixels.
pub fn visible_on_a_screen(position: [f32; 2], size: [f32; 2]) -> bool {
    let [left, top] = position;
    let (right, bottom) = (left + size[0], top + size[1]);
    work_areas()
        .iter()
        .any(|[l, t, r, b]| left < *r && right > *l && top < *b && bottom > *t)
}

#[repr(C)]
struct DisplayDevice {
    size: u32,
    name: [u16; 32],
    string: [u16; 128],
    flags: u32,
    id: [u16; 128],
    key: [u16; 128],
}

/// Whether Windows says it is ending this session: shutting down, restarting or signing out. That this clears when
/// the end is called off is assumed, not documented, so `Engine::session_ending` believes it for a while only.
pub fn session_ending() -> bool {
    const SM_SHUTTINGDOWN: i32 = 0x2000;
    // SAFETY: takes a plain value.
    unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
}

/// Why this PC can't offer the window more than OpenGL 1.1, if it can't: a Remote Desktop session,
/// or a main screen driven by Windows' own display driver because there is no graphics card. The
/// window then opens with DirectX, which Windows draws itself there (WARP).
pub fn no_graphics_card() -> Option<String> {
    const SM_REMOTESESSION: i32 = 0x1000;
    const DISPLAY_DEVICE_PRIMARY_DEVICE: u32 = 0x4;
    // SAFETY: takes a plain value.
    if unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0 {
        return Some("this is a Remote Desktop session".into());
    }
    for index in 0..64 {
        let mut device = DisplayDevice {
            size: std::mem::size_of::<DisplayDevice>() as u32,
            name: [0; 32],
            string: [0; 128],
            flags: 0,
            id: [0; 128],
            key: [0; 128],
        };
        // SAFETY: `device` is sized as Windows expects and outlives the call; no device name asks for adapters.
        if unsafe { EnumDisplayDevicesW(null(), index, &raw mut device, 0) } == 0 {
            break;
        }
        if device.flags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0 {
            let end = device.string.iter().position(|&c| c == 0).unwrap_or(device.string.len());
            let name = String::from_utf16_lossy(&device.string[..end]);
            return builtin_display(&name).then(|| format!("the screen uses {name}"));
        }
    }
    None
}

/// Windows' own display drivers, which offer no OpenGL beyond 1.1.
fn builtin_display(name: &str) -> bool {
    ["Basic Display", "Basic Render", "Remote Display", "Hyper-V Video", "Remote Desktop"]
        .iter()
        .any(|n| name.contains(n))
}

#[repr(C)]
#[derive(Default)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    thread: u32,
    owner: u32,
    base_priority: i32,
    delta_priority: i32,
    flags: u32,
}

/// An open handle to a running process, with a private CPU sampling cursor for each copy.
#[derive(Clone)]
pub struct Process {
    handle: Arc<OwnedHandle>,
    pid: u32,
    last_cpu: u64,
    last_sample: std::time::Instant,
}

impl Process {
    fn raw_handle(&self) -> Handle {
        self.handle.as_raw_handle()
    }

    pub(crate) fn same_handle(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.handle, &other.handle)
    }

    /// The whole command line it was started with.
    pub fn command_line(&self) -> Option<String> {
        let mut needed = 0;
        // SAFETY: an empty buffer only asks how big the answer is.
        unsafe { NtQueryInformationProcess(self.raw_handle(), COMMAND_LINE_CLASS, null_mut(), 0, &mut needed) };
        if (needed as usize) < std::mem::size_of::<CountedText>() {
            return None;
        }
        // Whole u64s, as the answer starts with a pointer that must be aligned.
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: the buffer holds at least `needed` bytes and outlives the call.
        let status = unsafe {
            NtQueryInformationProcess(
                self.raw_handle(),
                COMMAND_LINE_CLASS,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if status < 0 {
            return None;
        }
        // SAFETY: on success the buffer starts with a CountedText whose text sits later in the same buffer.
        unsafe {
            let line = &*buffer.as_ptr().cast::<CountedText>();
            (!line.text.is_null()).then(|| String::from_utf16_lossy(std::slice::from_raw_parts(line.text, usize::from(line.length) / 2)))
        }
    }

    pub fn open(pid: u32) -> Option<Self> {
        // SAFETY: OpenProcess takes plain values and returns null on failure.
        let handle = unsafe {
            OpenProcess(
                QUERY | TERMINATE | SYNCHRONIZE | SET_INFORMATION | SET_LIMITED_INFORMATION | VM_READ,
                0,
                pid,
            )
        };
        (!handle.is_null()).then(|| Self::from_spawned(handle, pid))
    }

    /// As `open`, but a process started with administrator rights by an earlier, elevated copy of this
    /// app can still be watched without them. It can't be force stopped then, but a console stop works,
    /// and above all nothing starts a second copy of it.
    pub fn open_or_watch(pid: u32) -> Option<Self> {
        Self::open(pid).or_else(|| Self::watch_only(pid))
    }

    /// A process this can watch but not end, as `open_or_watch` gives for one started with more rights.
    pub(crate) fn watch_only(pid: u32) -> Option<Self> {
        // SAFETY: as in open.
        let handle = unsafe { OpenProcess(QUERY | SYNCHRONIZE, 0, pid) };
        (!handle.is_null()).then(|| Self::from_spawned(handle, pid))
    }

    /// Takes ownership of the handle `CreateProcessW` returned.
    pub(crate) fn from_spawned(handle: Handle, pid: u32) -> Self {
        Self {
            // SAFETY: the caller transfers a valid handle returned by CreateProcessW or OpenProcess.
            handle: Arc::new(unsafe { OwnedHandle::from_raw_handle(handle) }),
            pid,
            last_cpu: 0,
            last_sample: std::time::Instant::now(),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn alive(&self) -> bool {
        // SAFETY: the handle stays open for the life of self.
        unsafe { WaitForSingleObject(self.raw_handle(), 0) == WAIT_TIMEOUT }
    }

    /// Whether the process is gone. A handle opened by `open_or_watch` can't terminate, so Windows refuses.
    pub fn kill(&self) -> bool {
        // Terminating a process that has already exited fails too, which still counts as gone.
        // SAFETY: as in alive().
        let done = unsafe { TerminateProcess(self.raw_handle(), 1) } != 0;
        done || !self.alive()
    }

    /// Whether it is (still) running from `program`. An id looked up a moment ago can name another
    /// process by the time it is opened; the handle kept here can't.
    pub(crate) fn runs(&self, program: &Path) -> bool {
        is_program(program).is_some_and(|same| image_of(self.raw_handle()).is_some_and(|image| same(&image)))
    }

    /// `level` is a position in `PRIORITY_NAMES`.
    /// Whether it worked, with the reason left in the app log under `server`, its name.
    pub fn set_priority(&self, server: &str, level: u8) -> bool {
        let Some(class) = PRIORITIES.get(level as usize) else { return true };
        // SAFETY: as in alive().
        let done = unsafe { SetPriorityClass(self.raw_handle(), *class) } != 0;
        if !done {
            crate::engine::write_app_log(server, "Windows refused its priority.");
        }
        done
    }

    /// Limits it to the chosen CPUs, or lifts any limit if none or all of them are chosen. CPU sets
    /// reach every group of 64, where a mask only reaches one, so a mask is just the fallback.
    /// Says whether it worked, with the reason left in the app log under `server`, its name.
    pub fn set_cpus(&self, server: &str, mask: u64, extra: &[u32]) -> bool {
        let all = cpus();
        // Only the plain numbers in `cpus` have an id of 0.
        if all.iter().all(|cpu| cpu.id != 0) {
            let ids = chosen_ids(all, mask, extra);
            // Settings from a bigger PC can name only CPUs missing here, which isn't a choice of none.
            // The caller says so in the log with the server's name (`warn_missing_cpus`).
            if ids.is_empty() && (mask != 0 || !extra.is_empty()) {
                return false;
            }
            let ids: &[u32] = if ids.len() == all.len() { &[] } else { &ids };
            self.set_cpu_sets(server, ids)
        } else {
            let count = u32::try_from(all.len()).unwrap_or(64);
            // As with CPU sets, a choice of only CPUs missing here leaves the limit alone.
            if names_no_cpu_here(mask, extra, count) {
                return false;
            }
            // SAFETY: as in alive().
            let done = unsafe { SetProcessAffinityMask(self.raw_handle(), normalise_mask(mask, count) as usize) } != 0;
            if !done {
                crate::engine::write_app_log(server, "Windows refused its CPU limit.");
            }
            done
        }
    }

    /// For the whole process and each thread it already has. An empty list
    /// clears any limit.
    fn set_cpu_sets(&self, server: &str, ids: &[u32]) -> bool {
        let list = if ids.is_empty() { null() } else { ids.as_ptr() };
        let count = u32::try_from(ids.len()).unwrap_or(0);
        // SAFETY: the list holds `count` ids and outlives the call, and null with 0 is how to clear it.
        let done = unsafe { SetProcessDefaultCpuSets(self.raw_handle(), list, count) } != 0;
        if !done {
            crate::engine::write_app_log(server, "Windows refused its CPU limit.");
        }
        for id in threads_of(self.pid) {
            // SAFETY: as above, and a thread that has just ended gives a null handle, which is skipped.
            unsafe {
                let thread = OpenThread(THREAD_SET, 0, id);
                if !thread.is_null() {
                    SetThreadSelectedCpuSets(thread, list, count);
                    CloseHandle(thread);
                }
            }
        }
        done
    }

    /// Whether Windows answered, when it created the process, and the kernel and user time used so far.
    fn times(&self) -> (bool, u64, u64, u64) {
        let (mut created, mut exited, mut kernel, mut user) = (0, 0, 0, 0);
        // SAFETY: every pointer refers to a live local of the expected type.
        let ok = unsafe { GetProcessTimes(self.raw_handle(), &mut created, &mut exited, &mut kernel, &mut user) };
        (ok != 0, created, kernel, user)
    }

    /// How long Windows says the process has been running, so a server picked up after the app
    /// starts still counts from its real start.
    pub fn age(&self) -> Option<std::time::Duration> {
        let (ok, created, ..) = self.times();
        if ok {
            // SAFETY: takes nothing and can't fail.
            let up = std::time::Duration::from_millis(unsafe { GetTickCount64() });
            age_since(created, std::time::SystemTime::now(), up)
        } else {
            None
        }
    }

    /// When Windows created the process, in its own 100 ns units. With the id, it names one process
    /// for good, as an id can be given to a new process once the old one ends.
    pub fn created(&self) -> Option<u64> {
        let (ok, created, ..) = self.times();
        (ok && created != 0).then_some(created)
    }

    /// CPU percent across all cores, resident bytes and private commit bytes.
    pub(crate) fn sample_with_commit(&mut self) -> (f32, u64, u64) {
        let (_, _, kernel, user) = self.times();
        let mut memory = MemoryCounters {
            size: std::mem::size_of::<MemoryCounters>() as u32,
            ..Default::default()
        };
        // SAFETY: the pointer refers to a live local of the expected type.
        unsafe {
            K32GetProcessMemoryInfo(self.raw_handle(), &mut memory, memory.size);
        }
        let cpu = kernel + user; // in 100 ns units
        let elapsed = self.last_sample.elapsed().as_secs_f32();
        let cores = cpus().len().max(1) as f32;
        let used = (cpu.saturating_sub(self.last_cpu)) as f32 / 10_000_000.0;
        let first = self.last_cpu == 0;
        self.last_cpu = cpu;
        self.last_sample = std::time::Instant::now();
        let percent = if first || elapsed <= 0.0 {
            0.0
        } else {
            used / elapsed / cores * 100.0
        };
        (percent, memory.working_set as u64, memory.page_file as u64)
    }
}

/// This app's highest memory use so far, in bytes: in RAM, and its own (private) memory.
pub fn own_peak_memory() -> (u64, u64) {
    let mut memory = MemoryCounters {
        size: std::mem::size_of::<MemoryCounters>() as u32,
        ..Default::default()
    };
    // SAFETY: the counters are a live local of the expected size, and the handle needs no closing.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut memory, memory.size) };
    (memory.peak_working_set as u64, memory.peak_page_file as u64)
}

/// Lowers this thread's CPU and disk priority until dropped, so a long zip or copy leaves the game
/// servers and the window first in line for a busy drive.
pub struct Background(bool);

pub fn background() -> Background {
    // THREAD_MODE_BACKGROUND_BEGIN; it fails, and so is left alone, if the thread is already in it.
    // SAFETY: the current thread handle needs no closing and the call takes plain values.
    Background(unsafe { SetThreadPriority(GetCurrentThread(), 0x0001_0000) } != 0)
}

impl Drop for Background {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: the current thread handle needs no closing and the call takes plain values.
            unsafe { SetThreadPriority(GetCurrentThread(), 0x0002_0000) };
        }
    }
}

/// Hands the heap's empty space back to Windows, so freed memory stops counting in Task Manager.
/// `trim` also empties the working set: the graphics driver keeps freed picture memory pooled, which
/// only a trim takes off Task Manager's count. Only after leaving a page, as the next frames fault
/// the pages they use back in, which costs CPU if done on every switch.
pub fn give_back_memory(trim: bool) {
    // SAFETY: plain calls on this process's own heap and process, whose handles need no closing.
    unsafe {
        HeapCompact(GetProcessHeap(), 0);
        if trim {
            SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
    }
}

/// Time from a creation time in 100 ns steps since 1601 (as Windows gives it) to `now`.
/// None when it would be older than the PC, which has been `up` that long: its clock was changed since.
fn age_since(created: u64, now: std::time::SystemTime, up: std::time::Duration) -> Option<std::time::Duration> {
    const TO_1970: u64 = 11_644_473_600 * 10_000_000;
    let now = u64::try_from(now.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos() / 100).ok()? + TO_1970;
    let age = std::time::Duration::from_nanos(now.checked_sub(created)?.saturating_mul(100));
    // A clock corrected by a little now and then is no reason to doubt it.
    (age <= up.saturating_add(std::time::Duration::from_secs(600))).then_some(age)
}

/// The CPUs this app had before it kept itself to a few, or 0 when it hasn't.
static BEFORE_TWO: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The `n` highest CPUs of a mask.
fn last_n(mask: usize, n: u32) -> usize {
    let mut left = mask;
    for _ in 0..mask.count_ones().saturating_sub(n) {
        left &= left - 1;
    }
    left
}

/// The highest CPU of each of the two highest physical cores the mask reaches, so the two don't share a core.
fn two_cores(mine: usize, cores: &[usize]) -> usize {
    let mut picked: Vec<usize> = cores
        .iter()
        .map(|core| core & mine)
        .filter(|cpus| *cpus != 0)
        .map(|cpus| last_n(cpus, 1))
        .collect();
    picked.sort_unstable();
    match picked.as_slice() {
        [.., a, b] => a | b,
        _ => last_n(mine, 2),
    }
}

/// The CPUs of each physical core in this app's processor group.
fn core_masks() -> Vec<usize> {
    // SYSTEM_LOGICAL_PROCESSOR_INFORMATION on 64-bit Windows is four 8-byte words: the mask, the
    // relationship (0 is a physical core) with padding, and a 16-byte union.
    const WORDS: usize = 4;
    let mut length = 0u32;
    // SAFETY: the first call only reports the size; the second writes at most `length` bytes into a
    // buffer of whole, aligned words that is at least that long.
    unsafe {
        GetLogicalProcessorInformation(std::ptr::null_mut(), &mut length);
        let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
        if length == 0 || GetLogicalProcessorInformation(buffer.as_mut_ptr().cast(), &mut length) == 0 {
            return Vec::new();
        }
        let words = (length as usize / 8).min(buffer.len());
        buffer[..words]
            .chunks_exact(WORDS)
            .filter(|entry| entry[1] as u32 == 0)
            .map(|entry| entry[0] as usize)
            .collect()
    }
}

/// How the app keeps Windows' software drawing (WARP) to few CPUs. ARK_HUB_WARP_CPUS picks one, so
/// ARK_HUB_FRAME_BENCH can measure each on a server: `last-two`, `two-cores`, `four` or `while-creating`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WarpCpus {
    LastTwo,
    TwoCores,
    Four,
    /// Two CPUs while the device is made, then all of them again. WARP's pool isn't fixed when the
    /// device is made: on the server it grew from 8 threads to 63 afterwards.
    WhileCreating,
}

impl WarpCpus {
    pub fn chosen() -> Self {
        match std::env::var("ARK_HUB_WARP_CPUS").as_deref().map(str::trim) {
            Ok("last-two") => Self::LastTwo,
            Ok("two-cores") => Self::TwoCores,
            Ok("four") => Self::Four,
            Ok("while-creating") => Self::WhileCreating,
            _ => Self::DEFAULT,
        }
    }

    /// Chosen on a 24-CPU desktop with WARP forced, where it had the least idle cost;
    /// it wasn't measured on the server. There, over Remote Desktop, every setup is too slow to use:
    /// 345-408 ms a frame (two-cores 406, last-two 408, four 375, while-creating 345) against 33 ms
    /// with Mesa llvmpipe. So this only saves idle CPU, and Mesa is the fix for speed. Without
    /// hyper-threading it is the last two CPUs anyway.
    pub const DEFAULT: Self = Self::TwoCores;

    pub fn name(self) -> &'static str {
        match self {
            Self::LastTwo => "the last two CPUs",
            Self::TwoCores => "two CPUs on different cores",
            Self::Four => "four CPUs",
            Self::WhileCreating => "two CPUs while the device is made, then all",
        }
    }

    fn mask(self, mine: usize) -> usize {
        let cores = if self == Self::TwoCores { core_masks() } else { Vec::new() };
        self.choose(mine, server_cpus_in_use(), &cores)
    }

    /// The CPUs of `mine` the window's drawing keeps to. A choice that lands on CPUs a server is
    /// limited to (`taken`) moves to the lowest CPUs no server uses, as many as before. Kept as it is
    /// when it clashes with no server, or when servers use every CPU there is.
    fn choose(self, mine: usize, taken: usize, cores: &[usize]) -> usize {
        let current = match self {
            Self::Four => last_n(mine, 4),
            Self::TwoCores => two_cores(mine, cores),
            Self::LastTwo | Self::WhileCreating => last_n(mine, 2),
        };
        let free = mine & !taken;
        if current & taken == 0 || free == 0 {
            return current;
        }
        let count = current.count_ones();
        let by_core = lowest_per_core(free, cores, count);
        if self == Self::TwoCores && by_core.count_ones() == count {
            by_core
        } else {
            lowest_n(free, count)
        }
    }
}

/// The `n` lowest CPUs of a mask.
fn lowest_n(mask: usize, n: u32) -> usize {
    (0..n)
        .fold((0, mask), |(kept, left), _| {
            (kept | (left & left.wrapping_neg()), left & left.wrapping_sub(1))
        })
        .0
}

/// The lowest CPU of each physical core that has one in `free`, for the `n` lowest such cores.
fn lowest_per_core(free: usize, cores: &[usize], n: u32) -> usize {
    let mut firsts: Vec<usize> = cores.iter().map(|core| lowest_n(core & free, 1)).filter(|cpu| *cpu != 0).collect();
    firsts.sort_unstable();
    firsts.iter().take(n as usize).fold(0, |picked, cpu| picked | cpu)
}

/// The first-group CPUs any server's CPU limit names, read from the saved settings, as the window
/// opens before they are loaded. Read once, so every use in this run agrees.
fn server_cpus_in_use() -> usize {
    static TAKEN: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *TAKEN.get_or_init(|| {
        let file = (!crate::roots::test_run()).then(crate::config::path);
        let text = file.and_then(|file| crate::ini::read_text(&file).ok());
        text.map_or(0, |text| masks_in_settings(&text) as usize)
    })
}

/// The CPUs of the first group that servers' limits name in the settings text, none when
/// CPU settings are turned off.
fn masks_in_settings(text: &str) -> u64 {
    let Ok(settings) = serde_json::from_str::<serde_json::Value>(text) else {
        return 0;
    };
    if settings["use_cpu_settings"].as_bool() == Some(false) {
        return 0;
    }
    settings["servers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|server| server["cpu_mask"].as_u64())
        .fold(0, |all, mask| all | mask)
}

/// DXGI_ADAPTER_DESC1.
#[repr(C)]
struct AdapterDesc {
    description: [u16; 128],
    vendor: u32,
    device: u32,
    subsystem: u32,
    revision: u32,
    memory: [usize; 3],
    luid: [u32; 2],
    flags: u32,
}

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

/// Asks DirectX 12 whether it could draw with an adapter, as wgpu does before it offers one, but
/// with nowhere to put a device, so nothing is made. d3d12.dll is looked up here, not linked, so
/// the app still starts on a Windows without it.
///
/// # Safety
/// `adapter` must be a live IDXGIAdapter.
unsafe fn directx12_works(adapter: *mut c_void) -> bool {
    type CreateDevice = unsafe extern "system" fn(*mut c_void, i32, *const Guid, *mut *mut c_void) -> i32;
    const FROM_SYSTEM32: u32 = 0x800;
    const LEVEL_11_0: i32 = 0xb000;
    // ID3D12Device.
    const DEVICE: Guid = Guid(0x1898_19f1, 0x1db6, 0x4b57, [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7]);
    static CREATE: std::sync::OnceLock<Option<CreateDevice>> = std::sync::OnceLock::new();
    let create = *CREATE.get_or_init(|| {
        // SAFETY: both names are live, null-terminated strings. The module is loaded at most once
        // for the process lifetime so repeated adapter checks do not leak reference counts.
        unsafe {
            let library = LoadLibraryExW(wide("d3d12.dll").as_ptr(), null_mut(), FROM_SYSTEM32);
            if library.is_null() {
                return None;
            }
            let proc = GetProcAddress(library, c"D3D12CreateDevice".as_ptr().cast());
            (!proc.is_null()).then(|| std::mem::transmute::<*const c_void, CreateDevice>(proc))
        }
    });
    // SAFETY: `create` is D3D12CreateDevice from d3d12.dll, and `adapter` is live by this function's contract.
    create.is_some_and(|create| unsafe { create(adapter, LEVEL_11_0, &DEVICE, null_mut()) >= 0 })
}

/// Windows' own adapters draw on the CPU: the Basic Render Driver (WARP) is flagged as software,
/// and the Remote Desktop and Hyper-V display adapters are Microsoft's too.
fn software_adapter(vendor: u32, flags: u32) -> bool {
    const SOFTWARE: u32 = 2;
    const MICROSOFT: u32 = 0x1414;
    flags & SOFTWARE != 0 || vendor == MICROSOFT
}

/// Every graphics adapter DirectX lists, by name, and whether DirectX 12 would draw on the CPU
/// rather than with it: Windows' own adapters, and chips DirectX 12 can't use, such as the Matrox
/// and ASPEED ones on server boards. Nothing is made on any of them, so this starts none of
/// WARP's workers.
fn adapters() -> Vec<(String, bool)> {
    type EnumAdapters1 = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32;
    type GetDesc1 = unsafe extern "system" fn(*mut c_void, *mut AdapterDesc) -> i32;
    type Release = unsafe extern "system" fn(*mut c_void) -> u32;
    /// # Safety
    /// The object must be live, and the index and type must identify one of its COM methods.
    unsafe fn method<F: Copy>(object: *mut c_void, index: usize) -> F {
        // SAFETY: the caller passes a live COM object and the index and type of one of its methods.
        unsafe { std::mem::transmute_copy(&*(*object.cast::<*const *const c_void>()).add(index)) }
    }
    // IDXGIFactory1.
    const FACTORY: Guid = Guid(0x770a_ae78, 0xf26f, 0x4dba, [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87]);
    let mut found = Vec::new();
    // SAFETY: the method numbers are those of IDXGIFactory1 (EnumAdapters1 is 12) and IDXGIAdapter1
    // (GetDesc1 is 10), Release is 2 on both, every out value is a live local, and each object is
    // released once.
    unsafe {
        let mut factory = null_mut();
        if CreateDXGIFactory1(&FACTORY, &mut factory) < 0 || factory.is_null() {
            return found;
        }
        for index in 0..16 {
            let mut adapter = null_mut();
            if method::<EnumAdapters1>(factory, 12)(factory, index, &mut adapter) < 0 || adapter.is_null() {
                break;
            }
            let mut desc: AdapterDesc = std::mem::zeroed();
            if method::<GetDesc1>(adapter, 10)(adapter, &mut desc) >= 0 {
                let end = desc.description.iter().position(|&c| c == 0).unwrap_or(desc.description.len());
                found.push((
                    String::from_utf16_lossy(&desc.description[..end]),
                    software_adapter(desc.vendor, desc.flags) || !directx12_works(adapter),
                ));
            }
            method::<Release>(adapter, 2)(adapter);
        }
        method::<Release>(factory, 2)(factory);
    }
    found
}

/// The graphics card DirectX 12 would draw the window with, by name. None when there is none, so
/// Windows would draw it on the CPU (WARP), or when DirectX can't be asked at all.
pub fn directx_graphics_card() -> Option<String> {
    adapters().into_iter().find(|(_, software)| !software).map(|(name, _)| name)
}

/// How many threads this app has now, to see how big WARP's pool of workers grew.
pub fn thread_count() -> usize {
    threads_of(std::process::id()).len()
}

/// Windows' software drawing (WARP) keeps a worker for every CPU the app may use, and they cost CPU
/// even with nothing to draw: measured idle, 31-100% of a core on 24 CPUs against 6-10% on two. So
/// with no graphics card the app keeps to a few CPUs (`WarpCpus`); what it starts gets them all back.
pub fn keep_to_few_cpus() {
    let setup = WarpCpus::chosen();
    let (mut mine, mut all) = (0usize, 0usize);
    // SAFETY: the pseudo handle needs no closing, and both outputs are live locals.
    unsafe {
        if GetProcessAffinityMask(GetCurrentProcess(), &mut mine, &mut all) == 0 {
            return;
        }
        let kept = setup.mask(mine);
        if kept == mine || kept == 0 {
            return;
        }
        if SetProcessAffinityMask(GetCurrentProcess(), kept) != 0 {
            BEFORE_TWO.store(mine, std::sync::atomic::Ordering::Relaxed);
            crate::engine::write_app_log("app", &format!("The window is drawn without a graphics card, so the app keeps to {} (mask {kept:#x}) with {} threads. Servers and SteamCMD still get every CPU.", setup.name(), thread_count()));
        }
    }
}

/// With `WarpCpus::WhileCreating`, gives the app its CPUs back once the device is made.
pub fn device_made() {
    if WarpCpus::chosen() != WarpCpus::WhileCreating {
        return;
    }
    let before = BEFORE_TWO.swap(0, std::sync::atomic::Ordering::Relaxed);
    if before != 0 {
        let made = thread_count();
        // SAFETY: the pseudo handle needs no closing.
        if unsafe { SetProcessAffinityMask(GetCurrentProcess(), before) } == 0 {
            crate::engine::write_app_log(
                "app",
                &format!(
                    "The app couldn't get every CPU back after the drawing device was made: {}.",
                    std::io::Error::last_os_error()
                ),
            );
            BEFORE_TWO.store(before, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        crate::engine::write_app_log(
            "app",
            &format!(
                "The drawing device is made with {made} threads, so the app has every CPU again ({} threads now).",
                thread_count()
            ),
        );
    }
}

pub fn cpus_kept() -> bool {
    BEFORE_TWO.load(std::sync::atomic::Ordering::Relaxed) != 0
}

/// Gives a process this app started the CPUs the app had before it kept to two, so a limit someone
/// set on the app by hand still passes on as it would have.
pub(crate) fn give_back_cpus(process: Handle) {
    let before = BEFORE_TWO.load(std::sync::atomic::Ordering::Relaxed);
    if before != 0 {
        // SAFETY: the caller's handle is open.
        if unsafe { SetProcessAffinityMask(process, before) } == 0 {
            log::warn!(
                "A program the app started keeps the app's CPU limit: {}.",
                std::io::Error::last_os_error()
            );
        }
    }
}

/// What a copy this one starts is told to go back to: `--affinity` and the CPUs this copy had before
/// it kept to a few, or nothing if it hasn't.
pub fn affinity_args() -> Vec<String> {
    match BEFORE_TWO.load(std::sync::atomic::Ordering::Relaxed) {
        0 => Vec::new(),
        before => vec!["--affinity".to_string(), format!("{before:x}")],
    }
}

/// A copy started by an earlier one would otherwise keep that one's few-CPU limit. With `original`,
/// the CPUs the earlier copy had, it gets those back, so a limit set by hand still passes on. Without,
/// as from an older copy, a limit that looks like the one this app sets is lifted, and a limit set by
/// hand is left alone.
pub fn use_all_cpus(original: Option<usize>) {
    let (mut mine, mut all) = (0usize, 0usize);
    // SAFETY: the pseudo handle needs no closing, and both outputs are live locals.
    unsafe {
        if GetProcessAffinityMask(GetCurrentProcess(), &mut mine, &mut all) == 0 {
            return;
        }
        match original.map(|original| original & all) {
            Some(back) if back != 0 => {
                if back != mine {
                    SetProcessAffinityMask(GetCurrentProcess(), back);
                }
            }
            _ if all.count_ones() > 2 && mine == WarpCpus::chosen().mask(all) => {
                SetProcessAffinityMask(GetCurrentProcess(), all);
            }
            _ => {}
        }
    }
}

/// A command that won't flash a console window.
pub fn hidden(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command.creation_flags(NO_WINDOW);
    command
}

/// Resolve built-in tools independently of PATH, the working directory and environment variables.
fn windows_folder(get: unsafe extern "system" fn(*mut u16, u32) -> u32) -> std::io::Result<PathBuf> {
    let mut buffer = vec![0u16; 32_768];
    // SAFETY: both Win32 directory functions take a writable buffer sized in UTF-16 code units.
    let len = unsafe { get(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if len >= buffer.len() {
        return Err(std::io::Error::other("Windows returned an oversized directory name"));
    }
    let path = PathBuf::from(OsString::from_wide(&buffer[..len]));
    if !path.is_absolute() {
        return Err(std::io::Error::other("Windows returned a relative directory name"));
    }
    Ok(path)
}

pub(crate) fn system_directory() -> std::io::Result<PathBuf> {
    windows_folder(GetSystemDirectoryW)
}

pub(crate) fn explorer() -> std::io::Result<Command> {
    let windows = windows_folder(GetSystemWindowsDirectoryW)?;
    let mut command = Command::new(windows.join("explorer.exe"));
    command.current_dir(windows);
    Ok(command)
}

pub(crate) fn windows_powershell() -> std::io::Result<Command> {
    let system = system_directory()?;
    let home = system.join(r"WindowsPowerShell\v1.0");
    let mut command = hidden(home.join("powershell.exe"));
    command
        .current_dir(system)
        .env("PSModulePath", home.join("Modules"))
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]);
    Ok(command)
}

/// False when another copy of this app is already running, in any Windows session: two supervisors over
/// the same servers would fight. The names live as long as this process. The session's own name is
/// what older versions hold.
pub fn first_instance() -> bool {
    take_all(INSTANCE_LOCKS)
}

/// They differ past the prefix too: in session 0, where services and tasks that run signed out live, both prefixes mean
/// one folder of names, and a copy would find its own first lock already taken.
const INSTANCE_LOCKS: [&str; 2] = ["Local\\ArkServerHub", "Global\\ArkServerHubOnAnySession"];

/// Whether none of these names was taken. They are from now on.
fn take_all(names: [&str; 2]) -> bool {
    const ALREADY_EXISTS: i32 = 183;
    names.into_iter().all(|name| {
        let name = wide(name);
        // SAFETY: the name is a live, null-terminated string, and the handle is kept open on purpose.
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            // Another account's copy refuses this one its lock, which is a copy running all the same.
            !handle.is_null() && std::io::Error::last_os_error().raw_os_error() != Some(ALREADY_EXISTS)
        }
    })
}

/// Whether another program holds the named lock it keeps while open, in this Windows session.
pub fn lock_held(name: &str) -> bool {
    const ACCESS_DENIED: i32 = 5;
    let name = wide(name);
    // SAFETY: the name is a live, null-terminated string, and the handle is closed at once.
    unsafe {
        let handle = OpenMutexW(SYNCHRONIZE, 0, name.as_ptr());
        if handle.is_null() {
            // A program run as administrator keeps its lock from a normal one, but it is still there.
            return std::io::Error::last_os_error().raw_os_error() == Some(ACCESS_DENIED);
        }
        CloseHandle(handle);
        true
    }
}

/// Holds a named lock until dropped, for `lock_held` in another program of this session. None when it couldn't be made.
pub fn hold_lock(name: &str) -> Option<HeldLock> {
    let name = wide(name);
    // SAFETY: the name is a live, null-terminated string, and the handle is closed once, by the guard.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    (!handle.is_null()).then_some(HeldLock(handle))
}

pub struct HeldLock(Handle);

impl Drop for HeldLock {
    fn drop(&mut self) {
        // SAFETY: the handle is open until here.
        unsafe { CloseHandle(self.0) };
    }
}

/// Whether a window is on the desktop rather than hidden. Asks no thread anything.
pub fn window_visible(window: isize) -> bool {
    // SAFETY: Windows checks the handle itself, and it is only passed back.
    unsafe { IsWindowVisible(window as Handle) != 0 }
}

/// True for this app's window. The class keeps a folder of the same name out of it.
fn is_app_window(class: &str, title: &str) -> bool {
    class == "Window Class" && (title == "Ark Server Hub" || title.ends_with(" - Ark Server Hub"))
}

/// Brings the copy that's already open to the front. False when its window can't be found.
pub fn show_open_window() -> bool {
    unsafe extern "system" fn check(window: Handle, found: isize) -> i32 {
        let (mut class, mut title) = ([0u16; 64], [0u16; 512]);
        // SAFETY: both buffers are live and their real lengths are passed, and `found` points at the
        // local below, which outlives EnumWindows.
        unsafe {
            let class_len = GetClassNameW(window, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
            let title_len = GetWindowTextW(window, title.as_mut_ptr(), title.len() as i32).max(0) as usize;
            if !is_app_window(
                &String::from_utf16_lossy(&class[..class_len]),
                &String::from_utf16_lossy(&title[..title_len]),
            ) {
                return 1;
            }
            *(found as *mut Handle) = window;
        }
        0
    }
    let mut found: Handle = null_mut();
    // SAFETY: `found` stays alive for the call, and the window it receives is only passed back to Windows.
    unsafe {
        EnumWindows(check, std::ptr::from_mut(&mut found) as isize);
        !found.is_null() && bring_up(found)
    }
}

/// Brings this app's own window up the way a second start does, for the notification-area icon.
#[cfg(feature = "desktop")]
pub(crate) fn show_window(window: isize) -> bool {
    // SAFETY: the handle is the app's window, or one that has gone since, which Windows checks.
    unsafe { bring_up(window as Handle) }
}

/// Shows a window and brings it to the front. Windows can let a window of a program with more rights be named the
/// foreground one while keeping it hidden, so only one that is on the desktop by then counts.
///
/// # Safety
/// `found` is a window's handle, or one that has gone since, which Windows checks.
unsafe fn bring_up(found: Handle) -> bool {
    const SW_RESTORE: i32 = 9;
    const SW_SHOW: i32 = 5;
    // SAFETY: the handle is only passed to Windows, by this function's contract.
    unsafe {
        if IsIconic(found) != 0 {
            ShowWindow(found, SW_RESTORE);
        }
        // Hidden by Run in the background, or started with --background.
        if IsWindowVisible(found) == 0 {
            ShowWindow(found, SW_SHOW);
        }
        SetForegroundWindow(found) != 0 && IsWindowVisible(found) != 0
    }
}

/// True when this app runs with administrator rights.
pub fn is_elevated() -> bool {
    // SAFETY: takes nothing and returns a value.
    unsafe { IsUserAnAdmin() != 0 }
}

/// Opens this app again with administrator rights. Returns false if the user said no.
/// The new copy is told to wait for this one, which may still hold the single copy lock when the
/// caller closes the window next, and would otherwise find it taken and quit, leaving no copy open.
/// With `activate`, this copy was only a launcher, not the one holding the lock: if another copy is
/// already open the new one shows it rather than closing quietly. `background` carries a
/// `--background` start through, so the elevated copy doesn't open its window either.
pub fn relaunch_elevated(background: bool, activate: bool) -> bool {
    // A UAC start drops this copy's environment, so a test run's marker wouldn't reach the elevated copy.
    if crate::roots::test_run() {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    let after = elevation_args(
        std::process::id(),
        background,
        activate,
        affinity_args(),
        crate::roots::explicit_root(),
    )
    .join(OsStr::new(" "));
    let (verb, file) = (wide("runas"), wide(&exe.to_string_lossy()));
    let args: Vec<_> = after.encode_wide().chain([0]).collect();
    // SAFETY: all three strings are null terminated and outlive the call.
    unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), file.as_ptr(), args.as_ptr(), null(), SHOW_NORMAL) as usize > 32 }
}

/// What the elevated copy is started with.
fn elevation_args(pid: u32, background: bool, activate: bool, affinity: Vec<String>, data_root: Option<&Path>) -> Vec<OsString> {
    let mut args = vec!["--after".into(), pid.to_string().into()];
    args.extend(affinity.into_iter().map(OsString::from));
    if background {
        args.push("--background".into());
    }
    // A start at login must not reveal a copy that is hidden on purpose.
    if activate && !background {
        args.push("--activate".into());
    }
    // ShellExecute with "runas" does not inherit the caller's environment.
    if let Some(root) = data_root {
        args.extend([crate::roots::DATA_ROOT_ARG.into(), quoted_root(root)]);
    }
    args
}

fn quoted_root(root: &Path) -> OsString {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    let mut quoted = vec![QUOTE];
    let mut slashes = 0;
    for unit in root.as_os_str().encode_wide() {
        if unit == QUOTE {
            quoted.extend(std::iter::repeat_n(SLASH, slashes + 1));
        }
        quoted.push(unit);
        slashes = if unit == SLASH { slashes + 1 } else { 0 };
    }
    // Backslashes before the closing quote must be doubled.
    quoted.extend(std::iter::repeat_n(SLASH, slashes));
    quoted.push(QUOTE);
    OsString::from_wide(&quoted)
}

/// Runs a program hidden with administrator rights, after Windows asks the person. Returns false
/// if they said no. Waits on that question, so keep it off any thread that must carry on.
pub fn run_elevated(program: &str, args: &str) -> bool {
    if !Path::new(program).is_absolute() || program.contains('\0') || args.contains('\0') || crate::roots::test_run() {
        return false;
    }
    let Some(directory) = Path::new(program).parent().and_then(Path::to_str) else {
        return false;
    };
    let directory = wide(directory);
    let (verb, file, args) = (wide("runas"), wide(program), wide(args));
    // SAFETY: all four strings are null terminated and outlive the call.
    unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), file.as_ptr(), args.as_ptr(), directory.as_ptr(), 0) as usize > 32 }
}

/// Waits for a process to end, up to a limit. True once it has, or when no process has that id. One that can't be
/// opened for another reason, such as rights, isn't waited for and counts as not ended.
pub fn wait_for(pid: u32, limit: std::time::Duration) -> bool {
    const ENDED: u32 = 0;
    // What OpenProcess says for an id no process has.
    const NO_SUCH_PROCESS: i32 = 87;
    // Waiting needs no more than this, so a process with higher rights than this one can still be waited on.
    // SAFETY: OpenProcess takes plain values and returns null on failure.
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return std::io::Error::last_os_error().raw_os_error() == Some(NO_SUCH_PROCESS);
    }
    let ms = u32::try_from(limit.as_millis()).unwrap_or(u32::MAX);
    // SAFETY: the handle is open until it is closed here, once.
    unsafe {
        let waited = WaitForSingleObject(handle, ms);
        CloseHandle(handle);
        waited == ENDED
    }
}

fn set_user_value(path: &str, name: &str, text: &str) -> bool {
    let (path, name, text) = (wide(path), wide(name), wide(text));
    let Ok(size) = u32::try_from(text.len() * 2) else { return false };
    // SAFETY: the strings are null terminated, and the size is the text's length in bytes.
    unsafe { RegSetKeyValueW(CURRENT_USER, path.as_ptr(), name.as_ptr(), TEXT_VALUE, text.as_ptr(), size) == 0 }
}

fn delete_user_value(path: &str, name: &str) -> bool {
    let (path, name) = (wide(path), wide(name));
    // SAFETY: both strings are null terminated and outlive the call.
    unsafe { RegDeleteKeyValueW(CURRENT_USER, path.as_ptr(), name.as_ptr()) == 0 }
}

fn has_user_value(path: &str, name: &str) -> bool {
    let (path, name) = (wide(path), wide(name));
    // SAFETY: both strings are null terminated, and null outputs only ask whether the value exists.
    unsafe {
        RegGetValueW(
            CURRENT_USER,
            path.as_ptr(),
            name.as_ptr(),
            ONLY_TEXT,
            null_mut(),
            null_mut(),
            null_mut(),
        ) == 0
    }
}

/// A task made from the plain schtasks options runs below normal priority, which the servers
/// would inherit, and is stopped after three days. These settings avoid both.
fn login_task(exe: &str, user: &str) -> String {
    let safe = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let (exe, user) = (safe(exe), safe(user));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers><LogonTrigger><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command></Exec></Actions>
</Task>
"#
    )
}

fn schtasks(args: &[&std::ffi::OsStr]) -> bool {
    let Ok(system) = system_directory() else { return false };
    hidden(system.join("schtasks.exe"))
        .current_dir(system)
        .args(args)
        .output()
        .is_ok_and(|done| done.status.success())
}

/// Whether a scheduled task of this name is in Task Scheduler's root folder.
pub fn task_exists(name: &str) -> bool {
    schtasks(&["/query".as_ref(), "/tn".as_ref(), name.as_ref()])
}

/// Removes a scheduled task; one made with the highest rights needs administrator rights.
pub fn delete_task(name: &str) -> bool {
    schtasks(&["/delete".as_ref(), "/tn".as_ref(), name.as_ref(), "/f".as_ref()])
}

/// Register the XML in memory. The task principal and trigger must both match the
/// current token. No user-writable temporary file is handed to an elevated tool.
const REGISTER_LOGIN_TASK: &str = r"
$ErrorActionPreference = 'Stop'
$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
[xml]$task = $env:ARK_HUB_LOGIN_XML
foreach ($user in $task.GetElementsByTagName('UserId')) { $user.InnerText = $sid }
$scheduler = [Activator]::CreateInstance([type]::GetTypeFromCLSID([guid]'0f87369f-a4e5-4cfc-bd3e-73e6154572dd'))
$scheduler.Connect()
$null = $scheduler.GetFolder('\').RegisterTask($env:ARK_HUB_LOGIN_NAME, $task.OuterXml, 6, $sid, $null, 3, $null)
";

fn login_task_command(exe: &Path) -> Option<Command> {
    let path = exe.to_str()?;
    // Task Scheduler expands environment variables in the command at logon.
    if !exe.is_absolute() || path.contains(['%', '"']) || path.chars().any(char::is_control) {
        return None;
    }
    let mut command = windows_powershell().ok()?;
    command
        .env("ARK_HUB_LOGIN_NAME", RUN_NAME)
        .env("ARK_HUB_LOGIN_XML", login_task(path, ""))
        .arg(REGISTER_LOGIN_TASK);
    Some(command)
}

/// Needs administrator rights, as does removing it again.
fn create_login_task(exe: &Path) -> bool {
    !crate::roots::test_run() && login_task_command(exe).is_some_and(|mut command| command.output().is_ok_and(|done| done.status.success()))
}

/// Sets how Windows starts this app at sign-in: not at all, normally, or as administrator with no
/// prompt. Only one of the two ways stays in place, so the app isn't opened twice.
/// Sign-in starts use the normal OS folders, including when this copy has an explicit data root.
pub fn set_run_at_login(on: bool, as_admin: bool, had_task: bool) -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    if on && as_admin {
        return create_login_task(&exe) && (!runs_at_login() || delete_user_value(RUN_KEY, RUN_NAME));
    }
    // With administrator rights a failed delete means someone already removed the task.
    if had_task && !delete_task(RUN_NAME) && !is_elevated() {
        return false;
    }
    if on {
        set_user_value(RUN_KEY, RUN_NAME, &format!("\"{}\"", exe.display()))
    } else {
        !runs_at_login() || delete_user_value(RUN_KEY, RUN_NAME)
    }
}

pub fn runs_at_login() -> bool {
    has_user_value(RUN_KEY, RUN_NAME)
}

/// Reads Windows' list of CPU sets. Each entry gives its own size, and other kinds of entry are skipped.
fn read_cpus(data: &[u8]) -> Vec<Cpu> {
    let mut found = Vec::new();
    let mut rest = data;
    while rest.len() >= 15 {
        let word = |at: usize| u32::from_le_bytes([rest[at], rest[at + 1], rest[at + 2], rest[at + 3]]);
        let size = word(0) as usize;
        if size < 15 || size > rest.len() {
            break;
        }
        if word(4) == 0 {
            found.push(Cpu {
                id: word(8),
                group: u16::from_le_bytes([rest[12], rest[13]]),
                number: rest[14],
            });
        }
        rest = &rest[size..];
    }
    found.sort_by_key(|cpu| cpu.index());
    found
}

fn system_cpus() -> Vec<Cpu> {
    let mut needed = 0;
    // SAFETY: an empty buffer only asks how big the answer is.
    unsafe { GetSystemCpuSetInformation(null_mut(), 0, &mut needed, null_mut(), 0) };
    // Whole u64s, as the entries must be aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    let mut returned = 0;
    // SAFETY: the buffer holds at least `needed` bytes and outlives the call.
    let done = unsafe { GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), needed, &mut returned, null_mut(), 0) };
    if done == 0 {
        return Vec::new();
    }
    // SAFETY: Windows filled `returned` bytes of the buffer, and any bytes can be read as u8.
    read_cpus(unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), returned as usize) })
}

/// Every logical CPU on this PC, in every group. Plain numbers stand in if Windows gives no list,
/// and then a mask is used in place of CPU sets.
pub fn cpus() -> &'static [Cpu] {
    static CPUS: std::sync::OnceLock<Vec<Cpu>> = std::sync::OnceLock::new();
    CPUS.get_or_init(|| {
        let listed = system_cpus();
        if !listed.is_empty() {
            return listed;
        }
        let count = std::thread::available_parallelism().map_or(1, |n| n.get()).min(64);
        (0..count)
            .map(|number| Cpu {
                id: 0,
                group: 0,
                number: number as u8,
            })
            .collect()
    })
}

/// The threads a process has right now.
fn threads_of(pid: u32) -> Vec<u32> {
    let mut found = Vec::new();
    // SAFETY: the entry says its own size and outlives each call, and the snapshot is closed once.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(SNAPSHOT_THREADS, 0);
        if snapshot == INVALID {
            return found;
        }
        let mut entry = ThreadEntry {
            size: std::mem::size_of::<ThreadEntry>() as u32,
            ..Default::default()
        };
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            if entry.owner == pid {
                found.push(entry.thread);
            }
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    found
}

fn chosen_ids(all: &[Cpu], mask: u64, extra: &[u32]) -> Vec<u32> {
    all.iter()
        .filter(|cpu| cpu_chosen(mask, extra, cpu.index()))
        .map(|cpu| cpu.id)
        .collect()
}

/// True when a choice is made but none of its CPUs are among the `cpus` this PC has in its first
/// group, as when settings were made on a bigger PC. No choice at all isn't that.
fn names_no_cpu_here(mask: u64, extra: &[u32], cpus: u32) -> bool {
    (mask != 0 || !extra.is_empty()) && normalise_mask_exact(mask, cpus) == 0
}

fn normalise_mask_exact(mask: u64, cpus: u32) -> u64 {
    mask & if cpus >= 64 { u64::MAX } else { (1 << cpus) - 1 }
}

/// Keeps only CPUs that exist; a mask matching none means all of them.
fn normalise_mask(mask: u64, cpus: u32) -> u64 {
    match normalise_mask_exact(mask, cpus) {
        0 => normalise_mask_exact(u64::MAX, cpus),
        kept => kept,
    }
}

pub(crate) fn image_path(pid: u32) -> Option<String> {
    // SAFETY: OpenProcess takes plain values, and the handle is closed once.
    unsafe {
        let handle = OpenProcess(QUERY, 0, pid);
        if handle.is_null() {
            return None;
        }
        let path = image_of(handle);
        CloseHandle(handle);
        path
    }
}

/// The program an open process runs from, as its full path.
fn image_of(handle: Handle) -> Option<String> {
    // Windows paths can run to 32767 characters, and a longer one than the buffer would hide the server.
    let mut name = vec![0u16; 32768];
    let mut size = name.len() as u32;
    // SAFETY: the buffer outlives the call and `size` holds its length; a bad handle is refused.
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, name.as_mut_ptr(), &mut size) };
    (ok != 0).then(|| String::from_utf16_lossy(&name[..(size as usize).min(name.len())]))
}

/// Says whether a full image path, as Windows gives it, is `program`, links followed.
fn is_program(program: &Path) -> Option<impl Fn(&str) -> bool> {
    // Resolve relative paths and dot segments before matching Windows' full image path.
    let program = std::path::absolute(program).ok()?;
    let wanted = program.to_string_lossy().replace('/', "\\").to_lowercase();
    let physical = std::fs::canonicalize(&program).ok().map(|p| p.to_string_lossy().to_lowercase());
    Some(move |image: &str| {
        image.to_lowercase() == wanted
            || physical
                .as_ref()
                .is_some_and(|wanted| std::fs::canonicalize(image).is_ok_and(|p| p.to_string_lossy().to_lowercase() == *wanted))
    })
}

/// Every process running from `program`, as its id and the id of what started it.
fn running(program: &Path) -> Vec<(u32, u32)> {
    matching_programs(program, false)
}

fn matching_programs(program: &Path, include_unreadable: bool) -> Vec<(u32, u32)> {
    let Some(same) = is_program(program) else { return Vec::new() };
    let Some(file) = program.file_name().map(|name| name.to_string_lossy().to_lowercase()) else {
        return Vec::new();
    };
    named(&file)
        .into_iter()
        .filter(|(pid, _)| match image_path(*pid) {
            Some(p) => same(&p),
            None => include_unreadable && exists(*pid),
        })
        .collect()
}

/// Whether any program with this file name is running, from any folder.
pub fn name_running(file: &str) -> bool {
    !named(&file.to_lowercase()).is_empty()
}

/// Every process whose file name is `file` (lower case), as its id and the id of what started it.
fn named(file: &str) -> Vec<(u32, u32)> {
    let mut found = Vec::new();
    // SAFETY: the entry's size field is set as the API requires, and the snapshot is closed below.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(SNAPSHOT_PROCESSES, 0);
        if snapshot == INVALID {
            return found;
        }
        let mut entry: ProcessEntry = std::mem::zeroed();
        entry.size = std::mem::size_of::<ProcessEntry>() as u32;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            let end = entry.name.iter().position(|c| *c == 0).unwrap_or(entry.name.len());
            if String::from_utf16_lossy(&entry.name[..end]).to_lowercase() == file {
                found.push((entry.pid, entry.parent));
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    found
}

/// Finds a process already running from `program`, so a restarted app picks its servers back up.
pub fn find_running(program: &Path) -> Option<u32> {
    running(program).first().map(|(pid, _)| *pid)
}

/// For work that must not touch an active install: an unreadable image with the same name
/// may be from this install. This must never be used to adopt or terminate such a process.
pub(crate) fn possibly_running(program: &Path) -> Option<u32> {
    matching_programs(program, true).first().map(|(pid, _)| *pid)
}

/// Every process running from `program`.
pub fn running_ids(program: &Path) -> Vec<u32> {
    running(program).into_iter().map(|(pid, _)| pid).collect()
}

/// True unless Windows has no process with this id. A process this one may not open still exists.
fn exists(pid: u32) -> bool {
    // SAFETY: OpenProcess takes plain values and returns null on failure.
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        const ACCESS_DENIED: i32 = 5;
        return pid != 0 && std::io::Error::last_os_error().raw_os_error() == Some(ACCESS_DENIED);
    }
    // SAFETY: the handle is open until it is closed here, once.
    let alive = unsafe { WaitForSingleObject(handle, 0) == WAIT_TIMEOUT };
    // SAFETY: as above.
    unsafe { CloseHandle(handle) };
    alive
}

/// A process running from `program` whose parent has gone, as one left behind by a crashed or closed
/// app is. One that something still running started belongs to that, and is left alone.
pub fn find_orphaned(program: &Path) -> Option<u32> {
    running(program)
        .into_iter()
        .find(|(_, parent)| !exists(*parent))
        .map(|(pid, _)| pid)
}

/// The copy of `program` that `loader` handed over to, once it's running. `launched` says whether
/// a command line is this launch's, for a copy the loader didn't start itself.
pub fn find_started_by(program: &Path, loader: u32, taken: &[u32], launched: impl Fn(&str) -> bool) -> Option<u32> {
    let ours = |pid: u32| {
        Process::open_or_watch(pid)
            .and_then(|p| p.command_line())
            .is_some_and(|line| launched(&line))
    };
    pick_started(&running(program), loader, taken, ours)
}

/// RM_PROCESS_INFO: the process (its id and start time), then names and status the caller ignores.
#[repr(C)]
struct RmProcessInfo {
    pid: u32,
    started: [u32; 2],
    app_name: [u16; 256],
    service_name: [u16; 64],
    app_type: i32,
    status: u32,
    session: u32,
    restartable: i32,
}

fn reached_listeners<T: Copy>(there: &[(std::net::IpAddr, T)], target: std::net::IpAddr) -> Vec<T> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let pick =
        |matches: &dyn Fn(IpAddr) -> bool| -> Vec<T> { there.iter().filter(|(ip, _)| matches(*ip)).map(|(_, owner)| *owner).collect() };
    match target {
        IpAddr::V4(v4) => {
            let mapped = IpAddr::V6(v4.to_ipv6_mapped());
            let exact = pick(&|ip| ip == target || ip == mapped);
            if !exact.is_empty() {
                return exact;
            }
            // Prefer an IPv4 wildcard (0.0.0.0) over [::] so a coexisting IPV6_V6ONLY listener
            // does not interfere with an IPv4 game listener.
            let v4_wild = pick(&|ip| ip == IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            if !v4_wild.is_empty() {
                return v4_wild;
            }
            // Fall back to [::] only when no IPv4 listener exists on this port (dual-stack socket).
            pick(&|ip| ip == IpAddr::V6(Ipv6Addr::UNSPECIFIED))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return reached_listeners(there, IpAddr::V4(v4));
            }
            let exact = pick(&|ip| ip == target);
            if !exact.is_empty() {
                return exact;
            }
            // 0.0.0.0 never receives native IPv6 connections.
            pick(&|ip| ip == IpAddr::V6(Ipv6Addr::UNSPECIFIED))
        }
    }
}

/// Whether a connection to `addr` reaches the process `pid` itself, as Windows lists what listens there. A
/// listener on that very address comes before one on every address. False when Windows can't tell.
pub fn listens_on(pid: u32, addr: std::net::SocketAddr) -> bool {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    // MIB_TCPROW_OWNER_PID is six numbers (state, address, port, two unused, process id), MIB_TCP6ROW_OWNER_PID
    // fourteen (address of four, scope, port, remote address of four, scope, port, state, process id).
    let port = |number: u32| u16::from_be(number as u16); // The low 16 bits, in network byte order.
    let v4 = listeners(2, 6)
        .into_iter()
        .map(|row| (IpAddr::V4(Ipv4Addr::from(row[1].to_ne_bytes())), port(row[2]), row[5]));
    let v6 = listeners(23, 14).into_iter().map(|row| {
        let mut bytes = [0; 16];
        bytes
            .chunks_exact_mut(4)
            .zip(&row)
            .for_each(|(part, number)| part.copy_from_slice(&number.to_ne_bytes()));
        (IpAddr::V6(Ipv6Addr::from(bytes)), port(row[5]), row[13])
    });
    let there: Vec<(IpAddr, u32)> = v4
        .chain(v6)
        .filter(|(_, port, _)| *port == addr.port())
        .map(|(ip, _, owner)| (ip, owner))
        .collect();
    let reached = reached_listeners(&there, addr.ip());
    !reached.is_empty() && reached.iter().all(|owner| *owner == pid)
}

/// The rows of Windows' table of listening TCP ports with their processes, for an address family. Empty when it can't be had.
fn listeners(family: u32, row: usize) -> Vec<Vec<u32>> {
    const INSUFFICIENT_BUFFER: u32 = 122;
    const TCP_TABLE_OWNER_PID_LISTENER: i32 = 3;
    let mut table: Vec<u32> = vec![0; 1 + 64 * row];
    // The table can grow between two calls, so it never takes many.
    for _ in 0..5 {
        let mut size = (table.len() * 4) as u32;
        // SAFETY: `table` is writable for `size` bytes and outlives the call.
        match unsafe { GetExtendedTcpTable(table.as_mut_ptr(), &mut size, 0, family, TCP_TABLE_OWNER_PID_LISTENER, 0) } {
            0 => {
                let rows = table[0] as usize;
                return table[1..].chunks_exact(row).take(rows).map(<[u32]>::to_vec).collect();
            }
            INSUFFICIENT_BUFFER => table = vec![0; size as usize / 4 + 1 + 16 * row],
            _ => break,
        }
    }
    Vec::new()
}

/// The processes that have `file` open, as Windows' Restart Manager reports them. None when it
/// can't tell. Each call writes a short-lived session to the registry, so it is for the odd look.
pub fn holders(file: &Path) -> Option<Vec<u32>> {
    const MORE_DATA: u32 = 234;
    let wide = crate::paths::wide_path(&std::path::absolute(file).ok()?).ok()?;
    let names = [wide.as_ptr()];
    let (mut session, mut key) = (0, [0u16; 33]);
    // SAFETY: the key buffer has the CCH_RM_SESSION_KEY + 1 characters the call asks for.
    if unsafe { RmStartSession(&mut session, 0, key.as_mut_ptr()) } != 0 {
        return None;
    }
    let mut found = None;
    // SAFETY: `names` holds one null-terminated path that outlives the call.
    if unsafe { RmRegisterResources(session, 1, names.as_ptr(), 0, null(), 0, null()) } == 0 {
        let mut info: Vec<RmProcessInfo> = Vec::new();
        // A process opening the file between the two calls needs one more round, never many.
        for _ in 0..3 {
            let (mut needed, mut count, mut reasons) = (0, info.len() as u32, 0);
            let list = if info.is_empty() { null_mut() } else { info.as_mut_ptr() };
            // SAFETY: `list` is null with a count of 0, or points to `count` entries.
            match unsafe { RmGetList(session, &mut needed, &mut count, list, &mut reasons) } {
                0 => {
                    found = Some(info.iter().take(count as usize).map(|entry| entry.pid).collect());
                    break;
                }
                // SAFETY: every field is a plain number or array, for which all zeroes is valid.
                MORE_DATA => info = (0..needed).map(|_| unsafe { std::mem::zeroed() }).collect(),
                _ => break,
            }
        }
    }
    // SAFETY: the session was started above and is ended once.
    unsafe { RmEndSession(session) };
    found
}

/// Free bytes on the drive holding `path`, walking up to a folder that exists, as Windows takes no file.
pub fn disk_free(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|p| p.is_dir())?;
    let wide = wide(&existing.to_string_lossy());
    let mut free = 0;
    // SAFETY: `wide` is null terminated and `free` is a live local.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, null_mut(), null_mut()) };
    (ok != 0).then_some(free)
}

/// True when `path` starts with a drive letter that Windows has mapped to a network share, which
/// can stall when asked about.
pub fn on_network_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return false;
    }
    drive_type(bytes[0]) == 4 // DRIVE_REMOTE
}

pub(crate) fn drive_type(letter: u8) -> u32 {
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a null terminated drive root and outlives the call.
    unsafe { GetDriveTypeW(root.as_ptr()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn elevation_keeps_background_and_asks_to_activate() {
        let args = elevation_args(42, true, true, vec!["--affinity".into(), "f".into()], None);
        assert_eq!(
            args,
            ["--after", "42", "--affinity", "f", "--background"],
            "a background start never asks to reveal an open copy"
        );
        assert_eq!(elevation_args(5, false, true, Vec::new(), None), ["--after", "5", "--activate"]);
        assert_eq!(elevation_args(7, false, false, Vec::new(), None), ["--after", "7"]);
        let args = elevation_args(8, false, true, Vec::new(), Some(Path::new(r"C:\a test root\")));
        assert_eq!(args.join(OsStr::new(" ")), r#"--after 8 --activate --data-root "C:\a test root\\""#);
    }

    #[test]
    fn a_missing_task_is_not_found_or_deleted() {
        assert!(!task_exists("ArkServerHub-test-no-such-task"));
        assert!(!delete_task("ArkServerHub-test-no-such-task"));
    }

    #[test]
    fn a_trim_takes_memory_off_the_working_set() {
        let working_set = || {
            let mut memory = MemoryCounters {
                size: std::mem::size_of::<MemoryCounters>() as u32,
                ..Default::default()
            };
            // SAFETY: as in own_peak_memory.
            unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut memory, memory.size) };
            memory.working_set
        };
        // Still held and touched, like the driver's pooled picture memory.
        let held = std::hint::black_box(vec![1u8; 64 << 20]);
        let before = working_set();
        give_back_memory(true);
        let after = working_set();
        assert!(after + (32 << 20) < before, "{} MB before, {} MB after", before >> 20, after >> 20);
        drop(held);
    }

    #[test]
    fn a_copy_in_session_0_isnt_taken_for_a_second_one() {
        // There both prefixes mean one folder of names, as here.
        let ours = INSTANCE_LOCKS.map(|name| format!("Local\\test-{}-{}", std::process::id(), name.split_once('\\').unwrap().1));
        let ours = [ours[0].as_str(), ours[1].as_str()];
        assert!(take_all(ours), "the only copy");
        assert!(!take_all(ours), "a second one");
    }

    #[test]
    fn another_programs_lock_is_seen_only_while_it_is_held() {
        first_instance();
        assert!(lock_held("Local\\ArkServerHub"));
        assert!(!lock_held(&format!("Local\\no-such-lock-{}", std::process::id())));
    }

    #[test]
    fn a_window_far_off_every_screen_isnt_put_back_there() {
        assert!(!visible_on_a_screen([-100_000.0, -100_000.0], [1280.0, 800.0]));
        // On a PC with a screen, a window inside its work area is put back.
        if let Some([left, top, ..]) = work_areas().first().copied() {
            assert!(visible_on_a_screen([left + 10.0, top + 10.0], [1280.0, 800.0]));
        }
    }

    #[test]
    fn a_process_can_say_how_it_was_started() {
        let line = Process::open(std::process::id())
            .and_then(|process| process.command_line())
            .unwrap();
        let exe = std::env::current_exe().unwrap();
        assert!(
            line.to_lowercase()
                .contains(&exe.file_stem().unwrap().to_string_lossy().to_lowercase()),
            "{line}"
        );
    }

    #[test]
    fn a_process_age_comes_from_its_creation_time() {
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let created = (11_644_473_600 + 1_000_000 - 7200) * 10_000_000;
        let hours = |hours: u64| std::time::Duration::from_secs(hours * 3600);
        assert_eq!(age_since(created, now, hours(3)), Some(hours(2)));
        assert_eq!(age_since(created * 2, now, hours(3)), None, "a start in the future gives no age");
        assert_eq!(age_since(created, now, hours(1)), None, "older than the PC has been on");
        let own = Process::open(std::process::id()).and_then(|process| process.age()).unwrap();
        assert!(own < std::time::Duration::from_secs(3600), "{own:?}");
    }

    #[test]
    fn system_helpers_and_login_registration_use_trusted_paths_and_data() {
        let system = system_directory().unwrap();
        assert!(system.is_absolute());
        let explorer = explorer().unwrap();
        assert_eq!(
            Path::new(explorer.get_program()),
            windows_folder(GetSystemWindowsDirectoryW).unwrap().join("explorer.exe")
        );
        let command = login_task_command(Path::new(r"C:\Games & Tools\hub.exe")).unwrap();
        assert_eq!(
            Path::new(command.get_program()),
            system.join(r"WindowsPowerShell\v1.0\powershell.exe")
        );
        assert_eq!(command.get_args().last(), Some(std::ffi::OsStr::new(REGISTER_LOGIN_TASK)));
        assert!(REGISTER_LOGIN_TASK.contains("WindowsIdentity]::GetCurrent().User.Value"));
        assert!(REGISTER_LOGIN_TASK.contains(".RegisterTask("));
        assert!(command.get_args().all(|arg| !arg.to_string_lossy().contains("Games")));
        let xml = command
            .get_envs()
            .find(|(key, _)| *key == "ARK_HUB_LOGIN_XML")
            .and_then(|(_, value)| value)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(xml.contains(r"<Command>C:\Games &amp; Tools\hub.exe</Command>"));
        for bad in [
            r"relative\hub.exe",
            r"C:\%TEMP%\hub.exe",
            r#"C:\Games"\hub.exe"#,
            "C:\\Games\n\\hub.exe",
        ] {
            assert!(login_task_command(Path::new(bad)).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn the_login_task_never_times_out_and_escapes_paths() {
        let task = login_task("C:\\Games & Tools\\hub.exe", "PC\\Sam");
        assert!(task.contains("<Command>C:\\Games &amp; Tools\\hub.exe</Command>"));
        assert!(task.contains("<UserId>PC\\Sam</UserId>"));
        assert!(
            task.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"),
            "the default stops it after three days"
        );
        assert!(task.contains("<Priority>4</Priority>"), "the default is below normal");
        assert!(task.contains("<RunLevel>HighestAvailable</RunLevel>"));
    }

    #[test]
    fn only_this_apps_own_window_is_brought_forward() {
        assert!(is_app_window("Window Class", "Ark Server Hub"));
        assert!(is_app_window("Window Class", "Island - Ark Server Hub"));
        assert!(!is_app_window("CabinetWClass", "Ark Server Hub"));
        assert!(!is_app_window("Window Class", "Ark Server Hub notes"));
    }

    #[test]
    fn registry_values_can_be_set_found_and_removed() {
        // A throwaway key of its own, so the real sign-in list is never touched.
        let path = format!(r"Software\ArkServerHubTest{}", std::process::id());
        assert!(!has_user_value(&path, "Value"));
        assert!(set_user_value(&path, "Value", r#""C:\Some Folder\app.exe""#));
        assert!(has_user_value(&path, "Value"));
        assert!(delete_user_value(&path, "Value"));
        assert!(!has_user_value(&path, "Value"));
        // SAFETY: the path is null terminated and outlives the call.
        assert_eq!(unsafe { RegDeleteKeyW(CURRENT_USER, wide(&path).as_ptr()) }, 0);
    }

    #[test]
    fn windows_cpu_list_is_read_and_other_entries_are_skipped() {
        let entry = |kind: u32, id: u32, group: u16, number: u8| {
            let mut bytes = vec![0u8; 32];
            bytes[..4].copy_from_slice(&32u32.to_le_bytes());
            bytes[4..8].copy_from_slice(&kind.to_le_bytes());
            bytes[8..12].copy_from_slice(&id.to_le_bytes());
            bytes[12..14].copy_from_slice(&group.to_le_bytes());
            bytes[14] = number;
            bytes
        };
        let data = [entry(0, 356, 1, 3), entry(9, 1, 0, 0), entry(0, 256, 0, 2)].concat();
        assert_eq!(
            read_cpus(&data),
            [
                Cpu {
                    id: 256,
                    group: 0,
                    number: 2
                },
                Cpu {
                    id: 356,
                    group: 1,
                    number: 3
                }
            ]
        );
        assert_eq!(read_cpus(&data[..40]).len(), 1, "a cut off entry is left out");
        assert!(read_cpus(&[0; 32]).is_empty(), "a size of nothing can't loop forever");
    }

    #[test]
    fn only_windows_own_adapters_count_as_no_graphics_card() {
        // The Basic Render Driver: Microsoft's, and flagged as software.
        assert!(super::software_adapter(0x1414, 2));
        // The Remote Desktop and Hyper-V adapters carry no flag.
        assert!(super::software_adapter(0x1414, 0));
        for vendor in [0x10de, 0x1002, 0x8086, 0x15ad] {
            assert!(!super::software_adapter(vendor, 0));
        }
        // Windows always lists the Basic Render Driver, so DirectX is being read correctly here.
        let found = super::adapters();
        assert!(
            found.iter().any(|(name, software)| *software && name.contains("Basic Render")),
            "{found:?}"
        );
        assert_eq!(
            super::directx_graphics_card().is_some(),
            found.iter().any(|(_, software)| !software)
        );
    }

    #[test]
    fn windows_own_display_drivers_mean_no_graphics_card() {
        assert!(super::builtin_display("Microsoft Basic Display Adapter"));
        assert!(super::builtin_display("Microsoft Remote Display Adapter"));
        assert!(super::builtin_display("Microsoft Hyper-V Video"));
        assert!(!super::builtin_display("NVIDIA GeForce RTX 4070"));
        assert!(!super::builtin_display("Intel(R) UHD Graphics 770"));
    }

    #[test]
    fn with_no_graphics_card_the_app_keeps_to_its_two_highest_cpus() {
        assert_eq!(last_n(0xff_ffff, 2), 0xc0_0000);
        assert_eq!(last_n(0b1011, 2), 0b1010, "gaps in a mask are skipped");
        assert_eq!(last_n(0xff, 4), 0xf0);
        assert_eq!(last_n(0b1, 4), 0b1);
        // Cores of two CPUs each: 0-1, 2-3, 4-5. The pick is one CPU from each of the last two cores.
        assert_eq!(two_cores(0b11_1111, &[0b11, 0b1100, 0b11_0000]), 0b10_1000);
        assert_eq!(two_cores(0b1111, &[0b1111]), 0b1100, "one core falls back to the last two CPUs");
        assert!(core_masks().iter().all(|core| *core != 0));
    }

    #[test]
    fn cpus_can_be_chosen_in_every_group() {
        let all = [
            Cpu {
                id: 256,
                group: 0,
                number: 0,
            },
            Cpu {
                id: 257,
                group: 0,
                number: 63,
            },
            Cpu {
                id: 300,
                group: 1,
                number: 0,
            },
            Cpu {
                id: 301,
                group: 2,
                number: 5,
            },
        ];
        assert_eq!(all[3].index(), 133);
        assert_eq!(chosen_ids(&all, 1 << 63, &[133]), [257, 301]);
        assert!(chosen_ids(&all, 0, &[]).is_empty());
        assert!(chosen_ids(&all, 0, &[999]).is_empty(), "a CPU this PC doesn't have is ignored");
    }

    #[test]
    fn this_pc_lists_its_cpus_and_a_process_can_be_limited_to_one() {
        assert_eq!(cpus().len(), std::thread::available_parallelism().unwrap().get());
        let mut child = Command::new("cmd")
            .args(["/c", "ping -n 6 127.0.0.1 >nul"])
            .creation_flags(NO_WINDOW)
            .spawn()
            .unwrap();
        let process = Process::open(child.id()).unwrap();
        let read = || {
            let (mut ids, mut count) = ([0u32; 8], 0);
            // SAFETY: the list has room for the 8 ids it says, and both outlive the call.
            let done = unsafe { GetProcessDefaultCpuSets(process.raw_handle(), ids.as_mut_ptr(), 8, &mut count) };
            assert_ne!(done, 0);
            ids[..count as usize].to_vec()
        };
        let read_thread = || {
            let (mut ids, mut count) = ([0u32; 8], 0);
            let id = threads_of(process.pid)[0];
            // SAFETY: as above, and the thread handle is closed once.
            unsafe {
                let thread = OpenThread(0x0800, 0, id);
                assert!(!thread.is_null());
                assert_ne!(GetThreadSelectedCpuSets(thread, ids.as_mut_ptr(), 8, &mut count), 0);
                CloseHandle(thread);
            }
            ids[..count as usize].to_vec()
        };
        let first = cpus()[0].id;
        assert_ne!(first, 0, "real CPU set ids are told from the stand-ins by not being 0");
        process.set_cpus("test", 1, &[]);
        assert_eq!(read(), [first]);
        assert_eq!(read_thread(), [first], "threads already running are limited too");
        let every: Vec<u32> = cpus().iter().map(|cpu| cpu.index()).filter(|index| *index >= 64).collect();
        process.set_cpus("test", u64::MAX, &every);
        assert!(read().is_empty(), "choosing every CPU is no limit at all");
        assert!(read_thread().is_empty());
        process.set_cpus("test", 1, &[]);
        assert!(!process.set_cpus("test", 0, &[9999]));
        assert_eq!(read(), [first], "CPUs this PC doesn't have leave the limit alone");
        process.set_cpus("test", 0, &[]);
        assert!(read().is_empty());
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn missing_cpus_are_named_and_what_remains_is_said() {
        let have: Vec<u32> = (0..32).collect();
        assert_eq!(
            missing_cpus(&have, 0b101 | 1 << 33 | 1 << 35, &[70, 70, 3]),
            [33, 35, 70],
            "a number under 64 in the list isn't a choice"
        );
        assert_eq!(
            missing_note(&have, 0xF << 32, &[], false).unwrap(),
            "CPUs 32-35 aren't on this PC (it has 0-31); no CPU limit set"
        );
        assert_eq!(
            missing_note(&have, 0xF << 32, &[], true).unwrap(),
            "CPUs 32-35 aren't on this PC (it has 0-31); the current CPU limit was left unchanged"
        );
        assert_eq!(
            missing_note(&have, 0b11 | 1 << 40, &[], true).unwrap(),
            "CPU 40 isn't on this PC (it has 0-31); using 0-1"
        );
        assert_eq!(missing_note(&have, 0b1010_0001, &[], false), None);
        assert_eq!(missing_note(&have, 0, &[], false), None, "no choice is every CPU");
        assert_eq!(ranges(&[0, 1, 2, 5, 7, 8]), "0-2, 5, 7-8");
    }

    #[test]
    fn the_window_keeps_off_the_cpus_servers_use() {
        let mine = (1usize << 36) - 1;
        // 18 cores of two CPUs each.
        let cores: Vec<usize> = (0..18).map(|i| 3 << (2 * i)).collect();
        let servers = 0xFusize << 32;
        assert_eq!(WarpCpus::TwoCores.choose(mine, 0, &cores), 1 << 33 | 1 << 35);
        assert_eq!(
            WarpCpus::TwoCores.choose(mine, servers, &cores),
            1 | 1 << 2,
            "the lowest CPU of the two lowest free cores"
        );
        assert_eq!(WarpCpus::LastTwo.choose(mine, servers, &[]), 0b11);
        assert_eq!(WarpCpus::Four.choose(mine, servers, &[]), 0b1111, "as many as before");
        assert_eq!(
            WarpCpus::LastTwo.choose(mine, 0xF << 8, &[]),
            last_n(mine, 2),
            "no clash keeps the choice"
        );
        assert_eq!(
            WarpCpus::LastTwo.choose(mine, mine, &[]),
            last_n(mine, 2),
            "every CPU taken keeps the choice"
        );
        assert_eq!(WarpCpus::LastTwo.choose(mine, mine & !(1 << 5), &[]), 1 << 5, "only one is left");
    }

    #[test]
    fn servers_cpu_limits_are_read_from_the_settings() {
        let text = r#"{"use_cpu_settings":true,"servers":[{"cpu_mask":240},{"cpu_mask":0},{"cpu_mask":3,"cpu_extra":[70]}]}"#;
        assert_eq!(masks_in_settings(text), 243);
        assert_eq!(
            masks_in_settings(&text.replace("true", "false")),
            0,
            "turned off in the app's settings"
        );
        assert_eq!(masks_in_settings("not json"), 0);
        assert_eq!(masks_in_settings(r#"{"servers":[]}"#), 0);
    }

    #[test]
    fn the_affinity_a_copy_is_told_to_go_back_to_is_read_as_hex() {
        assert_eq!(parse_affinity("ff"), Some(0xff));
        assert_eq!(parse_affinity(" 3000000000 "), Some(0x30_0000_0000));
        assert_eq!(parse_affinity("0"), None);
        assert_eq!(parse_affinity(""), None);
        assert_eq!(parse_affinity("zz"), None);
        assert_eq!(parse_affinity("-1"), None);
    }

    #[test]
    fn a_choice_of_only_missing_cpus_leaves_the_limit_alone_on_the_plain_mask_path() {
        assert!(names_no_cpu_here(0b1_0000, &[], 4));
        assert!(names_no_cpu_here(0, &[70], 4), "a CPU past the first group isn't here either");
        assert!(!names_no_cpu_here(0b0101, &[], 4));
        assert!(!names_no_cpu_here(0b1_0001, &[], 4), "one that exists is enough");
        assert!(!names_no_cpu_here(0, &[], 4), "no choice is no limit, which is applied");
    }

    #[test]
    fn cpu_mask_rules() {
        assert_eq!(normalise_mask(0b1_0000, 4), 0b1111);
        assert_eq!(normalise_mask(0b0101, 4), 0b0101);
        assert_eq!(normalise_mask(1, 64), 1);
    }

    #[test]
    fn core_grid_shows_every_core_when_none_are_saved() {
        let indexes = [0, 1, 2, 3];
        assert_eq!(ticked_cpus(0, &[], &indexes), vec![true; 4]);
        assert_eq!(ticked_cpus(0b0101, &[], &indexes), vec![true, false, true, false]);
        // Saved from a bigger PC, naming only cores this one lacks.
        assert_eq!(ticked_cpus(0b1_0000, &[70], &indexes), vec![true; 4]);
        assert_eq!(ticked_cpus(0, &[65], &[0, 64, 65]), vec![false, false, true]);
    }

    #[test]
    fn core_choice_builds_the_mask_and_keeps_one_ticked() {
        let indexes = [0, 1, 2, 3];
        assert_eq!(cpu_choice(&indexes, &[true, false, true, false]), Some((0b0101, Vec::new())));
        assert_eq!(cpu_choice(&indexes, &[false, false, false, true]), Some((0b1000, Vec::new())));
        assert_eq!(cpu_choice(&indexes, &[true; 4]), Some((0, Vec::new())), "all cores means no limit");
        assert_eq!(cpu_choice(&indexes, &[false; 4]), None, "at least one core stays ticked");
        assert_eq!(cpu_choice(&[], &[]), None);
        assert_eq!(cpu_choice(&[0, 63, 64, 65], &[false, true, false, true]), Some((1 << 63, vec![65])));
        assert_eq!(cpu_choice(&[0, 64], &[false, true]), Some((0, vec![64])));
    }

    #[test]
    fn core_grid_round_trips_on_a_pc_with_more_than_64_cores() {
        let indexes: Vec<u32> = (0..64).chain(64..72).collect();
        let mut ticks = vec![false; indexes.len()];
        ticks[3] = true;
        ticks[66] = true;
        let (mask, extra) = cpu_choice(&indexes, &ticks).unwrap();
        assert_eq!((mask, extra.as_slice()), (1 << 3, &[66][..]));
        assert_eq!(ticked_cpus(mask, &extra, &indexes), ticks);
        let inverted: Vec<bool> = ticks.iter().map(|t| !t).collect();
        let (mask, extra) = cpu_choice(&indexes, &inverted).unwrap();
        assert_eq!(ticked_cpus(mask, &extra, &indexes), inverted);
        assert_eq!(extra.len(), 7);
    }

    #[test]
    fn finds_and_measures_this_test_process() {
        let exe = std::env::current_exe().unwrap();
        let pid = find_running(&exe).unwrap();
        let mut process = Process::open(pid).unwrap();
        assert!(process.alive());
        let (_, resident, private) = process.sample_with_commit();
        assert!(resident > 0 && private > 0);
    }

    #[test]
    fn process_lookup_normalises_paths_without_matching_another_folder() {
        // Every process running this program, as another copy of the test program may be running beside this one
        // (find_running names just the first), and this one must be among them for each way of writing the path.
        let (exe, me) = (std::env::current_exe().unwrap(), std::process::id());
        let dotted = exe.parent().unwrap().join(".").join(exe.file_name().unwrap());
        assert!(running_ids(&dotted).contains(&me), "a path with a dot in it");
        if let Ok(relative) = exe.strip_prefix(std::env::current_dir().unwrap()) {
            assert!(running_ids(relative).contains(&me), "a relative path");
        }
        let mixed = exe.to_string_lossy().to_uppercase().replace('\\', "/");
        assert!(running_ids(Path::new(&mixed)).contains(&me), "capitals and slashes");
        assert!(find_running(&exe).is_some());
        let other = exe.parent().unwrap().join("another-server").join(exe.file_name().unwrap());
        assert!(running_ids(&other).is_empty() && find_running(&other).is_none(), "another folder");
    }

    #[test]
    fn a_loaders_own_game_is_chosen_over_another_servers() {
        let running = [(10, 1), (20, 7)];
        let any = |_: u32| true;
        assert_eq!(pick_started(&running, 7, &[10, 7], any), Some(20), "its own child");
        assert_eq!(
            pick_started(&running, 9, &[10, 9], any),
            Some(20),
            "started some other way, so the one nobody watches"
        );
        assert_eq!(pick_started(&running, 9, &[10, 20], any), None, "both belong to other servers");
        assert_eq!(pick_started(&[], 7, &[], any), None, "not started yet");
    }

    #[test]
    fn a_game_is_never_claimed_twice_or_by_guess() {
        // A and B start from one install. A's loader is 7, B's is 8; B's game 20 is not claimed yet.
        let running = [(20, 8)];
        assert_eq!(
            pick_started(&running, 7, &[7, 8], |_| true),
            None,
            "another server's loader started it"
        );
        // A claimed it anyway: B's own child is still not handed to B as well.
        assert_eq!(
            pick_started(&running, 8, &[7, 8, 20], |_| true),
            None,
            "already followed by another server"
        );
        // Started some other way: only a copy whose command line is this launch's, and only one.
        let strays = [(20, 1), (30, 2)];
        assert_eq!(pick_started(&strays, 7, &[7], |_| false), None, "nothing shows it is this launch");
        assert_eq!(pick_started(&strays, 7, &[7], |pid| pid == 30), Some(30));
        assert_eq!(
            pick_started(&strays, 7, &[7], |_| true),
            None,
            "two could be it, so neither is taken"
        );
    }

    #[test]
    fn folder_size_counts_files_and_ignores_junction_loops() {
        let root = crate::paths::scratch("folder-size");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.bin"), [0u8; 10]).unwrap();
        std::fs::write(root.join("sub").join("b.bin"), [0u8; 5]).unwrap();
        assert_eq!(folder_size(&root), 15);
        let made = Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(root.join("sub").join("loop"))
            .arg(&root)
            .creation_flags(NO_WINDOW)
            .output();
        if made.is_ok_and(|done| done.status.success()) {
            assert_eq!(folder_size(&root), 15, "a junction back up the tree is not followed");
            // Removing the junction itself leaves the target alone.
            let _ = std::fs::remove_dir(root.join("sub").join("loop"));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_parent_that_is_running_exists_and_one_that_has_ended_does_not() {
        assert!(exists(std::process::id()));
        assert!(!exists(0));
        let mut child = Command::new("cmd").args(["/c", "exit"]).creation_flags(NO_WINDOW).spawn().unwrap();
        let pid = child.id();
        let _ = child.wait();
        assert!(!exists(pid));
        // The test's own copy of the program has this process as its parent, so it isn't left over.
        assert_ne!(find_orphaned(&std::env::current_exe().unwrap()), Some(std::process::id()));
    }

    #[test]
    fn waiting_for_a_process_returns_once_it_has_ended() {
        let mut child = Command::new("cmd").args(["/c", "exit"]).creation_flags(NO_WINDOW).spawn().unwrap();
        let started = std::time::Instant::now();
        wait_for(child.id(), std::time::Duration::from_secs(20));
        assert!(started.elapsed() < std::time::Duration::from_secs(15));
        let _ = child.wait();
    }

    #[test]
    fn reads_disk_space_and_formats_sizes() {
        assert!(disk_free(&std::env::temp_dir().join("not-created-yet")).unwrap() > 0);
        // A file, such as steamcmd.exe, is measured by its folder: Windows only takes a directory.
        assert!(disk_free(&std::env::current_exe().unwrap()).unwrap() > 0);
        assert!(!on_network_drive("relative\\path"));
        assert!(!on_network_drive("\\\\server\\share"));
        assert!(!on_network_drive(&std::env::temp_dir().to_string_lossy()));
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
    }

    #[test]
    fn an_open_process_knows_the_program_it_runs_from() {
        let own = Process::open(std::process::id()).unwrap();
        assert!(own.runs(&std::env::current_exe().unwrap()));
        assert!(
            !own.runs(Path::new("C:\\Windows\\System32\\cmd.exe")),
            "an id that came to name another program is not followed"
        );
    }

    #[test]
    fn wildcard_listeners_match_address_families_without_cross_family_interference() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        let v4_any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let v6_any = IpAddr::V6(Ipv6Addr::UNSPECIFIED);
        let v4_lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let v6_lo = IpAddr::V6(Ipv6Addr::LOCALHOST);

        // Coexisting 0.0.0.0 (game) and IPV6_V6ONLY [::] (unrelated): IPv4 check sees only 0.0.0.0,
        // and IPv6 check sees only [::].
        let both = [(v4_any, 100u32), (v6_any, 200u32)];
        assert_eq!(reached_listeners(&both, v4_lo), [100]);
        assert_eq!(reached_listeners(&both, v6_lo), [200]);

        // Sole [::] dual-stack listener matches both IPv4 and IPv6.
        let dual = [(v6_any, 100u32)];
        assert_eq!(reached_listeners(&dual, v4_lo), [100]);
        assert_eq!(reached_listeners(&dual, v6_lo), [100]);

        // Sole 0.0.0.0 listener never matches IPv6.
        let v4_only = [(v4_any, 100u32)];
        assert_eq!(reached_listeners(&v4_only, v4_lo), [100]);
        assert!(reached_listeners(&v4_only, v6_lo).is_empty());

        // Exact address beats wildcards.
        let exact = [(v4_lo, 100u32), (v4_any, 200u32), (v6_any, 300u32)];
        assert_eq!(reached_listeners(&exact, v4_lo), [100]);
    }
}
