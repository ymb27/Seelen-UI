use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    resource::PluginId,
    system_state::{Relaunch, RelaunchArguments},
};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[cfg_attr(all(feature = "gen-binds", not(feature = "salvo")), derive(ts_rs::TS))]
#[serde(default, rename_all = "camelCase")]
pub struct WegItemData {
    /// internal UUID to differentiate items
    pub id: uuid::Uuid,
    /// display name of the item
    pub display_name: String,
    /// Application user model id.
    pub umid: Option<String>,
    /// path to file or program.
    pub path: PathBuf,
    /// the item will persist after all windows are closed
    pub pinned: bool,
    /// this item should not be pinnable
    pub prevent_pinning: bool,
    /// custom information to relaunch this app, if none, UMID or path should be used
    pub relaunch: Option<Relaunch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(all(feature = "gen-binds", not(feature = "salvo")), derive(ts_rs::TS))]
#[serde(tag = "type")]
pub enum WegItem {
    #[serde(alias = "PinnedApp", alias = "Pinned")]
    DeprecatedOldPinned(OldWegItemData),
    AppOrFile(WegItemData),
    Separator {
        id: uuid::Uuid,
    },
    Media {
        id: uuid::Uuid,
    },
    /// deprecated: migrated to `Plugin { plugin: "@default/weg-start-menu" }` on load
    #[serde(rename = "StartMenu")]
    DeprecatedStartMenu {
        id: uuid::Uuid,
    },
    /// deprecated: migrated to `Plugin { plugin: "@default/weg-show-desktop" }` on load
    #[serde(rename = "ShowDesktop")]
    DeprecatedShowDesktop {
        id: uuid::Uuid,
    },
    /// deprecated: migrated to `Plugin { plugin: "@default/weg-trash-bin" }` on load
    #[serde(rename = "TrashBin")]
    DeprecatedTrashBin {
        id: uuid::Uuid,
    },
    Plugin {
        id: uuid::Uuid,
        plugin: PluginId,
    },
}

impl WegItem {
    pub fn id(&self) -> &uuid::Uuid {
        match self {
            WegItem::DeprecatedOldPinned(data) => &data.id,
            WegItem::AppOrFile(data) => &data.id,
            WegItem::Separator { id } => id,
            WegItem::Media { id } => id,
            WegItem::DeprecatedStartMenu { id } => id,
            WegItem::DeprecatedShowDesktop { id } => id,
            WegItem::DeprecatedTrashBin { id } => id,
            WegItem::Plugin { id, .. } => id,
        }
    }

