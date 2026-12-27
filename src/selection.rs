//! Detects text selections anywhere on screen and captures the selected text.
//!
//! On Windows, a low-level mouse hook watches for a drag or double-click, sends
//! Ctrl+C to the foreground window, and restores the previous clipboard text.
//! On Linux (X11), XInput2 raw mouse events watch for drags and double-clicks,
//! reading the native X11 PRIMARY selection first (which also works in
//! terminals without sending Ctrl+C) and falling back to XTest Ctrl+C when an
//! application does not populate PRIMARY. Remote-desktop viewers that do not
//! share the clipboard fall back to screen OCR.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::window::Point;
use crate::{log, ocr};

#[derive(Clone, Copy, Debug)]
pub enum Gesture {
    Drag { from: Point, to: Point },
    DoubleClick { at: Point },
}

/// Process names (lower case) of remote-desktop and screen-viewer clients.
#[cfg(target_os = "windows")]
const REMOTE_APPS: &[&str] = &[
    "mstsc.exe",
    "msrdc.exe",
    "msrdcw.exe",
    "windows365.exe",
    "rdcman.exe",
    "vmconnect.exe",
    "todesk.exe",
    "teamviewer.exe",
    "anydesk.exe",
    "rustdesk.exe",
    "sunloginclient.exe",
    "awesun.exe",
    "vncviewer.exe",
    "tvnviewer.exe",
    "parsecd.exe",
    "wfica32.exe",
    "cdviewer.exe",
    "nxplayer.bin",
    "strwinclt.exe",
    "vmware.exe",
    "vmplayer.exe",
    "virtualboxvm.exe",
    "royalts.exe",
    "mremoteng.exe",
];

#[cfg(target_os = "linux")]
const REMOTE_APPS: &[&str] = &[
    "remmina",
    "xfreerdp",
    "wlfreerdp",
    "rdesktop",
    "rustdesk",
    "anydesk",
    "teamviewer",
    "todesk",
    "sunloginclient",
    "vncviewer",
    "xtigervncviewer",
    "tigervnc",
    "realvnc",
    "gvncviewer",
    "vinagre",
    "virt-viewer",
    "remote-viewer",
    "parsec",
    "parsecd",
    "wfica",
    "vmware",
    "vmplayer",
    "virtualbox",
    "virtualboxvm",
    "nxplayer.bin",
    "moonlight",
];

/// Button-down captures are requested here, so the hook never waits for pixels.
enum MouseEvent {
    Down { window: isize, point: Point, at: Instant },
    Up { gesture: Option<Gesture>, at: Instant },
}

static GESTURES: OnceLock<Sender<MouseEvent>> = OnceLock::new();

/// Starts watching for selections; `on_text` gets each newly selected text.
pub fn start(paused: Arc<AtomicBool>, on_text: impl Fn(String) + Send + 'static) {
    let (tx, rx) = mpsc::channel();
    GESTURES.set(tx).ok();
    thread::spawn(imp::hook_thread);
    thread::spawn(move || worker(rx, paused, on_text));
}

/// Pairs each release with its own timely baseline, including during debounce.
fn selection_event(
    event: MouseEvent,
    baseline: &mut Option<ocr::Baseline>,
    paused: bool,
    capture: impl FnOnce(isize, Point, Instant) -> Option<ocr::Baseline>,
) -> Option<(Gesture, Option<ocr::Baseline>)> {
    match event {
        MouseEvent::Down { window, point, at } => {
            *baseline = if paused { None } else { capture(window, point, at) };
            None
        }
        MouseEvent::Up { gesture, at } => {
            let before = baseline.take().filter(|b| b.ready_by(at));
            gesture.map(|g| (g, before))
        }
    }
}

fn needs_baseline(process: &str) -> bool {
    REMOTE_APPS.contains(&process) && !remote_clipboard_works(process)
}

fn worker(rx: Receiver<MouseEvent>, paused: Arc<AtomicBool>, on_text: impl Fn(String)) {
    imp::init_worker_thread();
    let mut last = String::new();
    let mut baseline = None;
    let mut press_state = imp::PressState::default();
    while let Ok(event) = rx.recv() {
        let Some((mut gesture, mut before)) =
            selection_event(event, &mut baseline, paused.load(Ordering::Relaxed), |window, point, at| {
                press_state.on_down();
                imp::baseline_for_press(window, point, at)
            })
        else {
            continue;
        };
        // Give the app a moment to finish updating its selection; a burst of
        // gestures (a triple-click) collapses into the latest one.
        thread::sleep(Duration::from_millis(30));
        while let Ok(event) = rx.try_recv() {
            if let Some(latest) =
                selection_event(event, &mut baseline, paused.load(Ordering::Relaxed), |window, point, at| {
                    press_state.on_down();
                    imp::baseline_for_press(window, point, at)
                })
            {
                (gesture, before) = latest;
            }
        }
        if paused.load(Ordering::Relaxed) {
            log!("gesture ignored: paused");
            continue;
        }
        // A panic here must not end the worker, or every later selection is lost.
        let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let Some(text) = imp::capture(gesture, before.as_ref(), &press_state) else { return };
            if text == last {
                log!("same text as last time, skipped");
                return;
            }
            last = text.clone();
            on_text(text);
        }));
        if handled.is_err() {
            log!("panic while handling a selection");
        }
    }
}

