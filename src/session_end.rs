//! Windows shutting down, restarting or signing out. winit 0.30 answers neither message, so Windows would
//! end the app with no save: a hidden window on a thread of its own hears of it, so the app's own window
//! keeps running meanwhile. The question is answered at once and the cleaning up done at the end, as
//! learn.microsoft.com/windows/win32/shutdown/shutdown-changes-for-windows-vista asks. Windows may end the
//! app after 5 seconds whatever it does, so what matters most is begun at the question.
use crate::paths::wide;
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::mpsc;
use std::time::{Duration, Instant};

mod shared;
pub use shared::*;

struct Watch {
    steps: Steps,
    hold: Duration,
    /// When Windows asked, and the end of what that began.
    saving: Option<(Instant, mpsc::Receiver<()>)>,
}

impl Watch {
    fn ask(&mut self) {
        // Asked again while it is still at it, as when another program refused first.
        if self
            .saving
            .as_ref()
            .is_some_and(|(_, done)| matches!(done.try_recv(), Err(mpsc::TryRecvError::Empty)))
        {
            return;
        }
        let (finished, done) = mpsc::channel::<()>();
        (self.steps.asked)();
        let prepare = self.steps.prepare.clone();
        std::thread::spawn(move || {
            let _finished = finished;
            prepare();
        });
        self.saving = Some((Instant::now(), done));
    }

    fn end(&mut self) {
        if self.saving.is_none() {
            self.ask();
        }
        let Some((asked, done)) = self.saving.take() else { return };
        // The sender is dropped, never used, when `prepare` is over.
        let finished = matches!(
            done.recv_timeout(self.hold.saturating_sub(asked.elapsed())),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        (self.steps.end)(finished);
    }

    fn cancel(&mut self) {
        if self.saving.take().is_some() {
            (self.steps.cancelled)();
        }
    }
}

thread_local! {
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

type Handle = *mut c_void;

#[repr(C)]
struct WindowClass {
    style: u32,
    procedure: unsafe extern "system" fn(Handle, u32, usize, isize) -> isize,
    class_extra: i32,
    window_extra: i32,
    instance: Handle,
    icon: Handle,
    cursor: Handle,
    background: Handle,
    menu: *const u16,
    name: *const u16,
}

#[repr(C)]
struct Message {
    window: Handle,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    point: [i32; 2],
    private: u32,
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(class: *const WindowClass) -> u16;
    fn CreateWindowExW(
        extended: u32,
        class: *const u16,
        title: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Handle,
        menu: Handle,
        instance: Handle,
        data: *mut c_void,
    ) -> Handle;
    fn DefWindowProcW(window: Handle, message: u32, wparam: usize, lparam: isize) -> isize;
    fn GetMessageW(message: *mut Message, window: Handle, first: u32, last: u32) -> i32;
    fn DispatchMessageW(message: *const Message) -> isize;
    fn ShutdownBlockReasonCreate(window: Handle, reason: *const u16) -> i32;
    fn ShutdownBlockReasonDestroy(window: Handle) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Handle;
}

const QUERY_END_SESSION: u32 = 0x11;
const END_SESSION: u32 = 0x16;
/// In `lparam`: a setup program or update wants this one program closed, and the session goes on
/// (learn.microsoft.com/windows/win32/rstmgr/guidelines-for-applications). A restart that opens programs again
/// afterwards sets it too.
const CLOSE_APP: isize = 1;
/// The programs are ended whatever they answer.
const CRITICAL: isize = 0x4000_0000;
const LOGOFF: isize = 0x8000_0000;

/// Whether only this program is asked for, while the session and so the servers go on.
fn only_this_program(lparam: isize) -> bool {
    let shutting_down = || {
        // A panic must not unwind across the Win32 window procedure boundary.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            WATCH.with_borrow(|watch| watch.as_ref().is_some_and(|watch| (watch.steps.shutting_down)()))
        }))
        .unwrap_or(false)
    };
    lparam & CLOSE_APP != 0 && lparam & (LOGOFF | CRITICAL) == 0 && !shutting_down()
}

/// Whether a question that was agreed to still waits for its answer.
fn agreed() -> bool {
    WATCH.with_borrow(|watch| watch.as_ref().is_some_and(|watch| watch.saving.is_some()))
}

fn with(act: impl FnOnce(&mut Watch)) {
    // A panic must not reach Windows, which called this.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        WATCH.with_borrow_mut(|watch| watch.as_mut().map(act))
    }));
}

