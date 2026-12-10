use std::time::{Duration, Instant};

use seelen_core::{Point, rect::Rect};
use windows::Win32::{
    Foundation::{HWND, RECT},
    UI::WindowsAndMessaging::{
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_ASYNCWINDOWPOS, SWP_NOMOVE, SWP_NOSIZE, WINDOW_EX_STYLE,
        WINDOW_STYLE, WS_CAPTION, WS_CHILD, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_MAXIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
    },
};

use crate::{
    error::ResultLogExt,
    platform::{hook::WindowEvent, monitor::Monitor, window::Window},
    utils::lock_free::TracedMutex,
    windows_api::WindowsApi,
};

const POPUP_TIMEOUT: Duration = Duration::from_millis(750);
const MAX_REPOSITIONS: u8 = 4;
const ELECTRON_ANCHOR_TOLERANCE: u32 = 64;
const BOTTOM_TASKBAR_MARGIN: i32 = 96;
const MIN_MENU_EXTENT: i32 = 16;

pub(super) struct PopupPlacement {
    state: TracedMutex<PlacementState>,
}

impl PopupPlacement {
    pub(super) fn new() -> Self {
        Self {
            state: TracedMutex::new(PlacementState {
                next_id: 1,
                request: None,
                topmost_applied: None,
            }),
        }
    }

    pub(super) fn on_click(
        &self,
        owner: Window,
        process_id: u32,
        thread: u32,
        anchor: Option<Point>,
    ) {
        let pending = anchor.map(|anchor| {
            let owner_was_visible = owner.is_visible();
            let electron_callback = owner.class() == "Electron_NotifyIconHostWindow";
            let owner_is_explorer = is_explorer_window(&owner);
            (
                anchor,
                owner_was_visible,
                electron_callback,
                owner_is_explorer,
            )
        });

        let prev_topmost = {
            let mut state = self.state.lock();
            state.begin_click(owner, process_id, thread, pending, Instant::now())
        };

        if let Some(prev) = prev_topmost {
            restore_not_topmost(prev);
        }
    }

    pub(super) fn on_window_event(&self, event: WindowEvent, window: Window) {
        if matches!(event, WindowEvent::Hidden | WindowEvent::Destroyed) {
            let restore = {
                let mut state = self.state.lock();
                state.on_closed(event, window)
            };
            if let Some(window) = restore {
                restore_not_topmost(window);
            }
            return;
        }

        let request = {
            let mut state = self.state.lock();
            state.active_request(Instant::now())
        };
        let Some(request) = request else { return };

        if event == WindowEvent::RectChanged && !request.allows_rect_changed(window) {
            return;
        }

        let hwnd = HWND(window.handle() as _);
        let (process_id, thread) = WindowsApi::window_thread_process_id(hwnd);
        if !request.matches_origin(process_id, thread) || !window.is_visible() {
            return;
        }
        if window == request.owner && !request.allows_owner_window(event) {
            return;
        }

        let Ok(popup) = window.outer_rect() else {
            return;
        };
        if popup.width() <= 0 || popup.height() <= 0 {
            return;
        }
        let inner = window.inner_rect().ok();

        let monitor = Monitor::at_point(&request.anchor);
        let Ok(work_area) = monitor.work_area() else {
            return;
        };
        let monitor_rect = monitor.rect().unwrap_or_else(|_| work_area.clone());

        let class = window.class();
        let ex_style = WindowsApi::get_ex_styles(hwnd);
        let popup_window = PopupWindow {
            class: &class,
            style: WindowsApi::get_styles(hwnd),
            ex_style,
            bounds: &popup,
        };

        let Some(_menu) = request.match_menu(
            event,
            window,
            &popup_window,
            window.owner() == Some(request.owner),
            &work_area,
            &monitor_rect,
        ) else {
            return;
        };

        let position = anchored_position(&request.anchor, &work_area, &popup, inner.as_ref());
        let needs_move = position != popup.position();
        let needs_topmost = !ex_style.contains(WS_EX_TOPMOST);

        let Some(decision) = ({
            let mut state = self.state.lock();
            state.commit_match(
                request.id,
                window,
                needs_move,
                needs_topmost,
                Instant::now(),
            )
        }) else {
            return;
        };

        if let Some(prev) = decision.prev_topmost
            && prev != window
        {
            restore_not_topmost(prev);
        }

        if decision.should_move && decision.should_topmost {
            WindowsApi::set_position(
                hwnd,
                Some(HWND_TOPMOST),
                &RECT {
                    left: position.x,
                    top: position.y,
                    ..Default::default()
                },
                SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
            )
            .log_error();
        } else if decision.should_move {
            // Moving across monitors can notify the app of a DPI change. Keep its size and focus.
            WindowsApi::move_window(
                hwnd,
                &RECT {
                    left: position.x,
                    top: position.y,
                    ..Default::default()
                },
            )
            .log_error();
        } else if decision.should_topmost {
            WindowsApi::set_position(
                hwnd,
                Some(HWND_TOPMOST),
                &RECT::default(),
                SWP_NOMOVE | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
            )
            .log_error();
        }

        // Re-check after releasing the lock during SetWindowPos: if a newer on_click or Hidden
        // revoked topmost ownership while we were applying HWND_TOPMOST, undo it immediately.
        if decision.should_topmost && !self.state.lock().still_owns_topmost(window) {
            restore_not_topmost(window);
        }
    }
}

