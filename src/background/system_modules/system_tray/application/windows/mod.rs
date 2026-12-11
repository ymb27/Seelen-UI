mod popup;
mod tray_hook_loader;
mod tray_icon;
mod util;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, OnceLock, Weak},
    time::{Duration, Instant},
};

use seelen_core::system_state::{SysTrayIcon, SystrayIconAction, WindowHandle};
use slu_ipc::messages::Win32TrayEvent;
use winreg::{
    RegKey,
    enums::{HKEY_CURRENT_USER, KEY_READ},
};

use crate::{
    error::Result,
    platform::hook::{HookManager, WindowEvent},
    system_modules::system_tray::domain::{SystemTrayEvent, SystemTraySystem, TrayIconConfig},
    utils::{
        keyed_debounce::KeyedDebounce,
        lock_free::{SyncHashMap, TracedMutex},
    },
    windows_api::WindowsApi,
};

use self::{popup::PopupPlacement, tray_hook_loader::TrayHookLoader, tray_icon::SavedIconImage};

/// Settings Explorer keeps for the icons (Windows 11 only), read once to import them.
const NOTIFY_ICON_SETTINGS: &str = "Control Panel\\NotifyIconSettings";
/// Low-frequency fallback interval for full-table dead-icon pruning when incoming tray IPC events
/// report no visible changes (e.g. apps polling `NIM_MODIFY` every second).
const PRUNE_FALLBACK_INTERVAL: Duration = Duration::from_secs(30);
/// Time without a new (non null) image after which a blinking icon is considered stopped.
/// Must outlast a full blink cycle (apps usually toggle every ~500ms).
const BLINK_END_DELAY: Duration = Duration::from_millis(1500);

type EventCallback = Box<dyn Fn(SystemTrayEvent) + Send + Sync>;

pub struct WindowsSystemTray {
    state: Arc<TrayState>,
    /// Injects the hook reporting the icons to the service. Dropping it removes the hook.
    _loader: Option<TrayHookLoader>,
}

impl SystemTraySystem for WindowsSystemTray {
    fn create() -> Self {
        Self {
            state: Arc::new(TrayState::new()),
            _loader: None,
        }
    }

    fn init<F>(&mut self, known_versions: HashMap<String, u32>, on_event: F) -> Result<()>
    where
        F: Fn(SystemTrayEvent) + Send + Sync + 'static,
    {
        let _ = self.state.on_event.set(Box::new(on_event));
        self.state.known_versions.replace(known_versions);

        let state = Arc::downgrade(&self.state);
        let _ = self.state.blink_end.set(KeyedDebounce::new(
            BLINK_END_DELAY,
            move |session_id: String| {
                if let Some(state) = Weak::upgrade(&state) {
                    state.stop_blinking(&session_id);
                }
            },
        ));

        // Explorer drops the icons of dead windows without notifying the
        // hook, so react to the owner window being destroyed instead.
        let state = self.state.clone();
        HookManager::subscribe(move |(event, window)| match event {
            WindowEvent::Destroyed => {
                state.on_window_destroyed(window.handle());
                state.popup_placement.on_window_event(event, window);
            }
            WindowEvent::Shown
            | WindowEvent::Uncloaked
            | WindowEvent::RectChanged
            | WindowEvent::Hidden => {
                state.popup_placement.on_window_event(event, window);
            }
            _ => {}
        });

        log::trace!("Creating system tray hook loader");
        self._loader = Some(TrayHookLoader::new()?);
        Ok(())
    }

    fn handle_hook_event(&self, event: Win32TrayEvent) {
        self.state.handle_event(event);
    }

    fn prune_dead_icons(&self) -> bool {
        self.state.prune_dead_icons()
    }

    fn icons(&self) -> Vec<SysTrayIcon> {
        self.state.icons.values()
    }

    fn send_action(&self, session_id: &str, action: &SystrayIconAction) -> Result<()> {
        self.state.send_action(session_id, action)
    }

    fn legacy_icon_configs(&self) -> Result<Vec<TrayIconConfig>> {
        let settings = RegKey::predef(HKEY_CURRENT_USER).open_subkey(NOTIFY_ICON_SETTINGS)?;
        let order = get_registry_ui_order().unwrap_or_default();

        let mut entries: Vec<RegistryNotifyIcon> = settings
            .enum_keys()
            .flatten()
            .filter_map(|key| read_registry_notify_icon(&settings, &key).ok())
            .collect();
        entries.sort_by_key(|entry| {
            order
                .iter()
                .position(|key| *key == entry.key)
                .unwrap_or(usize::MAX)
        });

        let mut configs: Vec<TrayIconConfig> = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(key) =
                TrayIconConfig::key_for(&entry.executable_path, entry.icon_uid, entry.icon_guid)
            else {
                continue;
            };
            if configs.iter().any(|config| config.key == key) {
                continue;
            }
            configs.push(TrayIconConfig {
                key,
                is_promoted: entry.is_promoted,
                version: None,
            });
        }
        Ok(configs)
    }
}

/// Known icons, shared with the hook subscription.
pub(super) struct TrayState {
    /// Icons by their session id.
    icons: SyncHashMap<String, SysTrayIcon>,
    /// Process that owned each icon's window when it was registered, used to
    /// detect a recycled window handle.
    owners: SyncHashMap<String, u32>,
    /// Icon images already written to disk, by owner (see `image_owner_key`) and `HICON`.
    /// Apps like Task Manager switch between a few hidden icons on every update, so
    /// each `HICON` is converted and written only once.
    images: SyncHashMap<String, HashMap<isize, SavedIconImage>>,
    popup_placement: PopupPlacement,
    prune_gate: TrayPruneGate,
    /// Protocol version last negotiated by each icon key (see `TrayIconConfig::version`), to
    /// restore it on icons found again through `NIM_MODIFY`.
    known_versions: SyncHashMap<String, u32>,
    on_event: OnceLock<EventCallback>,
    /// Ends the blink of each icon once it keeps its image (see `TrayState::stop_blinking`).
    blink_end: OnceLock<KeyedDebounce<String>>,
}