unsafe extern "system" fn procedure(window: Handle, message: u32, wparam: usize, lparam: isize) -> isize {
    // SAFETY: the window is this thread's own, as Windows calls this on the thread that made it, and the text is live.
    unsafe {
        match message {
            // Refused, as the servers would run on with nothing looking after them. Nothing is saved or ended for it
            // either: a person can close the app, which asks.
            QUERY_END_SESSION if only_this_program(lparam) => {
                with(|watch| (watch.steps.refused)());
                0
            }
            // Told to even so, or that it was called off. If this program is ended it is as by Task Manager, and
            // the servers are picked up at its next start. Never the answer to a question that was agreed to, as
            // when the session was ending by then.
            END_SESSION if only_this_program(lparam) && !agreed() => 0,
            QUERY_END_SESSION => {
                // Shown by Windows should the saves still be going when it has waited long enough.
                ShutdownBlockReasonCreate(window, wide("Saving the worlds of running servers").as_ptr());
                with(Watch::ask);
                // Never refused: the app only asks for the moment its saves take.
                1
            }
            END_SESSION => {
                with(if wparam != 0 { Watch::end } else { Watch::cancel });
                ShutdownBlockReasonDestroy(window);
                0
            }
            _ => DefWindowProcW(window, message, wparam, lparam),
        }
    }
}