struct PlacementState {
    next_id: u64,
    request: Option<PlacementRequest>,
    topmost_applied: Option<Window>,
}

impl PlacementState {
    fn begin_click(
        &mut self,
        owner: Window,
        process_id: u32,
        thread: u32,
        pending: Option<(Point, bool, bool, bool)>,
        now: Instant,
    ) -> Option<Window> {
        let prev = self.topmost_applied.take();
        self.request = pending.map(
            |(anchor, owner_was_visible, electron_callback, owner_is_explorer)| {
                let id = self.next_id;
                self.next_id = self.next_id.wrapping_add(1).max(1);
                PlacementRequest {
                    id,
                    owner,
                    process_id,
                    thread,
                    anchor,
                    created_at: now,
                    owner_was_visible,
                    electron_callback,
                    owner_is_explorer,
                    matched_window: None,
                    moves_applied: 0,
                }
            },
        );
        prev
    }

    fn on_closed(&mut self, event: WindowEvent, window: Window) -> Option<Window> {
        if self
            .request
            .as_ref()
            .is_some_and(|req| req.matched_window == Some(window))
        {
            self.request = None;
        }
        if self.topmost_applied == Some(window) {
            self.topmost_applied = None;
            (event == WindowEvent::Hidden).then_some(window)
        } else {
            None
        }
    }

    fn active_request(&mut self, now: Instant) -> Option<PlacementRequest> {
        if self.request.as_ref().is_some_and(|request| {
            now.saturating_duration_since(request.created_at) >= POPUP_TIMEOUT
        }) {
            self.request = None;
        }
        self.request.clone()
    }

    fn commit_match(
        &mut self,
        request_id: u64,
        window: Window,
        needs_move: bool,
        needs_topmost: bool,
        now: Instant,
    ) -> Option<MatchDecision> {
        let current = self.request.as_mut()?;
        if current.id != request_id
            || now.saturating_duration_since(current.created_at) >= POPUP_TIMEOUT
        {
            return None;
        }
        if current
            .matched_window
            .is_some_and(|matched| matched != window)
        {
            return None;
        }

        let should_move = needs_move && current.moves_applied < MAX_REPOSITIONS;
        current.matched_window = Some(window);
        if should_move {
            current.moves_applied += 1;
        }

        let prev_topmost = if needs_topmost && self.topmost_applied != Some(window) {
            self.topmost_applied.replace(window)
        } else {
            None
        };

        Some(MatchDecision {
            should_move,
            should_topmost: needs_topmost,
            prev_topmost,
        })
    }