/// After this many misses in a row, a remote viewer's clipboard is not tried for
/// a while: each try waits 1.5 s, and sends Ctrl+C into the remote session.
const REMOTE_MISSES: u32 = 2;
const REMOTE_RETRY_AFTER: Duration = Duration::from_secs(300);

/// Per remote viewer: misses in a row, and when the last one happened.
fn remote_misses() -> &'static Mutex<HashMap<String, (u32, Instant)>> {
    static MISSES: OnceLock<Mutex<HashMap<String, (u32, Instant)>>> = OnceLock::new();
    MISSES.get_or_init(Default::default)
}

/// Whether to try the clipboard for this remote viewer (it shares the
/// clipboard, or hasn't been tried recently).
fn remote_clipboard_works(process: &str) -> bool {
    match remote_misses().lock().unwrap().get(process) {
        Some(&(misses, last)) => misses < REMOTE_MISSES || last.elapsed() > REMOTE_RETRY_AFTER,
        None => true,
    }
}

fn remote_clipboard_result(process: &str, worked: bool) {
    let mut misses = remote_misses().lock().unwrap();
    if worked {
        misses.remove(process);
    } else {
        let entry = misses.entry(process.to_string()).or_insert((0, Instant::now()));
        *entry = (entry.0 + 1, Instant::now());
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::sync::OnceLock;
    use std::thread;
    use std::time::{Duration, Instant};

    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        keybd_event, GetAsyncKeyState, GetDoubleClickTime, KEYEVENTF_KEYUP, VK_C, VK_CONTROL, VK_LWIN, VK_MENU,
        VK_RWIN, VK_SHIFT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetAncestor, GetClassNameW, GetCursorInfo, GetForegroundWindow, GetMessageW, GetSystemMetrics,
        GetWindowRect, LoadCursorW, SetWindowsHookExW, WindowFromPoint, CURSORINFO, GA_ROOT, IDC_SIZEALL, IDC_SIZENESW,
        IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, MSG, MSLLHOOKSTRUCT, SM_CXDOUBLECLK, SM_CYDOUBLECLK, WH_MOUSE_LL,
        WM_LBUTTONDOWN, WM_LBUTTONUP,
    };

    use super::{
        needs_baseline, remote_clipboard_result, remote_clipboard_works, Gesture, MouseEvent, GESTURES, REMOTE_APPS,
    };
    use crate::window::{window_pid, Point};
    use crate::{clipboard, log, ocr};

    /// Consoles treat Ctrl+C as "interrupt", so never send it there.
    const CONSOLE_CLASSES: &[&str] =
        &["ConsoleWindowClass", "CASCADIA_HOSTING_WINDOW_CLASS", "mintty", "VirtualConsoleClass"];

    /// Screenshot tools: dragging there draws a snip, it never selects text.
    const SKIP_APPS: &[&str] = &["screenclippinghost.exe", "snippingtool.exe", "screensketch.exe"];

    /// Standard dialog boxes (message boxes, task dialogs): Ctrl+C there copies the
    /// whole dialog ("[Window Title] ..."), selection or not, so only text boxes in
    /// them are copied from.
    const DIALOG_CLASS: &str = "#32770";

    #[derive(Default)]
    pub struct PressState;

    impl PressState {
        pub fn on_down(&mut self) {}
    }

    pub fn init_worker_thread() {
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }

    pub fn hook_thread() {
        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            if SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0).is_err() {
                log!("could not install the mouse hook");
                return;
            }
            // Low-level hooks are called on this thread, so it must pump messages.
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
        }
    }

    /// What the hook remembers between button events. Only touched on the hook thread.
    struct ClickState {
        down: Option<Point>,
        /// The press began on a resize/move handle, not on text.
        down_on_handle: bool,
        /// The window under the press and its rectangle then, to spot window drags.
        down_window: Option<(HWND, RECT)>,
        last_up: Option<(Point, Instant)>,
    }

    static mut CLICKS: ClickState = ClickState { down: None, down_on_handle: false, down_window: None, last_up: None };

    unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 {
            let pt = (*(lparam.0 as *const MSLLHOOKSTRUCT)).pt;
            let point = Point { x: pt.x, y: pt.y };
            let clicks = &mut *std::ptr::addr_of_mut!(CLICKS);
            match wparam.0 as u32 {
                WM_LBUTTONDOWN => {
                    let window = GetAncestor(WindowFromPoint(pt), GA_ROOT);
                    clicks.down = Some(point);
                    clicks.down_on_handle = on_handle_cursor();
                    clicks.down_window = Some((window, rect_of(window)));
                    if let Some(tx) = GESTURES.get() {
                        let _ = tx.send(MouseEvent::Down { window: window.0 as isize, point, at: Instant::now() });
                    }
                }
                WM_LBUTTONUP => {
                    let at = Instant::now();
                    let gesture = button_released(clicks, point);
                    if let Some(tx) = GESTURES.get() {
                        let _ = tx.send(MouseEvent::Up { gesture, at });
                    }
                }
                _ => {}
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }

    unsafe fn button_released(clicks: &mut ClickState, up: Point) -> Option<Gesture> {
        let down = clicks.down.take()?;
        let now = Instant::now();
        let (dx, dy) = (up.x - down.x, up.y - down.y);
        let is_double_click = clicks.last_up.is_some_and(|(p, t)| {
            now - t <= Duration::from_millis(GetDoubleClickTime() as u64)
                && (p.x - up.x).abs() <= GetSystemMetrics(SM_CXDOUBLECLK)
                && (p.y - up.y).abs() <= GetSystemMetrics(SM_CYDOUBLECLK)
        });
        clicks.last_up = Some((up, now));
        let gesture = if dx * dx + dy * dy >= 36 {
            Gesture::Drag { from: down, to: up }
        } else if is_double_click {
            Gesture::DoubleClick { at: up }
        } else {
            return None;
        };

        let moved_window = clicks.down_window.take().is_some_and(|(w, r)| rect_of(w) != r);
        if clicks.down_on_handle {
            log!("gesture ignored: started on a resize handle");
            None
        } else if moved_window {
            log!("gesture ignored: a window was moved or resized");
            None
        } else {
            Some(gesture)
        }
    }

    unsafe fn on_handle_cursor() -> bool {
        static HANDLES: OnceLock<Vec<isize>> = OnceLock::new();
        let handles = HANDLES.get_or_init(|| {
            [IDC_SIZEALL, IDC_SIZENS, IDC_SIZEWE, IDC_SIZENESW, IDC_SIZENWSE]
                .iter()
                .filter_map(|&id| LoadCursorW(None, id).ok().map(|c| c.0 as isize))
                .collect()
        });
        let mut info = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
        GetCursorInfo(&mut info).is_ok() && handles.contains(&(info.hCursor.0 as isize))
    }

    pub fn baseline_for_press(window: isize, point: Point, at: Instant) -> Option<ocr::Baseline> {
        let window = HWND(window as *mut _);
        if unsafe { process_name(window) }.is_some_and(|p| needs_baseline(&p)) {
            ocr::Baseline::capture(window, point, at)
        } else {
            None
        }
    }

    pub fn capture(gesture: Gesture, baseline: Option<&ocr::Baseline>, _press: &PressState) -> Option<String> {
        let start = match gesture {
            Gesture::Drag { from, .. } => from,
            Gesture::DoubleClick { at } => at,
        };
        let start_pt = POINT { x: start.x, y: start.y };
        unsafe {
            // Ignore clicks and drags on our own windows.
            let own = std::process::id();
            if window_pid(GetAncestor(WindowFromPoint(start_pt), GA_ROOT)) == own {
                return None;
            }
            let fg = GetForegroundWindow();
            if fg.is_invalid() || window_pid(fg) == own {
                log!("gesture ignored: no foreground app, or it is this one");
                return None;
            }
            let class = class_name(fg);
            let process = process_name(fg).unwrap_or_default();
            log!("{gesture:?} in {process} [{class}]");
            if CONSOLE_CLASSES.contains(&class.as_str()) || SKIP_APPS.contains(&process.as_str()) {
                log!("skipped: console or screenshot tool");
                return None;
            }
            if class == DIALOG_CLASS && !is_text_box(WindowFromPoint(start_pt)) {
                log!("skipped: a dialog box, and not on a text box");
                return None;
            }

            let remote = REMOTE_APPS.contains(&process.as_str());
            if !remote {
                let text = copy_selection(Duration::from_millis(450))?;
                log!("copied {} characters", text.chars().count());
                return Some(text);
            }
            if remote_clipboard_works(&process) {
                if let Some(text) = copy_selection(Duration::from_millis(1500)) {
                    log!("copied {} characters", text.chars().count());
                    remote_clipboard_result(&process, true);
                    return Some(text);
                }
                remote_clipboard_result(&process, false);
            } else {
                log!("{process}: the clipboard hasn't come back lately, reading the screen");
            }
            let text = ocr::read_selection(gesture, baseline);
            log!("OCR read {} characters", text.as_ref().map_or(0, |t| t.chars().count()));
            text
        }
    }

    fn copy_selection(timeout: Duration) -> Option<String> {
        if !wait_for_modifiers_released() {
            log!("no copy: a modifier key was still held");
            return None;
        }
        unsafe {
            let saved = clipboard::get_text();
            let seq = GetClipboardSequenceNumber();
            keybd_event(VK_CONTROL.0 as u8, 0, Default::default(), 0);
            keybd_event(VK_C.0 as u8, 0, Default::default(), 0);
            keybd_event(VK_C.0 as u8, 0, KEYEVENTF_KEYUP, 0);
            keybd_event(VK_CONTROL.0 as u8, 0, KEYEVENTF_KEYUP, 0);

            let deadline = Instant::now() + timeout;
            while GetClipboardSequenceNumber() == seq {
                if Instant::now() > deadline {
                    log!("no copy: the clipboard did not change (nothing selected?)");
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
            // Remote clients announce the data first and fetch it on demand; give them a moment.
            let text = (0..20).find_map(|_| {
                let text = clipboard::get_text();
                if text.is_none() {
                    thread::sleep(Duration::from_millis(10));
                }
                text
            });
            if let Some(saved) = saved {
                clipboard::set_text(&saved);
            }
            text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
        }
    }

    fn wait_for_modifiers_released() -> bool {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let held = [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
                .iter()
                .any(|k| unsafe { GetAsyncKeyState(k.0 as i32) } as u16 & 0x8000 != 0);
            if !held {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    unsafe fn rect_of(hwnd: HWND) -> RECT {
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        r
    }

    unsafe fn class_name(hwnd: HWND) -> String {
        let mut buf = [0u16; 128];
        let len = GetClassNameW(hwnd, &mut buf) as usize;
        String::from_utf16_lossy(&buf[..len])
    }

    unsafe fn is_text_box(hwnd: HWND) -> bool {
        let class = class_name(hwnd).to_lowercase();
        class == "edit" || class.starts_with("richedit")
    }

    unsafe fn process_name(hwnd: HWND) -> Option<String> {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, window_pid(hwnd)).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        ok.ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit('\\').next().map(str::to_lowercase)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;
    use std::thread;
    use std::time::{Duration, Instant};

    use x11rb::connection::Connection;
    use x11rb::protocol::xfixes::{self, SelectionEventMask};
    use x11rb::protocol::xinput::{self, EventMask as XiEventMask, XIEventMask};
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ConnectionExt, KeyButMask, MapState, Window, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
    };
    use x11rb::protocol::xtest;
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;

    use super::{
        needs_baseline, remote_clipboard_result, remote_clipboard_works, Gesture, MouseEvent, GESTURES, REMOTE_APPS,
    };
    use crate::window::{self, Area, Point};
    use crate::{clipboard, log, ocr};

    /// Terminals treat Ctrl+C as SIGINT, so never synthesize Ctrl+C there
    /// (they still work seamlessly via X11 PRIMARY selection).
    const CONSOLE_APPS: &[&str] = &[
        "gnome-terminal",
        "gnome-terminal-server",
        "xterm",
        "uxterm",
        "alacritty",
        "kitty",
        "wezterm",
        "wezterm-gui",
        "konsole",
        "tilix",
        "terminator",
        "urxvt",
        "rxvt",
        "st",
        "foot",
        "xfce4-terminal",
        "mate-terminal",
        "lxterminal",
        "sakura",
        "guake",
        "tilda",
        "hyper",
        "tabby",
        "rio",
        "ghostty",
        "yakuake",
        "qterminal",
        "deepin-terminal",
        "ptyxis",
    ];

    /// Screenshot tools: dragging draws a snip rather than selecting text.
    const SKIP_APPS: &[&str] =
        &["gnome-screenshot", "flameshot", "spectacle", "xfce4-screenshooter", "ksnip", "shutter", "scrot", "maim"];

    const DOUBLE_CLICK_MS: u64 = 500;
    const DOUBLE_CLICK_DIST: i32 = 6;

    static PRIMARY_SEQ: AtomicU64 = AtomicU64::new(0);
    static CLIPBOARD_SEQ: AtomicU64 = AtomicU64::new(0);
    static PRIMARY_SEQ_AT_DOWN: AtomicU64 = AtomicU64::new(0);

    #[derive(Default)]
    pub struct PressState {
        primary_before: Option<String>,
    }

    impl PressState {
        pub fn on_down(&mut self) {
            self.primary_before = clipboard::get_primary_text();
        }
    }

    struct QueryX11 {
        conn: RustConnection,
        root: Window,
        net_active_window: Atom,
        net_client_list_stacking: Atom,
        wm_class: Atom,
        ctrl_keycode: u8,
        c_keycode: u8,
    }

    fn query_x11() -> Option<&'static QueryX11> {
        static CONN: OnceLock<Option<QueryX11>> = OnceLock::new();
        CONN.get_or_init(|| {
            let (conn, screen_num) = RustConnection::connect(None).ok()?;
            let root = conn.setup().roots.get(screen_num)?.root;
            let intern = |name: &[u8]| conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom);
            let net_active_window = intern(b"_NET_ACTIVE_WINDOW")?;
            let net_client_list_stacking = intern(b"_NET_CLIENT_LIST_STACKING")?;
            let wm_class = intern(b"WM_CLASS")?;
            let ctrl_keycode = keysym_to_keycode(&conn, 0xFFE3).unwrap_or(37); // XK_Control_L
            let c_keycode = keysym_to_keycode(&conn, 0x0063).unwrap_or(54); // XK_c
            Some(QueryX11 {
                conn,
                root,
                net_active_window,
                net_client_list_stacking,
                wm_class,
                ctrl_keycode,
                c_keycode,
            })
        })
        .as_ref()
    }

    fn keysym_to_keycode(conn: &RustConnection, target_keysym: u32) -> Option<u8> {
        let min_kc = conn.setup().min_keycode;
        let max_kc = conn.setup().max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let reply = conn.get_keyboard_mapping(min_kc, count).ok()?.reply().ok()?;
        let per = reply.keysyms_per_keycode as usize;
        if per == 0 {
            return None;
        }
        for (idx, chunk) in reply.keysyms.chunks(per).enumerate() {
            if chunk.contains(&target_keysym) {
                return Some(min_kc.saturating_add(idx as u8));
            }
        }
        None
    }

    pub fn init_worker_thread() {}

    pub fn hook_thread() {
        let Ok((conn, screen_num)) = RustConnection::connect(None) else {
            log!("X11 unavailable: global selection monitor disabled");
            return;
        };
        let Some(root) = conn.setup().roots.get(screen_num).map(|s| s.root) else { return };

        let Some(xi_ver) = xinput::xi_query_version(&conn, 2, 2).ok().and_then(|c| c.reply().ok()) else {
            log!("XInput2 unavailable: global selection monitor disabled");
            return;
        };
        let mask = XiEventMask {
            deviceid: u16::from(xinput::Device::ALL_MASTER),
            mask: vec![XIEventMask::RAW_BUTTON_PRESS | XIEventMask::RAW_BUTTON_RELEASE],
        };
        match xinput::xi_select_events(&conn, root, &[mask]) {
            Ok(cookie) => {
                if let Err(e) = cookie.check() {
                    log!("XInput2 select_events rejected: {e:?}");
                    return;
                }
            }
            Err(e) => {
                log!("could not send XInput2 select_events: {e}");
                return;
            }
        }

        let atom_primary: Atom = AtomEnum::PRIMARY.into();
        let atom_clipboard = conn
            .intern_atom(false, b"CLIPBOARD")
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
            .unwrap_or(0);
        let mut xfixes_active = false;
        if xfixes::query_version(&conn, 5, 0).ok().and_then(|c| c.reply().ok()).is_some() {
            let p_ok = xfixes::select_selection_input(&conn, root, atom_primary, SelectionEventMask::SET_SELECTION_OWNER)
                .ok()
                .is_some_and(|c| c.check().is_ok());
            if atom_clipboard != 0 {
                let _ = xfixes::select_selection_input(
                    &conn,
                    root,
                    atom_clipboard,
                    SelectionEventMask::SET_SELECTION_OWNER,
                )
                .ok()
                .map(|c| c.check());
            }
            xfixes_active = p_ok;
        }
        let _ = conn.flush();
        log!("X11 selection hook ready (XI {}.{}, xfixes={xfixes_active})", xi_ver.major_version, xi_ver.minor_version);

        let mut down: Option<Point> = None;
        let mut down_window: Option<(Window, Area)> = None;
        let mut last_up: Option<(Point, Instant)> = None;

        loop {
            let Ok(event) = conn.wait_for_event() else {
                log!("X11 event connection closed");
                return;
            };
            match event {
                Event::XfixesSelectionNotify(ev) => {
                    if ev.selection == atom_primary {
                        PRIMARY_SEQ.fetch_add(1, Ordering::SeqCst);
                    } else if ev.selection == atom_clipboard {
                        CLIPBOARD_SEQ.fetch_add(1, Ordering::SeqCst);
                    }
                }
                Event::XinputRawButtonPress(ev) if ev.detail == 1 => {
                    if pointer_on_own_window(&conn, root, std::process::id()) {
                        down = None;
                        down_window = None;
                        continue;
                    }
                    let point = pointer_pos(&conn, root);
                    let win = top_window_at(point);
                    down = Some(point);
                    down_window = win.map(|w| (w, window::window_rect(w)));
                    PRIMARY_SEQ_AT_DOWN.store(PRIMARY_SEQ.load(Ordering::SeqCst), Ordering::SeqCst);
                    if let Some(tx) = GESTURES.get() {
                        let _ = tx.send(MouseEvent::Down {
                            window: win.unwrap_or(0) as isize,
                            point,
                            at: Instant::now(),
                        });
                    }
                }
                Event::XinputRawButtonRelease(ev) if ev.detail == 1 => {
                    let at = Instant::now();
                    let up = pointer_pos(&conn, root);
                    let gesture = button_released(&mut down, &mut down_window, &mut last_up, up, at);
                    if let Some(tx) = GESTURES.get() {
                        let _ = tx.send(MouseEvent::Up { gesture, at });
                    }
                }
                Event::Error(err) => {
                    log!("X11 hook error: {err:?}");
                }
                _ => {}
            }
        }
    }

    fn pointer_pos(conn: &RustConnection, root: Window) -> Point {
        conn.query_pointer(root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| Point { x: r.root_x as i32, y: r.root_y as i32 })
            .unwrap_or_default()
    }

    fn button_released(
        down_slot: &mut Option<Point>,
        down_window: &mut Option<(Window, Area)>,
        last_up: &mut Option<(Point, Instant)>,
        up: Point,
        now: Instant,
    ) -> Option<Gesture> {
        let down = down_slot.take()?;
        let (dx, dy) = (up.x - down.x, up.y - down.y);
        let is_double_click = last_up.is_some_and(|(p, t)| {
            now.saturating_duration_since(t) <= Duration::from_millis(DOUBLE_CLICK_MS)
                && (p.x - up.x).abs() <= DOUBLE_CLICK_DIST
                && (p.y - up.y).abs() <= DOUBLE_CLICK_DIST
        });
        *last_up = Some((up, now));
        let gesture = if dx * dx + dy * dy >= 36 {
            Gesture::Drag { from: down, to: up }
        } else if is_double_click {
            Gesture::DoubleClick { at: up }
        } else {
            return None;
        };

        let moved_window = down_window.take().is_some_and(|(w, r)| window::window_rect(w) != r);
        if moved_window {
            log!("gesture ignored: a window was moved or resized");
            None
        } else {
            Some(gesture)
        }
    }

    pub fn baseline_for_press(window: isize, point: Point, at: Instant) -> Option<ocr::Baseline> {
        let win = window as u32;
        if win != 0 && process_name(win).is_some_and(|p| needs_baseline(&p)) {
            ocr::Baseline::capture(win, point, at)
        } else {
            None
        }
    }

    pub fn capture(gesture: Gesture, baseline: Option<&ocr::Baseline>, press: &PressState) -> Option<String> {
        let start = match gesture {
            Gesture::Drag { from, .. } => from,
            Gesture::DoubleClick { at } => at,
        };
        let own = std::process::id();
        if top_window_at(start).is_some_and(|w| window::window_pid(w) == own) {
            return None;
        }
        let fg = active_window()?;
        if fg == 0 || window::window_pid(fg) == own {
            log!("gesture ignored: no foreground app, or it is this one");
            return None;
        }
        let class = window_class(fg);
        let process = process_name(fg).unwrap_or_else(|| class.clone());
        log!("{gesture:?} in {process} [{class}]");
        if SKIP_APPS.iter().any(|&a| process == a || class == a) {
            log!("skipped: screenshot tool");
            return None;
        }

        // First try X11 PRIMARY selection: fast, non-invasive, and works in
        // terminals without sending Ctrl+C.
        if let Some(text) = read_primary_if_changed(press.primary_before.as_deref()) {
            log!("captured {} characters from PRIMARY", text.chars().count());
            return Some(text);
        }

        if CONSOLE_APPS.iter().any(|&a| process == a || class == a) {
            log!("skipped Ctrl+C: terminal emulator");
            return None;
        }

        let remote = REMOTE_APPS.iter().any(|&a| process == a || class == a);
        if !remote {
            let text = copy_selection(Duration::from_millis(450))?;
            log!("copied {} characters", text.chars().count());
            return Some(text);
        }
        if remote_clipboard_works(&process) {
            if let Some(text) = copy_selection(Duration::from_millis(1500)) {
                log!("copied {} characters", text.chars().count());
                remote_clipboard_result(&process, true);
                return Some(text);
            }
            remote_clipboard_result(&process, false);
        } else {
            log!("{process}: the clipboard hasn't come back lately, reading the screen");
        }
        let text = ocr::read_selection(gesture, baseline);
        log!("OCR read {} characters", text.as_ref().map_or(0, |t| t.chars().count()));
        text
    }

    fn read_primary_if_changed(before: Option<&str>) -> Option<String> {
        let down_seq = PRIMARY_SEQ_AT_DOWN.load(Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_millis(100);
        let mut seq_changed = PRIMARY_SEQ.load(Ordering::SeqCst) != down_seq;
        while !seq_changed && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
            seq_changed = PRIMARY_SEQ.load(Ordering::SeqCst) != down_seq;
        }
        let text = clipboard::get_primary_text()?.trim().to_string();
        if text.is_empty() {
            return None;
        }
        if seq_changed || before.map(str::trim) != Some(text.as_str()) {
            Some(text)
        } else {
            None
        }
    }

    fn copy_selection(timeout: Duration) -> Option<String> {
        let x = query_x11()?;
        if !wait_for_modifiers_released(x) {
            log!("no copy: a modifier key was still held");
            return None;
        }
        let saved = clipboard::get_text();
        let seq = CLIPBOARD_SEQ.load(Ordering::SeqCst);
        let _ = xtest::fake_input(&x.conn, KEY_PRESS_EVENT, x.ctrl_keycode, 0, x.root, 0, 0, 0);
        let _ = xtest::fake_input(&x.conn, KEY_PRESS_EVENT, x.c_keycode, 0, x.root, 0, 0, 0);
        let _ = xtest::fake_input(&x.conn, KEY_RELEASE_EVENT, x.c_keycode, 0, x.root, 0, 0, 0);
        let _ = xtest::fake_input(&x.conn, KEY_RELEASE_EVENT, x.ctrl_keycode, 0, x.root, 0, 0, 0);
        let _ = x.conn.flush();

        let deadline = Instant::now() + timeout;
        while CLIPBOARD_SEQ.load(Ordering::SeqCst) == seq {
            if Instant::now() > deadline {
                log!("no copy: the clipboard did not change (nothing selected?)");
                return None;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let text = (0..20).find_map(|_| {
            let text = clipboard::get_text();
            if text.is_none() {
                thread::sleep(Duration::from_millis(10));
            }
            text
        });
        if let Some(saved) = saved {
            clipboard::set_text(&saved);
        }
        text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
    }

    fn wait_for_modifiers_released(x: &QueryX11) -> bool {
        let mods = KeyButMask::SHIFT | KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4;
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let held = x
                .conn
                .query_pointer(x.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| r.mask.intersects(mods));
            if !held {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn active_window() -> Option<Window> {
        let x = query_x11()?;
        x.conn
            .get_property(false, x.root, x.net_active_window, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
    }

    fn pointer_on_own_window(conn: &RustConnection, root: Window, own_pid: u32) -> bool {
        let mut current = root;
        for _ in 0..16 {
            let Some(reply) = conn.query_pointer(current).ok().and_then(|c| c.reply().ok()) else {
                break;
            };
            let child = reply.child;
            if child == 0 {
                break;
            }
            if window::window_pid(child) == own_pid {
                return true;
            }
            current = child;
        }
        false
    }

    fn top_window_at(point: Point) -> Option<Window> {
        let x = query_x11()?;
        let reply = x
            .conn
            .get_property(false, x.root, x.net_client_list_stacking, AtomEnum::WINDOW, 0, 1024)
            .ok()?
            .reply()
            .ok()?;
        let windows: Vec<Window> = reply.value32()?.collect();
        for &w in windows.iter().rev() {
            let visible = x
                .conn
                .get_window_attributes(w)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|a| a.map_state == MapState::VIEWABLE);
            if !visible {
                continue;
            }
            let r = window::window_rect(w);
            if point.x >= r.left && point.x < r.right && point.y >= r.top && point.y < r.bottom {
                return Some(w);
            }
        }
        None
    }

    fn window_class(win: Window) -> String {
        let Some(x) = query_x11() else { return String::new() };
        let Some(reply) = x
            .conn
            .get_property(false, win, x.wm_class, AtomEnum::STRING, 0, 128)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return String::new();
        };
        let mut parts = reply.value.split(|&b| b == 0).filter(|s| !s.is_empty());
        let instance = parts.next().map(|s| String::from_utf8_lossy(s).to_lowercase());
        let class = parts.next().map(|s| String::from_utf8_lossy(s).to_lowercase());
        class.or(instance).unwrap_or_default()
    }

    fn process_name(win: Window) -> Option<String> {
        let pid = window::window_pid(win);
        if pid == 0 {
            return None;
        }
        std::fs::read_to_string(format!("/proc/{pid}/comm")).ok().map(|s| s.trim().to_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_event_pairs_down_and_up_during_debounce() {
        let pressed = Instant::now();
        let point = Point { x: 15, y: 20 };
        let mut baseline = None;
        let first_ready = pressed + Duration::from_millis(1);
        let second_ready = pressed + Duration::from_millis(11);
        let down = MouseEvent::Down { window: 7, point, at: pressed };
        assert!(selection_event(down, &mut baseline, false, |window, at, time| {
            assert_eq!(window, 7);
            assert_eq!(at, point);
            assert_eq!(time, pressed);
            Some(ocr::Baseline::for_test(first_ready))
        })
        .is_none());
        let first = selection_event(
            MouseEvent::Up {
                gesture: Some(Gesture::Drag { from: point, to: Point { x: 185, y: 20 } }),
                at: pressed + Duration::from_millis(5),
            },
            &mut baseline,
            false,
            |_, _, _| panic!("a release must not capture"),
        )
        .expect("first release");
        assert!(baseline.is_none());

        // A new press during debounce must not replace the completed gesture's baseline.
        selection_event(
            MouseEvent::Down { window: 7, point, at: pressed + Duration::from_millis(10) },
            &mut baseline,
            false,
            |_, _, _| Some(ocr::Baseline::for_test(second_ready)),
        );
        assert!(first.1.as_ref().is_some_and(|b| b.ready_by(first_ready)));
        assert!(!baseline.as_ref().expect("pending second press").ready_by(first_ready));
        let second = selection_event(
            MouseEvent::Up {
                gesture: Some(Gesture::DoubleClick { at: point }),
                at: pressed + Duration::from_millis(15),
            },
            &mut baseline,
            false,
            |_, _, _| panic!("a release must not capture"),
        )
        .expect("second release");
        assert!(matches!(second.0, Gesture::DoubleClick { .. }));
        assert!(second.1.as_ref().is_some_and(|b| b.ready_by(second_ready) && !b.ready_by(first_ready)));
        assert!(baseline.is_none());
    }

    #[test]
    fn selection_event_discards_unpaired_or_late_baselines() {
        let pressed = Instant::now();
        let point = Point { x: 15, y: 20 };
        let mut baseline = Some(ocr::Baseline::for_test(pressed));
        assert!(selection_event(
            MouseEvent::Up { gesture: None, at: pressed },
            &mut baseline,
            false,
            |_, _, _| panic!("a release must not capture"),
        )
        .is_none());
        assert!(baseline.is_none());
        baseline = Some(ocr::Baseline::for_test(pressed + Duration::from_millis(1)));
        let late = selection_event(
            MouseEvent::Up { gesture: Some(Gesture::DoubleClick { at: point }), at: pressed },
            &mut baseline,
            false,
            |_, _, _| panic!("a release must not capture"),
        )
        .expect("gesture survives a late baseline");
        assert!(late.1.is_none());
        assert!(baseline.is_none());
        baseline = Some(ocr::Baseline::for_test(pressed));
        selection_event(MouseEvent::Down { window: 7, point, at: pressed }, &mut baseline, false, |_, _, _| None);
        let missing = selection_event(
            MouseEvent::Up { gesture: Some(Gesture::DoubleClick { at: point }), at: pressed },
            &mut baseline,
            false,
            |_, _, _| panic!("a release must not capture"),
        )
        .expect("gesture survives a failed capture");
        assert!(missing.1.is_none());
        baseline = Some(ocr::Baseline::for_test(pressed));
        selection_event(MouseEvent::Down { window: 7, point, at: pressed }, &mut baseline, true, |_, _, _| {
            panic!("a paused press must not capture")
        });
        assert!(baseline.is_none());
    }

    #[test]
    fn baseline_skips_working_clipboards_and_local_apps() {
        let remote = REMOTE_APPS[0];
        for process in [remote, "notepad.exe"] {
            remote_clipboard_result(process, true);
            assert!(!needs_baseline(process));
            remote_clipboard_result(process, false);
            assert!(!needs_baseline(process));
            remote_clipboard_result(process, false);
            assert_eq!(needs_baseline(process), process == remote);
            remote_clipboard_result(process, true);
            assert!(!needs_baseline(process));
        }
    }
}
