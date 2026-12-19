use std::sync::LazyLock;

pub use slu_ipc::commands::WegCli;
use slu_ipc::commands::WegCommand;

use seelen_core::{
    resource::{WidgetId, WidgetTriggerPayload},
    state::{WegItem, WegItemData},
    system_state::{MonitorId, UserAppWindow, WindowHandle, WindowIdentity},
};
use tauri::Manager;

use crate::{
    app::get_app_handle,
    error::Result,
    platform::{
        cursor,
        monitor::Monitor,
        shell,
        window::{Window, WindowState},
    },
    state::{FULL_STATE, WEG_ITEMS_MANAGER},
    system_modules::{apps::UserAppsManager, monitors::MonitorManager},
    tauri_handlers::Handlers,
    utils::lock_free::TracedMutex,
    widgets::webview::{self, WidgetWebviewLabel},
};

/// Foreground window remembered right before revealing the dock via shortcut so dismissing the dock
/// can hand focus back cleanly without altering maximized/fullscreen window states.
static PREVIOUS_FOREGROUND: LazyLock<TracedMutex<Option<WindowIdentity>>> =
    LazyLock::new(|| TracedMutex::new(None));

/// Mirrors `getWindowsForItem` from the frontend (`src/ui/svelte/weg/state/dockItems.ts`).
///
/// Grouping rules:
///   1. Both item and window have a umid -> exact umid equality only (PWAs / profiles stay separate).
///   2. Window has a umid, item has none -> match by normalized executable path, unless another item
///      already owns that exact umid.
///   3. Window has no umid -> match by normalized executable path; if multiple items share the same
///      executable, only the first matching item claims it.
fn normalize_app_path(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

fn normalize_working_dir(path: &str) -> String {
    let normalized = normalize_app_path(path);
    if normalized.is_empty() {
        return normalized;
    }
    let trimmed = normalized.trim_end_matches('\\');
    if trimmed.is_empty() {
        return "\\".to_string();
    }
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        if normalized.len() > 2 {
            return format!("{trimmed}\\");
        }
        return trimmed.to_string();
    }
    trimmed.to_string()
}

fn item_executable_path(item: &WegItemData) -> String {
    item.relaunch
        .as_ref()
        .map(|r| normalize_app_path(&r.command))
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| normalize_app_path(&item.path.to_string_lossy()))
}

fn item_matches_window_relaunch(
    item: &WegItemData,
    win: &UserAppWindow,
    ignore_unknown_window_working_dir: bool,
) -> bool {
    let Some(win_relaunch) = &win.relaunch else {
        return false;
    };
    let win_cmd = normalize_app_path(&win_relaunch.command);
    let item_cmd = item_executable_path(item);
    if !win_cmd.is_empty() && item_cmd != win_cmd {
        return false;
    }

    let item_args = item
        .relaunch
        .as_ref()
        .and_then(|r| r.args.as_ref())
        .map(|a| a.to_string().trim().to_string())
        .unwrap_or_default();
    let win_args = win_relaunch
        .args
        .as_ref()
        .map(|a| a.to_string().trim().to_string())
        .unwrap_or_default();
    if item_args != win_args {
        return false;
    }

    let win_wd = win_relaunch
        .working_dir
        .as_ref()
        .map(|d| normalize_working_dir(&d.to_string_lossy()))
        .unwrap_or_default();
    if win_wd.is_empty() && ignore_unknown_window_working_dir {
        return true;
    }

    let item_wd = item
        .relaunch
        .as_ref()
        .and_then(|r| r.working_dir.as_ref())
        .map(|d| normalize_working_dir(&d.to_string_lossy()))
        .unwrap_or_default();
    item_wd == win_wd
}

fn pick_best_relaunch_owner<'a>(
    candidates: &[&'a WegItemData],
    win: &UserAppWindow,
) -> Option<&'a WegItemData> {
    if let Some(exact) = candidates
        .iter()
        .copied()
        .find(|other| item_matches_window_relaunch(other, win, false))
    {
        return Some(exact);
    }

    let win_wd_empty = win
        .relaunch
        .as_ref()
        .and_then(|r| r.working_dir.as_ref())
        .map(|d| normalize_working_dir(&d.to_string_lossy()))
        .unwrap_or_default()
        .is_empty();
    if win.relaunch.is_some()
        && win_wd_empty
        && let Some(by_cmd_and_args) = candidates
            .iter()
            .copied()
            .find(|other| item_matches_window_relaunch(other, win, true))
    {
        return Some(by_cmd_and_args);
    }

    if let Some(by_path) = candidates
        .iter()
        .copied()
        .find(|other| item_matches_window_path(other, win))
    {
        return Some(by_path);
    }

    candidates
        .iter()
        .copied()
        .find(|other| other.relaunch.is_none())
        .or_else(|| candidates.first().copied())
}

