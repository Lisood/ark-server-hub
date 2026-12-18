//! The notification-area icon, which shows that the app runs while its window is hidden. Clicking it brings the
//! window up as a second start of the app does, and its menu's Quit closes the app as closing the window does, so
//! whatever is running or unsaved is asked about first. A hidden window on a thread of its own hears the icon and
//! Explorer starting again, as session_end's does.
use crate::paths::wide;
use eframe::egui;
use std::cell::{Cell, OnceCell};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

type Handle = *mut c_void;

const APP: &str = "Ark Server Hub";
/// The icon's id among this window's icons.
const ICON_ID: u32 = 1;
const WM_NULL: u32 = 0;
const WM_DESTROY: u32 = 0x2;
const WM_CLOSE: u32 = 0x10;
const WM_CONTEXTMENU: u32 = 0x7B;
const WM_LBUTTONDBLCLK: u32 = 0x203;
const WM_APP: u32 = 0x8000;
/// What Explorer sends about the icon.
const ICON_MESSAGE: u32 = WM_APP + 1;
/// From the app's window: how many servers run, in `wparam`.
const RUNNING_MESSAGE: u32 = WM_APP + 2;
/// From the app, as it ends: the icon goes. A plain WM_CLOSE from outside (taskkill, Restart Manager) is ignored, as
/// the app goes on.
const CLOSE_MESSAGE: u32 = WM_APP + 3;
const WM_TIMER: u32 = 0x113;
/// Explorer can be up but too busy to take the icon at sign-in, so the add is tried again for about a minute.
const RETRY_TIMER: usize = 1;
const RETRY_EVERY_MS: u32 = 5000;
const TRIES: u32 = 12;
/// The longest the app's window waits for the icon's thread to be ready. Past it the window opens without the icon.
const SET_UP_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(2)
};
const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;
/// A click on the icon, and Enter or Space on it.
const NIN_SELECT: u32 = 0x400;
const NIN_KEYSELECT: u32 = 0x401;
const NIM_ADD: u32 = 0;
const NIM_MODIFY: u32 = 1;
const NIM_DELETE: u32 = 2;
const NIM_SETVERSION: u32 = 4;
const NIF_MESSAGE: u32 = 0x1;
const NIF_ICON: u32 = 0x2;
const NIF_TIP: u32 = 0x4;
const NIF_SHOWTIP: u32 = 0x80;
const NOTIFYICON_VERSION_4: u32 = 4;
const MF_STRING: u32 = 0;
const MF_SEPARATOR: u32 = 0x800;
const TPM_LEFTALIGN: u32 = 0;
const TPM_RIGHTBUTTON: u32 = 0x2;
const TPM_RIGHTALIGN: u32 = 0x8;
const TPM_NONOTIFY: u32 = 0x80;
const TPM_RETURNCMD: u32 = 0x100;
const SM_CXSMICON: i32 = 49;
const SM_CYSMICON: i32 = 50;
const SM_MENUDROPALIGNMENT: i32 = 40;
const IMAGE_ICON: u32 = 1;
const IDI_APPLICATION: usize = 32512;
const MSGFLT_ALLOW: u32 = 1;
const MENU_OPEN: usize = 1;
const MENU_QUIT: usize = 2;
/// The program's icon in assets/app.rc.
const APP_ICON_RESOURCE: usize = 1;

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

/// NOTIFYICONDATAW.
#[repr(C)]
struct NotifyIconData {
    size: u32,
    window: Handle,
    id: u32,
    flags: u32,
    callback_message: u32,
    icon: Handle,
    tip: [u16; 128],
    state: u32,
    state_mask: u32,
    info: [u16; 256],
    version: u32,
    info_title: [u16; 64],
    info_flags: u32,
    guid: [u8; 16],
    balloon_icon: Handle,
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
    fn PostMessageW(window: Handle, message: u32, wparam: usize, lparam: isize) -> i32;
    fn PostQuitMessage(code: i32);
    fn DestroyWindow(window: Handle) -> i32;
    fn SetTimer(window: Handle, id: usize, ms: u32, function: *const c_void) -> usize;
    fn KillTimer(window: Handle, id: usize) -> i32;
    fn RegisterWindowMessageW(name: *const u16) -> u32;
    fn ChangeWindowMessageFilterEx(window: Handle, message: u32, action: u32, status: *mut c_void) -> i32;
    fn LoadImageW(instance: Handle, name: *const u16, kind: u32, width: i32, height: i32, flags: u32) -> Handle;
    fn LoadIconW(instance: Handle, name: *const u16) -> Handle;
    fn DestroyIcon(icon: Handle) -> i32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn CreatePopupMenu() -> Handle;
    fn AppendMenuW(menu: Handle, flags: u32, id: usize, text: *const u16) -> i32;
    fn SetMenuDefaultItem(menu: Handle, item: u32, by_position: u32) -> i32;
    fn TrackPopupMenuEx(menu: Handle, flags: u32, x: i32, y: i32, window: Handle, params: *const c_void) -> i32;
    fn DestroyMenu(menu: Handle) -> i32;
    fn SetForegroundWindow(window: Handle) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(message: u32, data: *const NotifyIconData) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Handle;
    fn GetLastError() -> u32;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Open,
    Menu,
    Quit,
}