    fn set_id(&mut self, identifier: uuid::Uuid) {
        match self {
            WegItem::DeprecatedOldPinned(data) => data.id = identifier,
            WegItem::AppOrFile(data) => data.id = identifier,
            WegItem::Separator { id } => *id = identifier,
            WegItem::Media { id } => *id = identifier,
            WegItem::DeprecatedStartMenu { id } => *id = identifier,
            WegItem::DeprecatedShowDesktop { id } => *id = identifier,
            WegItem::DeprecatedTrashBin { id } => *id = identifier,
            WegItem::Plugin { id, .. } => *id = identifier,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(all(feature = "gen-binds", not(feature = "salvo")), derive(ts_rs::TS))]
#[serde(default, rename_all = "camelCase")]
#[cfg_attr(all(feature = "gen-binds", not(feature = "salvo")), ts(export))]
pub struct WegItems {
    /// Whether the reordering possible on the weg
    pub is_reorder_disabled: bool,
    pub left: Vec<WegItem>,
    pub center: Vec<WegItem>,
    pub right: Vec<WegItem>,
}

impl WegItems {
    fn migrate_item(item: WegItem) -> Option<WegItem> {
        let mut data = match item {
            WegItem::DeprecatedOldPinned(data) => data,
            WegItem::DeprecatedStartMenu { id } => {
                return Some(WegItem::Plugin {
                    id,
                    plugin: "@default/weg-start-menu".into(),
                });
            }
            WegItem::DeprecatedShowDesktop { id } => {
                return Some(WegItem::Plugin {
                    id,
                    plugin: "@default/weg-show-desktop".into(),
                });
            }
            WegItem::DeprecatedTrashBin { id } => {
                return Some(WegItem::Plugin {
                    id,
                    plugin: "@default/weg-trash-bin".into(),
                });
            }
            other => return Some(other),
        };

        // migration step for items before v2.1.6
        if data.subtype == OldWegItemSubtype::UnknownV2_1_6 {
            data.subtype = if data.relaunch_program.to_lowercase().contains(".exe") {
                OldWegItemSubtype::App
            } else if data.path.is_dir() {
                OldWegItemSubtype::Folder
            } else {
                OldWegItemSubtype::File
            };
        }

        if data.subtype == OldWegItemSubtype::Folder {
            return None;
        }

        // migration of old scheme before v2.5
        if let Some(args) = &data.relaunch_args
            && data.relaunch_program.contains("explorer")
            && args.to_string().starts_with("shell:AppsFolder")
        {
            data.relaunch_program = args.to_string();
            data.relaunch_args = None;
        }

        if data.relaunch_program.is_empty() {
            data.relaunch_program = data.path.to_string_lossy().to_string();
        }

        let relaunch = Some(Relaunch {
            command: data.relaunch_program,
            args: data.relaunch_args,
            working_dir: data.relaunch_in,
            icon: None,
        });

        Some(WegItem::AppOrFile(WegItemData {
            id: data.id,
            display_name: data.display_name,
            umid: data.umid,
            path: data.path,
            pinned: true,
            prevent_pinning: data.pin_disabled,
            relaunch,
        }))
    }

    fn migrate_items(items: Vec<WegItem>) -> Vec<WegItem> {
        items.into_iter().filter_map(Self::migrate_item).collect()
    }

    pub fn migrate(&mut self) {
        self.left = Self::migrate_items(std::mem::take(&mut self.left));
        self.center = Self::migrate_items(std::mem::take(&mut self.center));
        self.right = Self::migrate_items(std::mem::take(&mut self.right));
    }

    fn sanitize_items(dict: &mut HashSet<uuid::Uuid>, items: Vec<WegItem>) -> Vec<WegItem> {
        let mut result = Vec::new();
        for mut item in items {
            if let WegItem::AppOrFile(data) = &item {
                let should_ensure_path =
                    data.umid.is_none() || data.path.extension().is_some_and(|e| e == "lnk");
                if should_ensure_path && !data.path.exists() {
                    continue;
                }
            }

            if item.id().is_nil() {
                item.set_id(uuid::Uuid::new_v4());
            }

            if !dict.contains(item.id()) {
                dict.insert(*item.id());
                result.push(item);
            }
        }
        result
    }

    pub fn sanitize(&mut self) {
        self.migrate();
        let mut dict = HashSet::new();
        self.left = Self::sanitize_items(&mut dict, std::mem::take(&mut self.left));
        self.center = Self::sanitize_items(&mut dict, std::mem::take(&mut self.center));
        self.right = Self::sanitize_items(&mut dict, std::mem::take(&mut self.right));
        self.deduplicate_apps();
    }

    /// Merges duplicate `AppOrFile` items across all sections (e.g. a `umid: None` item and a
    /// `umid: Some(...)` item for the same executable) while keeping distinct UMIDs (PWAs / browser
    /// profiles) separate.
    fn deduplicate_apps(&mut self) {
        let mut seen: Vec<WegItemData> = Vec::new();
        let mut positions: Vec<(usize, usize)> = Vec::new();

        let mut sections = [
            std::mem::take(&mut self.left),
            std::mem::take(&mut self.center),
            std::mem::take(&mut self.right),
        ];

        for sec_idx in 0..sections.len() {
            let original = std::mem::take(&mut sections[sec_idx]);
            for item in original {
                match item {
                    WegItem::AppOrFile(data) => {
                        if let Some(dup_idx) = seen.iter().position(|e| is_same_app_item(e, &data))
                        {
                            merge_app_item(&mut seen[dup_idx], data);
                            let (prev_sec, prev_pos) = positions[dup_idx];
                            if let Some(WegItem::AppOrFile(slot)) =
                                sections[prev_sec].get_mut(prev_pos)
                            {
                                *slot = seen[dup_idx].clone();
                            }
                        } else {
                            let pos = sections[sec_idx].len();
                            seen.push(data.clone());
                            positions.push((sec_idx, pos));
                            sections[sec_idx].push(WegItem::AppOrFile(data));
                        }
                    }
                    other => sections[sec_idx].push(other),
                }
            }
        }

        let [left, center, right] = sections;
        self.left = left;
        self.center = center;
        self.right = right;
    }
}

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
        // Pure backslash root(s) such as `\` or `\\` must stay distinct from empty/unset.
        return "\\".to_string();
    }
    // Preserve explicit drive root (`c:\`, `c:\\` -> `c:\`) without turning drive-relative `c:`
    // into `c:\`.
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        if normalized.len() > 2 {
            return format!("{trimmed}\\");
        }
        return trimmed.to_string();
    }
    trimmed.to_string()
}

