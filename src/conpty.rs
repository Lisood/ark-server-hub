//! Runs a program in a hidden pseudo console. SteamCMD holds its output back when it's piped,
//! so this is the only way to see its progress as it happens.
use crate::paths::wide;
use std::ffi::c_void;
use std::io;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

type Handle = *mut c_void;

const PSEUDOCONSOLE_ATTRIBUTE: usize = 0x0002_0016;
const EXTENDED_STARTUP: u32 = 0x0008_0000;
const STILL_RUNNING: u32 = 258;
const USE_STD_HANDLES: u32 = 0x100;
const USE_SHOW_WINDOW: u32 = 1;
// Wide, so Steam's progress lines never wrap.
const COLUMNS: i16 = 240;
const ROWS: i16 = 50;
const POLL: Duration = Duration::from_millis(200);

#[repr(C)]
struct Size {
    x: i16,
    y: i16,
}

#[repr(C)]
struct StartupInfo {
    size: u32,
    reserved: *mut u16,
    desktop: *mut u16,
    title: *mut u16,
    position: [u32; 7],
    flags: u32,
    show: u16,
    reserved_size: u16,
    reserved_data: *mut u8,
    handles: [Handle; 3],
}

#[repr(C)]
struct StartupInfoEx {
    info: StartupInfo,
    attributes: *mut c_void,
}

#[repr(C)]
struct ProcessInformation {
    process: Handle,
    thread: Handle,
    process_id: u32,
    thread_id: u32,
}