fn find_window_owner<'a>(
    win: &UserAppWindow,
    all_app_items: &'a [&WegItemData],
) -> Option<&'a WegItemData> {
    let win_umid = win.umid.as_deref().filter(|u| !u.is_empty());
    if let Some(win_umid) = win_umid {
        let umid_candidates: Vec<&WegItemData> = all_app_items
            .iter()
            .copied()
            .filter(|other| other.umid.as_deref() == Some(win_umid))
            .collect();
        if !umid_candidates.is_empty() {
            return pick_best_relaunch_owner(&umid_candidates, win);
        }
    }

    // Never let an item with a different non-empty UMID claim a window with `win_umid` via path
    // fallback (e.g. pinned PWA.A must not claim running PWA.B sharing the same executable).
    let path_candidates: Vec<&WegItemData> = all_app_items
        .iter()
        .copied()
        .filter(|other| {
            (win_umid.is_none() || other.umid.as_deref().is_none_or(str::is_empty))
                && item_matches_window_path(other, win)
        })
        .collect();
    if path_candidates.is_empty() {
        return None;
    }
    pick_best_relaunch_owner(&path_candidates, win)
}

fn item_matches_window_path(item: &WegItemData, win: &UserAppWindow) -> bool {
    let win_path = win
        .process
        .path
        .as_ref()
        .map(|p| normalize_app_path(&p.to_string_lossy()))
        .unwrap_or_default();

    if win_path.is_empty() {
        return false;
    }

    let item_command = item
        .relaunch
        .as_ref()
        .map(|r| normalize_app_path(&r.command));
    let item_path = normalize_app_path(&item.path.to_string_lossy());

    item_command.as_deref() == Some(win_path.as_str()) || item_path == win_path
}

fn get_windows_for_item<'a>(
    item: &WegItemData,
    interactables: &'a [UserAppWindow],
    all_app_items: &[&WegItemData],
) -> Vec<&'a UserAppWindow> {
    interactables
        .iter()
        .filter(|w| find_window_owner(w, all_app_items).is_some_and(|owner| owner.id == item.id))
        .collect()
}

fn pick_toggle_monitor<F>(
    cursor_monitor: Option<&MonitorId>,
    foreground_monitor: Option<&MonitorId>,
    primary_monitor: Option<&MonitorId>,
    connected_monitors: &[MonitorId],
    is_enabled_on: F,
) -> Option<MonitorId>
where
    F: Fn(&MonitorId) -> bool,
{
    for candidate in [cursor_monitor, foreground_monitor, primary_monitor]
        .into_iter()
        .flatten()
    {
        if is_enabled_on(candidate) {
            return Some(candidate.clone());
        }
    }
    connected_monitors
        .iter()
        .find(|id| is_enabled_on(id))
        .cloned()
}

fn is_window_owned_by(win: &Window, target_hwnd: WindowHandle) -> bool {
    win.handle() == target_hwnd
        || win
            .owner()
            .is_some_and(|owner| owner.handle() == target_hwnd)
}

fn weg_webview_hwnd(monitor_id: &MonitorId) -> Option<WindowHandle> {
    let label =
        WidgetWebviewLabel::new(&WidgetId::known_weg(), Some(&monitor_id.to_string()), None);
    get_app_handle()
        .get_webview_window(&label.raw)
        .and_then(|webview| webview::native_window(&webview).ok())
        .map(|win| win.handle())
}

fn is_any_weg_window(win: &Window, connected_monitors: &[MonitorId]) -> bool {
    connected_monitors
        .iter()
        .filter_map(weg_webview_hwnd)
        .any(|hwnd| is_window_owned_by(win, hwnd))
}