fn is_shortcut_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
}

fn item_executable_path(item: &WegItemData) -> String {
    item.relaunch
        .as_ref()
        .map(|r| normalize_app_path(&r.command))
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| normalize_app_path(&item.path.to_string_lossy()))
}

fn item_relaunch_args(item: &WegItemData) -> String {
    item.relaunch
        .as_ref()
        .and_then(|r| r.args.as_ref())
        .map(|args| args.to_string().trim().to_string())
        .unwrap_or_default()
}

fn item_working_dir(item: &WegItemData) -> String {
    item.relaunch
        .as_ref()
        .and_then(|r| r.working_dir.as_ref())
        .map(|dir| normalize_working_dir(&dir.to_string_lossy()))
        .unwrap_or_default()
}

fn has_conflicting_non_empty_launch_spec(a: &WegItemData, b: &WegItemData) -> bool {
    let args_a = item_relaunch_args(a);
    let args_b = item_relaunch_args(b);
    if !args_a.is_empty() && !args_b.is_empty() && args_a != args_b {
        return true;
    }
    let wd_a = item_working_dir(a);
    let wd_b = item_working_dir(b);
    !wd_a.is_empty() && !wd_b.is_empty() && wd_a != wd_b
}

fn has_identical_pinned_launch_spec(a: &WegItemData, b: &WegItemData) -> bool {
    let lnk_a = is_shortcut_path(&a.path);
    let lnk_b = is_shortcut_path(&b.path);
    if lnk_a || lnk_b {
        if !(lnk_a && lnk_b) {
            return false;
        }
        if normalize_app_path(&a.path.to_string_lossy())
            != normalize_app_path(&b.path.to_string_lossy())
        {
            return false;
        }
        if let (Some(ra), Some(rb)) = (&a.relaunch, &b.relaunch) {
            return normalize_app_path(&ra.command) == normalize_app_path(&rb.command)
                && item_relaunch_args(a) == item_relaunch_args(b)
                && item_working_dir(a) == item_working_dir(b);
        }
        return true;
    }

    if item_relaunch_args(a) != item_relaunch_args(b) || item_working_dir(a) != item_working_dir(b)
    {
        return false;
    }

    let umid_a = a.umid.as_deref().filter(|u| !u.is_empty());
    let umid_b = b.umid.as_deref().filter(|u| !u.is_empty());

    // Distinguish `shell:AppsFolder\<umid>` launches (non-`.lnk`, `relaunch: None`, `umid: Some`)
    // from explicit custom `relaunch.command` launches (e.g. a helper exe sharing the same UMID).
    let launches_via_apps_folder_a = a.relaunch.is_none() && umid_a.is_some();
    let launches_via_apps_folder_b = b.relaunch.is_none() && umid_b.is_some();
    if launches_via_apps_folder_a || launches_via_apps_folder_b {
        return launches_via_apps_folder_a && launches_via_apps_folder_b && umid_a == umid_b;
    }

    let exec_a = item_executable_path(a);
    let exec_b = item_executable_path(b);
    !exec_a.is_empty() && exec_a == exec_b
}

