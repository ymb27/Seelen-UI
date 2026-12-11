use std::path::Path;
use std::sync::{LazyLock, atomic::Ordering};

use crate::{
    error::{Result, ResultLogExt},
    utils::constants::SEELEN_COMMON,
};
use seelen_core::state::VirtualDesktops;
use slu_utils::{Debounce, debounce};

use super::VdManager;

impl From<VirtualDesktops> for VdManager {
    fn from(value: VirtualDesktops) -> Self {
        Self::from_state_with_executor(value, super::VdWindowExecutor::spawn_native())
    }
}

impl From<&VdManager> for VirtualDesktops {
    fn from(value: &VdManager) -> Self {
        Self {
            monitors: value.monitors.to_hash_map(),
            pinned: value.pinned.to_vec(),
            switching: value.switching.load(Ordering::SeqCst) > 0,
        }
    }
}

pub fn load_stored() -> Result<VirtualDesktops> {
    load_stored_from_path(&SEELEN_COMMON.app_cache_dir().join("workspaces2.json"))
}

fn load_stored_from_path(path: &Path) -> Result<VirtualDesktops> {
    let file = std::fs::File::open(path)?;
    file.lock()?;
    Ok(serde_json::from_reader(file)?)
}

fn save_state() -> Result<()> {
    let path = SEELEN_COMMON.app_cache_dir().join("workspaces2.json");
    let state: VirtualDesktops = VdManager::instance().into();
    save_state_to_path(&path, &state)
}

fn save_state_to_path(path: &Path, state: &VirtualDesktops) -> Result<()> {
    let bytes = serde_json::to_vec(state)?;
    crate::utils::atomic_write_file(path, &bytes)?;
    log::trace!("desktop workspaces successfully saved");
    Ok(())
}

pub fn request_save() {
    static SAVE_DEBOUNCER: LazyLock<Debounce<()>> = LazyLock::new(|| {
        debounce(
            |_| {
                save_state().log_error();
            },
            std::time::Duration::from_secs(2),
        )
    });
    SAVE_DEBOUNCER.call(());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("seelen-vd-storage-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn workspaces_storage_roundtrips_atomically() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("workspaces2.json");
        let state = VirtualDesktops {
            switching: false,
            ..Default::default()
        };

        save_state_to_path(&path, &state).unwrap();
        let loaded = load_stored_from_path(&path).unwrap();
        assert_eq!(loaded.monitors.len(), state.monitors.len());
        assert_eq!(loaded.pinned, state.pinned);
        assert!(!loaded.switching);

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspaces_storage_failed_rename_cleans_up_temp_file() {
        let dir = temp_dir("fail");
        // Using an existing directory as target forces atomic rename to fail.
        let target_as_dir = dir.join("workspaces2.json");
        std::fs::create_dir_all(&target_as_dir).unwrap();

        let err = save_state_to_path(&target_as_dir, &VirtualDesktops::default());
        assert!(err.is_err());

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