fn restore_previous_focus(dock_hwnd: WindowHandle) -> Result<()> {
    let fg = Window::get_foregrounded();
    if !fg.is_window() || !is_window_owned_by(&fg, dock_hwnd) {
        return Ok(());
    }

    let previous = PREVIOUS_FOREGROUND.lock().take();
    if let Some(prev_id) = previous
        && let Ok(prev_win) = Window::try_from(&prev_id)
        && prev_win.handle() != dock_hwnd
        && prev_win.is_window()
        && prev_win.is_visible()
        && !prev_win.is_minimized()
        && !prev_win.is_cloaked()
        && prev_win.focus().is_ok()
    {
        return Ok(());
    }

    // Fallback: move focus to the desktop shell so `isSelfFocused` does not keep the dock open
    // when the previously focused window was closed or minimized.
    if let Ok(windows) = Window::enumerate()
        && let Some(desktop) = windows
            .into_iter()
            .find(|w| w.is_desktop() && w.is_window())
    {
        let _ = desktop.focus();
    }
    Ok(())
}

pub fn restore_previous_focus_for_webview(webview: &tauri::WebviewWindow) -> Result<()> {
    let dock_hwnd = webview::native_window(webview)?.handle();
    restore_previous_focus(dock_hwnd)
}

fn toggle_visibility() -> Result<()> {
    let state = FULL_STATE.load();
    let weg_id = WidgetId::known_weg();
    if !state.is_widget_enabled(&weg_id) {
        return Ok(());
    }

    let connected_monitors = MonitorManager::instance().get_cached_ids();
    let cursor_monitor = cursor::position()
        .ok()
        .and_then(|pos| Monitor::at_point(&pos).stable_id().ok());
    let fg = Window::get_foregrounded();
    let fg_monitor = fg.is_window().then(|| fg.monitor_id());
    let primary_monitor = Monitor::primary().stable_id().ok();

    let Some(target_monitor) = pick_toggle_monitor(
        cursor_monitor.as_ref(),
        fg_monitor.as_ref(),
        primary_monitor.as_ref(),
        &connected_monitors,
        |id| connected_monitors.contains(id) && state.is_widget_enable_on_monitor(&weg_id, id),
    ) else {
        return Ok(());
    };

    let dock_hwnd = weg_webview_hwnd(&target_monitor);
    let mut payload = WidgetTriggerPayload::new(weg_id);
    payload.monitor_id = Some(target_monitor);

    if let Some(hwnd) = dock_hwnd
        && fg.is_window()
        && is_window_owned_by(&fg, hwnd)
    {
        payload.add_custom_arg("action", serde_json::json!("hide"));
        Handlers::trigger_widget(payload)?;
        let _ = restore_previous_focus(hwnd);
        return Ok(());
    }

    if fg.is_window() && !is_any_weg_window(&fg, &connected_monitors) {
        PREVIOUS_FOREGROUND.lock().replace(fg.id());
    }

    payload.add_custom_arg("action", serde_json::json!("toggle"));
    Handlers::trigger_widget(payload)
}

