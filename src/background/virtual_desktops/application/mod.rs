pub mod native_wallpaper;
mod storage;
mod wallpapers;

use std::collections::HashMap;
use std::sync::{
    Arc, LazyLock,
    atomic::{AtomicU32, AtomicU64, Ordering},
};
use std::time::Duration;

use seelen_core::state::{DesktopWorkspace, VirtualDesktopMonitor, VirtualDesktops, WorkspaceId};
use seelen_core::system_state::{MonitorId, WindowHandle, WindowIdentity};

use crate::error::{Result, ResultLogExt};
use crate::event_manager;
use crate::platform::hook::{HookManager, WindowEvent};
use crate::platform::window::{Window, WindowState};
use crate::system_modules::apps::{UserAppWinEvent, UserAppsManager};
use crate::system_modules::monitors::{MonitorManager, MonitorManagerEvent};
use crate::utils::lock_free::{SyncHashMap, SyncVec};
use crate::utils::spawn_named_thread;

use super::domain::{VirtualDesktopEvent, get_indexes};

pub use self::wallpapers::WorkspaceWallpapersManager;

static WORKSPACES_MANAGER: LazyLock<VdManager> = LazyLock::new(VdManager::create);

/// Not a membership list — a window can belong to a workspace (be in its
/// `DesktopWorkspace.windows`) without being here. Tracks *why* a window is
/// currently minimized: only windows minimized by `hide()` because their
/// workspace got hidden are added here. Windows already minimized for another
/// reason (manually by the user, or by the WM as an inactive stack member) are
/// left out, so `restore()` knows not to touch them when their workspace comes
/// back — it only auto-`SW_RESTORE`s windows found in this set.
pub static MINIMIZED_BY_WORKSPACES: LazyLock<scc::HashSet<WindowHandle>> =
    LazyLock::new(scc::HashSet::new);

/// Addresses of windows that `restore()` is about to (or just did) `SW_RESTORE`
/// itself. `on_window_event`'s `Unminimized` handler consumes an entry here
/// to recognize "this unminimize was caused by our own workspace restore" and
/// ignore it, instead of misreading it as the user unminimizing the window
/// (which would otherwise re-trigger another `switch_to_id` in a loop).
static RESTORED_EVENT_QUEUE: LazyLock<SyncVec<WindowHandle>> = LazyLock::new(SyncVec::new);

/// Lock order: `monitors` -> (`pinned` | `workspace_index` | `window_index`) -> UserApps
/// `interactable_windows`. Never take `monitors` while holding any of the others.
pub struct VdManager {
    pub monitors: SyncHashMap<MonitorId, VirtualDesktopMonitor>,

    /// Only mutated while holding the `monitors` lock, so they never diverge from it.
    pub workspace_index: SyncHashMap<WorkspaceId, MonitorId>,
    pub window_index: SyncHashMap<WindowHandle, WorkspaceId>,

    pub pinned: SyncVec<WindowIdentity>,
    /// Count of in-flight `switch_to_id` calls. Used instead of a bool so that
    /// concurrent switches (e.g. on different monitors) don't race: the last
    /// one to finish is the only one allowed to clear the "switching" state.
    switching: AtomicU32,
    /// Monotonic state commit version updated under the `monitors` lock so out-of-order
    /// executor-carried snapshots can never overwrite newer direct mutations (e.g. rename).
    state_version: AtomicU64,
    /// Dedicated FIFO executor for external window show/hide/focus calls so `monitors` is never
    /// held across Win32 or service calls.
    executor: VdWindowExecutor,
    /// Event sink used for `SwitchingFinished` (defaults to `VdManager::send`; injectable in tests).
    on_event: Arc<dyn Fn(VirtualDesktopEvent) + Send + Sync>,
}

event_manager!(VdManager, VirtualDesktopEvent);