/// Starts a program with this exact command line and window style, and returns the handle Windows
/// gave for it, so a program that starts can always be watched or stopped.
pub(crate) fn spawn(command: &str, folder: &Path, show: u16) -> io::Result<crate::process::Process> {
    let mut command = wide(command);
    let directory = wide(&folder.to_string_lossy());
    // SAFETY: every pointer refers to a live local, and the thread handle is closed here.
    unsafe {
        let mut startup: StartupInfo = std::mem::zeroed();
        startup.size = std::mem::size_of::<StartupInfo>() as u32;
        startup.flags = USE_SHOW_WINDOW;
        startup.show = show;
        let mut information = ProcessInformation {
            process: null_mut(),
            thread: null_mut(),
            process_id: 0,
            thread_id: 0,
        };
        if CreateProcessW(
            null(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            start_flags(),
            null(),
            directory.as_ptr(),
            &startup,
            &mut information,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        if let Err(error) = let_run(&information) {
            CloseHandle(information.thread);
            CloseHandle(information.process);
            return Err(error);
        }
        CloseHandle(information.thread);
        Ok(crate::process::Process::from_spawned(information.process, information.process_id))
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn CreatePipe(read: *mut Handle, write: *mut Handle, attributes: *const c_void, size: u32) -> i32;
    fn GetModuleHandleW(name: *const u16) -> Handle;
    fn GetProcAddress(module: Handle, name: *const u8) -> *const c_void;
    fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
    fn InitializeProcThreadAttributeList(list: *mut c_void, count: u32, flags: u32, size: *mut usize) -> i32;
    fn UpdateProcThreadAttribute(
        list: *mut c_void,
        flags: u32,
        attribute: usize,
        value: *const c_void,
        size: usize,
        previous: *mut c_void,
        returned: *mut usize,
    ) -> i32;
    fn DeleteProcThreadAttributeList(list: *mut c_void);
    fn CreateProcessW(
        application: *const u16,
        command: *mut u16,
        process_attributes: *const c_void,
        thread_attributes: *const c_void,
        inherit: i32,
        flags: u32,
        environment: *const c_void,
        directory: *const u16,
        startup: *const StartupInfo,
        information: *mut ProcessInformation,
    ) -> i32;
    fn ReadFile(file: Handle, buffer: *mut u8, size: u32, read: *mut u32, overlapped: *mut c_void) -> i32;
    fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
    fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
    fn TerminateProcess(process: Handle, code: u32) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
    fn ResumeThread(thread: Handle) -> u32;
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> Handle;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn GetProcessIoCounters(process: Handle, counters: *mut c_void) -> i32;
    fn TerminateJobObject(job: Handle, code: u32) -> i32;
    fn QueryInformationJobObject(job: Handle, class: u32, info: *mut c_void, size: u32, returned: *mut u32) -> i32;
}

const SUSPENDED: u32 = 0x4;
const NO_WINDOW: u32 = 0x0800_0000;
const HANDLE_FLAG_INHERIT: u32 = 1;
const HIDDEN: u16 = 0;

/// The pseudo console calls arrived with Windows 10 1809 and Server 2019. Linking them directly would
/// stop the whole program loading on anything older, so they are looked up once when first needed.
#[derive(Clone, Copy)]
struct Pty {
    create: unsafe extern "system" fn(Size, Handle, Handle, u32, *mut Handle) -> i32,
    close: unsafe extern "system" fn(Handle),
}

fn pseudo_console() -> Option<Pty> {
    static FOUND: std::sync::OnceLock<Option<Pty>> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        // SAFETY: kernel32 is always loaded, and the names are NUL ended. A function that is found has
        // the signature Windows documents for it.
        unsafe {
            let kernel = GetModuleHandleW(wide("kernel32.dll").as_ptr());
            let create = GetProcAddress(kernel, c"CreatePseudoConsole".as_ptr().cast());
            let close = GetProcAddress(kernel, c"ClosePseudoConsole".as_ptr().cast());
            if kernel.is_null() || create.is_null() || close.is_null() {
                return None;
            }
            Some(Pty {
                create: std::mem::transmute::<*const c_void, unsafe extern "system" fn(Size, Handle, Handle, u32, *mut Handle) -> i32>(
                    create,
                ),
                close: std::mem::transmute::<*const c_void, unsafe extern "system" fn(Handle)>(close),
            })
        }
    })
}

/// With the app kept to two CPUs a program it starts would inherit that, so it starts paused and is
/// given every CPU before its first instruction runs.
fn start_flags() -> u32 {
    if crate::process::cpus_kept() {
        SUSPENDED
    } else {
        0
    }
}

/// Lets a program started with `start_flags` run, or ends it if it can't be let go.
/// # Safety
/// `information` must hold the live process and thread handles returned by `CreateProcessW`.
unsafe fn let_run(information: &ProcessInformation) -> io::Result<()> {
    crate::process::give_back_cpus(information.process);
    // Always resumed: the CPU limit can be lifted between start_flags and here, and resuming a
    // thread that isn't paused does nothing.
    if ResumeThread(information.thread) == u32::MAX {
        let error = io::Error::last_os_error();
        TerminateProcess(information.process, 1);
        return Err(error);
    }
    Ok(())
}

/// Joins a command line, quoting anything with spaces, tabs or quotes in it and anything empty.
/// Embedded quotes and backslashes immediately before a quote (including the closing quote) are
/// escaped per Windows command-line parsing rules for normal executables; `cmd.exe` does not
/// unescape `\"` and expects raw quotes and backslashes inside an outer quoted `/c` command string.
fn command_line(program: &Path, args: &[String]) -> String {
    let is_cmd = program
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("cmd.exe") || name.eq_ignore_ascii_case("cmd"));
    let quote = |part: &str, escape_quotes: bool| {
        if part.is_empty() {
            "\"\"".to_string()
        } else if part.contains([' ', '\t']) || (escape_quotes && part.contains('"')) {
            if !escape_quotes {
                return format!("\"{part}\"");
            }
            let mut out = String::with_capacity(part.len() + 2);
            out.push('"');
            let mut slashes = 0usize;
            for ch in part.chars() {
                match ch {
                    '\\' => {
                        slashes += 1;
                        out.push('\\');
                    }
                    '"' => {
                        for _ in 0..slashes {
                            out.push('\\');
                        }
                        slashes = 0;
                        out.push_str("\\\"");
                    }
                    _ => {
                        slashes = 0;
                        out.push(ch);
                    }
                }
            }
            for _ in 0..slashes {
                out.push('\\');
            }
            out.push('"');
            out
        } else {
            part.to_string()
        }
    };
    let mut parts = vec![quote(&program.to_string_lossy(), true)];
    parts.extend(args.iter().map(|a| quote(a, !is_cmd)));
    parts.join(" ")
}

/// Handle values are safe to move to the reader thread, which is their only user.
struct Reader(usize);

