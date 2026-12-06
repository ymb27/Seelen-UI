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
}
