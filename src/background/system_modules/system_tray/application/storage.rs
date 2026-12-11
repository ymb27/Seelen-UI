use std::{
    io::BufReader,
    path::{Path, PathBuf},
};

use crate::{
    error::Result,
    utils::{atomic_write_file, constants::SEELEN_COMMON},
};

use super::super::domain::TrayIconConfig;

const FILE_NAME: &str = "tray_icons.json";

/// Reads the stored icon settings, `None` if they were never stored.
pub fn load() -> Result<Option<Vec<TrayIconConfig>>> {
    load_from_path(&file_path())
}

pub fn save(configs: &[TrayIconConfig]) -> Result<()> {
    save_to_path(&file_path(), configs)
}

fn load_from_path(path: &Path) -> Result<Option<Vec<TrayIconConfig>>> {
    if !path.exists() {
        return Ok(None);
    }
    let file = std::fs::File::open(path)?;
    Ok(Some(serde_json::from_reader(BufReader::new(file))?))
}

fn save_to_path(path: &Path, configs: &[TrayIconConfig]) -> Result<()> {
    let bytes = serde_json::to_vec(configs)?;
    atomic_write_file(path, &bytes)?;
    log::trace!("Tray icons settings saved");
    Ok(())
}

fn file_path() -> PathBuf {
    SEELEN_COMMON.app_cache_dir().join(FILE_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "seelen-tray-storage-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tray_storage_preserves_order_and_cleans_temp_files() {
        let dir = temp_dir("roundtrip");
        let path = dir.join(FILE_NAME);
        assert!(load_from_path(&path).unwrap().is_none());

        let configs = vec![
            TrayIconConfig {
                key: "app_a::1".into(),
                is_promoted: true,
                version: Some(4),
            },
            TrayIconConfig {
                key: "app_b::2".into(),
                is_promoted: false,
                version: None,
            },
        ];
        save_to_path(&path, &configs).unwrap();
        let loaded = load_from_path(&path).unwrap().unwrap();
        assert_eq!(loaded, configs);
        assert_eq!(loaded[0].key, "app_a::1");
        assert!(loaded[0].is_promoted);
        assert_eq!(loaded[1].key, "app_b::2");
        assert!(!loaded[1].is_promoted);

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tray_storage_failed_rename_leaves_no_temp_file() {
        let dir = temp_dir("fail");
        let target_as_dir = dir.join(FILE_NAME);
        std::fs::create_dir_all(&target_as_dir).unwrap();

        let configs = vec![TrayIconConfig {
            key: "app_a::1".into(),
            is_promoted: true,
            version: Some(4),
        }];
        assert!(save_to_path(&target_as_dir, &configs).is_err());

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