    fn still_owns_topmost(&self, window: Window) -> bool {
        self.topmost_applied == Some(window)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct MatchDecision {
    should_move: bool,
    should_topmost: bool,
    prev_topmost: Option<Window>,
}

#[derive(Clone, PartialEq, Eq)]
struct PlacementRequest {
    id: u64,
    owner: Window,
    process_id: u32,
    thread: u32,
    anchor: Point,
    created_at: Instant,
    owner_was_visible: bool,
    electron_callback: bool,
    owner_is_explorer: bool,
    matched_window: Option<Window>,
    moves_applied: u8,
}

impl PlacementRequest {
    fn matches_origin(&self, process_id: u32, thread: u32) -> bool {
        if self.owner_is_explorer {
            process_id == self.process_id && thread == self.thread
        } else {
            process_id == self.process_id
        }
    }

    fn allows_rect_changed(&self, window: Window) -> bool {
        self.matched_window == Some(window) || self.electron_callback
    }

    fn allows_owner_window(&self, event: WindowEvent) -> bool {
        if self.owner_was_visible {
            return false;
        }
        self.matched_window == Some(self.owner)
            || matches!(event, WindowEvent::Shown | WindowEvent::Uncloaked)
    }

    fn match_menu(
        &self,
        event: WindowEvent,
        window: Window,
        candidate: &PopupWindow<'_>,
        directly_owned: bool,
        work_area: &Rect,
        monitor_rect: &Rect,
    ) -> Option<MenuMatch> {
        if self.matched_window.is_some_and(|matched| matched != window) {
            return None;
        }
        if candidate.is_excluded() {
            return None;
        }

        // Once a menu window is locked onto for this click, keep following its Shown/RectChanged
        // updates within the timeout window until it settles or closes.
        if self.matched_window == Some(window) {
            return Some(
                if self.electron_callback && candidate.class == "Chrome_WidgetWin_1" {
                    MenuMatch::Electron
                } else {
                    MenuMatch::Standard
                },
            );
        }

        if (self.electron_callback || candidate.ex_style.contains(WS_EX_TOOLWINDOW))
            && candidate.is_electron_menu(&self.anchor, work_area, monitor_rect)
        {
            return Some(MenuMatch::Electron);
        }

        if matches!(event, WindowEvent::Shown | WindowEvent::Uncloaked)
            && candidate.is_menu(directly_owned, work_area)
        {
            return Some(MenuMatch::Standard);
        }

        None
    }
}

#[derive(Debug, PartialEq, Eq)]
enum MenuMatch {
    Standard,
    Electron,
}

struct PopupWindow<'a> {
    class: &'a str,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    bounds: &'a Rect,
}

impl PopupWindow<'_> {
    fn is_excluded(&self) -> bool {
        if self.ex_style.contains(WS_EX_TRANSPARENT) {
            return true;
        }
        matches!(
            self.class,
            "tooltips_class32"
                | "SysShadow"
                | "IME"
                | "MSCTFIME UI"
                | "NotifyIconOverflowWindow"
                | "TopLevelWindowForOverflowXamlIsland"
        )
    }

    fn is_menu(&self, directly_owned: bool, work_area: &Rect) -> bool {
        if self.class == "#32768" {
            return true;
        }
        // Chromium/Electron windows must pass the stricter placement checks in `is_electron_menu`
        // so unrelated floating overlays/dialogs in the same process are never pulled to the tray.
        if self.class == "Chrome_WidgetWin_1" {
            return false;
        }
        if !self.has_popup_style() || !fits_menu_size(self.bounds, work_area) {
            return false;
        }
        if self.style.contains(WS_CAPTION) {
            return false;
        }
        if directly_owned && self.style.contains(WS_POPUP) {
            return true;
        }
        if self.style.contains(WS_SYSMENU) {
            return false;
        }
        if self.ex_style.contains(WS_EX_TOOLWINDOW) {
            return true;
        }
        self.style.contains(WS_POPUP) && self.ex_style.contains(WS_EX_TOPMOST)
    }

    fn is_electron_menu(&self, anchor: &Point, work_area: &Rect, monitor_rect: &Rect) -> bool {
        // Electron can show a standalone Chromium window as its tray menu. Its class also appears
        // on main windows and toast notifications, so require a non-resizable topmost popup near
        // the click or near the hidden Windows taskbar edge.
        if self.class != "Chrome_WidgetWin_1"
            || !self.has_popup_style()
            || !fits_menu_size(self.bounds, work_area)
            || !self.ex_style.contains(WS_EX_TOPMOST)
            || self.style.0 & (WS_SYSMENU | WS_MAXIMIZEBOX).0 != 0
        {
            return false;
        }

        let near_anchor = self.bounds.left - ELECTRON_ANCHOR_TOLERANCE as i32 <= anchor.x
            && anchor.x <= self.bounds.right + ELECTRON_ANCHOR_TOLERANCE as i32
            && (self.bounds.top.abs_diff(anchor.y) <= ELECTRON_ANCHOR_TOLERANCE
                || self.bounds.bottom.abs_diff(anchor.y) <= ELECTRON_ANCHOR_TOLERANCE);

        let near_hidden_bottom_taskbar = anchor.y <= work_area.center().y
            && self.bounds.bottom >= monitor_rect.bottom - BOTTOM_TASKBAR_MARGIN
            && (self.bounds.height() > self.bounds.width()
                || self.bounds.right >= anchor.x - ELECTRON_ANCHOR_TOLERANCE as i32);

        near_anchor || near_hidden_bottom_taskbar
    }

