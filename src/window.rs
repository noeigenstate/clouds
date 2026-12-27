//! Platform details of the cloud window: no taskbar button, never steals focus,
//! clipped to the cloud's shape, stays on screen, remembers its position.

use crate::settings::data_file;

pub const GL_FALLBACK: &str = "XIAOBAIYUN_GL_FALLBACK";

/// A point in physical screen pixels.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

/// A rectangle in physical screen pixels.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[cfg(target_os = "windows")]
mod imp {
    use std::cell::Cell;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};
    use windows::Win32::Graphics::Gdi::{
        CombineRgn, CreateRectRgn, DeleteObject, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, SetWindowRgn,
        HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY, RGN_OR,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetWindow, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
        SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, GW_HWNDPREV, HWND_TOPMOST, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    };

    use super::{Area, GL_FALLBACK};

    pub type WindowHandle = HWND;

    impl From<RECT> for Area {
        fn from(r: RECT) -> Self {
            Area { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
        }
    }

    pub fn wants_direct_composition() -> bool {
        std::env::var_os("SLINT_BACKEND").is_none() && std::env::var_os(GL_FALLBACK).is_none()
    }

    /// Present premultiplied alpha through DirectComposition instead of WGL, whose
    /// window alpha is ignored by some Windows 11 drivers (including AMD over RDP).
    pub fn init_renderer() -> Result<(), slint::PlatformError> {
        use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;

        let direct_composition = wants_direct_composition();
        let backend = slint::BackendSelector::new().with_winit_window_attributes_hook(move |attributes| {
            // ShowWindow must not activate while winit rewrites the HUD's styles.
            // Settings request focus explicitly through bring_to_front instead.
            attributes.with_active(false).with_no_redirection_bitmap(direct_composition)
        });
        // Keep explicit renderer overrides for diagnostics and older, GL-only GPUs.
        if std::env::var_os("SLINT_BACKEND").is_some() {
            return backend.select();
        }
        let renderer = if direct_composition {
            // WGPU's default HWND swap chain is opaque. A visual supports premultiplied
            // alpha; no redirection bitmap is needed behind the composition visual.
            // Set these before Slint probes adapters, while startup is single-threaded.
            std::env::set_var("WGPU_BACKEND", "dx12");
            std::env::set_var("WGPU_DX12_PRESENTATION_SYSTEM", "Visual");
            "femtovg-wgpu"
        } else {
            "femtovg"
        };
        backend.backend_name("winit".into()).renderer_name(renderer.into()).select()
    }

    pub fn handle(window: &slint::Window) -> Option<WindowHandle> {
        match window.window_handle().window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
            _ => None,
        }
    }

    /// Tool window (no taskbar/Alt-Tab entry) that is never activated, so clicking
    /// the cloud leaves the focus, and the selection, in the app you were using.
    pub fn make_floating(hwnd: WindowHandle) {
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let ex = (ex | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) & !WS_EX_APPWINDOW.0;
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex as isize);
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED;
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
        }
    }

    /// Hides the window from the screen (or shows it again) while it stays open and
    /// keeps rendering: DWM just doesn't compose it.
    pub fn cloak(hwnd: WindowHandle, cloaked: bool) {
        let value = BOOL::from(cloaked);
        unsafe {
            let size = std::mem::size_of::<BOOL>() as u32;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_CLOAK, &value as *const BOOL as *const _, size);
        }
    }

    /// Puts the window back in front when another app's window covers it:
    /// full-screen apps such as Remote Desktop are always-on-top too, and cover the
    /// cloud whenever they're activated. Tool windows (tooltips, menus) and our own
    /// settings window may stay in front of it.
    pub fn stay_on_top(hwnd: WindowHandle) {
        let cloud = window_rect(hwnd);
        unsafe {
            let mut above = GetWindow(hwnd, GW_HWNDPREV);
            while let Ok(w) = above {
                let r = window_rect(w);
                let overlaps =
                    r.left < cloud.right && cloud.left < r.right && r.top < cloud.bottom && cloud.top < r.bottom;
                let tool = GetWindowLongPtrW(w, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
                if overlaps && !tool && IsWindowVisible(w).as_bool() && window_pid(w) != std::process::id() {
                    let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                    return;
                }
                above = GetWindow(w, GW_HWNDPREV);
            }
        }
    }

    pub unsafe fn window_pid(hwnd: WindowHandle) -> u32 {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        pid
    }

    pub fn window_rect(hwnd: WindowHandle) -> Area {
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(hwnd, &mut r);
        }
        r.into()
    }

    /// Work area (screen minus taskbar) of the monitor showing the window.
    pub fn work_area(hwnd: WindowHandle) -> Area {
        unsafe { monitor_work_area(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)) }
    }

    pub fn primary_work_area() -> Area {
        unsafe { monitor_work_area(MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY)) }
    }

    unsafe fn monitor_work_area(monitor: HMONITOR) -> Area {
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut info);
        info.rcWork.into()
    }

    /// Clips the window to the cloud's shape, given as rectangles in logical pixels
    /// (`[left, top, right, bottom]`). The composition visual supplies per-pixel
    /// transparency; the region lets clicks next to the cloud reach the apps behind it.
    pub fn set_region(hwnd: WindowHandle, rects: &[[i32; 4]], scale: f32) {
        let px = |v: i32| (v as f32 * scale).round() as i32;
        unsafe {
            let region = CreateRectRgn(0, 0, 0, 0);
            for &[left, top, right, bottom] in rects {
                let part = CreateRectRgn(px(left), px(top), px(right), px(bottom));
                CombineRgn(Some(region), Some(region), Some(part), RGN_OR);
                let _ = DeleteObject(part.into());
            }
            // On success the system owns the region.
            if SetWindowRgn(hwnd, Some(region), true) == 0 {
                let _ = DeleteObject(region.into());
            }
        }
    }

    /// Gives the window keyboard focus (the settings window needs typing).
    pub fn bring_to_front(hwnd: WindowHandle) {
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
    }

    pub fn left_button_down() -> bool {
        unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000 != 0 }
    }

    pub fn move_to(hwnd: WindowHandle, x: i32, y: i32) {
        unsafe {
            let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    /// Moves a window with the mouse. It follows the cursor's screen position, not
    /// offsets measured inside the moving window, so it neither lags nor jitters.
    #[derive(Default)]
    pub struct Drag {
        /// Cursor and window top-left when the button went down.
        start: Cell<Option<(POINT, POINT)>>,
    }

    impl Drag {
        pub fn start(&self, hwnd: WindowHandle) {
            let rect = window_rect(hwnd);
            self.start.set(Some((cursor(), POINT { x: rect.left, y: rect.top })));
        }

        pub fn follow(&self, hwnd: WindowHandle) {
            if let Some((cursor0, window0)) = self.start.get() {
                let now = cursor();
                move_to(hwnd, window0.x + now.x - cursor0.x, window0.y + now.y - cursor0.y);
            }
        }
    }

    fn cursor() -> POINT {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        p
    }

    pub fn point_on_screen(x: i32, y: i32) -> bool {
        let probe = POINT { x, y };
        unsafe { !MonitorFromPoint(probe, MONITOR_DEFAULTTONULL).is_invalid() }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::cell::Cell;
    use std::sync::OnceLock;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use x11rb::connection::Connection;
    use x11rb::protocol::randr;
    use x11rb::protocol::shape;
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ClientMessageEvent, ClipOrdering, ConfigureWindowAux, ConnectionExt, EventMask, KeyButMask,
        MapState, PropMode, Rectangle, StackMode, Window, CLIENT_MESSAGE_EVENT,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as WrapperExt;

    use super::{Area, Point};

    /// X11 Window ID (0 when running under a non-X11 backend such as Wayland).
    pub type WindowHandle = u32;

    struct Atoms {
        wm_hints: Atom,
        net_wm_user_time: Atom,
        net_wm_window_type: Atom,
        net_wm_window_type_utility: Atom,
        net_wm_state: Atom,
        net_wm_state_above: Atom,
        net_wm_state_sticky: Atom,
        net_wm_state_skip_taskbar: Atom,
        net_wm_state_skip_pager: Atom,
        net_wm_state_demands_attention: Atom,
        net_wm_window_opacity: Atom,
        net_active_window: Atom,
        net_client_list_stacking: Atom,
        net_workarea: Atom,
        net_wm_pid: Atom,
    }

    struct X11 {
        conn: RustConnection,
        root: Window,
        atoms: Atoms,
    }

    fn x11() -> Option<&'static X11> {
        static X11_CONN: OnceLock<Option<X11>> = OnceLock::new();
        X11_CONN
            .get_or_init(|| {
                let (conn, screen_num) = RustConnection::connect(None).ok()?;
                let root = conn.setup().roots.get(screen_num)?.root;
                let intern = |name: &[u8]| conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom);
                let atoms = Atoms {
                    wm_hints: intern(b"WM_HINTS")?,
                    net_wm_user_time: intern(b"_NET_WM_USER_TIME")?,
                    net_wm_window_type: intern(b"_NET_WM_WINDOW_TYPE")?,
                    net_wm_window_type_utility: intern(b"_NET_WM_WINDOW_TYPE_UTILITY")?,
                    net_wm_state: intern(b"_NET_WM_STATE")?,
                    net_wm_state_above: intern(b"_NET_WM_STATE_ABOVE")?,
                    net_wm_state_sticky: intern(b"_NET_WM_STATE_STICKY")?,
                    net_wm_state_skip_taskbar: intern(b"_NET_WM_STATE_SKIP_TASKBAR")?,
                    net_wm_state_skip_pager: intern(b"_NET_WM_STATE_SKIP_PAGER")?,
                    net_wm_state_demands_attention: intern(b"_NET_WM_STATE_DEMANDS_ATTENTION")?,
                    net_wm_window_opacity: intern(b"_NET_WM_WINDOW_OPACITY")?,
                    net_active_window: intern(b"_NET_ACTIVE_WINDOW")?,
                    net_client_list_stacking: intern(b"_NET_CLIENT_LIST_STACKING")?,
                    net_workarea: intern(b"_NET_WORKAREA")?,
                    net_wm_pid: intern(b"_NET_WM_PID")?,
                };
                Some(X11 { conn, root, atoms })
            })
            .as_ref()
    }

    pub fn wants_direct_composition() -> bool {
        false
    }

    pub fn init_renderer() -> Result<(), slint::PlatformError> {
        let backend = slint::BackendSelector::new().with_winit_window_attributes_hook(|attributes| {
            // Do not request focus when mapping the HUD; SettingsWindow asks
            // for focus explicitly through bring_to_front.
            attributes.with_active(false)
        });
        if std::env::var_os("SLINT_BACKEND").is_some() {
            return backend.select();
        }
        backend.backend_name("winit".into()).renderer_name("femtovg".into()).select()
    }

    pub fn handle(window: &slint::Window) -> Option<WindowHandle> {
        match window.window_handle().window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(h) => Some(h.window as u32),
            RawWindowHandle::Xcb(h) => Some(h.window.get()),
            RawWindowHandle::Wayland(_) => Some(0),
            _ => None,
        }
    }

    /// Utility window (no taskbar/pager entry, never takes keyboard focus,
    /// always on top across workspaces) so clicking the cloud preserves the
    /// foreground app's focus and selection.
    pub fn make_floating(win: WindowHandle) {
        if win == 0 {
            return;
        }
        let Some(x) = x11() else { return };

        // ICCCM WM_HINTS: set InputHint = False so clicking never steals focus.
        let mut hints = [0u32; 9];
        if let Ok(cookie) = x.conn.get_property(false, win, x.atoms.wm_hints, x.atoms.wm_hints, 0, 9) {
            if let Ok(reply) = cookie.reply() {
                if let Some(vals) = reply.value32() {
                    for (slot, val) in hints.iter_mut().zip(vals) {
                        *slot = val;
                    }
                }
            }
        }
        hints[0] |= 1; // InputHint
        hints[1] = 0; // input = False
        let _ = x.conn.change_property32(PropMode::REPLACE, win, x.atoms.wm_hints, x.atoms.wm_hints, &hints);

        // Prevent focus on initial map under EWMH window managers.
        let _ = x.conn.change_property32(
            PropMode::REPLACE,
            win,
            x.atoms.net_wm_user_time,
            AtomEnum::CARDINAL,
            &[0],
        );

        let _ = x.conn.change_property32(
            PropMode::REPLACE,
            win,
            x.atoms.net_wm_window_type,
            AtomEnum::ATOM,
            &[x.atoms.net_wm_window_type_utility],
        );

        let states = [
            x.atoms.net_wm_state_above,
            x.atoms.net_wm_state_sticky,
            x.atoms.net_wm_state_skip_taskbar,
            x.atoms.net_wm_state_skip_pager,
        ];
        let _ = x.conn.change_property32(PropMode::REPLACE, win, x.atoms.net_wm_state, AtomEnum::ATOM, &states);

        // Send EWMH client messages too in case the window is already mapped.
        send_wm_state(x, win, 1, x.atoms.net_wm_state_above, x.atoms.net_wm_state_sticky);
        send_wm_state(x, win, 1, x.atoms.net_wm_state_skip_taskbar, x.atoms.net_wm_state_skip_pager);
        send_wm_state(x, win, 0, x.atoms.net_wm_state_demands_attention, 0);
        let _ = x.conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        let _ = x.conn.flush();
    }

    fn send_wm_state(x: &X11, win: Window, action: u32, atom1: Atom, atom2: Atom) {
        let ev = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: win,
            type_: x.atoms.net_wm_state,
            data: [action, atom1, atom2, 1, 0].into(),
        };
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = x.conn.send_event(false, x.root, mask, ev);
    }

    /// Hides the window visually during startup before the first frames render.
    pub fn cloak(win: WindowHandle, cloaked: bool) {
        if win == 0 {
            return;
        }
        let Some(x) = x11() else { return };
        if cloaked {
            let _ = x.conn.change_property32(
                PropMode::REPLACE,
                win,
                x.atoms.net_wm_window_opacity,
                AtomEnum::CARDINAL,
                &[0],
            );
        } else {
            let _ = x.conn.delete_property(win, x.atoms.net_wm_window_opacity);
        }
        let _ = x.conn.flush();
    }

    /// Re-raises the cloud when another app's overlapping window rises above it.
    pub fn stay_on_top(win: WindowHandle) {
        if win == 0 {
            return;
        }
        let Some(x) = x11() else { return };
        let cloud = window_rect(win);
        let own_pid = std::process::id();
        let Ok(cookie) = x.conn.get_property(
            false,
            x.root,
            x.atoms.net_client_list_stacking,
            AtomEnum::WINDOW,
            0,
            1024,
        ) else {
            return;
        };
        let Ok(reply) = cookie.reply() else { return };
        let Some(list) = reply.value32() else { return };
        let windows: Vec<Window> = list.collect();
        let Some(pos) = windows.iter().position(|&w| w == win) else { return };
        for &above in &windows[pos + 1..] {
            if window_pid(above) == own_pid {
                continue;
            }
            let visible = x
                .conn
                .get_window_attributes(above)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|a| a.map_state == MapState::VIEWABLE);
            if !visible {
                continue;
            }
            let r = window_rect(above);
            let overlaps = r.left < cloud.right && cloud.left < r.right && r.top < cloud.bottom && cloud.top < r.bottom;
            if overlaps {
                send_wm_state(x, win, 1, x.atoms.net_wm_state_above, 0);
                let _ = x.conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
                let _ = x.conn.flush();
                return;
            }
        }
    }

    pub fn window_pid(win: Window) -> u32 {
        if win == 0 {
            return 0;
        }
        let Some(x) = x11() else { return 0 };
        x.conn
            .get_property(false, win, x.atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32()?.next())
            .unwrap_or(0)
    }

    pub fn window_rect(win: WindowHandle) -> Area {
        if win == 0 {
            return Area::default();
        }
        let Some(x) = x11() else { return Area::default() };
        let Some(geom) = x.conn.get_geometry(win).ok().and_then(|c| c.reply().ok()) else {
            return Area::default();
        };
        let Some(coords) = x.conn.translate_coordinates(win, x.root, 0, 0).ok().and_then(|c| c.reply().ok())
        else {
            return Area::default();
        };
        Area {
            left: coords.dst_x as i32,
            top: coords.dst_y as i32,
            right: coords.dst_x as i32 + geom.width as i32,
            bottom: coords.dst_y as i32 + geom.height as i32,
        }
    }

    fn monitors() -> Vec<(Area, bool)> {
        let Some(x) = x11() else { return Vec::new() };
        if let Ok(cookie) = randr::get_monitors(&x.conn, x.root, true) {
            if let Ok(reply) = cookie.reply() {
                let list: Vec<(Area, bool)> = reply
                    .monitors
                    .into_iter()
                    .map(|m| {
                        let area = Area {
                            left: m.x as i32,
                            top: m.y as i32,
                            right: m.x as i32 + m.width as i32,
                            bottom: m.y as i32 + m.height as i32,
                        };
                        (area, m.primary)
                    })
                    .collect();
                if !list.is_empty() {
                    return list;
                }
            }
        }
        if let Some(geom) = x.conn.get_geometry(x.root).ok().and_then(|c| c.reply().ok()) {
            return vec![(Area { left: 0, top: 0, right: geom.width as i32, bottom: geom.height as i32 }, true)];
        }
        Vec::new()
    }

    fn net_workarea() -> Option<Area> {
        let x = x11()?;
        let reply = x.conn.get_property(false, x.root, x.atoms.net_workarea, AtomEnum::CARDINAL, 0, 4).ok()?.reply().ok()?;
        let mut vals = reply.value32()?;
        let left = vals.next()? as i32;
        let top = vals.next()? as i32;
        let width = vals.next()? as i32;
        let height = vals.next()? as i32;
        (width > 0 && height > 0).then_some(Area { left, top, right: left + width, bottom: top + height })
    }

    fn intersect_workarea(monitor: Area) -> Area {
        let Some(wa) = net_workarea() else { return monitor };
        let clipped = Area {
            left: monitor.left.max(wa.left),
            top: monitor.top.max(wa.top),
            right: monitor.right.min(wa.right),
            bottom: monitor.bottom.min(wa.bottom),
        };
        if clipped.right - clipped.left >= 200 && clipped.bottom - clipped.top >= 200 {
            clipped
        } else {
            monitor
        }
    }

    pub fn work_area(win: WindowHandle) -> Area {
        let mons = monitors();
        if mons.is_empty() {
            return Area { left: 0, top: 0, right: 1920, bottom: 1080 };
        }
        let rect = window_rect(win);
        let cx = (rect.left + rect.right) / 2;
        let cy = (rect.top + rect.bottom) / 2;
        let chosen = mons
            .iter()
            .find(|(m, _)| cx >= m.left && cx < m.right && cy >= m.top && cy < m.bottom)
            .or_else(|| mons.iter().find(|(_, primary)| *primary))
            .unwrap_or(&mons[0])
            .0;
        intersect_workarea(chosen)
    }

    pub fn primary_work_area() -> Area {
        let mons = monitors();
        let chosen = mons
            .iter()
            .find(|(_, primary)| *primary)
            .or_else(|| mons.first())
            .map(|(m, _)| *m)
            .unwrap_or(Area { left: 0, top: 0, right: 1920, bottom: 1080 });
        intersect_workarea(chosen)
    }

    pub fn screen_bounds() -> Area {
        let mons = monitors();
        if mons.is_empty() {
            return Area { left: 0, top: 0, right: 1920, bottom: 1080 };
        }
        let mut out = mons[0].0;
        for (m, _) in &mons[1..] {
            out.left = out.left.min(m.left);
            out.top = out.top.min(m.top);
            out.right = out.right.max(m.right);
            out.bottom = out.bottom.max(m.bottom);
        }
        out
    }

    /// Sets the X11 SHAPE input region so clicks next to the cloud pass straight
    /// through to the apps behind it, without visually clipping soft edges.
    pub fn set_region(win: WindowHandle, rects: &[[i32; 4]], scale: f32) {
        if win == 0 || rects.is_empty() {
            return;
        }
        let Some(x) = x11() else { return };
        let px = |v: i32| (v as f32 * scale).round() as i32;
        let xrects: Vec<Rectangle> = rects
            .iter()
            .filter_map(|&[left, top, right, bottom]| {
                let (l, t, r, b) = (px(left), px(top), px(right), px(bottom));
                let (w, h) = (r - l, b - t);
                (w > 0 && h > 0).then_some(Rectangle {
                    x: l.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                    y: t.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                    width: w.min(u16::MAX as i32) as u16,
                    height: h.min(u16::MAX as i32) as u16,
                })
            })
            .collect();
        if xrects.is_empty() {
            return;
        }
        let _ = shape::rectangles(&x.conn, shape::SO::SET, shape::SK::INPUT, ClipOrdering::UNSORTED, win, 0, 0, &xrects);
        let _ = x.conn.flush();
    }

    /// Gives the settings window keyboard focus and raises it.
    pub fn bring_to_front(win: WindowHandle) {
        if win == 0 {
            return;
        }
        let Some(x) = x11() else { return };
        let ev = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: win,
            type_: x.atoms.net_active_window,
            data: [1, 0, 0, 0, 0].into(),
        };
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = x.conn.send_event(false, x.root, mask, ev);
        let _ = x.conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        let _ = x.conn.flush();
    }

    pub fn left_button_down() -> bool {
        let Some(x) = x11() else { return false };
        x.conn
            .query_pointer(x.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.mask.contains(KeyButMask::BUTTON1))
    }

    pub fn move_to(win: WindowHandle, x_pos: i32, y_pos: i32) {
        if win == 0 {
            return;
        }
        let Some(x) = x11() else { return };
        let _ = x.conn.configure_window(win, &ConfigureWindowAux::new().x(x_pos).y(y_pos));
        let _ = x.conn.flush();
    }

    #[derive(Default)]
    pub struct Drag {
        start: Cell<Option<(Point, Point)>>,
    }

    impl Drag {
        pub fn start(&self, win: WindowHandle) {
            if win == 0 {
                return;
            }
            let rect = window_rect(win);
            self.start.set(Some((cursor(), Point { x: rect.left, y: rect.top })));
        }

        pub fn follow(&self, win: WindowHandle) {
            if win == 0 {
                return;
            }
            if let Some((cursor0, window0)) = self.start.get() {
                let now = cursor();
                move_to(win, window0.x + now.x - cursor0.x, window0.y + now.y - cursor0.y);
            }
        }
    }

    fn cursor() -> Point {
        let Some(x) = x11() else { return Point::default() };
        x.conn
            .query_pointer(x.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| Point { x: r.root_x as i32, y: r.root_y as i32 })
            .unwrap_or_default()
    }

    pub fn point_on_screen(x: i32, y: i32) -> bool {
        monitors().iter().any(|(m, _)| x >= m.left && x < m.right && y >= m.top && y < m.bottom)
    }
}

pub use imp::*;

pub fn save_position(x: i32, y: i32) {
    if let Some(path) = data_file("position.txt") {
        let _ = std::fs::write(path, format!("{x} {y}"));
    }
}

/// The saved position, if it is still on a connected monitor.
pub fn load_position() -> Option<(i32, i32)> {
    let text = std::fs::read_to_string(data_file("position.txt")?).ok()?;
    let mut parts = text.split_whitespace().map(|p| p.parse::<i32>());
    let (x, y) = (parts.next()?.ok()?, parts.next()?.ok()?);
    // A point well inside the cloud, not its transparent corner.
    imp::point_on_screen(x + 120, y + 80).then_some((x, y))
}
