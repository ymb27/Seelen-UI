#[cfg(windows)]
mod windows;

use std::{
    sync::LazyLock,
    time::{SystemTime, UNIX_EPOCH},
};

use seelen_core::system_state::{FocusedApp, UserAppWindow, WindowAttention, WindowHandle};

use crate::{
    error::{Result, ResultLogExt},
    event_manager,
    platform::window::Window,
    utils::lock_free::SyncVec,
};

use super::domain::{AppsSysEvent, AppsSystem, UserAppWinEvent, WindowChange};

#[cfg(windows)]
type Platform = windows::WindowsApps;

pub struct UserAppsManager {
    platform: Platform,
    /// The windows the user can interact with.
    pub interactable_windows: SyncVec<UserAppWindow>,
}

event_manager!(UserAppsManager, UserAppWinEvent);

impl UserAppsManager {
    pub fn instance() -> &'static Self {
        static MANAGER: LazyLock<UserAppsManager> = LazyLock::new(|| {
            let mut m = UserAppsManager::create();
            m.init().log_error();
            m
        });
        &MANAGER
    }

    fn create() -> Self {
        Self {
            platform: Platform::create(),
            interactable_windows: SyncVec::new(),
        }
    }

    fn init(&mut self) -> Result<()> {
        let mut windows = self.platform.list_windows();
        // The windows come in z-order (top-most first). Stamp last_foreground_at so that
        // clients sorting by that field preserve z-order on first load. Each item gets
        // now - index, keeping relative ordering without blocking any future foreground update.
        let now = now_millis();
        for (i, w) in windows.iter_mut().enumerate() {
            w.last_foreground_at = now - i as i64;
        }
        self.interactable_windows.replace(windows);
        self.platform.init(Self::on_platform_event)
    }

    fn on_platform_event(event: AppsSysEvent) {
        let manager = Self::instance();
        match event {
            AppsSysEvent::Added { window } => manager.add_window(*window),
            AppsSysEvent::Removed { hwnd } => manager.remove_window(hwnd),
            AppsSysEvent::Changed { hwnd, change } => manager.apply_change(hwnd, change),
            AppsSysEvent::BadgesChanged => manager.refresh_badge_values(),
        }
    }

    pub fn contains_win(&self, window: &Window) -> bool {
        let hwnd = window.handle();
        self.interactable_windows.any(|w| w.id.handle == hwnd)
    }

    /// Single locked check-and-insert, so a window reported twice is not duplicated.
    fn add_window(&self, mut window: UserAppWindow) {
        let hwnd = window.id.handle;
        if self.platform.is_focused(hwnd) {
            window.last_foreground_at = now_millis();
        }
        let inserted = self
            .interactable_windows
            .get_or_insert_with(|w| w.id.handle == hwnd, || window);
        if inserted {
            Self::send(UserAppWinEvent::Added(hwnd));
        }
    }

    fn remove_window(&self, hwnd: WindowHandle) {
        let mut removed = false;
        self.interactable_windows.retain(|w| {
            let keep = w.id.handle != hwnd;
            removed |= !keep;
            keep
        });
        if removed {
            Self::send(UserAppWinEvent::Removed(hwnd));
        }
    }

    fn apply_change(&self, hwnd: WindowHandle, change: WindowChange) {
        let mut changed = false;
        // The foreground change clears the attention while holding this same lock, so the
        // attention checks below can not race with the window being activated.
        self.interactable_windows.for_each(|data| {
            if data.id.handle == hwnd {
                changed = self.update_window_data(data, change.clone());
            }
        });
        if changed {
            Self::send(UserAppWinEvent::Updated(hwnd));
        }
    }

    /// Returns whether the window data changed.
    fn update_window_data(&self, data: &mut UserAppWindow, change: WindowChange) -> bool {
        match change {
            WindowChange::Title {
                title,
                app_name,
                umid,
                relaunch,
                prevent_pinning,
            } => {
                data.badge_value = umid
                    .as_deref()
                    .and_then(|umid| self.platform.badge_value(umid));
                data.title = title;
                data.app_name = app_name;
                data.umid = umid;
                data.relaunch = relaunch;
                data.prevent_pinning = prevent_pinning;
            }
            WindowChange::Placement {
                is_zoomed,
                is_fullscreen,
                rect,
                monitor,
            } => {
                if data.is_zoomed == is_zoomed
                    && data.is_fullscreen == is_fullscreen
                    && data.rect == rect
                    && data.monitor == monitor
                {
                    return false;
                }
                data.is_zoomed = is_zoomed;
                data.is_fullscreen = is_fullscreen;
                data.rect = rect;
                data.monitor = monitor;
            }
            WindowChange::Foreground {
                is_zoomed,
                is_fullscreen,
                rect,
                monitor,
            } => {
                data.last_foreground_at = now_millis();
                data.attention = WindowAttention::None;
                data.is_zoomed = is_zoomed;
                data.is_fullscreen = is_fullscreen;
                data.rect = rect;
                data.monitor = monitor;
            }
            WindowChange::Minimized { minimized } => {
                data.is_iconic = minimized;
            }
            WindowChange::Attention { attention } => {
                if data.attention == attention {
                    return false;
                }
                let allowed = match attention {
                    // the active window is already in front of the user
                    WindowAttention::Flashing => !self.platform.is_focused(data.id.handle),
                    // only a flash still in progress can end highlighted, not an activated window
                    WindowAttention::Highlighted => data.attention == WindowAttention::Flashing,
                    WindowAttention::None => true,
                };
                if !allowed {
                    return false;
                }
                data.attention = attention;
            }
            WindowChange::BadgeIcon {
                icon_path,
                updated_at,
            } => {
                data.badge_icon_path = icon_path;
                data.badge_updated_at = updated_at;
            }
        }
        true
    }

    fn refresh_badge_values(&self) {
        let changed = apply_badge_refresh(&self.interactable_windows, |umid| {
            self.platform.badge_value(umid)
        });
        if changed {
            Self::send(UserAppWinEvent::BatchUpdated);
        }
    }

    pub fn focused_app(&self) -> FocusedApp {
        self.platform.focused_app()
    }

    pub fn mouse_position(&self) -> [i32; 2] {
        self.platform.mouse_position()
    }

    pub fn is_key_down(&self, key: &str) -> Result<bool> {
        self.platform.is_key_down(key)
    }

    pub fn toggle_desktop(&self) -> Result<()> {
        self.platform.toggle_desktop()
    }
}