    fn has_popup_style(&self) -> bool {
        self.style.0 & (WS_CHILD | WS_THICKFRAME).0 == 0 && !self.ex_style.contains(WS_EX_APPWINDOW)
    }
}

fn fits_menu_size(bounds: &Rect, work_area: &Rect) -> bool {
    let width = bounds.width();
    let height = bounds.height();
    if width <= MIN_MENU_EXTENT || height <= MIN_MENU_EXTENT {
        return false;
    }
    let max_width = (work_area.width() * 3) / 4;
    let max_height = (work_area.height() * 4) / 5;
    width < max_width && height < max_height
}

fn anchored_position(
    anchor: &Point,
    work_area: &Rect,
    popup: &Rect,
    inner: Option<&Rect>,
) -> Point {
    let (pad_left, pad_top, width, height) = match inner {
        Some(inner)
            if inner.width() > 0
                && inner.height() > 0
                && inner.left >= popup.left
                && inner.top >= popup.top
                && inner.right <= popup.right
                && inner.bottom <= popup.bottom
                && (inner.left > popup.left
                    || inner.top > popup.top
                    || inner.right < popup.right
                    || inner.bottom < popup.bottom) =>
        {
            (
                inner.left - popup.left,
                inner.top - popup.top,
                inner.width(),
                inner.height(),
            )
        }
        _ => (0, 0, popup.width(), popup.height()),
    };

    let x = if anchor.x + width <= work_area.right {
        anchor.x
    } else if anchor.x - width >= work_area.left {
        anchor.x - width
    } else {
        anchor.x
    };

    let y = if anchor.y <= work_area.center().y {
        let down = anchor.y.max(work_area.top);
        if down + height <= work_area.bottom {
            down
        } else if anchor.y - height >= work_area.top {
            anchor.y - height
        } else {
            down
        }
    } else {
        let up = anchor.y.min(work_area.bottom) - height;
        if up >= work_area.top {
            up
        } else if anchor.y + height <= work_area.bottom {
            anchor.y
        } else {
            up
        }
    };

    let clamped_x = x.clamp(
        work_area.left,
        (work_area.right - width).max(work_area.left),
    );
    let clamped_y = y.clamp(
        work_area.top,
        (work_area.bottom - height).max(work_area.top),
    );

    Point::new(clamped_x - pad_left, clamped_y - pad_top)
}

fn is_explorer_window(window: &Window) -> bool {
    window.exe_path().ok().is_some_and(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("explorer.exe"))
    })
}

