use std::time::{Duration, Instant};

use seelen_core::{Point, rect::Rect};
use windows::Win32::{
    Foundation::{HWND, RECT},
    UI::WindowsAndMessaging::{
        WINDOW_EX_STYLE, WINDOW_STYLE, WS_CAPTION, WS_CHILD, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_MAXIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
    },
};

use crate::{
    error::ResultLogExt,
    platform::{hook::WindowEvent, monitor::Monitor, window::Window},
    utils::lock_free::TracedMutex,
    windows_api::WindowsApi,
};

const POPUP_TIMEOUT: Duration = Duration::from_millis(750);

pub(super) struct PopupPlacement {
    request: TracedMutex<Option<PlacementRequest>>,
}

impl PopupPlacement {
    pub(super) fn new() -> Self {
        Self {
            request: TracedMutex::new(None),
        }
    }

    pub(super) fn on_click(&self, owner: Window, thread: u32, anchor: Option<Point>) {
        let request = anchor.map(|anchor| PlacementRequest {
            owner,
            thread,
            anchor,
            created_at: Instant::now(),
            electron_callback: owner.class() == "Electron_NotifyIconHostWindow",
            matched_window: None,
        });
        *self.request.lock() = request;
    }

    pub(super) fn on_window_event(&self, event: WindowEvent, window: Window) {
        let request = {
            let mut pending = self.request.lock();
            if pending
                .as_ref()
                .is_some_and(|request| request.created_at.elapsed() >= POPUP_TIMEOUT)
            {
                *pending = None;
            }
            pending.clone()
        };
        let Some(request) = request else { return };
        if event == WindowEvent::RectChanged && !request.electron_callback {
            return;
        }

        let hwnd = HWND(window.handle() as _);
        let (_, thread) = WindowsApi::window_thread_process_id(hwnd);
        if thread != request.thread || window == request.owner || !window.is_visible() {
            return;
        }
        let Ok(popup) = window.outer_rect() else {
            return;
        };
        if popup.width() <= 0 || popup.height() <= 0 {
            return;
        }
        let popup_window = PopupWindow {
            class: &window.class(),
            style: WindowsApi::get_styles(hwnd),
            ex_style: WindowsApi::get_ex_styles(hwnd),
            bounds: &popup,
        };
        let Some(menu) = request.match_menu(
            event,
            window,
            &popup_window,
            window.owner() == Some(request.owner),
        ) else {
            return;
        };

        {
            let mut pending = self.request.lock();
            let Some(current) = pending.as_mut() else {
                return;
            };
            if *current != request || current.created_at.elapsed() >= POPUP_TIMEOUT {
                return;
            }
            match menu {
                MenuMatch::Electron => {
                    // Electron may show the last bounds before putting the menu at the click.
                    // Follow only this window for the rest of the current right-click request.
                    current.matched_window = Some(window);
                }
                MenuMatch::Standard => *pending = None,
            }
        }

        let Ok(work_area) = Monitor::at_point(&request.anchor).work_area() else {
            return;
        };
        let position = anchored_position(&request.anchor, &work_area, &popup);
        if position != popup.position() {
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
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PlacementRequest {
    owner: Window,
    thread: u32,
    anchor: Point,
    created_at: Instant,
    electron_callback: bool,
    matched_window: Option<Window>,
}

impl PlacementRequest {
    fn match_menu(
        &self,
        event: WindowEvent,
        window: Window,
        candidate: &PopupWindow<'_>,
        directly_owned: bool,
    ) -> Option<MenuMatch> {
        if self.matched_window.is_some_and(|matched| matched != window) {
            return None;
        }
        if self.electron_callback && candidate.is_electron_menu(&self.anchor) {
            return Some(MenuMatch::Electron);
        }
        if event == WindowEvent::Shown
            && self.matched_window.is_none()
            && candidate.is_menu(directly_owned)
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
    fn is_menu(&self, directly_owned: bool) -> bool {
        if self.class == "#32768" {
            return true;
        }
        if !self.has_popup_style() {
            return false;
        }
        if directly_owned && self.style.contains(WS_POPUP) && !self.style.contains(WS_CAPTION) {
            return true;
        }

        // Qt gives its popup windows a distinct class even when there is no Win32 owner.
        self.ex_style.contains(WS_EX_TOPMOST | WS_EX_TOOLWINDOW)
            && self.class.starts_with("Qt")
            && self.class.contains("QWindowPopup")
    }

    fn is_electron_menu(&self, anchor: &Point) -> bool {
        // Electron can show a standalone Chromium window as its tray menu. Its class
        // also appears on main windows, so require a topmost window aligned to the click.
        self.class == "Chrome_WidgetWin_1"
            && self.has_popup_style()
            && self.ex_style.contains(WS_EX_TOPMOST)
            && self.style.0 & (WS_SYSMENU | WS_MAXIMIZEBOX).0 == 0
            && (self.bounds.left..=self.bounds.right).contains(&anchor.x)
            && (self.bounds.top.abs_diff(anchor.y) <= 2
                || self.bounds.bottom.abs_diff(anchor.y) <= 2)
    }

    fn has_popup_style(&self) -> bool {
        self.style.0 & (WS_CHILD | WS_THICKFRAME).0 == 0 && !self.ex_style.contains(WS_EX_APPWINDOW)
    }
}

fn anchored_position(anchor: &Point, work_area: &Rect, popup: &Rect) -> Point {
    let width = popup.width();
    let height = popup.height();
    let y = if anchor.y <= work_area.center().y {
        anchor.y
    } else {
        anchor.y - height
    };

    Point::new(
        anchor.x.clamp(
            work_area.left,
            (work_area.right - width).max(work_area.left),
        ),
        y.clamp(
            work_area.top,
            (work_area.bottom - height).max(work_area.top),
        ),
    )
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

    #[test]
    fn recognizes_the_unowned_qt_menu_at_the_bottom_of_the_screen() {
        let popup = PopupWindow {
            class: "Qt51514QWindowPopupSaveBits",
            style: WINDOW_STYLE(0x16000000),
            ex_style: WINDOW_EX_STYLE(0x80088),
            bounds: &rect(3147, 1373, 3357, 1465),
        };
        let anchor = Point::new(3171, 24);

        assert!(popup.is_menu(false));
        assert_eq!(
            anchored_position(&anchor, &rect(0, 35, 3440, 1465), popup.bounds),
            Point::new(3171, 35)
        );
    }

    #[test]
    fn recognizes_the_unowned_electron_menu_above_the_cursor() {
        let popup = PopupWindow {
            class: "Chrome_WidgetWin_1",
            style: WINDOW_STYLE(0x14c20000),
            ex_style: WINDOW_EX_STYLE(0x200108),
            bounds: &rect(3138, -476, 3284, 20),
        };
        let anchor = Point::new(3138, 20);

        assert!(popup.is_electron_menu(&anchor));
        assert_eq!(
            anchored_position(&anchor, &rect(0, 35, 3440, 1465), popup.bounds),
            Point::new(3138, 35)
        );
    }

    #[test]
    fn leaves_unrelated_topmost_windows_where_the_application_placed_them() {
        let mut popup = PopupWindow {
            class: "Chrome_WidgetWin_1",
            style: WINDOW_STYLE(0x14c20000),
            ex_style: WINDOW_EX_STYLE(0x200108),
            bounds: &rect(1320, 437, 2120, 1037),
        };

        assert!(!popup.is_electron_menu(&Point::new(3138, 20)));
        popup.style |= WS_THICKFRAME;
        assert!(!popup.is_electron_menu(&Point::new(1320, 437)));
    }

    #[test]
    fn still_recognizes_native_and_owned_borderless_menus() {
        let mut popup = PopupWindow {
            class: "#32768",
            style: WINDOW_STYLE(0),
            ex_style: WINDOW_EX_STYLE(0),
            bounds: &rect(1720, 840, 1920, 1040),
        };
        assert!(popup.is_menu(false));
        popup.class = "CustomMenu";
        popup.style = WS_POPUP;
        assert!(popup.is_menu(true));
        assert!(!popup.is_menu(false));
    }

    #[test]
    fn electron_menu_can_be_identified_after_the_app_sets_topmost() {
        let window = Window::from(2);
        let request = PlacementRequest {
            owner: Window::from(1),
            thread: 1,
            anchor: Point::new(3132, 20),
            created_at: Instant::now(),
            electron_callback: true,
            matched_window: None,
        };
        let mut popup = PopupWindow {
            class: "Chrome_WidgetWin_1",
            style: WINDOW_STYLE(0x14c20000),
            ex_style: WINDOW_EX_STYLE(0x200100),
            bounds: &rect(3132, -476, 3278, 20),
        };

        assert_eq!(
            request.match_menu(WindowEvent::Shown, window, &popup, false),
            None
        );
        popup.ex_style |= WS_EX_TOPMOST;
        assert_eq!(
            request.match_menu(WindowEvent::RectChanged, window, &popup, false),
            Some(MenuMatch::Electron)
        );
    }

    #[test]
    fn follows_a_reused_electron_menu_when_it_leaves_its_previous_position() {
        let window = Window::from(2);
        let mut request = PlacementRequest {
            owner: Window::from(1),
            thread: 1,
            anchor: Point::new(3133, 23),
            created_at: Instant::now(),
            electron_callback: true,
            matched_window: None,
        };
        let mut popup = PopupWindow {
            class: "Chrome_WidgetWin_1",
            style: WINDOW_STYLE(0x14c20000),
            ex_style: WINDOW_EX_STYLE(0x200108),
            bounds: &rect(3135, 34, 3281, 530),
        };

        assert_eq!(
            request.match_menu(WindowEvent::Shown, window, &popup, false),
            None
        );
        let above_screen = rect(3133, -473, 3279, 23);
        popup.bounds = &above_screen;
        assert_eq!(
            request.match_menu(WindowEvent::RectChanged, window, &popup, false),
            Some(MenuMatch::Electron)
        );
        request.matched_window = Some(window);
        assert_eq!(
            request.match_menu(WindowEvent::RectChanged, Window::from(3), &popup, false),
            None
        );
        assert_eq!(
            request.match_menu(WindowEvent::RectChanged, window, &popup, false),
            Some(MenuMatch::Electron)
        );
    }

    #[test]
    fn anchors_a_menu_from_the_windows_tray_to_the_top_toolbar() {
        let anchor = Point::new(1750, 16);
        let work_area = rect(0, 32, 1920, 1080);
        let windows_position = rect(1720, 840, 1920, 1040);
        let cursor_position = rect(1720, 16, 1920, 216);
        let expected = Point::new(1720, 32);

        assert_eq!(
            anchored_position(&anchor, &work_area, &windows_position),
            expected
        );
        assert_eq!(
            anchored_position(&anchor, &work_area, &cursor_position),
            expected
        );
    }

    #[test]
    fn opens_upward_at_the_bottom_of_a_secondary_monitor() {
        let anchor = Point::new(-40, 882);
        let work_area = rect(-1600, -300, 0, 870);
        let popup = rect(1720, 840, 1920, 1040);

        assert_eq!(
            anchored_position(&anchor, &work_area, &popup),
            Point::new(-200, 670)
        );
    }

    #[test]
    fn keeps_a_tall_popup_inside_the_work_area() {
        let anchor = Point::new(60, 250);
        let work_area = rect(0, 30, 800, 630);
        let popup = rect(600, 150, 800, 550);

        assert_eq!(
            anchored_position(&anchor, &work_area, &popup),
            Point::new(60, 230)
        );
    }

    #[test]
    fn keeps_the_top_left_of_an_oversized_popup_reachable() {
        let anchor = Point::new(-15, 30);
        let work_area = rect(-800, 26, 0, 550);
        let popup = rect(100, 40, 1000, 640);

        assert_eq!(
            anchored_position(&anchor, &work_area, &popup),
            Point::new(-800, 26)
        );
    }
}