fn read_all(reader: Reader, sender: &mpsc::Sender<Vec<u8>>) {
    let handle = reader.0 as Handle;
    let mut buffer = vec![0u8; 8192];
    loop {
        let mut count = 0;
        // SAFETY: the buffer and count outlive the call, and the handle stays open until this returns.
        let ok = unsafe { ReadFile(handle, buffer.as_mut_ptr(), buffer.len() as u32, &mut count, null_mut()) };
        if ok == 0 || count == 0 || sender.send(buffer[..count as usize].to_vec()).is_err() {
            break;
        }
    }
    // SAFETY: nothing else uses this end of the pipe.
    unsafe {
        CloseHandle(handle);
    }
}

/// A program and everything it starts, in a Windows job, so all of it can be ended and its disk use seen.
/// Where Windows refuses the job, only the program itself is ended, and its disk use isn't known.
pub(crate) struct Tree {
    job: Handle,
    process: Handle,
}

impl Tree {
    /// # Safety
    /// `process` must be a live process handle that outlives this.
    pub(crate) unsafe fn holding(process: Handle) -> Self {
        let mut job = CreateJobObjectW(null(), null());
        if !job.is_null() && AssignProcessToJobObject(job, process) == 0 {
            CloseHandle(job);
            job = null_mut();
        }
        Self { job, process }
    }

    /// Bytes all of it has read from and written to files so far.
    fn moved(&self) -> u64 {
        let info = self.accounts();
        info[9].saturating_add(info[10])
    }

    /// How many of its programs are running. 0 without a job, where that isn't known.
    fn active(&self) -> u32 {
        self.accounts()[5] as u32
    }

    /// JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION: 4 times, then the page faults, the programs in all, those
    /// running and those ended by a limit, half a word each, then IO_COUNTERS, with the read and written bytes 4th and 5th.
    fn accounts(&self) -> [u64; 12] {
        const BASIC_AND_IO: u32 = 8;
        let mut info = [0u64; 12];
        // SAFETY: the buffer is as long as each call takes it to be. A refusal leaves it at zero.
        unsafe {
            // Asked without a job, Windows would answer for this app's own.
            if self.job.is_null() {
                GetProcessIoCounters(self.process, info.as_mut_ptr().add(6).cast());
            } else {
                QueryInformationJobObject(
                    self.job,
                    BASIC_AND_IO,
                    info.as_mut_ptr().cast(),
                    std::mem::size_of_val(&info) as u32,
                    null_mut(),
                );
            }
        }
        info
    }

    pub(crate) fn end(&self) {
        // SAFETY: both handles are open for as long as this is. The program is ended by itself too, for a job that was refused.
        unsafe {
            if !self.job.is_null() {
                TerminateJobObject(self.job, 1);
            }
            TerminateProcess(self.process, 1);
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if !self.job.is_null() {
            // SAFETY: closed once, here. Closing it ends nothing.
            unsafe { CloseHandle(self.job) };
        }
    }
}

/// How long a program that was ended gets to go. One Windows can't end must not hold anything up.
const END_WAIT: Duration = Duration::from_secs(30);

fn still_there() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "the program was stopped but Windows couldn't end it")
}

/// Runs `program` until it and everything it started have exited, `cancel` is set or `stuck` says to end
/// it, passing its output along as it arrives. `stuck` is asked several times a second, with the bytes
/// read and written so far and whether `program` itself has exited, as one that replaced itself has.
/// Ending it ends everything it started too.
/// Returns the exit code. Where Windows has no pseudo console, the output comes through a plain
/// pipe instead, which the program may hold back longer.
pub fn run(
    program: &Path,
    args: &[String],
    folder: &Path,
    cancel: &AtomicBool,
    stuck: impl FnMut(u64, bool) -> bool,
    output: impl FnMut(&[u8]),
) -> io::Result<u32> {
    run_with(pseudo_console(), program, args, folder, cancel, stuck, output)
}