fn is_same_app_item(a: &WegItemData, b: &WegItemData) -> bool {
    let umid_a = a.umid.as_deref().filter(|u| !u.is_empty());
    let umid_b = b.umid.as_deref().filter(|u| !u.is_empty());

    let same_shortcut = is_shortcut_path(&a.path)
        && is_shortcut_path(&b.path)
        && normalize_app_path(&a.path.to_string_lossy())
            == normalize_app_path(&b.path.to_string_lossy())
        && match (umid_a, umid_b) {
            (Some(ua), Some(ub)) => ua == ub,
            _ => true,
        };

    let same_target = same_shortcut
        || match (umid_a, umid_b) {
            (Some(ua), Some(ub)) => ua == ub,
            _ => {
                let path_a = item_executable_path(a);
                let path_b = item_executable_path(b);
                !path_a.is_empty() && path_a == path_b
            }
        };

    if !same_target {
        return false;
    }

    if a.pinned && b.pinned {
        return has_identical_pinned_launch_spec(a, b);
    }

    !has_conflicting_non_empty_launch_spec(a, b)
}

fn merge_app_item(existing: &mut WegItemData, duplicate: WegItemData) {
    let existing_has_umid = existing.umid.as_deref().is_some_and(|u| !u.is_empty());
    let dup_has_umid = duplicate.umid.as_deref().is_some_and(|u| !u.is_empty());
    let dup_pinned = duplicate.pinned;

    // When an unpinned running item appeared before a pinned launch item, preserve the pinned
    // item's identity, display name, path, and relaunch specification.
    if !existing.pinned && dup_pinned {
        let mut pinned = duplicate;
        if !dup_has_umid
            && existing_has_umid
            && !is_shortcut_path(&pinned.path)
            && pinned.relaunch.is_none()
        {
            pinned.umid = existing.umid.clone();
        }
        pinned.prevent_pinning = existing.prevent_pinning && pinned.prevent_pinning;
        *existing = pinned;
        return;
    }

    let was_pinned = existing.pinned;
    existing.pinned = existing.pinned || dup_pinned;
    existing.prevent_pinning = existing.prevent_pinning && duplicate.prevent_pinning;

    if !existing_has_umid && dup_has_umid {
        // Only block unpinned running windows from injecting a UMID onto a custom pinned item;
        // two pinned copies of the same .lnk share identity and should carry the identifying UMID.
        let keep_launch_target = was_pinned
            && !dup_pinned
            && (is_shortcut_path(&existing.path) || existing.relaunch.is_some());
        if !keep_launch_target {
            existing.umid = duplicate.umid;
        }
        if !was_pinned && !duplicate.display_name.is_empty() {
            existing.display_name = duplicate.display_name;
        }
        if !was_pinned && !duplicate.path.as_os_str().is_empty() {
            existing.path = duplicate.path.clone();
        }
    }

    // Only allow another pinned copy (never an unpinned running window) to backfill an empty
    // MSIX path or missing .lnk relaunch metadata on an already-pinned item.
    if existing.path.as_os_str().is_empty()
        && (!was_pinned || dup_pinned)
        && !duplicate.path.as_os_str().is_empty()
    {
        existing.path = duplicate.path;
    }

    if !was_pinned && existing.relaunch.is_none() {
        existing.relaunch = duplicate.relaunch;
    } else if was_pinned
        && dup_pinned
        && existing.relaunch.is_none()
        && duplicate.relaunch.is_some()
        && is_shortcut_path(&existing.path)
    {
        existing.relaunch = duplicate.relaunch;
    }
}

// ===================== DEPRECATED STRUCTS =====================

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(feature = "gen-binds", not(feature = "salvo")), derive(ts_rs::TS))]
#[cfg_attr(all(feature = "gen-binds", not(feature = "salvo")), ts(repr(enum = name)))]
pub enum OldWegItemSubtype {
    File,
    Folder,
    App,
    #[default]
    UnknownV2_1_6,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(all(feature = "gen-binds", not(feature = "salvo")), derive(ts_rs::TS))]