impl TrayState {
    fn new() -> Self {
        Self {
            icons: SyncHashMap::new(),
            owners: SyncHashMap::new(),
            images: SyncHashMap::new(),
            popup_placement: PopupPlacement::new(),
            prune_gate: TrayPruneGate::new(PRUNE_FALLBACK_INTERVAL),
            known_versions: SyncHashMap::new(),
            on_event: OnceLock::new(),
            blink_end: OnceLock::new(),
        }
    }

    fn notify_changed(&self) {
        self.emit(SystemTrayEvent::Changed);
    }

    fn emit(&self, event: SystemTrayEvent) {
        if let Some(on_event) = self.on_event.get() {
            on_event(event);
        }
    }

    /// Drops the icons owned by a window that was just destroyed.
    fn on_window_destroyed(&self, address: WindowHandle) {
        let owns_icon = self
            .icons
            .any(|(_, icon)| icon.window_handle.is_some_and(|w| w.handle == address));
        if owns_icon {
            self.prune_gate.mark_pruned(Instant::now());
            if self.prune_dead_icons() {
                self.notify_changed();
            }
        }
    }

    /// Ends the blink of an icon, called once it stopped alternating its image with a null one.
    fn stop_blinking(&self, session_id: &str) {
        let stopped = self
            .icons
            .with_lock(|icons| match icons.get_mut(session_id) {
                Some(icon) if icon.is_blinking => {
                    icon.is_blinking = false;
                    true
                }
                _ => false,
            });
        if stopped {
            log::trace!("Tray icon stopped blinking: {session_id}");
            self.notify_changed();
        }
    }

    /// Handles a tray event reported by the hook.
    fn handle_event(&self, event: Win32TrayEvent) {
        let changed = self.process_event(event).is_some();
        let pruned = if self.prune_gate.should_prune(changed, Instant::now()) {
            self.prune_dead_icons()
        } else {
            false
        };
        if changed || pruned {
            self.notify_changed();
        }
    }
}

struct TrayPruneGate {
    fallback_interval: Duration,
    last_prune: TracedMutex<Option<Instant>>,
}

impl TrayPruneGate {
    fn new(fallback_interval: Duration) -> Self {
        Self {
            fallback_interval,
            last_prune: TracedMutex::new(None),
        }
    }

    fn mark_pruned(&self, now: Instant) {
        *self.last_prune.lock() = Some(now);
    }

    fn should_prune(&self, changed: bool, now: Instant) -> bool {
        let mut last = self.last_prune.lock();
        let due = match *last {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= self.fallback_interval,
        };
        if changed || due {
            *last = Some(now);
            true
        } else {
            false
        }
    }
}

/// Entry of an icon under `NotifyIconSettings`.
struct RegistryNotifyIcon {
    key: String,
    executable_path: PathBuf,
    icon_guid: Option<uuid::Uuid>,
    icon_uid: Option<u32>,
    is_promoted: bool,
}

fn read_registry_notify_icon(settings: &RegKey, key: &str) -> Result<RegistryNotifyIcon> {
    let regkey = settings.open_subkey_with_flags(key, KEY_READ)?;
    let path_with_guid: String = regkey.get_value("ExecutablePath")?;
    Ok(RegistryNotifyIcon {
        key: key.to_string(),
        executable_path: WindowsApi::resolve_guid_path(path_with_guid)?,
        icon_guid: regkey
            .get_value::<String, _>("IconGuid")
            .ok()
            .and_then(|guid| uuid::Uuid::parse_str(&guid).ok()),
        icon_uid: regkey.get_value("UID").ok(),
        is_promoted: regkey
            .get_value::<u32, _>("IsPromoted")
            .is_ok_and(|v| v != 0),
    })
}

/// Registry keys of the icons in the order they are displayed on the Win Taskbar and Win Tray Overflow.
fn get_registry_ui_order() -> Result<Vec<String>> {
    let settings = RegKey::predef(HKEY_CURRENT_USER).open_subkey(NOTIFY_ICON_SETTINGS)?;
    let list = settings.get_raw_value("UIOrderList")?.bytes;
    Ok(list
        .chunks_exact(8)
        .map(|chunk| {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(chunk);
            u64::from_le_bytes(bytes).to_string()
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_prune_gate_throttles_identical_noop_bursts_and_allows_real_changes() {
        let gate = TrayPruneGate::new(Duration::from_secs(30));
        let start = Instant::now();

        // Simulate 300 identical G HUB no-op updates (1 per second over 5 minutes).
        let mut prunes = 0usize;
        for sec in 0..300u64 {
            if gate.should_prune(false, start + Duration::from_secs(sec)) {
                prunes += 1;
            }
        }
        // Only initial tick (0s) + every 30s fallback (30, 60, ..., 270) = 10 prunes instead of 300.
        assert_eq!(prunes, 10);

        // Real change prunes immediately even 1s after a fallback prune, and resets the clock.
        assert!(gate.should_prune(true, start + Duration::from_secs(271)));
        assert!(!gate.should_prune(false, start + Duration::from_secs(300)));
        assert!(gate.should_prune(false, start + Duration::from_secs(301)));

        // External prune (e.g. on_window_destroyed) resets the fallback clock too.
        gate.mark_pruned(start + Duration::from_secs(310));
        assert!(!gate.should_prune(false, start + Duration::from_secs(339)));
        assert!(gate.should_prune(false, start + Duration::from_secs(340)));
    }
}
