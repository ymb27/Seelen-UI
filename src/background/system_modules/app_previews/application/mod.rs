#[cfg(windows)]
mod windows;

use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
    time::{Duration, Instant},
};

use seelen_core::system_state::{
    LiveWindowPreviewState, UserAppWindowColors, UserAppWindowPreview, WindowHandle,
    WindowIdentity, WindowPreviewTarget,
};
use slu_utils::{Debounce, debounce};

use crate::{
    error::{Result, ResultLogExt},
    event_manager,
    system_modules::apps::{UserAppWinEvent, UserAppsManager},
    utils::lock_free::{SyncHashMap, TracedMutex},
};

use super::domain::{
    AppPreviewsSystem, PreviewsEvent, PreviewsSysEvent, encode_preview, image_hash,
    sample_edge_colors, shrink_capture,
};

#[cfg(windows)]
type Platform = windows::WindowsAppPreviews;

/// Captures of the same window are debounced by this interval.
const CAPTURE_DEBOUNCE: Duration = Duration::from_millis(200);
/// A restored window takes a moment to draw its content.
const RESTORED_CAPTURE_DELAY: Duration = Duration::from_millis(300);
/// Snapshot fallbacks (windows DWM could not compose live) are refreshed at most this often.
const FALLBACK_REFRESH: Duration = Duration::from_secs(1);

static MANAGER: OnceLock<AppPreviewsManager> = OnceLock::new();

pub struct AppPreviewsManager {
    platform: Platform,
    previews: SyncHashMap<WindowHandle, PreviewEntry>,
    /// One-by-one capture queue, processed by a dedicated thread.
    capture_tx: crossbeam_channel::Sender<WindowHandle>,
    pending: TracedMutex<HashSet<WindowHandle>>,
}

event_manager!(AppPreviewsManager, PreviewsEvent);

impl AppPreviewsManager {
    pub fn instance() -> &'static Self {
        MANAGER.get_or_init(|| {
            let mut m = AppPreviewsManager::create();
            m.init().log_error();
            m
        })
    }

    /// `None` until something requested previews: shutdown must not spin the manager up.
    pub fn get_if_initialized() -> Option<&'static Self> {
        MANAGER.get()
    }

    fn create() -> Self {
        let (capture_tx, capture_rx) = crossbeam_channel::unbounded::<WindowHandle>();
        std::thread::Builder::new()
            .name("win-capture-queue".into())
            .spawn(move || {
                for hwnd in capture_rx {
                    let manager = Self::instance();
                    if crate::platform::session::is_interactive() {
                        manager.capture(hwnd).log_error();
                    }
                    manager.pending.lock().remove(&hwnd);
                }
            })
            .log_error();

        Self {
            platform: Platform::create(),
            previews: SyncHashMap::new(),
            capture_tx,
            pending: TracedMutex::new(HashSet::new()),
        }
    }

    fn init(&mut self) -> Result<()> {
        let apps = UserAppsManager::instance();
        for identity in apps.interactable_windows.map(|window| window.id) {
            self.register_window(identity);
        }

        UserAppsManager::subscribe(|event| {
            let manager = Self::instance();
            match event {
                UserAppWinEvent::Added(hwnd) => {
                    let identity = UserAppsManager::instance()
                        .interactable_windows
                        .find_and_clone(|window| window.id.handle == hwnd)
                        .map(|window| window.id);
                    if let Some(hwnd) = identity {
                        manager.register_window(hwnd);
                    }
                }
                UserAppWinEvent::Updated(_) | UserAppWinEvent::BatchUpdated => {}
                UserAppWinEvent::Removed(hwnd) => {
                    for event in remove_preview_entry(&manager.previews, hwnd) {
                        Self::send(event);
                    }
                }
            }
        });

        self.platform.init(|event| {
            let manager = Self::instance();
            match event {
                PreviewsSysEvent::WindowChanged { hwnd } => manager.request_capture(hwnd),
                PreviewsSysEvent::WindowRestored { hwnd } => {
                    std::thread::spawn(move || {
                        std::thread::sleep(RESTORED_CAPTURE_DELAY);
                        Self::instance().request_capture(hwnd);
                    });
                }
            }
        })
    }

    fn register_window(&self, identity: WindowIdentity) {
        let hwnd = identity.handle;
        let capture = debounce(
            move |_| {
                Self::instance().queue_capture(hwnd);
            },
            CAPTURE_DEBOUNCE,
        );
        self.previews.upsert(
            hwnd,
            PreviewEntry {
                hwnd: identity,
                preview: None,
                colors: None,
                capture,
                requested: None,
            },
        );
        self.request_capture(hwnd);
    }

    /// Only the registered (interactable) windows are captured.
    fn request_capture(&self, hwnd: WindowHandle) {
        self.previews.get(&hwnd, |entry| entry.capture.call(()));
    }

    fn queue_capture(&self, hwnd: WindowHandle) {
        let inserted = self.pending.lock().insert(hwnd);
        if inserted && self.capture_tx.send(hwnd).is_err() {
            self.pending.lock().remove(&hwnd);
        }
    }

    /// Refresh only visible snapshot fallbacks, at most once per [`FALLBACK_REFRESH`].
    pub fn refresh_fallback(&self, hwnd: WindowHandle) {
        let mut requested = false;
        self.previews.get(&hwnd, |entry| {
            if entry
                .requested
                .is_none_or(|time| time.elapsed() >= FALLBACK_REFRESH)
            {
                entry.requested = Some(Instant::now());
                requested = true;
            }
        });
        if requested {
            self.queue_capture(hwnd);
        }
    }

    fn capture(&self, hwnd: WindowHandle) -> Result<()> {
        let Some(identity) = self.previews.get(&hwnd, |entry| entry.hwnd) else {
            return Ok(());
        };
        let Some(image) = self.platform.capture(hwnd)? else {
            return Ok(());
        };
        log::trace!("captured window ({hwnd:x})");

        for event in apply_captured_image(&self.previews, hwnd, identity, image)? {
            Self::send(event);
        }
        Ok(())
    }

    pub fn clear_native_previews(&self) {
        self.platform.clear_native_previews();
    }

    pub fn update_live(
        &self,
        owner: WindowHandle,
        session: String,
        targets: Vec<WindowPreviewTarget>,
        opacity: u8,
    ) -> Result<LiveWindowPreviewState> {
        self.platform.update_live(owner, session, targets, opacity)
    }
    pub fn clear_live(&self, owner: WindowHandle, session: &str) {
        self.platform.clear_live(owner, session);
    }

    pub fn preview(&self, identity: WindowIdentity) -> Option<UserAppWindowPreview> {
        self.previews
            .get(&identity.handle, |entry| {
                if entry.hwnd == identity {
                    entry.preview.clone()
                } else {
                    None
                }
            })
            .flatten()
    }

    pub fn previews(&self) -> HashMap<WindowIdentity, UserAppWindowPreview> {
        let identities = interactable_identities();
        let mut map = HashMap::new();
        self.previews.for_each(|(k, v)| {
            if identities.get(k) == Some(&v.hwnd)
                && let Some(preview) = &v.preview
            {
                map.insert(v.hwnd, preview.clone());
            }
        });
        map
    }

    pub fn colors(&self) -> HashMap<WindowIdentity, UserAppWindowColors> {
        let identities = interactable_identities();
        let mut map = HashMap::new();
        self.previews.for_each(|(k, v)| {
            if identities.get(k) == Some(&v.hwnd)
                && let Some(colors) = &v.colors
            {
                map.insert(v.hwnd, colors.clone());
            }
        });
        map
    }
}