#[serde(default, rename_all = "camelCase")]
pub struct OldWegItemData {
    /// internal UUID to differentiate items
    pub id: uuid::Uuid,
    /// Subtype of the item (mandatory, but is optional for backward compatibility)
    pub subtype: OldWegItemSubtype,
    /// Application user model id.
    pub umid: Option<String>,
    /// path to file, folder or program.
    pub path: PathBuf,
    /// program to be executed
    pub relaunch_program: String,
    /// arguments to be passed to the relaunch program
    pub relaunch_args: Option<RelaunchArguments>,
    /// path where ejecute the relaunch command
    pub relaunch_in: Option<PathBuf>,
    /// display name of the item
    pub display_name: String,
    /// This intention is to prevent pinned state change, when this is neccesary
    #[serde(skip_deserializing)]
    pub pin_disabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_item(display_name: &str, umid: Option<&str>, path: &str, pinned: bool) -> WegItem {
        WegItem::AppOrFile(WegItemData {
            id: uuid::Uuid::new_v4(),
            display_name: display_name.into(),
            umid: umid.map(str::to_string),
            path: path.into(),
            pinned,
            prevent_pinning: false,
            relaunch: None,
        })
    }

    #[test]
    fn deduplicates_same_exe_with_and_without_umid() {
        let exe = r"C:\Program Files (x86)\Battle.net\Battle.net.exe";
        let mut items = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![
                app_item("Battle․net", None, exe, false),
                app_item(
                    "Battle.net",
                    Some("BlizzardEntertainment.Battlenet.beta"),
                    exe,
                    false,
                ),
            ],
            right: vec![],
        };