/// What a message about the icon asks for. With NOTIFYICON_VERSION_4 the event is in `lparam`'s low word.
fn on_icon(lparam: isize) -> Option<Action> {
    match (lparam & 0xFFFF) as u32 {
        NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONDBLCLK => Some(Action::Open),
        // A right click, Shift+F10 or the menu key.
        WM_CONTEXTMENU => Some(Action::Menu),
        _ => None,
    }
}

/// What was picked from the icon's menu, or None when it was closed with nothing picked.
fn on_menu(picked: i32) -> Option<Action> {
    match usize::try_from(picked).ok()? {
        MENU_OPEN => Some(Action::Open),
        MENU_QUIT => Some(Action::Quit),
        _ => None,
    }
}

/// Where the menu opens: the screen point Explorer gives in `wparam`, which is left of or above the main screen as
/// a negative number.
fn anchor(wparam: usize) -> (i32, i32) {
    (i32::from(wparam as u16 as i16), i32::from((wparam >> 16) as u16 as i16))
}

/// The icon's tooltip: the app's name, and how many servers run when any do.
fn tip(running: usize) -> String {
    match running {
        0 => APP.into(),
        1 => format!("{APP}\n1 server running"),
        n => format!("{APP}\n{n} servers running"),
    }
}

/// Does what the icon asked for. `show` brings the window up as a second start of the app does. winit is told too,
/// rather than left to the window's next look (`note_shown`), which a hide just before may not have reached: winit
/// would then still take the window for hidden, and a later Run in the background would do nothing.
fn act(action: Action, ui: &egui::Context, window: isize, show: impl FnOnce(isize) -> bool) {
    match action {
        Action::Open => {
            show(window);
            // Also wakes a hidden window that draws nothing.
            ui.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        }
        // The window's own close, so what is running or unsaved is asked about first.
        Action::Quit => ui.send_viewport_cmd(egui::ViewportCommand::Close),
        Action::Menu => {}
    }
}

/// What the icon's thread keeps. Only read once set, so a message that comes while another is handled finds it.
struct State {
    ui: egui::Context,
    /// The app's window.
    main: isize,
    icon: Handle,
    running: Cell<usize>,
    /// Sent to every window when Explorer starts, so after it ended or broke too. 0 when it couldn't be registered.
    taskbar_created: u32,
    retry: Cell<Retry>,
    unavailable: Arc<AtomicBool>,
}

/// Adds tried since the last start or Explorer start, and whether a timer tick is to try again.
#[derive(Clone, Copy, Default)]
struct Retry {
    tries: u32,
    armed: bool,
}

impl Retry {
    /// Counts an add and says whether the timer is to try again. A tick already queued when the timer is stopped
    /// still comes, so it is the armed flag, not the timer, that a tick goes by.
    fn added(&mut self, added: bool) -> bool {
        self.tries += 1;
        self.armed = !added && self.tries < TRIES;
        self.armed
    }

    /// Explorer started: the tries begin again.
    fn restart(&mut self) {
        self.tries = 0;
    }
}

/// Whether `message` is TaskbarCreated, by the id Windows gave it. One that couldn't be registered matches nothing,
/// where 0 would take WM_NULL for it.
fn is_taskbar_created(message: u32, registered: u32) -> bool {
    registered != 0 && message == registered
}

/// Puts the icon up with version 4's messages. An icon that is up but would get the old ones is taken down again,
/// so the add counts as failed and is tried again.
fn add(mut shell: impl FnMut(u32) -> bool) -> bool {
    if !shell(NIM_ADD) {
        return false;
    }
    if shell(NIM_SETVERSION) {
        return true;
    }
    shell(NIM_DELETE);
    false
}