fn run_with(
    pty: Option<Pty>,
    program: &Path,
    args: &[String],
    folder: &Path,
    cancel: &AtomicBool,
    mut stuck: impl FnMut(u64, bool) -> bool,
    mut output: impl FnMut(&[u8]),
) -> io::Result<u32> {
    let Some(pty) = pty else {
        return run_piped(program, args, folder, cancel, stuck, output);
    };
    let mut command = wide(&command_line(program, args));
    let directory = wide(&folder.to_string_lossy());
    // SAFETY: each handle is checked as it's created and closed once, the attribute list lives in
    // `list` for as long as Windows uses it, and every pointer passed refers to a live local.
    unsafe {
        let (mut in_read, mut in_write, mut out_read, mut out_write) = (null_mut(), null_mut(), null_mut(), null_mut());
        if CreatePipe(&mut in_read, &mut in_write, null(), 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        if CreatePipe(&mut out_read, &mut out_write, null(), 0) == 0 {
            let error = io::Error::last_os_error();
            CloseHandle(in_read);
            CloseHandle(in_write);
            return Err(error);
        }
        let mut console = null_mut();
        let result = (pty.create)(Size { x: COLUMNS, y: ROWS }, in_read, out_write, 0, &mut console);
        CloseHandle(in_read);
        CloseHandle(out_write);
        if result != 0 {
            CloseHandle(in_write);
            CloseHandle(out_read);
            return Err(io::Error::from_raw_os_error(result));
        }

        let mut size = 0;
        // Only asks for the size, so it fails by design; a size left at 0 fails the real call below.
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
        let mut list = attribute_storage(size);
        let attributes = list.as_mut_ptr().cast::<c_void>();
        let mut information = ProcessInformation {
            process: null_mut(),
            thread: null_mut(),
            process_id: 0,
            thread_id: 0,
        };
        let mut startup: StartupInfoEx = std::mem::zeroed();
        startup.info.size = std::mem::size_of::<StartupInfoEx>() as u32;
        startup.attributes = attributes;
        // Without this, a parent with redirected output hands that to the child instead of the console.
        startup.info.flags = USE_STD_HANDLES;
        // Only delete an attribute list that Windows successfully initialized.
        let initialised = size != 0 && InitializeProcThreadAttributeList(attributes, 1, 0, &mut size) != 0;
        let ready = initialised
            && UpdateProcThreadAttribute(
                attributes,
                0,
                PSEUDOCONSOLE_ATTRIBUTE,
                console,
                std::mem::size_of::<Handle>(),
                null_mut(),
                null_mut(),
            ) != 0;
        let started = ready
            && CreateProcessW(
                null(),
                command.as_mut_ptr(),
                null(),
                null(),
                0,
                EXTENDED_STARTUP | SUSPENDED,
                null(),
                directory.as_ptr(),
                &startup.info,
                &mut information,
            ) != 0;
        let start_error = io::Error::last_os_error();
        if initialised {
            DeleteProcThreadAttributeList(attributes);
        }
        if !started {
            (pty.close)(console);
            CloseHandle(in_write);
            CloseHandle(out_read);
            return Err(start_error);
        }
        // Held before its first instruction runs, so nothing it starts is missed.
        let tree = Tree::holding(information.process);
        // A child that couldn't be let go has been ended, and is then seen exiting below.
        let _ = let_run(&information);
        CloseHandle(information.thread);

        let (sender, receiver) = mpsc::channel();
        let reader = Reader(out_read as usize);
        let thread = std::thread::spawn(move || read_all(reader, &sender));
        if !watch(&tree, &receiver, cancel, &mut stuck, &mut output) {
            // Closing the console can wait for the program, so that is left to a thread of its own.
            let console = console as usize;
            std::thread::spawn(move || (pty.close)(console as Handle));
            CloseHandle(in_write);
            drop(tree);
            CloseHandle(information.process);
            return Err(still_there());
        }
        // Closing the console ends the pipe, so the reader finishes once the last output is in.
        (pty.close)(console);
        CloseHandle(in_write);
        for bytes in receiver {
            output(&bytes);
        }
        let _ = thread.join();
        let mut code = 1;
        GetExitCodeProcess(information.process, &mut code);
        drop(tree);
        CloseHandle(information.process);
        Ok(code)
    }
}

#[repr(C)]
struct Security {
    size: u32,
    descriptor: *mut c_void,
    inherit: i32,
}

/// Passes the output along until the program exits, ending it if `cancel` is set or it is `stuck`.
/// False when it was ended but hasn't gone.
///
/// # Safety
/// `tree` must hold a live process handle.
unsafe fn watch(
    tree: &Tree,
    receiver: &mpsc::Receiver<Vec<u8>>,
    cancel: &AtomicBool,
    stuck: &mut impl FnMut(u64, bool) -> bool,
    output: &mut impl FnMut(&[u8]),
) -> bool {
    let mut stopped: Option<Instant> = None;
    loop {
        let exited = WaitForSingleObject(tree.process, 0) != STILL_RUNNING;
        if exited && (stopped.is_some() || tree.active() == 0) {
            return true;
        }
        match stopped {
            None if cancel.load(Ordering::Relaxed) || stuck(tree.moved(), exited) => {
                tree.end();
                stopped = Some(Instant::now());
            }
            Some(at) if at.elapsed() >= END_WAIT => return false,
            _ => {}
        }
        match receiver.recv_timeout(POLL) {
            Ok(bytes) => output(&bytes),
            // The reader can finish before the program does, and this mustn't spin.
            Err(mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(POLL),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// The same as a pseudo console run, for a Windows that has none: the program's output and errors
/// go into one pipe, and it gets an input pipe nobody writes to, with no window.
fn run_piped(
    program: &Path,
    args: &[String],
    folder: &Path,
    cancel: &AtomicBool,
    mut stuck: impl FnMut(u64, bool) -> bool,
    mut output: impl FnMut(&[u8]),
) -> io::Result<u32> {
    let mut command = wide(&command_line(program, args));
    let directory = wide(&folder.to_string_lossy());
    // SAFETY: each handle is checked as it's created and closed once, and every pointer passed
    // refers to a live local. Only the child's ends of the pipes can be inherited.
    unsafe {
        let inheritable = Security {
            size: std::mem::size_of::<Security>() as u32,
            descriptor: null_mut(),
            inherit: 1,
        };
        let (mut in_read, mut in_write, mut out_read, mut out_write) = (null_mut(), null_mut(), null_mut(), null_mut());
        if CreatePipe(&mut in_read, &mut in_write, (&raw const inheritable).cast(), 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        if CreatePipe(&mut out_read, &mut out_write, (&raw const inheritable).cast(), 0) == 0 {
            let error = io::Error::last_os_error();
            CloseHandle(in_read);
            CloseHandle(in_write);
            return Err(error);
        }
        SetHandleInformation(in_write, HANDLE_FLAG_INHERIT, 0);
        SetHandleInformation(out_read, HANDLE_FLAG_INHERIT, 0);
        let mut information = ProcessInformation {
            process: null_mut(),
            thread: null_mut(),
            process_id: 0,
            thread_id: 0,
        };
        let mut startup: StartupInfo = std::mem::zeroed();
        startup.size = std::mem::size_of::<StartupInfo>() as u32;
        startup.flags = USE_STD_HANDLES | USE_SHOW_WINDOW;
        startup.show = HIDDEN;
        startup.handles = [in_read, out_write, out_write];
        let started = CreateProcessW(
            null(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            NO_WINDOW | SUSPENDED,
            null(),
            directory.as_ptr(),
            &startup,
            &mut information,
        ) != 0;
        let start_error = io::Error::last_os_error();
        // The child has its own copies now, and the pipe only ends when none are left here.
        CloseHandle(in_read);
        CloseHandle(out_write);
        if !started {
            CloseHandle(in_write);
            CloseHandle(out_read);
            return Err(start_error);
        }
        let tree = Tree::holding(information.process);
        // A child that couldn't be let go has been ended, and is then seen exiting below.
        let _ = let_run(&information);
        CloseHandle(information.thread);

        let (sender, receiver) = mpsc::channel();
        let reader = Reader(out_read as usize);
        let thread = std::thread::spawn(move || read_all(reader, &sender));
        let gone = watch(&tree, &receiver, cancel, &mut stuck, &mut output);
        drop(tree);
        CloseHandle(in_write);
        if !gone {
            CloseHandle(information.process);
            return Err(still_there());
        }
        // Something the program started can keep the pipe open after it has gone, so the last output
        // is waited for only briefly, and the reader is left to finish by itself if it never ends.
        drain_pipe(
            &receiver,
            cancel,
            Instant::now() + Duration::from_secs(2),
            Instant::now,
            &mut output,
        );
        if thread.is_finished() {
            let _ = thread.join();
        }
        let mut code = 1;
        GetExitCodeProcess(information.process, &mut code);
        CloseHandle(information.process);
        Ok(code)
    }
}

fn drain_pipe(
    receiver: &mpsc::Receiver<Vec<u8>>,
    cancel: &AtomicBool,
    deadline: Instant,
    now: impl Fn() -> Instant,
    output: &mut impl FnMut(&[u8]),
) {
    while !cancel.load(Ordering::Relaxed) {
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            break;
        }
        match receiver.recv_timeout(remaining.min(POLL)) {
            Ok(bytes) if !cancel.load(Ordering::Relaxed) => output(&bytes),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => break,
        }
    }
}

fn attribute_storage(size: usize) -> Vec<u64> {
    // Windows expects the attribute list to be pointer-aligned.
    vec![0; size.div_ceil(std::mem::size_of::<u64>())]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_legacy_drain_deadline_does_not_reset_when_output_keeps_arriving() {
        let (sender, receiver) = mpsc::channel();
        for n in 0..4 {
            sender.send(vec![n]).unwrap();
        }
        let start = Instant::now();
        let tick = std::cell::Cell::new(0);
        let mut seen = Vec::new();
        let cancel = AtomicBool::new(false);
        drain_pipe(
            &receiver,
            &cancel,
            start + Duration::from_secs(2),
            || {
                let n = tick.get();
                tick.set(n + 1);
                start + Duration::from_secs(n)
            },
            &mut |bytes| seen.extend_from_slice(bytes),
        );
        assert_eq!(seen, [0, 1]);
        cancel.store(true, Ordering::Relaxed);
        drain_pipe(&receiver, &cancel, start + Duration::from_secs(2), || start, &mut |_| {
            panic!("cancelled drain")
        });
        assert_eq!(receiver.try_recv().unwrap(), [2]);
    }

    #[test]
    fn without_a_pseudo_console_the_output_and_exit_code_still_arrive() {
        let mut seen = Vec::new();
        let args = ["/c".to_string(), "echo hello& echo oops 1>&2& exit 4".to_string()];
        let code = run_with(
            None,
            &cmd(),
            &args,
            &std::env::temp_dir(),
            &AtomicBool::new(false),
            |_, _| false,
            |b| seen.extend_from_slice(b),
        )
        .unwrap();
        let seen = String::from_utf8_lossy(&seen);
        assert_eq!(code, 4);
        assert!(seen.contains("hello") && seen.contains("oops"), "{seen}");
        let stopped = Instant::now();
        let args = ["/c".to_string(), "ping -n 30 127.0.0.1 >nul".to_string()];
        run_with(
            None,
            &cmd(),
            &args,
            &std::env::temp_dir(),
            &AtomicBool::new(true),
            |_, _| false,
            |_| {},
        )
        .unwrap();
        assert!(stopped.elapsed() < Duration::from_secs(10));
        assert!(run_with(
            None,
            Path::new("C:/no/such.exe"),
            &[],
            &std::env::temp_dir(),
            &AtomicBool::new(false),
            |_, _| false,
            |_| {}
        )
        .is_err());
    }

    #[test]
    fn the_attribute_list_storage_is_pointer_aligned_and_rounds_up() {
        let bytes = std::mem::size_of::<Handle>() + 1;
        let list = attribute_storage(bytes);
        assert!(std::mem::align_of_val(list.as_slice()) >= std::mem::align_of::<Handle>());
        assert!(std::mem::size_of_val(list.as_slice()) >= bytes);
    }

    #[test]
    fn the_pseudo_console_calls_are_looked_up_not_linked() {
        // Present on this machine or not, finding them must never fail the program loading.
        let _ = pseudo_console();
    }

    fn cmd() -> PathBuf {
        PathBuf::from(std::env::var("ComSpec").unwrap())
    }

    #[test]
    fn quotes_paths_with_spaces() {
        let line = command_line(Path::new("C:/a b/x.exe"), &["+dir".into(), "C:\\my folder\\".into()]);
        assert_eq!(line, "\"C:/a b/x.exe\" +dir \"C:\\my folder\\\\\"");
    }

    #[test]
    fn plain_and_empty_arguments_keep_their_meaning() {
        let line = command_line(Path::new("x.exe"), &["C:\\".into(), String::new(), "D:\\steam\\".into()]);
        assert_eq!(line, "x.exe C:\\ \"\" D:\\steam\\");
    }

    #[test]
    fn quotes_tabs_and_escapes_embedded_quotes() {
        let line = command_line(Path::new("x.exe"), &["a\tb".into(), "say \"hi\"\\".into(), r#"c:\dir\"x""#.into()]);
        assert_eq!(line, "x.exe \"a\tb\" \"say \\\"hi\\\"\\\\\" \"c:\\dir\\\\\\\"x\\\"\"");
        let cmd_line = command_line(Path::new("cmd.exe"), &["/c".into(), r#"echo "hi"\"#.into()]);
        assert_eq!(cmd_line, "cmd.exe /c \"echo \"hi\"\\\"");
    }

    #[test]
    fn captures_output_and_the_exit_code() {
        let mut seen = Vec::new();
        let args = ["/c".to_string(), "echo hello& exit 3".to_string()];
        let code = run(
            &cmd(),
            &args,
            &std::env::temp_dir(),
            &AtomicBool::new(false),
            |_, _| false,
            |b| seen.extend_from_slice(b),
        )
        .unwrap();
        assert_eq!(code, 3);
        assert!(String::from_utf8_lossy(&seen).contains("hello"));
    }

    #[test]
    fn output_arrives_while_the_program_still_runs() {
        let args = ["/c".to_string(), "echo early& ping -n 3 127.0.0.1 >nul".to_string()];
        let started = Instant::now();
        let mut first = None;
        run(
            &cmd(),
            &args,
            &std::env::temp_dir(),
            &AtomicBool::new(false),
            |_, _| false,
            |b| {
                if first.is_none() && String::from_utf8_lossy(b).contains("early") {
                    first = Some(started.elapsed());
                }
            },
        )
        .unwrap();
        assert!(first.unwrap() < started.elapsed() - Duration::from_millis(500));
    }

    #[test]
    fn cancel_stops_the_program() {
        let args = ["/c".to_string(), "ping -n 30 127.0.0.1 >nul".to_string()];
        let started = Instant::now();
        run(&cmd(), &args, &std::env::temp_dir(), &AtomicBool::new(true), |_, _| false, |_| {}).unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn ending_a_program_ends_everything_it_started() {
        let root = crate::paths::scratch("process-tree");
        let (beat, child) = (root.join("beat.txt"), root.join("child.bat"));
        std::fs::write(
            &child,
            format!(
                "@echo off\r\nfor /l %%i in (1,1,15) do (echo x>>\"{}\"& ping -n 2 127.0.0.1 >nul)\r\n",
                beat.display()
            ),
        )
        .unwrap();
        let args = [
            "/c".to_string(),
            format!("start \"\" /b cmd /c \"{}\"& ping -n 30 127.0.0.1 >nul", child.display()),
        ];
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let began = std::thread::spawn({
            let (beat, stop) = (beat.clone(), cancel.clone());
            move || {
                let deadline = Instant::now() + Duration::from_secs(30);
                while !beat.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                }
                let saw_heartbeat = beat.exists();
                stop.store(true, Ordering::Relaxed);
                saw_heartbeat
            }
        });
        // Without a pseudo console, whose closing would end what the program started by itself.
        let ran = run_with(None, &cmd(), &args, &std::env::temp_dir(), &cancel, |_, _| false, |_| {});
        let saw_heartbeat = began.join().unwrap();
        ran.unwrap();
        assert!(saw_heartbeat, "The child batch file did not write its heartbeat within 30 seconds");
        std::thread::sleep(Duration::from_millis(500));
        let written = std::fs::metadata(&beat).unwrap().len();
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(std::fs::metadata(&beat).unwrap().len(), written, "what it started is still running");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_missing_program_is_an_error() {
        assert!(run(
            Path::new("C:/no/such.exe"),
            &[],
            &std::env::temp_dir(),
            &AtomicBool::new(false),
            |_, _| false,
            |_| {}
        )
        .is_err());
    }
}