        items.deduplicate_apps();
        assert_eq!(items.center.len(), 1);
        let WegItem::AppOrFile(merged) = &items.center[0] else {
            panic!("expected AppOrFile");
        };
        assert_eq!(
            merged.umid.as_deref(),
            Some("BlizzardEntertainment.Battlenet.beta")
        );
        assert_eq!(merged.display_name, "Battle.net");
    }

    #[test]
    fn preserves_distinct_umids_sharing_executable() {
        let exe = r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe";
        let mut items = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![
                app_item("Edge", Some("MSEdge"), exe, true),
                app_item("YouTube", Some("MSEdge._crx_yt"), exe, true),
            ],
            right: vec![],
        };

        items.deduplicate_apps();
        assert_eq!(items.center.len(), 2);
    }

    #[test]
    fn preserves_pinned_items_with_distinct_launch_semantics() {
        use crate::system_state::{Relaunch, RelaunchArguments};

        let exe = r"C:\Tools\app.exe";
        let with_relaunch =
            |name: &str, path: &str, umid: Option<&str>, args: Option<&str>, wd: Option<&str>| {
                WegItem::AppOrFile(WegItemData {
                    id: uuid::Uuid::new_v4(),
                    display_name: name.into(),
                    umid: umid.map(str::to_string),
                    path: path.into(),
                    pinned: true,
                    prevent_pinning: false,
                    relaunch: Some(Relaunch {
                        command: exe.into(),
                        args: args.map(|a| RelaunchArguments::String(a.into())),
                        working_dir: wd.map(PathBuf::from),
                        icon: None,
                    }),
                })
            };

        // Different working dirs (including drive root vs subfolder)
        let mut by_wd = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![
                with_relaunch("App Root", exe, None, None, Some(r"C:\")),
                with_relaunch("App Work", exe, None, None, Some(r"C:\Work")),
            ],
            right: vec![],
        };
        by_wd.deduplicate_apps();
        assert_eq!(by_wd.center.len(), 2);

        // Case-sensitive args
        let mut by_case_args = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![
                with_relaunch("App Upper", exe, None, Some("-Profile Dev"), None),
                with_relaunch("App Lower", exe, None, Some("-profile dev"), None),
            ],
            right: vec![],
        };
        by_case_args.deduplicate_apps();
        assert_eq!(by_case_args.center.len(), 2);

        // Empty args vs non-empty args
        let mut by_empty_vs_args = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![
                with_relaunch("App Plain", exe, None, None, None),
                with_relaunch("App Flag", exe, None, Some("--work"), None),
            ],
            right: vec![],
        };
        by_empty_vs_args.deduplicate_apps();
        assert_eq!(by_empty_vs_args.center.len(), 2);

        // Same UMID but different working_dir
        let mut same_umid_diff_wd = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![
                with_relaunch("Code A", exe, Some("VSCode"), None, Some(r"C:\RepoA")),
                with_relaunch("Code B", exe, Some("VSCode"), None, Some(r"C:\RepoB")),
            ],
            right: vec![],
        };
        same_umid_diff_wd.deduplicate_apps();
        assert_eq!(same_umid_diff_wd.center.len(), 2);

        // Two distinct pinned .lnk shortcuts pointing to the same exe
        let mut two_lnks = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![
                with_relaunch("Lnk A", r"C:\Shortcuts\A.lnk", None, None, None),
                with_relaunch("Lnk B", r"C:\Shortcuts\B.lnk", None, None, None),
            ],
            right: vec![],
        };
        two_lnks.deduplicate_apps();
        assert_eq!(two_lnks.center.len(), 2);
    }

    #[test]
    fn preserves_pinned_shortcut_identity_and_target_when_merging_unpinned_item() {
        let exe = r"C:\Program Files\Demo\demo.exe";
        let pinned_id = uuid::Uuid::new_v4();
        let unpinned = WegItem::AppOrFile(WegItemData {
            id: uuid::Uuid::new_v4(),
            display_name: "Demo Window".into(),
            umid: Some("Vendor.Demo".into()),
            path: exe.into(),
            pinned: false,
            prevent_pinning: false,
            relaunch: None,
        });
        let pinned_lnk = WegItem::AppOrFile(WegItemData {
            id: pinned_id,
            display_name: "My Custom Shortcut".into(),
            umid: None,
            path: r"C:\Shortcuts\Demo.lnk".into(),
            pinned: true,
            prevent_pinning: false,
            relaunch: Some(crate::system_state::Relaunch {
                command: exe.into(),
                args: None,
                working_dir: None,
                icon: None,
            }),
        });

        let mut items = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![unpinned, pinned_lnk],
            right: vec![],
        };
        items.deduplicate_apps();
        assert_eq!(items.center.len(), 1);
        let WegItem::AppOrFile(merged) = &items.center[0] else {
            panic!("expected AppOrFile");
        };
        assert_eq!(merged.id, pinned_id);
        assert!(merged.pinned);
        assert_eq!(merged.display_name, "My Custom Shortcut");
        assert_eq!(merged.path, PathBuf::from(r"C:\Shortcuts\Demo.lnk"));
        assert_eq!(merged.umid, None);
    }

    #[test]
    fn deduplicates_msix_empty_path_with_resolved_path_and_same_lnk_with_or_without_relaunch() {
        let msix_empty = app_item("Terminal", Some("Microsoft.WindowsTerminal!App"), "", true);
        let msix_resolved = app_item(
            "Terminal",
            Some("Microsoft.WindowsTerminal!App"),
            r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal\wt.exe",
            true,
        );
        let mut msix_items = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![msix_empty, msix_resolved],
            right: vec![],
        };
        msix_items.deduplicate_apps();
        assert_eq!(msix_items.center.len(), 1);
        let WegItem::AppOrFile(merged_msix) = &msix_items.center[0] else {
            panic!("expected AppOrFile");
        };
        assert_eq!(
            merged_msix.path,
            PathBuf::from(r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal\wt.exe")
        );

        let lnk = r"C:\Shortcuts\Code.lnk";
        let imported_lnk = WegItem::AppOrFile(WegItemData {
            id: uuid::Uuid::new_v4(),
            display_name: "VS Code".into(),
            umid: Some("Microsoft.VisualStudioCode".into()),
            path: lnk.into(),
            pinned: true,
            prevent_pinning: false,
            relaunch: Some(crate::system_state::Relaunch {
                command: r"C:\Apps\Code.exe".into(),
                args: None,
                working_dir: None,
                icon: None,
            }),
        });
        let repinned_lnk = app_item("VS Code", Some("Microsoft.VisualStudioCode"), lnk, true);
        let mut lnk_items = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![imported_lnk, repinned_lnk],
            right: vec![],
        };
        lnk_items.deduplicate_apps();
        assert_eq!(lnk_items.center.len(), 1);
    }

    #[test]
    fn working_dir_normalization_distinguishes_drive_relative_drive_root_and_backslash_root() {
        assert_eq!(normalize_working_dir("C:"), "c:");
        assert_eq!(normalize_working_dir(r"C:\"), r"c:\");
        assert_eq!(normalize_working_dir(r"C:\\"), r"c:\");
        assert_eq!(normalize_working_dir(r"\"), r"\");
        assert_eq!(normalize_working_dir(r"\\"), r"\");
        assert_eq!(normalize_working_dir(""), "");
        assert_eq!(normalize_working_dir(r"C:\Work\"), r"c:\work");
    }

    #[test]
    fn shortcut_without_umid_dedupes_relaunch_and_keeps_explicit_differences_and_pinned_immutability()
     {
        use crate::system_state::{Relaunch, RelaunchArguments};

        let lnk = r"C:\Shortcuts\Tool.lnk";
        let imported = WegItem::AppOrFile(WegItemData {
            id: uuid::Uuid::new_v4(),
            display_name: "Tool".into(),
            umid: None,
            path: lnk.into(),
            pinned: true,
            prevent_pinning: false,
            relaunch: Some(Relaunch {
                command: r"C:\Tools\tool.exe".into(),
                args: None,
                working_dir: None,
                icon: None,
            }),
        });
        let repinned = app_item("Tool", None, lnk, true);
        let mut same_lnk_no_umid = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![imported.clone(), repinned],
            right: vec![],
        };
        same_lnk_no_umid.deduplicate_apps();
        assert_eq!(same_lnk_no_umid.center.len(), 1);

        // Two explicit relaunch specs on the same .lnk with different command or empty vs non-empty args stay separate.
        let explicit_diff_cmd = WegItem::AppOrFile(WegItemData {
            id: uuid::Uuid::new_v4(),
            display_name: "Tool Alt".into(),
            umid: None,
            path: lnk.into(),
            pinned: true,
            prevent_pinning: false,
            relaunch: Some(Relaunch {
                command: r"C:\Tools\other.exe".into(),
                args: None,
                working_dir: None,
                icon: None,
            }),
        });
        let explicit_with_args = WegItem::AppOrFile(WegItemData {
            id: uuid::Uuid::new_v4(),
            display_name: "Tool Work".into(),
            umid: None,
            path: lnk.into(),
            pinned: true,
            prevent_pinning: false,
            relaunch: Some(Relaunch {
                command: r"C:\Tools\tool.exe".into(),
                args: Some(RelaunchArguments::String("--work".into())),
                working_dir: None,
                icon: None,
            }),
        });
        let mut diff_cmd_items = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![imported.clone(), explicit_diff_cmd],
            right: vec![],
        };
        diff_cmd_items.deduplicate_apps();
        assert_eq!(diff_cmd_items.center.len(), 2);

        let mut diff_args_items = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![imported, explicit_with_args],
            right: vec![],
        };
        diff_args_items.deduplicate_apps();
        assert_eq!(diff_args_items.center.len(), 2);

        // Unpinned running item must NEVER backfill relaunch onto a pinned .lnk in either order.
        let pinned_work_lnk = app_item("Work", Some("Vendor.App"), r"C:\Shortcuts\work.lnk", true);
        let running_default = WegItem::AppOrFile(WegItemData {
            id: uuid::Uuid::new_v4(),
            display_name: "App".into(),
            umid: Some("Vendor.App".into()),
            path: r"C:\Apps\app.exe".into(),
            pinned: false,
            prevent_pinning: false,
            relaunch: Some(Relaunch {
                command: r"C:\Apps\app.exe".into(),
                args: Some(RelaunchArguments::String("--default".into())),
                working_dir: None,
                icon: None,
            }),
        });
        for order in [
            vec![pinned_work_lnk.clone(), running_default.clone()],
            vec![running_default, pinned_work_lnk],
        ] {
            let mut items = WegItems {
                is_reorder_disabled: false,
                left: vec![],
                center: order,
                right: vec![],
            };
            items.deduplicate_apps();
            assert_eq!(items.center.len(), 1);
            let WegItem::AppOrFile(merged) = &items.center[0] else {
                panic!("expected AppOrFile");
            };
            assert!(merged.pinned);
            assert_eq!(merged.path, PathBuf::from(r"C:\Shortcuts\work.lnk"));
            assert!(merged.relaunch.is_none());
        }

        // Bare pinned .lnk followed by two explicit pinned variants of the same .lnk keeps 2 items
        // regardless of order (backfilling explicit relaunch only from pinned copies).
        let bare_lnk = app_item("Tool", None, lnk, true);
        let lnk_work = WegItem::AppOrFile(WegItemData {
            id: uuid::Uuid::new_v4(),
            display_name: "Tool Work".into(),
            umid: Some("Vendor.Tool".into()),
            path: lnk.into(),
            pinned: true,
            prevent_pinning: false,
            relaunch: Some(Relaunch {
                command: r"C:\Tools\tool.exe".into(),
                args: Some(RelaunchArguments::String("--work".into())),
                working_dir: None,
                icon: None,
            }),
        });
        let lnk_play = WegItem::AppOrFile(WegItemData {
            id: uuid::Uuid::new_v4(),
            display_name: "Tool Play".into(),
            umid: Some("Vendor.Tool".into()),
            path: lnk.into(),
            pinned: true,
            prevent_pinning: false,
            relaunch: Some(Relaunch {
                command: r"C:\Tools\tool.exe".into(),
                args: Some(RelaunchArguments::String("--play".into())),
                working_dir: None,
                icon: None,
            }),
        });
        for order in [
            vec![bare_lnk.clone(), lnk_work.clone(), lnk_play.clone()],
            vec![bare_lnk.clone(), lnk_play.clone(), lnk_work.clone()],
            vec![lnk_work.clone(), bare_lnk.clone(), lnk_play.clone()],
            vec![lnk_work.clone(), lnk_play.clone(), bare_lnk.clone()],
            vec![lnk_play.clone(), bare_lnk.clone(), lnk_work.clone()],
            vec![lnk_play, lnk_work, bare_lnk],
        ] {
            let mut items = WegItems {
                is_reorder_disabled: false,
                left: vec![],
                center: order,
                right: vec![],
            };
            items.deduplicate_apps();
            assert_eq!(items.center.len(), 2);
            for item in &items.center {
                let WegItem::AppOrFile(data) = item else {
                    panic!("expected AppOrFile");
                };
                assert_eq!(data.umid.as_deref(), Some("Vendor.Tool"));
                assert!(data.relaunch.is_some());
            }
        }

        // Packaged MSIX (AppsFolder launch) vs explicit custom helper command sharing the same UMID
        // must remain 2 distinct pinned items even when args/workingDir are empty.
        let msix_appsfolder = app_item("Terminal", Some("Pkg!App"), "", true);
        let custom_helper = WegItem::AppOrFile(WegItemData {
            id: uuid::Uuid::new_v4(),
            display_name: "Helper".into(),
            umid: Some("Pkg!App".into()),
            path: "".into(),
            pinned: true,
            prevent_pinning: false,
            relaunch: Some(Relaunch {
                command: r"C:\Tools\helper.exe".into(),
                args: None,
                working_dir: None,
                icon: None,
            }),
        });
        let mut msix_vs_helper = WegItems {
            is_reorder_disabled: false,
            left: vec![],
            center: vec![msix_appsfolder, custom_helper],
            right: vec![],
        };
        msix_vs_helper.deduplicate_apps();
        assert_eq!(msix_vs_helper.center.len(), 2);
    }
}