/// Puts the icon up, or keeps trying every few seconds for a while.
fn put_up(window: Handle, state: &State) {
    let added = add(|message| notify(window, state, message));
    let mut retry = state.retry.get();
    let again = retry.added(added);
    // SAFETY: the window is this thread's own; a timer with the same id replaces the last.
    unsafe {
        if again {
            retry.armed = SetTimer(window, RETRY_TIMER, RETRY_EVERY_MS, std::ptr::null()) != 0;
        } else {
            KillTimer(window, RETRY_TIMER);
        }
    }
    state.retry.set(retry);
    let unavailable = !added && !retry.armed;
    state.unavailable.store(unavailable, Ordering::Relaxed);
    // Explorer may have restarted after a successful hide. Never leave a hidden window stranded.
    if unavailable && crate::desktop::window_hidden() {
        state.ui.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        state.ui.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    }
}

thread_local! {
    static STATE: OnceCell<State> = const { OnceCell::new() };
}

/// Sends the icon to Explorer with `message`: add, change, set its version or take it down.
fn notify(window: Handle, state: &State, message: u32) -> bool {
    // SAFETY: NOTIFYICONDATAW is plain data, for which all zeroes are valid.
    let mut data: NotifyIconData = unsafe { std::mem::zeroed() };
    data.size = size_of::<NotifyIconData>() as u32;
    data.window = window;
    data.id = ICON_ID;
    data.flags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.callback_message = ICON_MESSAGE;
    data.icon = state.icon;
    data.version = NOTIFYICON_VERSION_4;
    // The tip is short and plain ASCII, well inside the 127 characters the field holds.
    for (slot, unit) in data.tip.iter_mut().zip(tip(state.running.get()).encode_utf16().take(127)) {
        *slot = unit;
    }
    // SAFETY: the data is a live local with its size set.
    unsafe { Shell_NotifyIconW(message, &data) != 0 }
}

/// Shows the icon's menu at `wparam`'s point and gives what was picked.
fn menu(window: Handle, wparam: usize) -> i32 {
    let (x, y) = anchor(wparam);
    // SAFETY: the menu is made, used and destroyed here, its texts outlive the calls that copy them, and the window
    // is this thread's own.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return 0;
        }
        AppendMenuW(menu, MF_STRING, MENU_OPEN, wide("&Open Ark Server Hub").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, MENU_QUIT, wide("&Quit Ark Server Hub").as_ptr());
        SetMenuDefaultItem(menu, MENU_OPEN as u32, 0);
        let align = if GetSystemMetrics(SM_MENUDROPALIGNMENT) != 0 {
            TPM_RIGHTALIGN
        } else {
            TPM_LEFTALIGN
        };
        // Otherwise the menu stays up after a click elsewhere (Shell_NotifyIconW's remarks, and TrackPopupMenu's).
        SetForegroundWindow(window);
        let picked = TrackPopupMenuEx(
            menu,
            align | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            x,
            y,
            window,
            std::ptr::null(),
        );
        PostMessageW(window, WM_NULL, 0, 0);
        DestroyMenu(menu);
        picked
    }
}

/// None leaves the message to Windows.
fn handle(window: Handle, message: u32, wparam: usize, lparam: isize) -> Option<isize> {
    match message {
        // The app goes on after a close from outside, so its icon stays.
        WM_CLOSE => return Some(0),
        CLOSE_MESSAGE => {
            // SAFETY: the window is this thread's own.
            unsafe { DestroyWindow(window) };
            return Some(0);
        }
        _ => {}
    }
    STATE.with(|state| {
        let state = state.get()?;
        match message {
            ICON_MESSAGE => {
                let action = match on_icon(lparam)? {
                    Action::Menu => on_menu(menu(window, wparam))?,
                    action => action,
                };
                act(action, &state.ui, state.main, crate::process::show_window);
            }
            RUNNING_MESSAGE => {
                state.running.set(wparam);
                notify(window, state, NIM_MODIFY);
            }
            // Explorer started again, so the icon is put back. At sign-in the app may also start before it.
            message if is_taskbar_created(message, state.taskbar_created) => {
                let mut retry = state.retry.get();
                retry.restart();
                state.retry.set(retry);
                put_up(window, state);
            }
            WM_TIMER if wparam == RETRY_TIMER => {
                if state.retry.get().armed {
                    put_up(window, state);
                }
            }
            WM_DESTROY => {
                notify(window, state, NIM_DELETE);
                // SAFETY: takes a plain number.
                unsafe { PostQuitMessage(0) };
            }
            _ => return None,
        }
        Some(0)
    })
}