/// Makes the hidden window and listens from a thread of its own. Gives the window's handle, or None
/// when it couldn't be made. The app keeps the shutdown level every program starts with: being put before the
/// game servers (`SetProcessShutdownParameters`) would have it asked and ended first, and what Microsoft documents
/// doesn't say that nothing ends until every program has agreed. Someone who then cancels at another program's
/// unsaved work would be left with the servers running and the app gone.
pub fn watch(steps: Steps, hold: Duration) -> Option<isize> {
    let (made, window) = mpsc::channel();
    let listen = move || {
        WATCH.set(Some(Watch { steps, hold, saving: None }));
        let name = wide("ArkServerHubSessionEnd");
        // SAFETY: the class and its name outlive both calls, and the procedure lives as long as the program.
        // Not a message-only window, which is sent neither message. It is never shown.
        let window = unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let none = std::ptr::null_mut();
            RegisterClassW(&WindowClass {
                style: 0,
                procedure,
                class_extra: 0,
                window_extra: 0,
                instance,
                icon: none,
                cursor: none,
                background: none,
                menu: std::ptr::null(),
                name: name.as_ptr(),
            });
            CreateWindowExW(0, name.as_ptr(), name.as_ptr(), 0, 0, 0, 0, 0, none, none, instance, none)
        };
        let _ = made.send((!window.is_null()).then_some(window as isize));
        if window.is_null() {
            return;
        }
        // SAFETY: the message is a live local of plain data.
        unsafe {
            let mut message: Message = std::mem::zeroed();
            while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                DispatchMessageW(&message);
            }
        }
    };
    std::thread::Builder::new().name("session end".into()).spawn(listen).ok()?;
    window.recv().ok().flatten()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
    use std::sync::Arc;

    #[link(name = "user32")]
    extern "system" {
        fn SendMessageW(window: Handle, message: u32, wparam: usize, lparam: isize) -> isize;
    }

    fn send(window: isize, message: u32, wparam: usize) -> isize {
        send_with(window, message, wparam, 0)
    }

    pub(crate) fn send_with(window: isize, message: u32, wparam: usize, lparam: isize) -> isize {
        // SAFETY: the window was made by `watch`, whose thread still runs.
        unsafe { SendMessageW(window as Handle, message, wparam, lparam) }
    }

    #[derive(Default)]
    struct Seen {
        begun: AtomicU32,
        cancelled: AtomicU32,
        refused: AtomicU32,
        shutting_down: AtomicU32,
        ended: AtomicU32,
        finished: AtomicU32,
    }

    fn window(takes: Duration, hold: Duration) -> (isize, Arc<Seen>) {
        let seen = Arc::new(Seen::default());
        let (a, b, c, d) = (seen.clone(), seen.clone(), seen.clone(), seen.clone());
        let ending = seen.clone();
        let steps = Steps {
            asked: Box::new(|| {}),
            shutting_down: Box::new(move || ending.shutting_down.load(SeqCst) != 0),
            prepare: Arc::new(move || {
                a.begun.fetch_add(1, SeqCst);
                std::thread::sleep(takes);
            }),
            cancelled: Box::new(move || {
                b.cancelled.fetch_add(1, SeqCst);
            }),
            refused: Box::new(move || {
                d.refused.fetch_add(1, SeqCst);
            }),
            end: Box::new(move |finished| {
                c.ended.fetch_add(1, SeqCst);
                c.finished.fetch_add(u32::from(finished), SeqCst);
            }),
        };
        (watch(steps, hold).expect("a hidden window"), seen)
    }

    #[test]
    fn a_setup_program_closing_the_app_is_refused_and_ends_nothing() {
        let (window, seen) = window(Duration::from_millis(10), Duration::from_secs(5));
        assert_eq!(
            send_with(window, QUERY_END_SESSION, 0, CLOSE_APP),
            0,
            "refused: nothing would look after the servers"
        );
        send_with(window, END_SESSION, 1, CLOSE_APP);
        send_with(window, END_SESSION, 0, CLOSE_APP);
        assert_eq!(
            (
                seen.begun.load(SeqCst),
                seen.ended.load(SeqCst),
                seen.cancelled.load(SeqCst),
                seen.refused.load(SeqCst)
            ),
            (0, 0, 0, 1)
        );
        // A real sign-out, and one that ends the programs whatever they answer, also while a restart asks this way.
        for (at, lparam) in [LOGOFF, CRITICAL, LOGOFF | CRITICAL, CLOSE_APP | CRITICAL, CLOSE_APP | LOGOFF]
            .into_iter()
            .enumerate()
        {
            assert_eq!(send_with(window, QUERY_END_SESSION, 0, lparam), 1);
            send_with(window, END_SESSION, 1, lparam);
            assert_eq!(seen.ended.load(SeqCst) as usize, at + 1);
        }
        // Windows itself says the session is ending, though the message doesn't: nothing is refused or lost.
        seen.shutting_down.store(1, SeqCst);
        assert_eq!(
            send_with(window, QUERY_END_SESSION, 0, CLOSE_APP),
            1,
            "a restart that opens programs again is a restart"
        );
        send_with(window, END_SESSION, 1, CLOSE_APP);
        assert_eq!((seen.ended.load(SeqCst), seen.refused.load(SeqCst)), (6, 1));
        // And one called off by then says so in the same words, and still isn't taken for a setup program's.
        assert_eq!(send_with(window, QUERY_END_SESSION, 0, CLOSE_APP), 1);
        seen.shutting_down.store(0, SeqCst);
        send_with(window, END_SESSION, 0, CLOSE_APP);
        assert_eq!(
            (seen.ended.load(SeqCst), seen.cancelled.load(SeqCst)),
            (6, 1),
            "what was begun is never called off otherwise"
        );
    }

    #[test]
    fn the_end_of_the_session_saves_first_and_is_never_held_for_good() {
        // Saves that finish are waited for.
        let (quick, seen) = window(Duration::from_millis(800), Duration::from_secs(20));
        let began = Instant::now();
        assert_eq!(send(quick, QUERY_END_SESSION, 0), 1, "never refused");
        assert!(began.elapsed() < Duration::from_millis(700), "and answered at once");
        send(quick, END_SESSION, 1);
        assert_eq!(
            (seen.begun.load(SeqCst), seen.ended.load(SeqCst), seen.finished.load(SeqCst)),
            (1, 1, 1)
        );

        // Saves that hang are not.
        let (stuck, seen) = window(Duration::from_secs(60), Duration::from_millis(400));
        let began = Instant::now();
        send(stuck, QUERY_END_SESSION, 0);
        send(stuck, END_SESSION, 1);
        assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
        assert_eq!((seen.ended.load(SeqCst), seen.finished.load(SeqCst)), (1, 0));
    }

    #[test]
    fn a_session_that_goes_on_after_all_ends_nothing() {
        let (window, seen) = window(Duration::from_millis(50), Duration::from_secs(5));
        send(window, QUERY_END_SESSION, 0);
        send(window, END_SESSION, 0);
        assert_eq!((seen.cancelled.load(SeqCst), seen.ended.load(SeqCst)), (1, 0));
        // And the next one is handled afresh.
        send(window, QUERY_END_SESSION, 0);
        send(window, END_SESSION, 1);
        assert_eq!((seen.begun.load(SeqCst), seen.ended.load(SeqCst)), (2, 1));
    }
}