pub fn process(cmd: WegCli) -> Result<()> {
    match cmd.subcommand {
        WegCommand::ForegroundOrRunApp { index } => {
            let weg_items = WEG_ITEMS_MANAGER.get();

            let all_items: Vec<&WegItemData> = weg_items
                .left
                .iter()
                .chain(weg_items.center.iter())
                .chain(weg_items.right.iter())
                .filter_map(|item| match item {
                    WegItem::AppOrFile(data) => Some(data),
                    _ => None,
                })
                .collect();

            if all_items.len() <= index {
                return Ok(());
            }

            let inner_data = all_items[index];

            let interactables = UserAppsManager::instance().interactable_windows.to_vec();
            let windows = get_windows_for_item(inner_data, &interactables, &all_items);

            if windows.is_empty() {
                let command = inner_data
                    .relaunch
                    .as_ref()
                    .map(|r| r.command.clone())
                    .unwrap_or_else(|| {
                        let is_shortcut = inner_data
                            .path
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"));
                        if is_shortcut {
                            inner_data.path.to_string_lossy().to_string()
                        } else if inner_data.path.as_os_str().is_empty() {
                            inner_data
                                .umid
                                .as_deref()
                                .map(|u| format!("shell:AppsFolder\\{u}"))
                                .unwrap_or_default()
                        } else {
                            inner_data.path.to_string_lossy().to_string()
                        }
                    });
                let args = inner_data
                    .relaunch
                    .as_ref()
                    .and_then(|r| r.args.as_ref())
                    .map(|a| a.to_string());
                let working_dir = inner_data
                    .relaunch
                    .as_ref()
                    .and_then(|r| r.working_dir.clone());
                shell::execute(&command, args.as_deref(), working_dir.as_deref(), false)?;
            } else {
                let focused = windows
                    .iter()
                    .find(|w| Window::from(w.id.handle).is_focused());
                if let Some(w) = focused {
                    Window::from(w.id.handle).set_state_async(WindowState::Minimized)?;
                } else if let Some(w) = windows.first() {
                    let window = Window::from(w.id.handle);
                    if window.is_window() {
                        window.unminimize()?;
                        window.focus()?;
                    }
                }
            }
        }
        WegCommand::ToggleVisibility => {
            toggle_visibility()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use seelen_core::system_state::{ProcessInformation, WindowAttention, WindowIdentity};
    use uuid::Uuid;

    fn make_window(handle: isize, umid: Option<&str>, path: &str) -> UserAppWindow {
        UserAppWindow {
            id: WindowIdentity::from_handle(handle),
            #[allow(deprecated)]
            hwnd: WindowIdentity::from_handle(handle),
            monitor: "monitor-a".into(),
            title: "Win".into(),
            app_name: "App".into(),
            is_zoomed: false,
            is_iconic: false,
            is_fullscreen: false,
            umid: umid.map(str::to_string),
            process: ProcessInformation {
                id: 1,
                path: Some(path.into()),
            },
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

    fn make_item(umid: Option<&str>, path: &str) -> WegItemData {
        WegItemData {
            id: Uuid::new_v4(),
            display_name: "App".into(),
            umid: umid.map(str::to_string),
            path: path.into(),
            pinned: false,
            prevent_pinning: false,
            relaunch: None,
        }
    }

    #[test]
    fn battlenet_windows_with_and_without_umid_match_same_item() {
        let exe = r"C:\Program Files (x86)\Battle.net\Battle.net.exe";
        let item = make_item(Some("BlizzardEntertainment.Battlenet.beta"), exe);
        let w_no_umid = make_window(1, None, exe);
        let w_umid = make_window(2, Some("BlizzardEntertainment.Battlenet.beta"), exe);
        let wins = [w_no_umid, w_umid];

        let matched = get_windows_for_item(&item, &wins, &[&item]);
        assert_eq!(matched.len(), 2);
    }

    #[test]
    fn distinct_umids_on_same_exe_stay_separate() {
        let exe = r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe";
        let edge = make_item(Some("MSEdge"), exe);
        let pwa = make_item(Some("MSEdge._crx_yt"), exe);
        let w_edge = make_window(1, Some("MSEdge"), exe);
        let w_pwa = make_window(2, Some("MSEdge._crx_yt"), exe);
        let w_no_umid = make_window(3, None, exe);
        let all = [&edge, &pwa];
        let wins = [w_edge, w_pwa, w_no_umid];

        let edge_matched = get_windows_for_item(&edge, &wins, &all);
        let pwa_matched = get_windows_for_item(&pwa, &wins, &all);
        assert_eq!(edge_matched.len(), 2);
        assert_eq!(pwa_matched.len(), 1);
        assert_eq!(pwa_matched[0].id.handle, 2);
    }

    #[test]
    fn shared_umid_items_assign_unique_window_owner_preferring_relaunch_match() {
        use seelen_core::system_state::Relaunch;

        let exe = r"C:\Apps\Code.exe";
        let mut item_a = make_item(Some("VSCode"), exe);
        item_a.relaunch = Some(Relaunch {
            command: exe.into(),
            args: None,
            working_dir: Some(r"C:\RepoA".into()),
            icon: None,
        });
        let mut item_b = make_item(Some("VSCode"), exe);
        item_b.relaunch = Some(Relaunch {
            command: exe.into(),
            args: None,
            working_dir: Some(r"C:\RepoB".into()),
            icon: None,
        });

        let w_plain = make_window(10, Some("VSCode"), exe);
        let mut w_repo_b = make_window(11, Some("VSCode"), exe);
        w_repo_b.relaunch = Some(Relaunch {
            command: exe.into(),
            args: None,
            working_dir: Some(r"C:\RepoB".into()),
            icon: None,
        });

        let all = [&item_a, &item_b];
        let wins = [w_plain, w_repo_b];
        let a_matched = get_windows_for_item(&item_a, &wins, &all);
        let b_matched = get_windows_for_item(&item_b, &wins, &all);
        assert_eq!(
            a_matched.iter().map(|w| w.id.handle).collect::<Vec<_>>(),
            vec![10]
        );
        assert_eq!(
            b_matched.iter().map(|w| w.id.handle).collect::<Vec<_>>(),
            vec![11]
        );
    }

    #[test]
    fn distinct_umid_item_never_claims_other_pwa_and_unknown_window_wd_matches_by_args() {
        use seelen_core::system_state::{Relaunch, RelaunchArguments};

        let edge_exe = r"C:\Program Files\Edge\msedge.exe";
        let pwa_a = make_item(Some("MSEdge._crx_A"), edge_exe);
        let win_pwa_b = make_window(20, Some("MSEdge._crx_B"), edge_exe);
        assert!(get_windows_for_item(&pwa_a, &[win_pwa_b], &[&pwa_a]).is_empty());

        let app_exe = r"C:\Apps\app.exe";
        let mut work = make_item(Some("Vendor.App"), app_exe);
        work.relaunch = Some(Relaunch {
            command: app_exe.into(),
            args: Some(RelaunchArguments::String("--work".into())),
            working_dir: Some(r"C:\Work".into()),
            icon: None,
        });
        let mut play = make_item(Some("Vendor.App"), app_exe);
        play.relaunch = Some(Relaunch {
            command: app_exe.into(),
            args: Some(RelaunchArguments::String("--play".into())),
            working_dir: Some(r"C:\Play".into()),
            icon: None,
        });
        let mut win_play = make_window(21, Some("Vendor.App"), app_exe);
        win_play.relaunch = Some(Relaunch {
            command: app_exe.into(),
            args: Some(RelaunchArguments::String("--play".into())),
            working_dir: None,
            icon: None,
        });

        let all = [&work, &play];
        assert!(get_windows_for_item(&work, &[win_play.clone()], &all).is_empty());
        assert_eq!(get_windows_for_item(&play, &[win_play], &all).len(), 1);

        // Packaged MSIX (empty path, AppsFolder) vs explicit helper.exe sharing the same UMID:
        // helper window must always route to helper regardless of dock item order.
        let msix = make_item(Some("Pkg!App"), "");
        let mut helper = make_item(Some("Pkg!App"), "");
        helper.relaunch = Some(Relaunch {
            command: r"C:\Tools\helper.exe".into(),
            args: None,
            working_dir: None,
            icon: None,
        });
        let mut win_helper = make_window(22, Some("Pkg!App"), r"C:\Tools\helper.exe");
        win_helper.relaunch = Some(Relaunch {
            command: r"C:\Tools\helper.exe".into(),
            args: None,
            working_dir: None,
            icon: None,
        });
        let win_msix = make_window(23, Some("Pkg!App"), r"C:\WindowsApps\Pkg\app.exe");

        for all_pair in [[&msix, &helper], [&helper, &msix]] {
            assert_eq!(
                get_windows_for_item(&msix, &[win_helper.clone(), win_msix.clone()], &all_pair)
                    .iter()
                    .map(|w| w.id.handle)
                    .collect::<Vec<_>>(),
                vec![23]
            );
            assert_eq!(
                get_windows_for_item(&helper, &[win_helper.clone(), win_msix.clone()], &all_pair)
                    .iter()
                    .map(|w| w.id.handle)
                    .collect::<Vec<_>>(),
                vec![22]
            );
        }
    }

    #[test]
    fn pick_toggle_monitor_prefers_cursor_then_foreground_then_primary_then_connected() {
        let mon_a = MonitorId("mon-a".to_string());
        let mon_b = MonitorId("mon-b".to_string());
        let mon_c = MonitorId("mon-c".to_string());
        let connected = [mon_a.clone(), mon_b.clone(), mon_c.clone()];

        assert_eq!(
            pick_toggle_monitor(Some(&mon_b), Some(&mon_a), Some(&mon_c), &connected, |_| {
                true
            }),
            Some(mon_b.clone())
        );
        assert_eq!(
            pick_toggle_monitor(
                Some(&mon_b),
                Some(&mon_a),
                Some(&mon_c),
                &connected,
                |id| id != &mon_b
            ),
            Some(mon_a.clone())
        );
        assert_eq!(
            pick_toggle_monitor(
                Some(&mon_b),
                Some(&mon_a),
                Some(&mon_c),
                &connected,
                |id| id == &mon_c
            ),
            Some(mon_c.clone())
        );
        assert_eq!(
            pick_toggle_monitor(None, None, None, &connected, |id| id == &mon_b),
            Some(mon_b.clone())
        );
        assert_eq!(
            pick_toggle_monitor(Some(&mon_a), Some(&mon_b), Some(&mon_c), &connected, |_| {
                false
            }),
            None
        );
    }
}