unsafe extern "system" fn procedure(window: Handle, message: u32, wparam: usize, lparam: isize) -> isize {
    // A panic must not reach Windows, which called this.
    let handled = std::panic::catch_unwind(|| handle(window, message, wparam, lparam)).ok().flatten();
    // SAFETY: Windows calls this on the thread that made the window, with its own arguments.
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(window, message, wparam, lparam) })
}

/// The program's own icon at the notification area's size, or Windows' plain one where the program file has none
/// (a build without the Windows SDK). The second says whether it is this thread's to destroy.
fn load_icon(instance: Handle) -> (Handle, bool) {
    // SAFETY: both are resource ids, which Windows takes in place of a name.
    unsafe {
        let own = LoadImageW(
            instance,
            APP_ICON_RESOURCE as *const u16,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            0,
        );
        if own.is_null() {
            (LoadIconW(std::ptr::null_mut(), IDI_APPLICATION as *const u16), false)
        } else {
            (own, true)
        }
    }
}

/// The icon, while the app's window runs. Dropping it takes the icon down.
pub(crate) struct Tray {
    window: isize,
    running: usize,
    unavailable: Arc<AtomicBool>,
    /// Closed once the icon's thread has taken it down.
    gone: mpsc::Receiver<()>,
}

impl Tray {
    /// Puts the icon up for the window `main`. None when its own window couldn't be made.
    pub(crate) fn start(ui: egui::Context, main: isize) -> Option<Self> {
        // Handed over only once taken, so a thread too late for the window learns of it and ends with no icon.
        let (made, window) = mpsc::sync_channel(0);
        let (taken_down, gone) = mpsc::channel::<()>();
        let unavailable = Arc::new(AtomicBool::new(false));
        let icon_status = unavailable.clone();
        let listen = move || {
            let _taken_down = taken_down;
            let name = wide("ArkServerHubTray");
            let taskbar_created = wide("TaskbarCreated");
            // SAFETY: the class and both names outlive the calls, and the procedure lives as long as the program.
            // Not a message-only window, which isn't sent TaskbarCreated. It is never shown.
            let (window, instance, taskbar_created) = unsafe {
                let instance = GetModuleHandleW(std::ptr::null());
                let none = std::ptr::null_mut();
                let registered = RegisterClassW(&WindowClass {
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
                }) != 0
                    || GetLastError() == ERROR_CLASS_ALREADY_EXISTS;
                let window = if registered {
                    CreateWindowExW(0, name.as_ptr(), std::ptr::null(), 0, 0, 0, 0, 0, none, none, instance, none)
                } else {
                    none
                };
                (window, instance, RegisterWindowMessageW(taskbar_created.as_ptr()))
            };
            if window.is_null() {
                let _ = made.send(None);
                return;
            }
            // Run as administrator, the app would otherwise not hear Explorer, which runs without.
            for message in [taskbar_created, ICON_MESSAGE].into_iter().filter(|&message| message != 0) {
                // SAFETY: the window is this thread's own.
                unsafe { ChangeWindowMessageFilterEx(window, message, MSGFLT_ALLOW, std::ptr::null_mut()) };
            }
            let (icon, own_icon) = load_icon(instance);
            STATE.with(|state| {
                let _ = state.set(State {
                    ui,
                    main,
                    icon,
                    running: Cell::new(0),
                    taskbar_created,
                    retry: Cell::default(),
                    unavailable: icon_status,
                });
            });
            if made.send(Some(window as isize)).is_ok() {
                // Fails until Explorer is up, which then sends TaskbarCreated, or while it is too busy at sign-in.
                STATE.with(|state| state.get().map(|state| put_up(window, state)));
            } else {
                // The app's window stopped waiting, so nothing would take the icon down. The loop below ends at once.
                // SAFETY: the window is this thread's own.
                unsafe { DestroyWindow(window) };
            }
            // SAFETY: the message is a live local of plain data, and the icon was loaded above and is no longer shown.
            unsafe {
                let mut message: Message = std::mem::zeroed();
                while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                    DispatchMessageW(&message);
                }
                if own_icon {
                    DestroyIcon(icon);
                }
            }
        };
        std::thread::Builder::new().name("tray".into()).spawn(listen).ok()?;
        let window = made_in_time(&window)?;
        Some(Self {
            window,
            running: 0,
            unavailable,
            gone,
        })
    }

    pub(crate) fn can_hide(&self) -> bool {
        !self.unavailable.load(Ordering::Relaxed) && matches!(self.gone.try_recv(), Err(mpsc::TryRecvError::Empty))
    }

    /// How many servers run, for the tooltip. Only a change goes to the icon.
    pub(crate) fn running(&mut self, count: usize) {
        if std::mem::replace(&mut self.running, count) != count {
            // SAFETY: the window is the icon's, whose thread runs until this is dropped.
            unsafe { PostMessageW(self.window as Handle, RUNNING_MESSAGE, count, 0) };
        }
    }
}