fn apply_badge_refresh(
    windows: &SyncVec<UserAppWindow>,
    mut lookup: impl FnMut(&str) -> Option<seelen_core::system_state::BadgeValue>,
) -> bool {
    let mut changed = false;
    windows.for_each(|w| {
        let value = w.umid.as_deref().and_then(&mut lookup);
        if w.badge_value != value {
            w.badge_value = value;
            changed = true;
        }
    });
    changed
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use seelen_core::system_state::{BadgeValue, ProcessInformation, WindowIdentity};

    fn make_window(handle: WindowHandle, umid: Option<&str>) -> UserAppWindow {
        let id = WindowIdentity::from_handle(handle);
        UserAppWindow {
            id,
            #[allow(deprecated)]
            hwnd: id,
            monitor: "mon-1".into(),
            title: "App".into(),
            app_name: "App".into(),
            is_zoomed: false,
            is_iconic: false,
            is_fullscreen: false,
            umid: umid.map(str::to_string),
            process: ProcessInformation { id: 1, path: None },
            prevent_pinning: false,
            relaunch: None,
            rect: None,
            last_foreground_at: 0,
            attention: WindowAttention::None,
            badge_icon_path: None,
            badge_updated_at: 0,
            badge_value: None,
        }
    }

    #[test]
    fn badge_refresh_reports_single_change_for_batch_and_false_when_unchanged() {
        let windows = SyncVec::new();
        windows.replace(
            (1..=5)
                .map(|i| make_window(i, Some("Vendor.Chat")))
                .collect(),
        );

        // 0 changes when no badge exists
        assert!(!apply_badge_refresh(&windows, |_| None));

        // 5 windows updated in one batch -> single true signal
        assert!(apply_badge_refresh(&windows, |_| Some(BadgeValue::Count(
            3
        ))));

        // Repeating the same badge value produces no redundant broadcast
        assert!(!apply_badge_refresh(&windows, |_| Some(BadgeValue::Count(
            3
        ))));
    }
}
