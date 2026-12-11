mod storage;
#[cfg(windows)]
mod windows;

use std::sync::LazyLock;

use seelen_core::system_state::{SysTrayIcon, SystrayIconAction};
use slu_ipc::messages::Win32TrayEvent;

use crate::{
    error::{Result, ResultLogExt},
    event_manager,
    utils::lock_free::TracedMutex,
};

use super::domain::{
    SystemTrayEvent, SystemTraySystem, TrayIconConfig, apply_configs, reorder_configs,
    set_promoted, set_version,
};

#[cfg(windows)]
type Platform = windows::WindowsSystemTray;

/// The icons are tied to their owner windows, so the native layer keeps them, while the
/// user settings over them (pinned state and order) are kept here.
pub struct SystemTrayManager {
    platform: Platform,
    /// User settings of the icons, in display order.
    configs: TracedMutex<Vec<TrayIconConfig>>,
}

event_manager!(SystemTrayManager, SystemTrayEvent);

impl SystemTrayManager {
    pub fn instance() -> &'static Self {
        static MANAGER: LazyLock<SystemTrayManager> = LazyLock::new(|| {
            let mut m = SystemTrayManager::create();
            m.init().log_error();
            m
        });
        &MANAGER
    }

    fn create() -> Self {
        Self {
            platform: Platform::create(),
            configs: TracedMutex::new(Vec::new()),
        }
    }

    fn init(&mut self) -> Result<()> {
        let configs = self.load_configs();
        let known_versions = configs
            .iter()
            .filter_map(|config| Some((config.key.clone(), config.version?)))
            .collect();
        *self.configs.lock() = configs;
        self.platform.init(known_versions, |event| match event {
            // only reported once the manager exists: the icons come later through the IPC
            SystemTrayEvent::VersionNegotiated { key, version } => {
                Self::instance().remember_version(&key, version);
            }
            event => Self::send(event),
        })
    }

    /// Stores the protocol version negotiated by an icon, to restore it on the next sessions.
    fn remember_version(&self, key: &str, version: u32) {
        let mut configs = self.configs.lock();
        update_configs_atomically(
            &mut configs,
            |next| {
                set_version(next, key, version);
            },
            storage::save,
        )
        .log_error();
    }

    /// Stored settings, imported from the OS the first time.
    fn load_configs(&self) -> Vec<TrayIconConfig> {
        match storage::load() {
            Ok(Some(configs)) => return configs,
            Ok(None) => {}
            Err(err) => {
                log::error!("Failed to read the tray icons settings: {err}");
                return Vec::new();
            }
        }

        let configs = self.platform.legacy_icon_configs().unwrap_or_else(|err| {
            log::warn!("Tray icons settings of the OS not imported: {err}");
            Vec::new()
        });
        log::info!("Imported the settings of {} tray icons", configs.len());
        // stored right away so the import only happens once
        storage::save(&configs).log_error();
        configs
    }

    /// Handles a tray event received via IPC.
    pub fn handle_tray_event(event: Win32TrayEvent) {
        Self::instance().platform.handle_hook_event(event);
    }

    /// Icons in display order with their settings applied, without the ones of dead apps.
    pub fn icons(&self) -> Vec<SysTrayIcon> {
        if self.platform.prune_dead_icons() {
            // keep every other tray consumer in sync, not only this caller
            Self::send(SystemTrayEvent::Changed);
        }
        let mut icons = self.platform.icons();
        apply_configs(&mut icons, &self.configs.lock());
        icons
    }

    pub fn send_action(&self, session_id: &str, action: &SystrayIconAction) -> Result<()> {
        self.platform.send_action(session_id, action)
    }

    /// Shows the icon directly on the toolbar or only in the tray popup. The setting is
    /// stored by key, so it applies to every icon sharing it (e.g. all the instances of a
    /// multi-instance app).
    pub fn set_promoted(&self, session_id: &str, promoted: bool) -> Result<()> {
        let key = self
            .platform
            .icons()
            .iter()
            .find(|icon| icon.session_id == session_id)
            .ok_or("Icon not found")
            .map(TrayIconConfig::key_of)?
            .ok_or("Icon without key, its executable is unknown")?;
        {
            let mut configs = self.configs.lock();
            update_configs_atomically(
                &mut configs,
                |next| set_promoted(next, &key, promoted),
                storage::save,
            )?;
        }
        Self::send(SystemTrayEvent::Changed);
        Ok(())
    }

    /// Reorders the given icons, the others keep their position. Icons without key are ignored.
    pub fn set_order(&self, session_ids: &[String]) -> Result<()> {
        let icons = self.platform.icons();
        let keys: Vec<String> = session_ids
            .iter()
            .filter_map(|id| icons.iter().find(|icon| &icon.session_id == id))
            .filter_map(TrayIconConfig::key_of)
            .collect();
        {
            let mut configs = self.configs.lock();
            update_configs_atomically(
                &mut configs,
                |next| reorder_configs(next, &keys),
                storage::save,
            )?;
        }
        Self::send(SystemTrayEvent::Changed);
        Ok(())
    }
}

fn update_configs_atomically(
    configs: &mut Vec<TrayIconConfig>,
    mutate: impl FnOnce(&mut Vec<TrayIconConfig>),
    persist: impl FnOnce(&[TrayIconConfig]) -> Result<()>,
) -> Result<()> {
    let mut next = configs.clone();
    mutate(&mut next);
    if next == *configs {
        return Ok(());
    }
    persist(&next)?;
    *configs = next;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_persist_leaves_in_memory_configs_unchanged() {
        let mut configs = vec![TrayIconConfig {
            key: "a".into(),
            is_promoted: false,
            version: None,
        }];
        let err = update_configs_atomically(
            &mut configs,
            |next| set_promoted(next, "a", true),
            |_| Err("disk full".into()),
        );
        assert!(err.is_err());
        assert!(!configs[0].is_promoted);
    }

    #[test]
    fn version_updates_preserve_pinning_and_only_commit_after_save() {
        let mut configs = vec![TrayIconConfig {
            key: "a".into(),
            is_promoted: true,
            version: Some(3),
        }];
        let update = |next: &mut Vec<TrayIconConfig>| {
            set_version(next, "a", 4);
        };
        assert!(
            update_configs_atomically(&mut configs, update, |_| Err("disk full".into())).is_err()
        );
        assert_eq!(configs[0].version, Some(3));
        update_configs_atomically(&mut configs, update, |_| Ok(())).unwrap();
        assert_eq!(configs[0].version, Some(4));
        assert!(configs[0].is_promoted);
        update_configs_atomically(&mut configs, update, |_| panic!("unchanged version")).unwrap();
    }

    #[test]
    fn successful_persist_commits_in_memory_configs() {
        let mut configs = vec![TrayIconConfig {
            key: "a".into(),
            is_promoted: false,
            version: None,
        }];
        let mut saved_snapshot = Vec::new();
        update_configs_atomically(
            &mut configs,
            |next| set_promoted(next, "a", true),
            |next| {
                saved_snapshot = next.to_vec();
                Ok(())
            },
        )
        .unwrap();
        assert!(configs[0].is_promoted);
        assert!(saved_snapshot[0].is_promoted);
    }
}