impl Drop for Tray {
    /// Takes the icon down before the app ends, which would otherwise leave it there until the mouse passes over it.
    /// An Explorer that doesn't answer holds the close up for a moment only.
    fn drop(&mut self) {
        // SAFETY: the window is the icon's, and Windows checks a handle that has gone.
        unsafe { PostMessageW(self.window as Handle, CLOSE_MESSAGE, 0, 0) };
        let _ = self.gone.recv_timeout(Duration::from_secs(2));
    }
}

/// The icon's window, once its thread has it, or None if that thread couldn't make it or wasn't ready in time. The
/// app's window opens either way.
fn made_in_time(made: &mpsc::Receiver<Option<isize>>) -> Option<isize> {
    let window = made.recv_timeout(SET_UP_WAIT);
    if window.is_err() {
        crate::engine::write_app_log(
            "app",
            "The notification-area icon wasn't ready in time, so this run goes without it.",
        );
    }
    window.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::ViewportCommand;

    #[test]
    fn reg_f1_a_click_or_enter_opens_and_a_right_click_asks() {
        // The high word is the icon's id, which changes nothing.
        let with_id = |event: u32| (event | ICON_ID << 16) as isize;
        for event in [NIN_SELECT, NIN_KEYSELECT, WM_LBUTTONDBLCLK] {
            assert_eq!(on_icon(with_id(event)), Some(Action::Open), "{event:#x}");
        }
        assert_eq!(on_icon(with_id(WM_CONTEXTMENU)), Some(Action::Menu));
        // Mouse moves, button downs and tooltip messages do nothing.
        for event in [0x200, 0x201, 0x204, 0x205, 0x406, 0x407] {
            assert_eq!(on_icon(with_id(event)), None, "{event:#x}");
        }
    }

    #[test]
    fn reg_f1_the_menu_opens_or_quits_and_nothing_picked_does_nothing() {
        assert_eq!(on_menu(MENU_OPEN as i32), Some(Action::Open));
        assert_eq!(on_menu(MENU_QUIT as i32), Some(Action::Quit));
        assert_eq!(on_menu(0), None);
        assert_eq!(on_menu(-1), None);
    }

    #[test]
    fn reg_f1_the_menu_opens_where_explorer_says_on_any_screen() {
        assert_eq!(anchor((700 << 16) | 1200), (1200, 700));
        // A screen left of and above the main one.
        assert_eq!(anchor((0xFF38 << 16) | 0xFC18), (-1000, -200));
    }

    #[test]
    fn reg_f1_the_tooltip_names_the_app_and_says_what_runs() {
        assert_eq!(tip(0), "Ark Server Hub");
        assert_eq!(tip(1), "Ark Server Hub\n1 server running");
        assert_eq!(tip(12), "Ark Server Hub\n12 servers running");
        assert!(tip(usize::MAX).encode_utf16().count() < 128);
    }

    #[test]
    fn reg_f1_open_shows_the_window_as_a_second_start_does_and_wakes_it() {
        let ctx = egui::Context::default();
        // A new context asks for its first frames itself.
        for _ in 0..3 {
            ctx.run_ui(Default::default(), |_| {}).textures_delta.clear();
        }
        assert!(!ctx.has_requested_repaint());
        let shown = Cell::new(0);
        act(Action::Open, &ctx, 42, |window| {
            shown.set(window);
            true
        });
        assert_eq!(shown.get(), 42);
        assert!(
            ctx.has_requested_repaint(),
            "a hidden window that draws nothing would not hear of it"
        );
        let mut output = ctx.run_ui(Default::default(), |_| {});
        output.textures_delta.clear();
        let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
        assert_eq!(commands, &[ViewportCommand::Visible(true)]);
    }

    #[test]
    fn reg_f1_open_right_after_a_hide_still_tells_winit_the_window_is_shown() {
        let ctx = egui::Context::default();
        let frame = |ctx: &egui::Context, hide: bool| {
            let mut output = ctx.run_ui(Default::default(), |ui| {
                if hide {
                    // Run in the background.
                    ui.ctx().send_viewport_cmd(ViewportCommand::Visible(false));
                }
            });
            output.textures_delta.clear();
            output.viewport_output[&egui::ViewportId::ROOT].commands.clone()
        };
        frame(&ctx, false);
        assert!(frame(&ctx, true).contains(&ViewportCommand::Visible(false)));
        // Open before the app's next look at the window, which would have found it hidden.
        act(Action::Open, &ctx, 42, |_| true);
        assert!(frame(&ctx, false).contains(&ViewportCommand::Visible(true)));
    }

    #[test]
    fn reg_f1_a_close_from_outside_leaves_the_icon() {
        // Before the thread's state is even looked at, so it holds on any thread.
        assert_eq!(handle(std::ptr::null_mut(), WM_CLOSE, 0, 0), Some(0));
    }

    #[test]
    fn reg_f1_an_add_is_tried_again_for_about_a_minute() {
        let mut retry = Retry::default();
        for _ in 1..TRIES {
            assert!(retry.added(false));
        }
        assert!(!retry.added(false) && !retry.armed, "it gives up");
        retry.restart();
        assert!(retry.added(false));
        assert!(!retry.added(true) && !retry.armed, "and stops once the icon is up");
        assert!(u64::from(RETRY_EVERY_MS) * u64::from(TRIES) <= 60_000);
    }

    #[test]
    fn reg_f1_a_tick_queued_before_explorer_took_the_icon_does_nothing() {
        let mut retry = Retry::default();
        assert!(retry.added(false) && retry.armed, "the first add failed, so a tick will try again");
        // TaskbarCreated comes before the queued tick, and its add works.
        retry.restart();
        assert!(!retry.added(true));
        assert!(!retry.armed, "the late tick adds nothing and starts no new tries");
        assert_eq!(retry.tries, 1);
    }

    #[test]
    fn reg_f1_an_icon_without_version_4_is_taken_down_and_counts_as_not_added() {
        let run = |answers: &[(u32, bool)]| {
            let mut sent = Vec::new();
            let added = add(|message| {
                sent.push(message);
                answers.iter().find(|(asked, _)| *asked == message).is_none_or(|(_, ok)| *ok)
            });
            (added, sent)
        };
        assert_eq!(run(&[]), (true, vec![NIM_ADD, NIM_SETVERSION]));
        assert_eq!(run(&[(NIM_ADD, false)]), (false, vec![NIM_ADD]));
        assert_eq!(run(&[(NIM_SETVERSION, false)]), (false, vec![NIM_ADD, NIM_SETVERSION, NIM_DELETE]));
    }

    #[test]
    fn reg_f1_an_unregistered_taskbar_created_matches_nothing() {
        assert!(!is_taskbar_created(WM_NULL, 0));
        assert!(!is_taskbar_created(0xC123, 0));
        assert!(is_taskbar_created(0xC123, 0xC123));
        assert!(!is_taskbar_created(WM_NULL, 0xC123));
    }

    #[test]
    fn reg_f1_a_stalled_icon_thread_doesnt_hold_the_window_up() {
        let (made, window) = mpsc::sync_channel::<Option<isize>>(0);
        // Ready well past the wait, but ready, so a wait without a limit would take its window rather than hang.
        let late = std::thread::spawn(move || {
            std::thread::sleep(SET_UP_WAIT * 20);
            made.send(Some(1)).is_err()
        });
        assert_eq!(made_in_time(&window), None, "the window waited for a stalled thread");
        drop(window);
        // The thread, ready too late, learns that nobody took its window, and so puts no icon up.
        assert!(late.join().unwrap());
    }

    #[test]
    fn reg_f1_quit_is_the_windows_own_close() {
        let ctx = egui::Context::default();
        act(Action::Quit, &ctx, 42, |_| panic!("Quit shows nothing by itself"));
        let mut output = ctx.run_ui(Default::default(), |_| {});
        output.textures_delta.clear();
        assert!(output.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&ViewportCommand::Close));
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn reg_f1_the_icon_data_has_windows_layout() {
        // NOTIFYICONDATAW's size on 64-bit Windows, which Shell_NotifyIconW checks.
        assert_eq!(size_of::<NotifyIconData>(), 976);
    }
}