impl VdManager {
    pub fn instance() -> &'static Self {
        &WORKSPACES_MANAGER
    }

    pub(super) fn from_state_with_executor(
        value: VirtualDesktops,
        executor: VdWindowExecutor,
    ) -> Self {
        Self::from_state_with_executor_and_events(value, executor, Arc::new(VdManager::send))
    }

    fn from_state_with_executor_and_events(
        value: VirtualDesktops,
        executor: VdWindowExecutor,
        on_event: Arc<dyn Fn(VirtualDesktopEvent) + Send + Sync>,
    ) -> Self {
        let (workspace_index, window_index) = get_indexes(&value.monitors);
        Self {
            monitors: SyncHashMap::from(value.monitors),
            pinned: SyncVec::from(value.pinned),
            switching: AtomicU32::new(0),
            state_version: AtomicU64::new(1),
            workspace_index: SyncHashMap::from(workspace_index),
            window_index: SyncHashMap::from(window_index),
            executor,
            on_event,
        }
    }

    fn finish_switching(&self) -> Option<VirtualDesktopEvent> {
        self.monitors.with_lock(|monitors| {
            // Only the switch that brings the counter back to 0 is done switching;
            // running `fetch_sub` under `monitors` serializes it with `switch_to_id`
            // and gives `SwitchingFinished` a strictly newer version than any in-flight
            // snapshot captured while `switching == true`.
            if self.switching.fetch_sub(1, Ordering::SeqCst) == 1 {
                let version = self.bump_state_version();
                let snapshot = VirtualDesktops {
                    monitors: monitors.clone(),
                    pinned: self.pinned.to_vec(),
                    switching: false,
                };
                Some(VirtualDesktopEvent::SwitchingFinished { snapshot, version })
            } else {
                None
            }
        })
    }

    pub(super) fn bump_state_version(&self) -> u64 {
        self.state_version.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn snapshot_with_version(&self) -> (u64, VirtualDesktops) {
        self.monitors.with_lock(|monitors| {
            (
                self.state_version.load(Ordering::SeqCst),
                VirtualDesktops {
                    monitors: monitors.clone(),
                    pinned: self.pinned.to_vec(),
                    switching: self.switching.load(Ordering::SeqCst) > 0,
                },
            )
        })
    }

    fn create() -> Self {
        let mut manager = Self::from(match storage::load_stored() {
            Ok(mut state) => {
                state.sanitize();
                state
            }
            Err(_) => Default::default(),
        });
        manager.initialize().log_error();

        // Initialize wallpaper manager and set initial wallpapers
        WorkspaceWallpapersManager::init(&manager);
        manager
    }

    /// TODO: try to move windows on others native virtual desktops to only one,
    /// or add a warning message to users.
    fn initialize(&mut self) -> Result<()> {
        // ensure saved windows are still the same ones (handles can be reused by the OS).
        // todo: check if they are on correct monitor
        self.for_each_workspace(|workspace| {
            workspace.windows = workspace
                .windows
                .iter()
                .filter_map(refresh_stored_identity)
                .collect();
        });
        self.pinned.replace(
            self.pinned
                .to_vec()
                .iter()
                .filter_map(refresh_stored_identity)
                .collect(),
        );
        self.rebuild_indexes();

        // restore workspaces state outside the monitors lock so Win32/service calls never block it
        let mut init_plans = Vec::new();
        self.monitors.for_each(|(_, monitor)| {
            for row in monitor.workspaces.rows() {
                for workspace in row {
                    if &workspace.id == monitor.active_workspace_id() {
                        init_plans.push(WorkspaceTransitionPlan {
                            hide: Vec::new(),
                            force_hide: false,
                            restore: workspace.windows.clone(),
                            focus_last: true,
                        });
                    } else {
                        // allow resume workspaces correctly on change
                        for id in &workspace.windows {
                            let _ = MINIMIZED_BY_WORKSPACES.insert_sync(id.handle);
                        }
                        init_plans.push(WorkspaceTransitionPlan {
                            hide: workspace.windows.clone(),
                            force_hide: true,
                            restore: Vec::new(),
                            focus_last: false,
                        });
                    }
                }
            }
        });
        for plan in init_plans {
            match self.executor.enqueue(plan, Vec::new(), Vec::new()) {
                Ok(done_rx) => {
                    if done_rx.recv().is_err() {
                        log::error!(
                            "Virtual desktop window executor terminated during startup initialization; continuing in degraded mode"
                        );
                        break;
                    }
                }
                Err(err) => {
                    log::error!(
                        "Failed to enqueue initial workspace visibility plan: {err}; continuing in degraded mode"
                    );
                    break;
                }
            }
        }

        // create monitors
        for id in MonitorManager::instance().get_cached_ids() {
            if self.monitors.contains_key(&id) {
                continue;
            }
            self.monitors.upsert(id, VirtualDesktopMonitor::create());
        }

        // scan no added windows, but only add the non minimized ones to the current active workspace.
        // Collected first to not hold the interactables lock while taking the monitors lock (see lock order).
        let interactables = UserAppsManager::instance()
            .interactable_windows
            .map(|data| data.id.handle);
        for hwnd in interactables {
            let window = Window::from(hwnd);
            if !window.is_minimized() {
                self.add_to_current_workspace(&window);
            }
        }

        MonitorManager::subscribe(|e| match e {
            MonitorManagerEvent::ViewAdded { id: monitor_id } => {
                let manager = Self::instance();
                manager.monitors.with_lock(|monitors| {
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        monitors.entry(monitor_id)
                    {
                        slot.insert(VirtualDesktopMonitor::create());
                        manager.bump_state_version();
                    }
                });
            }
            MonitorManagerEvent::ViewRemoved { .. } => {
                // Todo: move windows to another monitor, this is probably already done by windows events btw.
                // we don't remove the workspaces items to persist monitor workspaces configuration.
                // Self::instance().monitors.remove(&monitor_id);
            }
            _ => {}
        });

        UserAppsManager::subscribe(|event| match event {
            UserAppWinEvent::Added(addr) => {
                Self::instance().add_to_current_workspace(&Window::from(addr));
            }
            UserAppWinEvent::Removed(addr) => {
                Self::instance().remove(&Window::from(addr));
            }
            _ => {}
        });

        let eid = HookManager::subscribe(|(event, origin)| {
            Self::on_window_event(event, origin).log_error();
        });
        HookManager::set_event_handler_priority(&eid, 2);

        // Save state on any change
        Self::subscribe(|_e| {
            storage::request_save();
        });
        Ok(())
    }

    pub fn for_each_workspace<F: Fn(&mut DesktopWorkspace)>(&mut self, f: F) {
        self.monitors.for_each(|(_, monitor)| {
            for row in monitor.workspaces.rows_mut() {
                for workspace in row {
                    f(workspace);
                }
            }
        });
    }

    pub fn get_workspace_of_window(&self, window_id: WindowHandle) -> Option<WorkspaceId> {
        self.window_index.get(&window_id, |x| x.clone())
    }

    pub fn workspace_of(&self, window: &Window) -> Result<WorkspaceId> {
        Ok(self
            .get_workspace_of_window(window.handle())
            .ok_or("This window is not binded to a seelen ui workspace")?)
    }

    pub fn get_monitor_of_workspace(&self, workspace_id: &WorkspaceId) -> Option<MonitorId> {
        self.workspace_index.get(workspace_id, |x| x.clone())
    }

    pub fn is_pinned(&self, window_id: &WindowHandle) -> bool {
        self.pinned.any(|id| &id.handle == window_id)
    }

    /// Must be called while holding the monitors lock, so indexes never diverge from it.
    fn replace_indexes(&self, monitors: &HashMap<MonitorId, VirtualDesktopMonitor>) {
        let (workspace_index, window_index) = get_indexes(monitors);
        self.workspace_index.replace(workspace_index);
        self.window_index.replace(window_index);
    }

    fn rebuild_indexes(&self) {
        self.monitors
            .with_lock(|monitors| self.replace_indexes(monitors));
    }

    fn add_to_current_workspace(&self, window: &Window) {
        let window_id = window.handle();
        // Win32 calls are done before taking the lock
        // already destroyed, or the UAC prompt: it belongs to no workspace and restoring it
        // would open the prompt
        if !window.is_window() || window.is_uac_prompt() {
            return;
        }
        let identity = window.id();
        let monitor_id = window.monitor().stable_id();

        // Checks and insertion are done under the monitors lock, so this can't interleave
        // with other add/remove/send_to/switch and track the window twice or as a ghost.
        let added = self.monitors.with_lock(|monitors| {
            // A window belongs to one workspace only, don't track it twice.
            if self.is_pinned(&window_id) || self.window_index.contains_key(&window_id) {
                return None;
            }

            // The window could have been removed from the interactables (and so from here)
            // after the caller checked it, in that case tracking it would leave a ghost window.
            if !UserAppsManager::instance().contains_win(window) {
                return None;
            }

            let Ok(monitor_id) = monitor_id else {
                // As fallback we gonna add the window to the pinned list.
                // If getting monitor id continues to fail, this won't be able to be unpinned.
                self.pinned.push(identity);
                self.bump_state_version();
                return None;
            };

            let workspace_id = {
                let active_workspace = monitors
                    .entry(monitor_id.clone())
                    .or_insert_with(VirtualDesktopMonitor::create)
                    .active_workspace_mut();
                active_workspace.windows.push(identity);
                active_workspace.id.clone()
            };

            self.workspace_index
                .upsert(workspace_id.clone(), monitor_id);
            self.window_index.upsert(window_id, workspace_id.clone());
            self.bump_state_version();
            Some(workspace_id)
        });

        if let Some(workspace_id) = added {
            log::trace!("added {window} to workspace {workspace_id}");
            Self::send(VirtualDesktopEvent::WindowAdded {
                window: window_id,
                desktop: workspace_id,
            });
        }
    }

    fn remove(&self, window: &Window) {
        let window_id = window.handle();

        let was_tracked = self.monitors.with_lock(|monitors| {
            let mut was_tracked = self.window_index.remove(&window_id).is_some();
            self.pinned.retain(|w| {
                let is_it = w.handle == window_id;
                was_tracked |= is_it;
                !is_it
            });
            for monitor in monitors.values_mut() {
                for row in monitor.workspaces.rows_mut() {
                    for workspace in row {
                        workspace.remove(window_id);
                    }
                }
            }
            if was_tracked {
                self.bump_state_version();
            }
            was_tracked
        });

        if was_tracked {
            log::trace!("removed {window} from workspaces");
            Self::send(VirtualDesktopEvent::WindowRemoved { window: window_id });
        }
    }

    /// Switch to a workspace by ID, the owning monitor is resolved from the workspace index
    pub fn switch_to_id(&self, workspace_id: &WorkspaceId) -> Result<()> {
        self.switch_to_id_with_delay(workspace_id, Duration::from_millis(300))
    }

    fn switch_to_id_with_delay(
        &self,
        workspace_id: &WorkspaceId,
        settle_delay: Duration,
    ) -> Result<()> {
        let monitor_id = self
            .get_monitor_of_workspace(workspace_id)
            .ok_or("Workspace not found")?;

        let (done_rx, did_switch) = self.monitors.with_lock(|monitors| -> Result<_> {
            let monitor = monitors.get(&monitor_id).ok_or("Monitor not found")?;
            if monitor.active_workspace_id() == workspace_id {
                log::trace!("Already on workspace {workspace_id} on monitor {monitor_id}");
                // Fence behind any in-flight FIFO job targeting this workspace so callers don't
                // observe completion before the prior hide/restore has finished (or silently miss
                // an executor failure).
                let done_rx = self.executor.enqueue(
                    WorkspaceTransitionPlan::default(),
                    Vec::new(),
                    Vec::new(),
                )?;
                return Ok((done_rx, false));
            }
            if !monitor.workspaces.contains(workspace_id) {
                return Err("Workspace not found in monitor".into());
            }

            let pre_monitors = monitors.clone();
            let mut post_monitors = monitors.clone();
            post_monitors
                .get_mut(&monitor_id)
                .ok_or("Monitor not found")?
                .set_active_workspace(workspace_id)?;

            let previous_id = monitor.active_workspace_id().clone();
            let hide = monitor
                .workspaces
                .get_by_id(&previous_id)
                .map(|w| w.windows.clone())
                .unwrap_or_default();
            let restore = monitor
                .workspaces
                .get_by_id(workspace_id)
                .map(|w| w.windows.clone())
                .unwrap_or_default();
            let pinned = self.pinned.to_vec();

            let pre_version = self.state_version.load(Ordering::SeqCst) + 1;
            let post_version = pre_version + 1;
            let pre_events = vec![VirtualDesktopEvent::SwitchingDesktop {
                snapshot: VirtualDesktops {
                    monitors: pre_monitors,
                    pinned: pinned.clone(),
                    switching: true,
                },
                version: pre_version,
            }];
            let post_events = vec![VirtualDesktopEvent::DesktopChanged {
                monitor: monitor_id.clone(),
                workspace: workspace_id.clone(),
                snapshot: VirtualDesktops {
                    monitors: post_monitors.clone(),
                    pinned,
                    switching: true,
                },
                version: post_version,
            }];
            let plan = WorkspaceTransitionPlan {
                hide,
                force_hide: false,
                restore,
                focus_last: true,
            };

            // Enqueue non-blockingly under the lock before committing state so FIFO execution
            // order matches commit order and a disconnected executor never leaves partial state.
            let done_rx = self.executor.enqueue(plan, pre_events, post_events)?;

            *monitors = post_monitors;
            self.state_version.store(post_version, Ordering::SeqCst);
            self.switching.fetch_add(1, Ordering::SeqCst);
            log::trace!("Switched to workspace {workspace_id} on monitor {monitor_id}");
            Ok((done_rx, true))
        })?;

        let _guard = did_switch.then(|| SwitchingGuard::new(self));
        done_rx
            .recv()
            .map_err(|_| "Virtual desktop window executor terminated unexpectedly")?;
        if did_switch && !settle_delay.is_zero() {
            std::thread::sleep(settle_delay);
        }

        Ok(())
    }

    /// Send a window to a specific workspace
    pub fn send_to(&self, window: &Window, workspace_id: &WorkspaceId) -> Result<()> {
        let window_id = window.handle();
        let Some(monitor_id) = self.get_monitor_of_workspace(workspace_id) else {
            return Ok(());
        };

        // The whole state move is done under the monitors lock, while any external minimize runs
        // on the FIFO executor after the lock is released.
        let queued = self.monitors.with_lock(|monitors| -> Result<Option<_>> {
            // Only move windows that are already tracked on a workspace; non-interactable windows
            // don't belong to any workspace and pinned windows are not affected by workspaces,
            // so neither should be added to one by being "moved".
            let Some(current_workspace_id) = self.get_workspace_of_window(window_id) else {
                return Ok(None);
            };

            if &current_workspace_id == workspace_id {
                let done_rx = self.executor.enqueue(
                    WorkspaceTransitionPlan::default(),
                    Vec::new(),
                    Vec::new(),
                )?;
                return Ok(Some(done_rx));
            }

            let target_monitor = monitors.get(&monitor_id).ok_or("Monitor not found")?;
            if !target_monitor.workspaces.contains(workspace_id) {
                return Err("Workspace not found in monitor".into());
            }
            let is_target_active = target_monitor.active_workspace_id() == workspace_id;

            let existing_identity = monitors
                .values()
                .flat_map(|m| m.workspaces.rows().iter().flatten())
                .find_map(|ws| ws.windows.iter().find(|w| w.handle == window_id).copied());
            let identity = existing_identity.unwrap_or_else(|| window.id());

            let mut next_monitors = monitors.clone();
            for monitor in next_monitors.values_mut() {
                for row in monitor.workspaces.rows_mut() {
                    for workspace in row {
                        workspace.remove(window_id);
                    }
                }
            }
            if let Some(target_workspace) = next_monitors
                .get_mut(&monitor_id)
                .and_then(|m| m.workspaces.get_by_id_mut(workspace_id))
            {
                target_workspace.windows.push(identity);
            }

            let plan = if is_target_active {
                WorkspaceTransitionPlan::default()
            } else {
                WorkspaceTransitionPlan {
                    hide: vec![identity],
                    force_hide: false,
                    restore: Vec::new(),
                    focus_last: false,
                }
            };
            let post_version = self.state_version.load(Ordering::SeqCst) + 1;
            let post_events = vec![VirtualDesktopEvent::WindowMoved {
                window: window_id,
                desktop: workspace_id.clone(),
                snapshot: VirtualDesktops {
                    monitors: next_monitors.clone(),
                    pinned: self.pinned.to_vec(),
                    switching: self.switching.load(Ordering::SeqCst) > 0,
                },
                version: post_version,
            }];
            let done_rx = self.executor.enqueue(plan, Vec::new(), post_events)?;

            // Commit the validated state mutation
            *monitors = next_monitors;
            self.state_version.store(post_version, Ordering::SeqCst);
            self.window_index.upsert(window_id, workspace_id.clone());

            Ok(Some(done_rx))
        })?;

        if let Some(done_rx) = queued {
            done_rx
                .recv()
                .map_err(|_| "Virtual desktop window executor terminated unexpectedly")?;
        }
        Ok(())
    }

    /// Create a new workspace column (or row) on a specific monitor
    pub fn create_desktop(&self, monitor_id: &MonitorId, as_row: bool) -> Result<WorkspaceId> {
        let workspace_id = self
            .monitors
            .get(monitor_id, |monitor| {
                let workspace_id = if as_row {
                    monitor.add_workspace_row()
                } else {
                    monitor.add_workspace_column()
                };
                // A new column/row adds a workspace on each row/column, index all of them.
                for workspace in monitor.workspaces.rows().iter().flatten() {
                    self.workspace_index
                        .upsert(workspace.id.clone(), monitor_id.clone());
                }
                self.bump_state_version();
                workspace_id
            })
            .ok_or("Monitor not found")?;

        // Set wallpaper to the new workspace
        WorkspaceWallpapersManager::update_workspace_wallpapers_internal(self);

        Self::send(VirtualDesktopEvent::DesktopCreated(workspace_id.clone()));
        Ok(workspace_id)
    }

    /// Destroy a workspace, the owning monitor is resolved from the workspace index
    pub fn destroy_desktop(&self, workspace_id: &WorkspaceId) -> Result<()> {
        let monitor_id = self
            .get_monitor_of_workspace(workspace_id)
            .ok_or("Workspace not found")?;
        let done_rx = self.monitors.with_lock(|monitors| -> Result<_> {
            let current_monitor = monitors.get(&monitor_id).ok_or("Monitor not found")?;
            let previous_active = current_monitor.active_workspace_id().clone();
            let before: Vec<(WorkspaceId, Vec<WindowIdentity>)> = current_monitor
                .workspaces
                .rows()
                .iter()
                .flatten()
                .map(|w| (w.id.clone(), w.windows.clone()))
                .collect();

            // Mutate a clone first so executor disconnect or validation errors never leave partial state.
            let mut next_monitor = current_monitor.clone();
            next_monitor.remove_workspace(workspace_id)?;

            let mut removed_ids = Vec::new();
            let mut moved_windows = Vec::new();
            for (id, windows) in before {
                if next_monitor.workspaces.contains(&id) {
                    continue;
                }
                for window in windows {
                    if let Some(target) = next_monitor.workspaces.get_by_window_id(window.handle) {
                        moved_windows.push((window.handle, target.id.clone()));
                    }
                }
                removed_ids.push(id);
            }

            let (active_id, active_changed, restore) = {
                let active = next_monitor.active_workspace();
                let active_changed = active.id != previous_active;
                let restore = if active_changed
                    || moved_windows.iter().any(|(_, target)| target == &active.id)
                {
                    active.windows.clone()
                } else {
                    Vec::new()
                };
                (active.id.clone(), active_changed, restore)
            };

            let mut next_monitors = monitors.clone();
            if let Some(slot) = next_monitors.get_mut(&monitor_id) {
                *slot = next_monitor;
            }
            let post_version = self.state_version.load(Ordering::SeqCst) + 1;
            let post_snapshot = VirtualDesktops {
                monitors: next_monitors.clone(),
                pinned: self.pinned.to_vec(),
                switching: self.switching.load(Ordering::SeqCst) > 0,
            };

            let mut post_events = Vec::new();
            for (window, desktop) in moved_windows {
                post_events.push(VirtualDesktopEvent::WindowMoved {
                    window,
                    desktop,
                    snapshot: post_snapshot.clone(),
                    version: post_version,
                });
            }
            for id in removed_ids {
                post_events.push(VirtualDesktopEvent::DesktopDestroyed {
                    id,
                    snapshot: post_snapshot.clone(),
                    version: post_version,
                });
            }
            if active_changed {
                post_events.push(VirtualDesktopEvent::DesktopChanged {
                    monitor: monitor_id.clone(),
                    workspace: active_id,
                    snapshot: post_snapshot,
                    version: post_version,
                });
            }

            let plan = WorkspaceTransitionPlan {
                hide: Vec::new(),
                force_hide: false,
                restore,
                focus_last: true,
            };
            let done_rx = self.executor.enqueue(plan, Vec::new(), post_events)?;

            *monitors = next_monitors;
            self.state_version.store(post_version, Ordering::SeqCst);
            self.replace_indexes(monitors);
            Ok(done_rx)
        })?;

        done_rx
            .recv()
            .map_err(|_| "Virtual desktop window executor terminated unexpectedly")?;
        Ok(())
    }

    /// Rename a workspace, the owning monitor is resolved from the workspace index
    pub fn rename_desktop(&self, workspace_id: &WorkspaceId, name: Option<String>) -> Result<()> {
        let monitor_id = self
            .get_monitor_of_workspace(workspace_id)
            .ok_or("Workspace not found")?;
        self.monitors
            .get(&monitor_id, |monitor| -> Result<()> {
                monitor.rename_workspace(workspace_id, name)?;
                self.bump_state_version();
                Ok(())
            })
            .ok_or("Monitor not found")??;
        // Not a DesktopChanged, the active workspace didn't change, only its data.
        Self::send(VirtualDesktopEvent::StateChanged);
        Ok(())
    }

    /// Update z-order: move the window to the end of its workspace's list,
    /// so it is the last restored (and focused) when the workspace is restored.
    fn move_to_top(&self, window_id: WindowHandle) {
        let updated = self.monitors.with_lock(|monitors| {
            let mut updated = false;
            for monitor in monitors.values_mut() {
                if let Some(workspace) = monitor.workspaces.get_by_window_id_mut(window_id)
                    && let Some(identity) = workspace.remove(window_id)
                {
                    workspace.windows.push(identity);
                    updated = true;
                }
            }
            if updated {
                self.bump_state_version();
            }
            updated
        });
        if updated {
            storage::request_save();
        }
    }

    /// Handles a window unminimized by the user (not by our workspace restore).
    fn on_user_unminimize(window: &Window) -> Result<()> {
        let window_id = window.handle();
        let manager = Self::instance();

        let Ok(workspace_id) = manager.workspace_of(window) else {
            // Add minimized windows during the scanning, to the current active workspace.
            // Pinned and non-interactable windows are filtered inside.
            manager.add_to_current_workspace(window);
            return Ok(());
        };

        let monitor_id = manager
            .get_monitor_of_workspace(&workspace_id)
            .ok_or("Workspace not found")?;

        if MonitorManager::instance()
            .get_cached_ids()
            .contains(&monitor_id)
        {
            // The foreground event of this window may arrive after this one, so
            // bring it to the top first, so the workspace restore ends focusing it.
            manager.move_to_top(window_id);
            // Restore workspace if the window was unminimized by the user via alt+tab or others
            manager.switch_to_id(&workspace_id)?;
        } else {
            // The workspace's monitor is disconnected, switching there would hide
            // windows that are now visible on other monitors. Instead only this
            // window is moved to the active workspace of the monitor it's shown on.
            MINIMIZED_BY_WORKSPACES.remove_sync(&window_id);
            let current_monitor_id = window.monitor().stable_id()?;
            if let Some(target_workspace_id) = manager
                .monitors
                .get(&current_monitor_id, |m| m.active_workspace_id().clone())
            {
                manager.send_to(window, &target_workspace_id)?;
            }
        }
        Ok(())
    }

    fn on_window_event(event: WindowEvent, window: Window) -> Result<()> {
        let window_id = window.handle();
        match event {
            WindowEvent::Unminimized => {
                // Check if the window was restored by our workspace system
                let mut found = false;
                RESTORED_EVENT_QUEUE.retain(|w| {
                    if !found && w == &window_id {
                        found = true;
                        return false;
                    }
                    true
                });

                // If found in the queue, it was restored by us, so ignore the event
                if found {
                    return Ok(());
                }

                let result = Self::on_user_unminimize(&window);

                // Genuine user action (taskbar click, alt-tab, etc.), not an echo of our own
                // restore(). Let other modules (e.g. the TWM) react to it without having to
                // listen to the raw, indiscriminate Unminimized hook event themselves.
                // Always sent once the event is fully processed, so listeners find the window
                // on its final workspace (e.g. via `VdManager::workspace_of`).
                Self::send(VirtualDesktopEvent::WindowUnminimizedByUser { window: window_id });
                result?;
            }
            WindowEvent::Destroyed => {
                // A destroyed window will never emit the Unminimized that would
                // consume its entries, and its address could be reused by a new window.
                RESTORED_EVENT_QUEUE.retain(|w| w != &window_id);
                MINIMIZED_BY_WORKSPACES.remove_sync(&window_id);
            }
            WindowEvent::Foregrounded | WindowEvent::Focused => {
                Self::instance().move_to_top(window_id);
            }
            WindowEvent::RectChanged => {
                let manager = Self::instance();
                if manager.is_pinned(&window_id) {
                    return Ok(());
                }

                let Ok(current_monitor_id) = window.monitor().stable_id() else {
                    return Ok(());
                };

                // Find the monitor whose workspace bookkeeping currently owns this window.
                let recorded_monitor_id = manager.monitors.with_lock(|monitors| {
                    monitors.iter().find_map(|(monitor_id, monitor)| {
                        if monitor.workspaces.get_by_window_id(window_id).is_some() {
                            Some(monitor_id.clone())
                        } else {
                            None
                        }
                    })
                });

                let Some(recorded_monitor_id) = recorded_monitor_id else {
                    // window is not tracked by any workspace, nothing to reconcile
                    return Ok(());
                };

                // Window's physical monitor still matches its workspace's monitor, as it
                // should be, so this is just a regular rect change, not a monitor move.
                if recorded_monitor_id == current_monitor_id {
                    return Ok(());
                }

                let Some(target_workspace_id) = manager
                    .monitors
                    .get(&current_monitor_id, |m| m.active_workspace_id().clone())
                else {
                    return Ok(());
                };

                // Skip if the window is already recorded under the monitor's active
                // workspace (e.g. it was just moved there programmatically via `send_to`).
                // Otherwise this would unconditionally remove+re-add the window, emitting
                // redundant WindowRemoved/WindowAdded events for no actual change.
                let already_there = manager
                    .monitors
                    .get(&current_monitor_id, |m| {
                        m.active_workspace().contains(window_id)
                    })
                    .unwrap_or(false);

                if !already_there {
                    manager.send_to(&window, &target_workspace_id)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct WorkspaceTransitionPlan {
    hide: Vec<WindowIdentity>,
    force_hide: bool,
    restore: Vec<WindowIdentity>,
    focus_last: bool,
}

trait WindowVisibilityOps: Send + Sync {
    /// Returns `Some(is_minimized)` if the window is still alive and matches `id`, or `None`.
    fn minimize_state(&self, id: WindowIdentity) -> Option<bool>;
    fn set_state(&self, id: WindowIdentity, state: WindowState) -> Result<()>;
    fn focus(&self, id: WindowIdentity) -> Result<()>;
}

struct NativeWindowOps;

impl WindowVisibilityOps for NativeWindowOps {
    fn minimize_state(&self, id: WindowIdentity) -> Option<bool> {
        let window = Window::try_from(&id).ok()?;
        window.is_window().then(|| window.is_minimized())
    }

    fn set_state(&self, id: WindowIdentity, state: WindowState) -> Result<()> {
        let window = Window::try_from(&id)?;
        window.set_state_sync(state)
    }

    fn focus(&self, id: WindowIdentity) -> Result<()> {
        let window = Window::try_from(&id)?;
        window.focus()
    }
}

struct VdWindowJob {
    plan: WorkspaceTransitionPlan,
    pre_events: Vec<VirtualDesktopEvent>,
    post_events: Vec<VirtualDesktopEvent>,
    done: crossbeam_channel::Sender<()>,
}

pub(super) struct VdWindowExecutor {
    tx: crossbeam_channel::Sender<VdWindowJob>,
}

impl VdWindowExecutor {
    pub(super) fn spawn_native() -> Self {
        Self::spawn_with_ops_and_events(Arc::new(NativeWindowOps), Arc::new(VdManager::send))
    }

    fn spawn_with_ops_and_events(
        ops: Arc<dyn WindowVisibilityOps>,
        on_event: Arc<dyn Fn(VirtualDesktopEvent) + Send + Sync>,
    ) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded::<VdWindowJob>();
        spawn_named_thread("VdWindowOps", move || {
            while let Ok(job) = rx.recv() {
                let VdWindowJob {
                    plan,
                    pre_events,
                    post_events,
                    done,
                } = job;
                for event in pre_events {
                    on_event(event);
                }
                execute_transition_plan(&plan, ops.as_ref());
                for event in post_events {
                    on_event(event);
                }
                // Signal completion only after the job finishes without panicking; if the worker
                // panics, `done` drops unsignaled so waiters receive `Err` and propagate failure.
                let _ = done.send(());
            }
        });
        Self { tx }
    }

    fn enqueue(
        &self,
        plan: WorkspaceTransitionPlan,
        pre_events: Vec<VirtualDesktopEvent>,
        post_events: Vec<VirtualDesktopEvent>,
    ) -> Result<crossbeam_channel::Receiver<()>> {
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        self.tx
            .send(VdWindowJob {
                plan,
                pre_events,
                post_events,
                done: done_tx,
            })
            .map_err(|_| "Virtual desktop window executor is disconnected")?;
        Ok(done_rx)
    }
}

struct SwitchingGuard<'a> {
    manager: &'a VdManager,
}

impl<'a> SwitchingGuard<'a> {
    fn new(manager: &'a VdManager) -> Self {
        Self { manager }
    }
}

impl Drop for SwitchingGuard<'_> {
    fn drop(&mut self) {
        if let Some(event) = self.manager.finish_switching() {
            (self.manager.on_event)(event);
        }
    }
}

fn remove_one_restored_entry(handle: WindowHandle) {
    let mut removed = false;
    RESTORED_EVENT_QUEUE.retain(|entry| {
        if !removed && *entry == handle {
            removed = true;
            false
        } else {
            true
        }
    });
}

fn execute_transition_plan(plan: &WorkspaceTransitionPlan, ops: &dyn WindowVisibilityOps) {
    let hide_state = if plan.force_hide {
        WindowState::ForceMinimized
    } else {
        WindowState::Minimized
    };

    for &id in &plan.hide {
        if ops.minimize_state(id) == Some(false) {
            let _ = MINIMIZED_BY_WORKSPACES.insert_sync(id.handle);
            if let Err(err) = ops.set_state(id, hide_state) {
                log::error!("Failed to hide workspace window {}: {err}", id);
                MINIMIZED_BY_WORKSPACES.remove_sync(&id.handle);
            }
        }
    }

    let len = plan.restore.len();
    for (idx, &id) in plan.restore.iter().enumerate() {
        let Some(is_minimized) = ops.minimize_state(id) else {
            continue;
        };

        // avoid restoring windows manually minimized by the user
        if is_minimized && !MINIMIZED_BY_WORKSPACES.contains_sync(&id.handle) {
            continue;
        }

        if is_minimized {
            // Push before set_state to avoid a race where Unminimized fires on the hook thread
            // before this thread reaches the push.
            RESTORED_EVENT_QUEUE.push(id.handle);
            if let Err(err) = ops.set_state(id, WindowState::Restored) {
                log::error!("Failed to restore workspace window {}: {err}", id);
                remove_one_restored_entry(id.handle);
                // Keep MINIMIZED_BY_WORKSPACES entry so a subsequent restore can retry.
                continue;
            }
        }
        MINIMIZED_BY_WORKSPACES.remove_sync(&id.handle);

        // ensure correct focus
        if plan.focus_last && idx == len - 1 {
            ops.focus(id).log_error();
        }
    }
}

/// Returns the current identity of a stored window, or `None` if it no longer points to the same
/// window (its handle could have been reused by another one) or the window can no longer be
/// managed by the workspaces.
///
/// Handle-only identities (stored by older versions as plain numbers) can't be validated, so they
/// are trusted as before and upgraded to the full identity, to be validated on the next runs.
fn refresh_stored_identity(stored: &WindowIdentity) -> Option<WindowIdentity> {
    let window = Window::from(stored.handle);
    if !window.is_window() {
        return None;
    }
    let current = window.id();
    let is_same = stored.is_handle_only() || &current == stored;
    (is_same && window.is_interactable_and_not_hidden()).then_some(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::lock_free::TracedMutex;
    use std::sync::Barrier;

    type HideGate = (WindowIdentity, Arc<Barrier>, Arc<Barrier>);

    struct MockWindowOps {
        minimized: TracedMutex<HashMap<WindowIdentity, bool>>,
        fail_hide: TracedMutex<Option<WindowIdentity>>,
        fail_restore: TracedMutex<Option<WindowIdentity>>,
        panic_on_hide: TracedMutex<Option<WindowIdentity>>,
        log: TracedMutex<Vec<String>>,
        hide_gate: TracedMutex<Option<HideGate>>,
    }

    impl MockWindowOps {
        fn new(windows: impl IntoIterator<Item = (WindowIdentity, bool)>) -> Self {
            Self {
                minimized: TracedMutex::new(windows.into_iter().collect()),
                fail_hide: TracedMutex::new(None),
                fail_restore: TracedMutex::new(None),
                panic_on_hide: TracedMutex::new(None),
                log: TracedMutex::new(Vec::new()),
                hide_gate: TracedMutex::new(None),
            }
        }
    }

    impl WindowVisibilityOps for MockWindowOps {
        fn minimize_state(&self, id: WindowIdentity) -> Option<bool> {
            self.minimized.lock().get(&id).copied()
        }

        fn set_state(&self, id: WindowIdentity, state: WindowState) -> Result<()> {
            if matches!(state, WindowState::Minimized | WindowState::ForceMinimized) {
                let gate = {
                    let mut slot = self.hide_gate.lock();
                    if slot.as_ref().is_some_and(|(target, _, _)| *target == id) {
                        slot.take()
                    } else {
                        None
                    }
                };
                if let Some((_, entered, release)) = gate {
                    entered.wait();
                    release.wait();
                }
                if *self.panic_on_hide.lock() == Some(id) {
                    panic!("simulated executor panic on hide");
                }
                if *self.fail_hide.lock() == Some(id) {
                    return Err("hide failed".into());
                }
                if let Some(slot) = self.minimized.lock().get_mut(&id) {
                    *slot = true;
                }
                self.log.lock().push(format!("hide:{}", id.handle));
                return Ok(());
            }
            if matches!(state, WindowState::Restored) {
                if *self.fail_restore.lock() == Some(id) {
                    return Err("restore failed".into());
                }
                if let Some(slot) = self.minimized.lock().get_mut(&id) {
                    *slot = false;
                }
                self.log.lock().push(format!("restore:{}", id.handle));
            }
            Ok(())
        }

        fn focus(&self, id: WindowIdentity) -> Result<()> {
            self.log.lock().push(format!("focus:{}", id.handle));
            Ok(())
        }
    }

    fn make_two_workspace_state(
        mon: &str,
        w1: WindowIdentity,
        w2: WindowIdentity,
    ) -> (VirtualDesktops, WorkspaceId, WorkspaceId) {
        let mut monitor = VirtualDesktopMonitor::create();
        let ws1 = monitor.active_workspace_id().clone();
        let ws2 = monitor.add_workspace_column();
        monitor
            .workspaces
            .get_by_id_mut(&ws1)
            .unwrap()
            .windows
            .push(w1);
        monitor
            .workspaces
            .get_by_id_mut(&ws2)
            .unwrap()
            .windows
            .push(w2);

        let mut monitors = HashMap::new();
        monitors.insert(MonitorId(mon.to_string()), monitor);
        let state = VirtualDesktops {
            monitors,
            pinned: Vec::new(),
            switching: false,
        };
        (state, ws1, ws2)
    }

    fn make_three_workspace_state(
        mon: &str,
        w1: WindowIdentity,
        w2: WindowIdentity,
        w3: WindowIdentity,
    ) -> (VirtualDesktops, WorkspaceId, WorkspaceId, WorkspaceId) {
        let mut monitor = VirtualDesktopMonitor::create();
        let ws1 = monitor.active_workspace_id().clone();
        let ws2 = monitor.add_workspace_column();
        let ws3 = monitor.add_workspace_column();
        monitor
            .workspaces
            .get_by_id_mut(&ws1)
            .unwrap()
            .windows
            .push(w1);
        monitor
            .workspaces
            .get_by_id_mut(&ws2)
            .unwrap()
            .windows
            .push(w2);
        monitor
            .workspaces
            .get_by_id_mut(&ws3)
            .unwrap()
            .windows
            .push(w3);

        let mut monitors = HashMap::new();
        monitors.insert(MonitorId(mon.to_string()), monitor);
        let state = VirtualDesktops {
            monitors,
            pinned: Vec::new(),
            switching: false,
        };
        (state, ws1, ws2, ws3)
    }

    #[test]
    fn switch_releases_monitors_lock_before_slow_window_ops() {
        let w1 = WindowIdentity {
            handle: 0x9101,
            pid: 100,
            process_created_at: 1,
        };
        let w2 = WindowIdentity {
            handle: 0x9102,
            pid: 101,
            process_created_at: 2,
        };
        let _ = MINIMIZED_BY_WORKSPACES.insert_sync(w2.handle);

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let ops = Arc::new(MockWindowOps::new([(w1, false), (w2, true)]));
        *ops.hide_gate.lock() = Some((w1, entered.clone(), release.clone()));

        let (state, _ws1, ws2) = make_two_workspace_state("mon-lock-test", w1, w2);
        let manager = Arc::new(VdManager::from_state_with_executor(
            state,
            VdWindowExecutor::spawn_with_ops_and_events(ops.clone(), Arc::new(|_| {})),
        ));

        let mgr_switch = manager.clone();
        let ws2_clone = ws2.clone();
        let handle = std::thread::spawn(move || {
            mgr_switch
                .switch_to_id_with_delay(&ws2_clone, Duration::ZERO)
                .unwrap();
        });

        // Wait deterministically until the executor has entered `set_state(Minimized)`.
        entered.wait();
        let active_while_blocked = manager
            .monitors
            .get(&MonitorId("mon-lock-test".to_string()), |m| {
                m.active_workspace_id().clone()
            });
        assert_eq!(active_while_blocked, Some(ws2));
        release.wait();

        handle.join().unwrap();
        assert_eq!(manager.switching.load(Ordering::SeqCst), 0);
        assert_eq!(
            *ops.log.lock(),
            vec![
                format!("hide:{}", w1.handle),
                format!("restore:{}", w2.handle),
                format!("focus:{}", w2.handle),
            ]
        );
        MINIMIZED_BY_WORKSPACES.remove_sync(&w1.handle);
        MINIMIZED_BY_WORKSPACES.remove_sync(&w2.handle);
        RESTORED_EVENT_QUEUE.retain(|h| *h != w2.handle);
    }

    #[test]
    fn dual_switch_a_b_c_emits_monotonic_snapshots_in_commit_order() {
        let w1 = WindowIdentity {
            handle: 0x9401,
            pid: 400,
            process_created_at: 1,
        };
        let w2 = WindowIdentity {
            handle: 0x9402,
            pid: 401,
            process_created_at: 2,
        };
        let w3 = WindowIdentity {
            handle: 0x9403,
            pid: 402,
            process_created_at: 3,
        };
        let _ = MINIMIZED_BY_WORKSPACES.insert_sync(w2.handle);
        let _ = MINIMIZED_BY_WORKSPACES.insert_sync(w3.handle);

        let mon_id = MonitorId("mon-abc".to_string());
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let ops = Arc::new(MockWindowOps::new([(w1, false), (w2, true), (w3, true)]));
        *ops.hide_gate.lock() = Some((w1, entered.clone(), release.clone()));

        let emitted_active: Arc<TracedMutex<Vec<(&'static str, WorkspaceId)>>> =
            Arc::new(TracedMutex::new(Vec::new()));
        let emitted_sink = emitted_active.clone();
        let mon_sink = mon_id.clone();

        let (state, ws1, ws2, ws3) = make_three_workspace_state("mon-abc", w1, w2, w3);
        let manager = Arc::new(VdManager::from_state_with_executor(
            state,
            VdWindowExecutor::spawn_with_ops_and_events(
                ops.clone(),
                Arc::new(move |event| {
                    if let Some((_version, snapshot)) = event.snapshot()
                        && let Some(mon) = snapshot.monitors.get(&mon_sink)
                    {
                        let kind = match event {
                            VirtualDesktopEvent::SwitchingDesktop { .. } => "pre",
                            VirtualDesktopEvent::DesktopChanged { .. } => "post",
                            _ => "other",
                        };
                        emitted_sink
                            .lock()
                            .push((kind, mon.active_workspace_id().clone()));
                    }
                }),
            ),
        ));

        let m1 = manager.clone();
        let ws2_c = ws2.clone();
        let t1 = std::thread::spawn(move || {
            m1.switch_to_id_with_delay(&ws2_c, Duration::ZERO).unwrap();
        });

        // Hold A->B mid-flight while B->C is committed onto the same FIFO queue.
        entered.wait();
        let m2 = manager.clone();
        let ws3_c = ws3.clone();
        let t2 = std::thread::spawn(move || {
            m2.switch_to_id_with_delay(&ws3_c, Duration::ZERO).unwrap();
        });

        // Wait deterministically until t2 has committed active == ws3 while t1 is still parked.
        loop {
            if manager
                .monitors
                .get(&mon_id, |m| m.active_workspace_id() == &ws3)
                .unwrap_or(false)
            {
                break;
            }
            std::thread::yield_now();
        }
        release.wait();

        t1.join().unwrap();
        t2.join().unwrap();

        assert_eq!(
            *emitted_active.lock(),
            vec![
                ("pre", ws1),
                ("post", ws2.clone()),
                ("pre", ws2),
                ("post", ws3),
            ]
        );
        for w in [w1, w2, w3] {
            MINIMIZED_BY_WORKSPACES.remove_sync(&w.handle);
            RESTORED_EVENT_QUEUE.retain(|h| *h != w.handle);
        }
    }

    #[test]
    fn same_target_switch_waits_for_inflight_transition() {
        let w1 = WindowIdentity {
            handle: 0x9501,
            pid: 500,
            process_created_at: 1,
        };
        let w2 = WindowIdentity {
            handle: 0x9502,
            pid: 501,
            process_created_at: 2,
        };
        let _ = MINIMIZED_BY_WORKSPACES.insert_sync(w2.handle);

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let ops = Arc::new(MockWindowOps::new([(w1, false), (w2, true)]));
        *ops.hide_gate.lock() = Some((w1, entered.clone(), release.clone()));

        let (state, _ws1, ws2) = make_two_workspace_state("mon-same-target", w1, w2);
        let manager = Arc::new(VdManager::from_state_with_executor(
            state,
            VdWindowExecutor::spawn_with_ops_and_events(ops.clone(), Arc::new(|_| {})),
        ));

        let m1 = manager.clone();
        let ws2_a = ws2.clone();
        let t1 = std::thread::spawn(move || {
            m1.switch_to_id_with_delay(&ws2_a, Duration::ZERO).unwrap();
        });

        entered.wait();

        // Second call targeting the same ws2 must NOT return before the in-flight transition finishes.
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let m2 = manager.clone();
        let ws2_b = ws2.clone();
        let t2 = std::thread::spawn(move || {
            let res = m2.switch_to_id_with_delay(&ws2_b, Duration::ZERO);
            let _ = done_tx.send(res);
        });

        assert!(
            done_rx.recv_timeout(Duration::from_millis(25)).is_err(),
            "same-target switch must wait for the in-flight FIFO job"
        );
        release.wait();

        done_rx.recv().unwrap().unwrap();
        t1.join().unwrap();
        t2.join().unwrap();
        assert_eq!(manager.switching.load(Ordering::SeqCst), 0);

        MINIMIZED_BY_WORKSPACES.remove_sync(&w1.handle);
        MINIMIZED_BY_WORKSPACES.remove_sync(&w2.handle);
        RESTORED_EVENT_QUEUE.retain(|h| *h != w2.handle);
    }

    #[test]
    fn executor_panic_propagates_error_and_resets_switching_counter() {
        let w1 = WindowIdentity {
            handle: 0x9601,
            pid: 600,
            process_created_at: 1,
        };
        let w2 = WindowIdentity {
            handle: 0x9602,
            pid: 601,
            process_created_at: 2,
        };
        let ops = Arc::new(MockWindowOps::new([(w1, false), (w2, true)]));
        *ops.panic_on_hide.lock() = Some(w1);

        let (state, _ws1, ws2) = make_two_workspace_state("mon-panic", w1, w2);
        let manager = VdManager::from_state_with_executor(
            state,
            VdWindowExecutor::spawn_with_ops_and_events(ops, Arc::new(|_| {})),
        );

        let err = manager.switch_to_id_with_delay(&ws2, Duration::ZERO);
        assert!(err.is_err(), "worker panic must propagate as Err");
        assert_eq!(manager.switching.load(Ordering::SeqCst), 0);
        MINIMIZED_BY_WORKSPACES.remove_sync(&w1.handle);
    }

    #[test]
    fn reused_hwnd_with_different_identity_is_skipped() {
        let live_id = WindowIdentity {
            handle: 0x9701,
            pid: 700,
            process_created_at: 10,
        };
        let stale_id = WindowIdentity {
            handle: 0x9701,
            pid: 701,
            process_created_at: 20,
        };
        let ops = MockWindowOps::new([(live_id, false)]);
        let _ = MINIMIZED_BY_WORKSPACES.insert_sync(stale_id.handle);

        let plan = WorkspaceTransitionPlan {
            hide: vec![stale_id],
            force_hide: false,
            restore: vec![stale_id],
            focus_last: true,
        };
        execute_transition_plan(&plan, &ops);

        assert!(
            ops.log.lock().is_empty(),
            "stale identity sharing a reused HWND must be ignored"
        );
        MINIMIZED_BY_WORKSPACES.remove_sync(&stale_id.handle);
    }

    #[test]
    fn stale_window_moved_snapshot_does_not_revert_concurrent_rename() {
        let w1 = WindowIdentity {
            handle: 0x9801,
            pid: 800,
            process_created_at: 1,
        };
        let w2 = WindowIdentity {
            handle: 0x9802,
            pid: 801,
            process_created_at: 2,
        };
        let mon_id = MonitorId("mon-rename-race".to_string());
        let (state, ws1, ws2) = make_two_workspace_state("mon-rename-race", w1, w2);

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let ops = Arc::new(MockWindowOps::new([(w1, false), (w2, true)]));
        *ops.hide_gate.lock() = Some((w1, entered.clone(), release.clone()));

        let publisher = Arc::new(super::super::domain::SnapshotPublisher::new());
        let emitted_names: Arc<TracedMutex<Vec<Option<String>>>> =
            Arc::new(TracedMutex::new(Vec::new()));

        let pub_sink = publisher.clone();
        let names_sink = emitted_names.clone();
        let mon_sink = mon_id.clone();
        let ws1_sink = ws1.clone();

        let manager = Arc::new(VdManager::from_state_with_executor(
            state,
            VdWindowExecutor::spawn_with_ops_and_events(
                ops,
                Arc::new(move |event| {
                    if let Some((version, snapshot)) = event.snapshot() {
                        pub_sink.publish(version, snapshot, |snap| {
                            let name = snap
                                .monitors
                                .get(&mon_sink)
                                .and_then(|m| m.workspaces.get_by_id(&ws1_sink))
                                .and_then(|ws| ws.name.clone());
                            names_sink.lock().push(name);
                        });
                    }
                }),
            ),
        ));

        let mgr_move = manager.clone();
        let ws2_move = ws2.clone();
        let move_thread = std::thread::spawn(move || {
            mgr_move
                .send_to(&Window::from(w1.handle), &ws2_move)
                .unwrap();
        });

        // Pause `send_to` mid-hide (its queued WindowMoved snapshot still has name: None at v=1).
        entered.wait();

        // Concurrently rename ws1 to "Work" (bumps state_version to v=2) and publish live snapshot.
        manager
            .rename_desktop(&ws1, Some("Work".to_string()))
            .unwrap();
        let (rename_ver, rename_snap) = manager.snapshot_with_version();
        assert!(publisher.publish(rename_ver, rename_snap, |snap| {
            let name = snap
                .monitors
                .get(&mon_id)
                .and_then(|m| m.workspaces.get_by_id(&ws1))
                .and_then(|ws| ws.name.clone());
            emitted_names.lock().push(name);
        }));

        // Resume `send_to`; its stale v=1 WindowMoved snapshot must be dropped by SnapshotPublisher.
        release.wait();
        move_thread.join().unwrap();

        assert_eq!(*emitted_names.lock(), vec![Some("Work".to_string())]);
        MINIMIZED_BY_WORKSPACES.remove_sync(&w1.handle);
    }

    #[test]
    fn failed_hide_and_restore_roll_back_transient_markers() {
        let w_hide = WindowIdentity {
            handle: 0x9201,
            pid: 200,
            process_created_at: 1,
        };
        let w_restore = WindowIdentity {
            handle: 0x9202,
            pid: 201,
            process_created_at: 2,
        };
        MINIMIZED_BY_WORKSPACES.remove_sync(&w_hide.handle);
        let _ = MINIMIZED_BY_WORKSPACES.insert_sync(w_restore.handle);
        RESTORED_EVENT_QUEUE.retain(|h| *h != w_restore.handle);

        let ops = MockWindowOps::new([(w_hide, false), (w_restore, true)]);
        *ops.fail_hide.lock() = Some(w_hide);
        *ops.fail_restore.lock() = Some(w_restore);

        let plan = WorkspaceTransitionPlan {
            hide: vec![w_hide],
            force_hide: false,
            restore: vec![w_restore],
            focus_last: true,
        };
        execute_transition_plan(&plan, &ops);

        // Failed hide must NOT leave a stale MINIMIZED_BY_WORKSPACES marker.
        assert!(!MINIMIZED_BY_WORKSPACES.contains_sync(&w_hide.handle));
        // Failed restore must roll back RESTORED_EVENT_QUEUE and keep MINIMIZED_BY_WORKSPACES retryable.
        assert!(MINIMIZED_BY_WORKSPACES.contains_sync(&w_restore.handle));
        assert!(!RESTORED_EVENT_QUEUE.any(|h| *h == w_restore.handle));

        MINIMIZED_BY_WORKSPACES.remove_sync(&w_restore.handle);
    }

    #[test]
    fn disconnected_executor_does_not_mutate_monitors_or_indexes() {
        let w1 = WindowIdentity {
            handle: 0x9301,
            pid: 300,
            process_created_at: 1,
        };
        let w2 = WindowIdentity {
            handle: 0x9302,
            pid: 301,
            process_created_at: 2,
        };
        let (state, ws1, ws2) = make_two_workspace_state("mon-disc", w1, w2);
        let (tx, rx) = crossbeam_channel::unbounded();
        drop(rx); // disconnect immediately

        let manager = VdManager::from_state_with_executor(state, VdWindowExecutor { tx });
        assert!(
            manager
                .switch_to_id_with_delay(&ws2, Duration::ZERO)
                .is_err()
        );
        let active = manager
            .monitors
            .get(&MonitorId("mon-disc".to_string()), |m| {
                m.active_workspace_id().clone()
            });
        assert_eq!(active, Some(ws1));
        assert_eq!(manager.switching.load(Ordering::SeqCst), 0);

        assert!(manager.destroy_desktop(&ws2).is_err());
        assert!(manager.get_monitor_of_workspace(&ws2).is_some());
    }

    #[test]
    fn switching_guard_decrements_counter_even_on_panic() {
        let w1 = WindowIdentity {
            handle: 0x9901,
            pid: 900,
            process_created_at: 1,
        };
        let w2 = WindowIdentity {
            handle: 0x9902,
            pid: 901,
            process_created_at: 2,
        };
        let (state, _, _) = make_two_workspace_state("mon-guard-panic", w1, w2);
        let ops = Arc::new(MockWindowOps::new([]));
        let manager = VdManager::from_state_with_executor_and_events(
            state,
            VdWindowExecutor::spawn_with_ops_and_events(ops, Arc::new(|_| {})),
            Arc::new(|_| {}),
        );
        manager.switching.store(1, Ordering::SeqCst);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = SwitchingGuard::new(&manager);
            panic!("simulated failure");
        }));
        assert!(res.is_err());
        assert_eq!(manager.switching.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn stale_window_moved_captured_during_switching_does_not_revert_switching_false() {
        let w1 = WindowIdentity {
            handle: 0x9A01,
            pid: 910,
            process_created_at: 1,
        };
        let w2 = WindowIdentity {
            handle: 0x9A02,
            pid: 911,
            process_created_at: 2,
        };
        let (state, _ws1, ws2) = make_two_workspace_state("mon-switch-settle", w1, w2);

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let ops = Arc::new(MockWindowOps::new([(w1, false), (w2, true)]));
        *ops.hide_gate.lock() = Some((w1, entered.clone(), release.clone()));

        let publisher = Arc::new(super::super::domain::SnapshotPublisher::new());
        let switching_history: Arc<TracedMutex<Vec<bool>>> = Arc::new(TracedMutex::new(Vec::new()));

        let pub_sink = publisher.clone();
        let hist_sink = switching_history.clone();
        let on_event: Arc<dyn Fn(VirtualDesktopEvent) + Send + Sync> = Arc::new(move |event| {
            if let Some((version, snapshot)) = event.snapshot() {
                pub_sink.publish(version, snapshot, |snap| {
                    hist_sink.lock().push(snap.switching);
                });
            }
        });

        let manager = Arc::new(VdManager::from_state_with_executor_and_events(
            state,
            VdWindowExecutor::spawn_with_ops_and_events(ops, on_event.clone()),
            on_event,
        ));

        // Simulate being inside a switch's settle period (`switching == 1`) with an active guard.
        manager.switching.store(1, Ordering::SeqCst);
        let guard = SwitchingGuard::new(&manager);

        let mgr_move = manager.clone();
        let ws2_move = ws2.clone();
        let move_thread = std::thread::spawn(move || {
            mgr_move
                .send_to(&Window::from(w1.handle), &ws2_move)
                .unwrap();
        });

        // Wait until `send_to` has captured `(v, switching: true)` and parked inside `hide()`.
        entered.wait();

        // Settle period ends while `send_to` is still parked: guard drops, bumps state_version,
        // and publishes `(v+1, switching: false)`.
        drop(guard);
        assert_eq!(*switching_history.lock(), vec![false]);

        // Unblock `send_to`; its stale `(v, switching: true)` snapshot must be dropped so
        // webviews remain at `switching: false`.
        release.wait();
        move_thread.join().unwrap();

        assert_eq!(*switching_history.lock(), vec![false]);
        MINIMIZED_BY_WORKSPACES.remove_sync(&w1.handle);
    }
}