struct PreviewEntry {
    hwnd: WindowIdentity,
    preview: Option<UserAppWindowPreview>,
    colors: Option<UserAppWindowColors>,
    capture: Debounce<()>,
    requested: Option<Instant>,
}

/// Identities of the tracked app windows by handle, taken while they were alive: a preview can
/// outlive its window until it is cleaned, and a destroyed window can't be queried anymore.
fn interactable_identities() -> HashMap<WindowHandle, WindowIdentity> {
    UserAppsManager::instance()
        .interactable_windows
        .map(|w| (w.id.handle, w.id))
        .into_iter()
        .collect()
}

fn apply_captured_image(
    previews: &SyncHashMap<WindowHandle, PreviewEntry>,
    hwnd: WindowHandle,
    identity: WindowIdentity,
    image: image::RgbaImage,
) -> Result<Vec<PreviewsEvent>> {
    let Some((previous_hash, has_colors)) = previews
        .get(&hwnd, |entry| {
            if entry.hwnd != identity {
                return None;
            }
            Some((
                entry.preview.as_ref().map(|preview| preview.hash.clone()),
                entry.colors.is_some(),
            ))
        })
        .flatten()
    else {
        return Ok(Vec::new());
    };

    let image = shrink_capture(image);
    let hash = image_hash(&image);
    let hash_matches = previous_hash.as_deref() == Some(hash.as_str());
    if hash_matches && has_colors {
        return Ok(Vec::new());
    }

    let colors = sample_edge_colors(&image);
    let preview = if hash_matches {
        None
    } else {
        Some(encode_preview(image, hash)?)
    };
    let preview_changed = preview.is_some();
    let stored = previews
        .get(&hwnd, |entry| {
            if entry.hwnd != identity {
                return None;
            }
            if let Some(preview) = preview {
                entry.preview = Some(preview);
            }
            let colors_changed = entry.colors.as_ref() != Some(&colors);
            if colors_changed {
                entry.colors = Some(colors);
            }
            Some(colors_changed)
        })
        .flatten();
    let Some(colors_changed) = stored else {
        return Ok(Vec::new());
    };

    let mut events = Vec::new();
    if preview_changed {
        events.push(PreviewsEvent::Captured { hwnd: identity });
    }
    if colors_changed {
        events.push(PreviewsEvent::ColorsUpdated { hwnd });
    }
    Ok(events)
}

