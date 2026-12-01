pub use slu_ipc::commands::WegCli;
use slu_ipc::commands::WegCommand;

use seelen_core::{
    state::{WegItem, WegItemData},
    system_state::UserAppWindow,
};

use crate::{
    error::Result,
    platform::{
        shell,
        window::{Window, WindowState},
    },
    state::WEG_ITEMS_MANAGER,
    system_modules::apps::UserAppsManager,
};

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
        .filter(|w| {
            if let Some(win_umid) = w.umid.as_deref().filter(|u| !u.is_empty()) {
                if let Some(item_umid) = item.umid.as_deref().filter(|u| !u.is_empty()) {
                    return item_umid == win_umid;
                }
                if all_app_items
                    .iter()
                    .any(|other| other.umid.as_deref() == Some(win_umid))
                {
                    return false;
                }
                return item_matches_window_path(item, w);
            }

            if !item_matches_window_path(item, w) {
                return false;
            }

            if let Some(owner) = all_app_items
                .iter()
                .find(|other| item_matches_window_path(other, w))
                && owner.id != item.id
            {
                return false;
            }

            true
        })
        .collect()
}

pub fn process(cmd: WegCli) -> Result<()> {
    #[allow(irrefutable_let_patterns)]
    if let WegCommand::ForegroundOrRunApp { index } = cmd.subcommand {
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
                .unwrap_or_else(|| inner_data.path.to_string_lossy().to_string());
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
}