fn restore_not_topmost(window: Window) {
    if !window.is_window() {
        return;
    }
    WindowsApi::set_position(
        HWND(window.handle() as _),
        Some(HWND_NOTOPMOST),
        &RECT::default(),
        SWP_NOMOVE | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
    )
    .log_error();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    fn make_request(owner: Window, anchor: Point) -> PlacementRequest {
        PlacementRequest {
            id: 1,
            owner,
            process_id: 100,
            thread: 1,
            anchor,
            created_at: Instant::now(),
            owner_was_visible: false,
            electron_callback: false,
            owner_is_explorer: false,
            matched_window: None,
            moves_applied: 0,
        }
    }

    #[test]
    fn recognizes_the_unowned_qt_menu_at_the_bottom_of_the_screen() {
        let work_area = rect(0, 35, 3440, 1465);
        let popup = PopupWindow {
            class: "Qt51514QWindowPopupSaveBits",
            style: WINDOW_STYLE(0x16000000),
            ex_style: WINDOW_EX_STYLE(0x80088),
            bounds: &rect(3147, 1373, 3357, 1465),
        };
        let anchor = Point::new(3171, 24);

        assert!(popup.is_menu(false, &work_area));
        assert_eq!(
            anchored_position(&anchor, &work_area, popup.bounds, None),
            Point::new(3171, 35)
        );
    }

    #[test]
    fn recognizes_qt6_tool_menu_and_lghub_winui_owner_panel_and_steam_vgui() {
        let work_area = rect(0, 34, 3440, 1440);

        // Qt6 QWindowToolSaveBits without WS_EX_TRANSPARENT
        let qt6_menu = PopupWindow {
            class: "Qt624QWindowToolSaveBits",
            style: WINDOW_STYLE(0x86000000),
            ex_style: WINDOW_EX_STYLE(0x80088),
            bounds: &rect(1426, 593, 1605, 830),
        };
        assert!(qt6_menu.is_menu(false, &work_area));

        // LGHUB WinUI owner window shown at bottom-right without WS_EX_TOPMOST
        let lghub = PopupWindow {
            class: "WinUIDesktopWin32WindowClass",
            style: WINDOW_STYLE(0x04030000),
            ex_style: WINDOW_EX_STYLE(0x80),
            bounds: &rect(3090, 1185, 3440, 1438),
        };
        assert!(lghub.is_menu(false, &work_area));

        // Steam vguiPopupWindow without direct owner
        let steam = PopupWindow {
            class: "vguiPopupWindow",
            style: WINDOW_STYLE(0x86000000),
            ex_style: WINDOW_EX_STYLE(0x80),
            bounds: &rect(3200, 1200, 3380, 1420),
        };
        assert!(steam.is_menu(false, &work_area));
    }

    #[test]
    fn excludes_tooltips_shadows_ime_transparent_overlays_and_tiny_placeholders() {
        let work_area = rect(0, 34, 3440, 1440);
        let monitor_rect = rect(0, 0, 3440, 1440);
        let request = make_request(Window::from(1), Point::new(3200, 20));

        // Click-through Qt overlay (WS_EX_TRANSPARENT = 0x20, e.g. Snipaste hint layer)
        let transparent_qt = PopupWindow {
            class: "Qt624QWindowToolSaveBits",
            style: WINDOW_STYLE(0x86000000),
            ex_style: WINDOW_EX_STYLE(0x800a8),
            bounds: &rect(1426, 593, 1605, 830),
        };
        assert_eq!(
            request.match_menu(
                WindowEvent::Shown,
                Window::from(2),
                &transparent_qt,
                false,
                &work_area,
                &monitor_rect
            ),
            None
        );

        for excluded_class in [
            "tooltips_class32",
            "SysShadow",
            "IME",
            "MSCTFIME UI",
            "NotifyIconOverflowWindow",
            "TopLevelWindowForOverflowXamlIsland",
        ] {
            let popup = PopupWindow {
                class: excluded_class,
                style: WINDOW_STYLE(0x86000000),
                ex_style: WINDOW_EX_STYLE(0x88),
                bounds: &rect(3100, 100, 3300, 200),
            };
            assert_eq!(
                request.match_menu(
                    WindowEvent::Shown,
                    Window::from(3),
                    &popup,
                    false,
                    &work_area,
                    &monitor_rect
                ),
                None,
                "class {excluded_class} should be excluded"
            );
        }

        // 1x1 helper toolwindow
        let tiny = PopupWindow {
            class: "Qt624QWindowToolSaveBits",
            style: WINDOW_STYLE(0x86000000),
            ex_style: WINDOW_EX_STYLE(0x80088),
            bounds: &rect(0, 0, 1, 1),
        };
        assert!(!tiny.is_menu(false, &work_area));

        // Oversized borderless main window
        let big = PopupWindow {
            class: "CustomOverlay",
            style: WINDOW_STYLE(0x86000000),
            ex_style: WINDOW_EX_STYLE(0x80),
            bounds: &rect(0, 34, 3000, 1400),
        };
        assert!(!big.is_menu(false, &work_area));
    }

    #[test]
    fn recognizes_electron_menus_near_anchor_with_offset_or_at_bottom_taskbar() {
        let work_area = rect(0, 35, 3440, 1440);
        let monitor_rect = rect(0, 0, 3440, 1440);
        let anchor = Point::new(3138, 20);

        // Above cursor
        let above = PopupWindow {
            class: "Chrome_WidgetWin_1",
            style: WINDOW_STYLE(0x14c20000),
            ex_style: WINDOW_EX_STYLE(0x200108),
            bounds: &rect(3138, -476, 3284, 20),
        };
        assert!(above.is_electron_menu(&anchor, &work_area, &monitor_rect));

        // Offset by 12px margin / shadow from cursor
        let offset = PopupWindow {
            class: "Chrome_WidgetWin_1",
            style: WINDOW_STYLE(0x14c20000),
            ex_style: WINDOW_EX_STYLE(0x200108),
            bounds: &rect(3150, 32, 3310, 420),
        };
        assert!(offset.is_electron_menu(&anchor, &work_area, &monitor_rect));

        // Placed at bottom native hidden taskbar by Shell_NotifyIconGetRect
        let bottom = PopupWindow {
            class: "Chrome_WidgetWin_1",
            style: WINDOW_STYLE(0x14c20000),
            ex_style: WINDOW_EX_STYLE(0x200108),
            bounds: &rect(3100, 960, 3300, 1400),
        };
        assert!(bottom.is_electron_menu(&anchor, &work_area, &monitor_rect));
    }

    #[test]
    fn leaves_unrelated_topmost_windows_and_toasts_where_the_app_placed_them() {
        let work_area = rect(0, 35, 3440, 1440);
        let monitor_rect = rect(0, 0, 3440, 1440);
        let mut popup = PopupWindow {
            class: "Chrome_WidgetWin_1",
            style: WINDOW_STYLE(0x14c20000),
            ex_style: WINDOW_EX_STYLE(0x200108),
            bounds: &rect(1320, 437, 2120, 1037),
        };

        assert!(!popup.is_electron_menu(&Point::new(3138, 20), &work_area, &monitor_rect));
        popup.style |= WS_THICKFRAME;
        assert!(!popup.is_electron_menu(&Point::new(1320, 437), &work_area, &monitor_rect));

        // Wide horizontal toast on bottom-left should not be mistaken for a right-aligned tray menu
        let wide_toast = PopupWindow {
            class: "Chrome_WidgetWin_1",
            style: WINDOW_STYLE(0x14c20000),
            ex_style: WINDOW_EX_STYLE(0x200108),
            bounds: &rect(20, 1300, 420, 1400),
        };
        assert!(!wide_toast.is_electron_menu(&Point::new(3138, 20), &work_area, &monitor_rect));

        // Center-screen borderless Chrome_WidgetWin_1 (WS_POPUP | WS_EX_TOPMOST) must NOT fall
        // through to generic `is_menu` on Shown.
        let mut request = make_request(Window::from(1), Point::new(3138, 20));
        request.electron_callback = true;
        let center_chrome_popup = PopupWindow {
            class: "Chrome_WidgetWin_1",
            style: WINDOW_STYLE(WS_POPUP.0),
            ex_style: WINDOW_EX_STYLE(WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0),
            bounds: &rect(1500, 600, 1800, 800),
        };
        assert_eq!(
            request.match_menu(
                WindowEvent::Shown,
                Window::from(9),
                &center_chrome_popup,
                false,
                &work_area,
                &monitor_rect
            ),
            None
        );
    }

    #[test]
    fn placement_state_enforces_reposition_cap_and_topmost_lifecycle() {
        let mut state = PlacementState {
            next_id: 1,
            request: None,
            topmost_applied: None,
        };
        let t0 = Instant::now();
        let owner = Window::from(1);
        let menu = Window::from(2);

        assert_eq!(
            state.begin_click(
                owner,
                100,
                1,
                Some((Point::new(3200, 20), false, false, false)),
                t0
            ),
            None
        );
        let req_id = state.active_request(t0).unwrap().id;

        // First match moves and records topmost_applied
        assert_eq!(
            state.commit_match(req_id, menu, true, true, t0),
            Some(MatchDecision {
                should_move: true,
                should_topmost: true,
                prev_topmost: None,
            })
        );
        assert!(state.still_owns_topmost(menu));

        // Subsequent repositions allowed up to MAX_REPOSITIONS (4 total), then capped
        for _ in 1..MAX_REPOSITIONS {
            let decision = state.commit_match(req_id, menu, true, false, t0).unwrap();
            assert!(decision.should_move);
        }
        let capped = state.commit_match(req_id, menu, true, false, t0).unwrap();
        assert!(!capped.should_move);

        // Hidden restores topmost and clears the active request
        assert_eq!(state.on_closed(WindowEvent::Hidden, menu), Some(menu));
        assert!(!state.still_owns_topmost(menu));
        assert!(state.active_request(t0).is_none());

        // New click + topmost, then Destroyed clears without asking to restore
        state.begin_click(
            owner,
            100,
            1,
            Some((Point::new(3200, 20), false, false, false)),
            t0,
        );
        let req_id_2 = state.active_request(t0).unwrap().id;
        state.commit_match(req_id_2, menu, true, true, t0);
        assert_eq!(state.on_closed(WindowEvent::Destroyed, menu), None);
        assert!(!state.still_owns_topmost(menu));
        assert!(state.active_request(t0).is_none());

        // Interleaved on_click revokes topmost ownership so in-flight caller detects stale state
        state.begin_click(
            owner,
            100,
            1,
            Some((Point::new(3200, 20), false, false, false)),
            t0,
        );
        let req_id_3 = state.active_request(t0).unwrap().id;
        state.commit_match(req_id_3, menu, true, true, t0);
        assert_eq!(state.begin_click(owner, 100, 1, None, t0), Some(menu));
        assert!(!state.still_owns_topmost(menu));
    }

    #[test]
    fn still_recognizes_native_and_owned_borderless_menus() {
        let work_area = rect(0, 32, 1920, 1080);
        let mut popup = PopupWindow {
            class: "#32768",
            style: WINDOW_STYLE(0),
            ex_style: WINDOW_EX_STYLE(0),
            bounds: &rect(1720, 840, 1920, 1040),
        };
        assert!(popup.is_menu(false, &work_area));
        popup.class = "CustomMenu";
        popup.style = WS_POPUP;
        assert!(popup.is_menu(true, &work_area));
        assert!(!popup.is_menu(false, &work_area));
    }

    #[test]
    fn standard_and_electron_menus_follow_rect_changes_only_after_matching() {
        let work_area = rect(0, 35, 3440, 1440);
        let monitor_rect = rect(0, 0, 3440, 1440);
        let menu_window = Window::from(2);
        let mut request = make_request(Window::from(1), Point::new(3133, 23));

        // Before matching, non-Electron RectChanged is ignored
        assert!(!request.allows_rect_changed(menu_window));

        let qt_menu = PopupWindow {
            class: "Qt624QWindowPopupSaveBits",
            style: WINDOW_STYLE(0x16000000),
            ex_style: WINDOW_EX_STYLE(0x80088),
            bounds: &rect(3133, 1200, 3333, 1400),
        };
        assert_eq!(
            request.match_menu(
                WindowEvent::Shown,
                menu_window,
                &qt_menu,
                false,
                &work_area,
                &monitor_rect
            ),
            Some(MenuMatch::Standard)
        );

        // Once matched, the same window is followed on RectChanged, while other windows are ignored
        request.matched_window = Some(menu_window);
        assert!(request.allows_rect_changed(menu_window));
        assert!(!request.allows_rect_changed(Window::from(3)));
        assert_eq!(
            request.match_menu(
                WindowEvent::RectChanged,
                menu_window,
                &qt_menu,
                false,
                &work_area,
                &monitor_rect
            ),
            Some(MenuMatch::Standard)
        );
        assert_eq!(
            request.match_menu(
                WindowEvent::RectChanged,
                Window::from(3),
                &qt_menu,
                false,
                &work_area,
                &monitor_rect
            ),
            None
        );

        // Electron menu can be identified on RectChanged after setting WS_EX_TOPMOST
        let mut electron_req = make_request(Window::from(1), Point::new(3132, 20));
        electron_req.electron_callback = true;
        let mut electron_popup = PopupWindow {
            class: "Chrome_WidgetWin_1",
            style: WINDOW_STYLE(0x14c20000),
            ex_style: WINDOW_EX_STYLE(0x200100),
            bounds: &rect(3132, -476, 3278, 20),
        };
        assert_eq!(
            electron_req.match_menu(
                WindowEvent::Shown,
                menu_window,
                &electron_popup,
                false,
                &work_area,
                &monitor_rect
            ),
            None
        );
        electron_popup.ex_style |= WS_EX_TOPMOST;
        assert_eq!(
            electron_req.match_menu(
                WindowEvent::RectChanged,
                menu_window,
                &electron_popup,
                false,
                &work_area,
                &monitor_rect
            ),
            Some(MenuMatch::Electron)
        );
    }

    #[test]
    fn owner_window_only_matches_when_it_was_hidden_and_explorer_requires_same_thread() {
        let owner = Window::from(10);
        let mut request = make_request(owner, Point::new(3200, 20));

        assert!(request.allows_owner_window(WindowEvent::Shown));
        assert!(request.allows_owner_window(WindowEvent::Uncloaked));
        assert!(!request.allows_owner_window(WindowEvent::RectChanged));

        // Once already visible at click time, owner cannot be dragged
        request.owner_was_visible = true;
        assert!(!request.allows_owner_window(WindowEvent::Shown));

        // Non-explorer allows another UI thread in the same process
        assert!(request.matches_origin(100, 2));
        assert!(!request.matches_origin(101, 1));

        // Explorer requires strict thread match
        request.owner_is_explorer = true;
        assert!(request.matches_origin(100, 1));
        assert!(!request.matches_origin(100, 2));
    }

    #[test]
    fn flips_left_near_right_edge_to_align_with_cursor_instead_of_stacking_at_edge() {
        let work_area = rect(0, 32, 1920, 1080);
        let popup = rect(1720, 840, 1920, 1040); // 200x200

        // Cursor near right edge: 1750 + 200 > 1920, so right edge aligns to cursor (1750 - 200 = 1550)
        assert_eq!(
            anchored_position(&Point::new(1750, 16), &work_area, &popup, None),
            Point::new(1550, 32)
        );
        // Different cursor near right edge moves with the cursor
        assert_eq!(
            anchored_position(&Point::new(1860, 16), &work_area, &popup, None),
            Point::new(1660, 32)
        );
    }

    #[test]
    fn compensates_dwm_shadow_frame_and_falls_back_when_inner_equals_outer() {
        let work_area = rect(0, 34, 3440, 1440);
        let outer = rect(100, 100, 320, 420); // 220x320 outer
        let inner = rect(110, 108, 310, 412); // 200x304 visible, pad=(10,8)
        let anchor = Point::new(3300, 20);

        // Visible right edge aligns to 3300 -> vis_x = 3100, vis_y = 34 -> outer = (3090, 26)
        let pos = anchored_position(&anchor, &work_area, &outer, Some(&inner));
        assert_eq!(pos, Point::new(3090, 26));

        // Idempotent after moving to `pos`
        let moved_outer = rect(pos.x, pos.y, pos.x + outer.width(), pos.y + outer.height());
        let moved_inner = rect(
            pos.x + 10,
            pos.y + 8,
            pos.x + 10 + inner.width(),
            pos.y + 8 + inner.height(),
        );
        assert_eq!(
            anchored_position(&anchor, &work_area, &moved_outer, Some(&moved_inner)),
            pos
        );

        // When inner == outer (e.g. before first DWM frame), falls back cleanly to outer bounds
        assert_eq!(
            anchored_position(&anchor, &work_area, &outer, Some(&outer)),
            Point::new(3080, 34)
        );
    }

    #[test]
    fn opens_upward_at_the_bottom_and_flips_symmetrically_when_tight() {
        let work_area = rect(-1600, -300, 0, 870);
        let popup = rect(1720, 840, 1920, 1040); // 200x200

        // Bottom-right of secondary monitor: flips left (-40 - 200 = -240) and upward (870 - 200 = 670)
        assert_eq!(
            anchored_position(&Point::new(-40, 882), &work_area, &popup, None),
            Point::new(-240, 670)
        );

        // Upper half with tall popup that overflows bottom -> clamped inside work area bottom
        let short_work_area = rect(0, 50, 1000, 600);
        let tall_popup = rect(0, 0, 150, 350);
        assert_eq!(
            anchored_position(&Point::new(400, 300), &short_work_area, &tall_popup, None),
            Point::new(400, 250)
        );
        // Lower half with tall popup that overflows top -> clamped inside work area top
        assert_eq!(
            anchored_position(&Point::new(400, 350), &short_work_area, &tall_popup, None),
            Point::new(400, 50)
        );
    }

    #[test]
    fn keeps_tall_and_oversized_popups_inside_the_work_area() {
        let work_area = rect(0, 30, 800, 630);
        let popup = rect(600, 150, 800, 550); // 200x400
        assert_eq!(
            anchored_position(&Point::new(60, 250), &work_area, &popup, None),
            Point::new(60, 230)
        );

        let neg_work_area = rect(-800, 26, 0, 550);
        let oversized = rect(100, 40, 1000, 640); // 900x600
        assert_eq!(
            anchored_position(&Point::new(-15, 30), &neg_work_area, &oversized, None),
            Point::new(-800, 26)
        );
    }
}