fn remove_preview_entry(
    previews: &SyncHashMap<WindowHandle, PreviewEntry>,
    hwnd: WindowHandle,
) -> Vec<PreviewsEvent> {
    let Some(entry) = previews.remove(&hwnd) else {
        return Vec::new();
    };
    let mut events = vec![PreviewsEvent::Cleaned { hwnd: entry.hwnd }];
    if entry.colors.is_some() {
        events.push(PreviewsEvent::ColorsUpdated { hwnd });
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn insert_entry(previews: &SyncHashMap<WindowHandle, PreviewEntry>, identity: WindowIdentity) {
        previews.upsert(
            identity.handle,
            PreviewEntry {
                hwnd: identity,
                preview: None,
                colors: None,
                capture: debounce(|_| {}, CAPTURE_DEBOUNCE),
                requested: None,
            },
        );
    }

    fn solid_image(color: [u8; 4]) -> RgbaImage {
        RgbaImage::from_pixel(16, 16, Rgba(color))
    }

    #[test]
    fn capture_emits_events_only_on_actual_preview_or_color_changes_and_verifies_identity() {
        let previews = SyncHashMap::new();
        let id1 = WindowIdentity {
            handle: 0xA101,
            pid: 1,
            process_created_at: 10,
        };
        insert_entry(&previews, id1);

        // First capture emits both Captured and ColorsUpdated.
        let first =
            apply_captured_image(&previews, id1.handle, id1, solid_image([10, 20, 30, 255]))
                .unwrap();
        assert_eq!(first.len(), 2);
        assert!(matches!(first[0], PreviewsEvent::Captured { hwnd } if hwnd == id1));
        assert!(matches!(first[1], PreviewsEvent::ColorsUpdated { hwnd } if hwnd == id1.handle));

        // Identical frame emits zero events.
        let same = apply_captured_image(&previews, id1.handle, id1, solid_image([10, 20, 30, 255]))
            .unwrap();
        assert!(same.is_empty());

        // Inner pixel change with identical edge colors emits Captured only (no ColorsUpdated).
        let mut inner_changed = solid_image([10, 20, 30, 255]);
        inner_changed.put_pixel(8, 8, Rgba([200, 200, 200, 255]));
        let only_preview = apply_captured_image(&previews, id1.handle, id1, inner_changed).unwrap();
        assert_eq!(only_preview.len(), 1);
        assert!(matches!(only_preview[0], PreviewsEvent::Captured { hwnd } if hwnd == id1));

        // Edge color change emits both Captured and ColorsUpdated.
        let edge_changed =
            apply_captured_image(&previews, id1.handle, id1, solid_image([200, 10, 10, 255]))
                .unwrap();
        assert_eq!(edge_changed.len(), 2);
        assert!(matches!(edge_changed[0], PreviewsEvent::Captured { hwnd } if hwnd == id1));
        assert!(
            matches!(edge_changed[1], PreviewsEvent::ColorsUpdated { hwnd } if hwnd == id1.handle)
        );

        // Stale identity targeting a reused HWND emits nothing.
        let stale = WindowIdentity {
            handle: id1.handle,
            pid: 99,
            process_created_at: 99,
        };
        let ignored =
            apply_captured_image(&previews, id1.handle, stale, solid_image([0, 0, 0, 255]))
                .unwrap();
        assert!(ignored.is_empty());

        // Cleaning a window that had colors emits both Cleaned and ColorsUpdated.
        let cleaned_with_colors = remove_preview_entry(&previews, id1.handle);
        assert_eq!(cleaned_with_colors.len(), 2);
        assert!(matches!(cleaned_with_colors[0], PreviewsEvent::Cleaned { hwnd } if hwnd == id1));
        assert!(
            matches!(cleaned_with_colors[1], PreviewsEvent::ColorsUpdated { hwnd } if hwnd == id1.handle)
        );

        // Cleaning a window without colors emits Cleaned only.
        let id2 = WindowIdentity {
            handle: 0xA102,
            pid: 2,
            process_created_at: 20,
        };
        insert_entry(&previews, id2);
        let cleaned_without_colors = remove_preview_entry(&previews, id2.handle);
        assert_eq!(cleaned_without_colors.len(), 1);
        assert!(
            matches!(cleaned_without_colors[0], PreviewsEvent::Cleaned { hwnd } if hwnd == id2)
        );
    }
}
