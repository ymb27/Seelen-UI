use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use seelen_core::{
    resource::{Widget, WidgetInstanceMode, WidgetStatus},
    system_state::WindowHandle,
};
use tauri::{Emitter, Listener};
use uuid::Uuid;

use crate::{
    app::get_app_handle,
    error::ResultLogExt,
    get_tokio_handle,
    platform::window::Window,
    state::FULL_STATE,
    system_modules::monitors::MonitorManager,
    utils::lock_free::SyncHashMap,
    widgets::{
        WidgetWebviewLabel,
        lifecycle::allocate_pod_generation,
        manager::WIDGET_MANAGER,
        notify_widget_statuses_change,
        recovery::{LivenessPongSlot, WIDGET_RECOVERY, allocate_liveness_ping_id},
        webview::{self, DetachedProcessFailedGuard, WidgetWebview},
    },
};

const LIVENESS_PROVE_INTERVAL_VISIBLE: Duration = Duration::from_secs(5);
const LIVENESS_PROVE_INTERVAL_HIDDEN: Duration = Duration::from_secs(30);
const LIVENESS_PROVE_WAIT_TIMEOUT: Duration = Duration::from_secs(3);
// A webview still on its first mount (cold WebView2 profile, slow devices) does not answer
// pings yet; reloading it would only restart the mount. Missed pings are ignored meanwhile.
const LIVENESS_MOUNT_GRACE_PERIOD: Duration = Duration::from_secs(60);
// Grace period after session resume so liveness probes wait for session-resume reloads.
const LIVENESS_RELOAD_GRACE_PERIOD: Duration = Duration::from_secs(10);
// Hidden widgets may remain loaded for quick reopening. Periodically reclaim
// their unused memory only when the entire shared browser pool is hidden.
const MEMORY_PRESSURE_INTERVAL: Duration = Duration::from_secs(60);

pub struct WidgetDeployment {
    pub definition: Arc<Widget>,
    pub pods: SyncHashMap<WidgetWebviewLabel, WidgetPod>,
}

impl WidgetDeployment {
    pub fn new(definition: Arc<Widget>) -> Self {
        log::trace!("Registering widget: {}", definition.id);
        Self {
            definition,
            pods: SyncHashMap::new(),
        }
    }

    /// Re-evaluates all widget instances based on current settings and connected monitors.
    /// Never locks `WIDGET_LIFECYCLE` or drops windows under lock; returns removed pods and
    /// newly created pod metadata for the caller to process strictly outside locks.
    pub fn reconcile(&self) -> ReconcileDelta {
        let mut delta = ReconcileDelta::default();
        match self.definition.instances {
            WidgetInstanceMode::Single => {
                if self.pods.is_empty() {
                    let label = WidgetWebviewLabel::new(&self.definition.id, None, None);
                    let generation = allocate_pod_generation();
                    let instance = WidgetPod::create_unregistered(
                        label.clone(),
                        None,
                        PodSource::Static,
                        generation,
                    );
                    self.pods.upsert(label.clone(), instance);
                    delta.added.push(RegisteredPod {
                        label,
                        generation,
                        owner_hwnd: None,
                    });
                }
            }
            WidgetInstanceMode::Multiple => {
                let nil_id = Uuid::nil();
                if !self.definition.lazy && self.pods.is_empty() {
                    let label = WidgetWebviewLabel::new(&self.definition.id, None, Some(&nil_id));
                    let generation = allocate_pod_generation();
                    let instance = WidgetPod::create_unregistered(
                        label.clone(),
                        None,
                        PodSource::Static,
                        generation,
                    );
                    self.pods.upsert(label.clone(), instance);
                    delta.added.push(RegisteredPod {
                        label,
                        generation,
                        owner_hwnd: None,
                    });
                }

                let replicas_ids = FULL_STATE
                    .load()
                    .get_widget_instances_ids(&self.definition.id);

                let to_remove: Vec<WidgetWebviewLabel> = self
                    .pods
                    .map(|(label, pod)| {
                        if matches!(pod.source, PodSource::Runtime) {
                            return None;
                        }
                        let instance_id = label.instance_id.expect("Missing instance id");
                        if instance_id == nil_id || replicas_ids.contains(&instance_id) {
                            None
                        } else {
                            Some(label.clone())
                        }
                    })
                    .into_iter()
                    .flatten()
                    .collect();

                for label in to_remove {
                    if let Some(pod) = self.pods.remove(&label) {
                        delta.removed.push(pod);
                    }
                }

                for replica_id in replicas_ids {
                    if !self
                        .pods
                        .any(|(label, _)| label.instance_id == Some(replica_id))
                    {
                        let label =
                            WidgetWebviewLabel::new(&self.definition.id, None, Some(&replica_id));
                        let generation = allocate_pod_generation();
                        let instance = WidgetPod::create_unregistered(
                            label.clone(),
                            None,
                            PodSource::Static,
                            generation,
                        );
                        self.pods.upsert(label.clone(), instance);
                        delta.added.push(RegisteredPod {
                            label,
                            generation,
                            owner_hwnd: None,
                        });
                    }
                }
            }
            WidgetInstanceMode::ReplicaByMonitor => {
                let configs = FULL_STATE.load();
                let connected_ids = MonitorManager::instance().get_cached_ids();

                let to_remove: Vec<WidgetWebviewLabel> = self
                    .pods
                    .map(|(label, _)| {
                        let monitor_id = label.monitor_id.as_ref().expect("Missing monitor id");
                        if connected_ids.contains(monitor_id)
                            && configs.is_widget_enable_on_monitor(&self.definition.id, monitor_id)
                        {
                            None
                        } else {
                            Some(label.clone())
                        }
                    })
                    .into_iter()
                    .flatten()
                    .collect();

                for label in to_remove {
                    if let Some(pod) = self.pods.remove(&label) {
                        delta.removed.push(pod);
                    }
                }

                for monitor_id in connected_ids {
                    if self
                        .pods
                        .any(|(label, _)| label.monitor_id.as_ref() == Some(&monitor_id))
                    {
                        continue;
                    }

                    if !configs.is_widget_enable_on_monitor(&self.definition.id, &monitor_id) {
                        continue;
                    }

                    let label =
                        WidgetWebviewLabel::new(&self.definition.id, Some(&monitor_id), None);
                    let generation = allocate_pod_generation();
                    let instance = WidgetPod::create_unregistered(
                        label.clone(),
                        None,
                        PodSource::Static,
                        generation,
                    );
                    self.pods.upsert(label.clone(), instance);
                    delta.added.push(RegisteredPod {
                        label,
                        generation,
                        owner_hwnd: None,
                    });
                }
            }
        }
        delta
    }

    /// Atomically retires the pod matching `destroyed_generation` and, when `!game_mode` and
    /// the static instance is still valid, swaps in an unregistered replacement `Pending` pod
    /// under the same short map lock so `pods` never observes an empty gap.
    /// Returns `(retired_pod, replacement_installed)` for out-of-lock drop.
    pub fn swap_destroyed_pod_for_handoff(
        &self,
        label: &WidgetWebviewLabel,
        destroyed_generation: u64,
        next_generation: Option<u64>,
    ) -> (Option<WidgetPod>, bool) {
        let matched_source = self
            .pods
            .get(label, |pod| {
                (pod.generation == destroyed_generation).then_some(pod.source)
            })
            .flatten();
        let Some(source) = matched_source else {
            return (None, false);
        };

        let Some(next_gen) = next_generation else {
            return (self.pods.remove(label), false);
        };

        let can_replace = match (self.definition.instances, source) {
            (WidgetInstanceMode::Single, _) => true,
            (WidgetInstanceMode::ReplicaByMonitor, _) => {
                label.monitor_id.as_ref().is_some_and(|mid| {
                    let configs = FULL_STATE.load();
                    let connected_ids = MonitorManager::instance().get_cached_ids();
                    connected_ids.contains(mid)
                        && configs.is_widget_enable_on_monitor(&self.definition.id, mid)
                })
            }
            (WidgetInstanceMode::Multiple, PodSource::Static) => {
                let nil_id = Uuid::nil();
                let replicas_ids = FULL_STATE
                    .load()
                    .get_widget_instances_ids(&self.definition.id);
                label.instance_id.is_some_and(|id| {
                    (!self.definition.lazy && id == nil_id) || replicas_ids.contains(&id)
                })
            }
            (WidgetInstanceMode::Multiple, PodSource::Runtime) => false,
        };

        if !can_replace {
            return (self.pods.remove(label), false);
        }

        let replacement =
            WidgetPod::create_unregistered(label.clone(), None, PodSource::Static, next_gen);
        let retired = self.pods.upsert(label.clone(), replacement);
        (retired, true)
    }

    /// Creates a runtime pod for `Multiple` widgets without touching `WIDGET_LIFECYCLE`.
    /// Returns `Some(RegisteredPod)` when newly inserted so the caller registers it outside locks.
    pub fn ensure_runtime_instance(
        &self,
        instance_id: &Uuid,
        owner_hwnd: Option<WindowHandle>,
    ) -> Option<RegisteredPod> {
        let label = WidgetWebviewLabel::new(&self.definition.id, None, Some(instance_id));
        if self.pods.contains_key(&label) {
            return None;
        }
        let generation = allocate_pod_generation();
        let instance = WidgetPod::create_unregistered(
            label.clone(),
            owner_hwnd,
            PodSource::Runtime,
            generation,
        );
        self.pods.upsert(label.clone(), instance);
        Some(RegisteredPod {
            label,
            generation,
            owner_hwnd,
        })
    }

    pub fn collect_startable_labels(&self) -> Vec<WidgetWebviewLabel> {
        self.pods
            .map(|(label, pod)| pod.can_claim_start().then(|| label.clone()))
            .into_iter()
            .flatten()
            .collect()
    }

    /// Returns whether `label` still refers to an enabled, valid target (e.g. connected monitor).
    pub fn is_target_valid(&self, label: &WidgetWebviewLabel) -> bool {
        match self.definition.instances {
            WidgetInstanceMode::Single | WidgetInstanceMode::Multiple => true,
            WidgetInstanceMode::ReplicaByMonitor => label.monitor_id.as_ref().is_some_and(|mid| {
                let configs = FULL_STATE.load();
                let connected_ids = MonitorManager::instance().get_cached_ids();
                connected_ids.contains(mid)
                    && configs.is_widget_enable_on_monitor(&self.definition.id, mid)
            }),
        }
    }

    /// Read-only peek of a startable pod's generation (never mutates `WidgetStatus`).
    pub fn peek_startable_generation(&self, label: &WidgetWebviewLabel) -> Option<u64> {
        self.pods
            .get(label, |pod| pod.can_claim_start().then_some(pod.generation))
            .flatten()
    }

    /// Claims the exact `expected_generation` pod for out-of-lock webview creation AFTER
    /// `WIDGET_LIFECYCLE.claim_start_for_generation` has exclusively awarded the start lease.
    pub fn claim_pod_for_generation(
        &self,
        label: &WidgetWebviewLabel,
        expected_generation: u64,
        suspend_epoch: u64,
    ) -> Option<StartClaim> {
        let definition = self.definition.clone();
        self.pods
            .get(label, |pod| {
                if pod.generation != expected_generation || !pod.can_claim_start() {
                    return None;
                }
                pod.set_status(WidgetStatus::Creating);
                Some(StartClaim {
                    label: pod.label.clone(),
                    generation: pod.generation,
                    suspend_epoch,
                    owner_hwnd: pod.owner_hwnd,
                    definition,
                    pong_slot: pod.pong_slot.clone(),
                })
            })
            .flatten()
    }

    /// Prepares an exact `(label, generation)` pod for out-of-lock recovery destruction by
    /// detaching its `ProcessFailed` COM guard (to be dropped strictly BEFORE `destroy()`) and
    /// returning its cloned handle, cached HWND, and whether a visible self-showing lazy window
    /// (`@seelen/settings`) should auto-respawn after destruction.
    /// Other lazy windows (popups, trigger-payload editors like `@seelen/icon-editor`, and
    /// `PodSource::Runtime` dialogs) stay `Pending` / `Retired` until re-triggered with context.
    pub fn take_destroy_target_for_generation(
        &self,
        label: &WidgetWebviewLabel,
        generation: u64,
    ) -> Option<DestroyRecoveryTarget> {
        let is_self_showing_lazy_window = self.definition.id.as_str() == "@seelen/settings";
        self.pods
            .get(label, |pod| {
                if pod.generation != generation {
                    return None;
                }
                let window = pod.window.as_mut()?;
                Some(DestroyRecoveryTarget {
                    webview: window.handle(),
                    cached_hwnd: window.cached_hwnd(),
                    process_failed_guard: window.take_process_failed_guard(),
                    respawn_if_visible: matches!(pod.source, PodSource::Static)
                        && is_self_showing_lazy_window,
                })
            })
            .flatten()
    }

    /// Returns a cloned immutable handle to the exact `tauri::WebviewWindow` owned by `generation`.
    pub fn webview_handle_for_generation(
        &self,
        label: &WidgetWebviewLabel,
        generation: u64,
    ) -> Option<tauri::WebviewWindow> {
        self.pods
            .get(label, |pod| {
                (pod.generation == generation)
                    .then(|| pod.window.as_ref().map(WidgetWebview::handle))
                    .flatten()
            })
            .flatten()
    }

    /// Commits a webview created outside locks back into the matching pod generation.
    /// Returns `Some(window)` if the pod was removed or superseded so the caller drops it outside locks.
    pub fn commit_created_webview(
        &self,
        claim: &StartClaim,
        window: WidgetWebview,
    ) -> Option<WidgetWebview> {
        let mut window_slot = Some(window);
        let committed = self
            .pods
            .get(&claim.label, |pod| {
                if pod.generation != claim.generation || pod.status() != &WidgetStatus::Creating {
                    return false;
                }
                if let Some(window) = window_slot.take() {
                    pod.attach_window(window);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);

        if committed { None } else { window_slot }
    }

    /// Records creation failure on the matching pod generation so subsequent clicks may retry.
    pub fn fail_claimed_start(&self, label: &WidgetWebviewLabel, generation: u64) {
        self.pods.get(label, |pod| {
            if pod.generation == generation && pod.status() == &WidgetStatus::Creating {
                pod.set_status(WidgetStatus::CrashedOnCreation);
            }
        });
    }

    /// Collects reload snapshots (label, generation, handle, data_dir) without calling `reload()` under lock.
    pub fn collect_reload_targets(&self) -> Vec<ReloadTarget> {
        self.pods
            .map(|(label, pod)| {
                pod.window.as_ref().map(|window| ReloadTarget {
                    label: label.clone(),
                    generation: pod.generation,
                    webview: window.handle(),
                    data_dir: window.data_dir().to_path_buf(),
                })
            })
            .into_iter()
            .flatten()
            .collect()
    }

    pub fn reload_target_for_label(
        &self,
        label: &WidgetWebviewLabel,
        expected_generation: Option<u64>,
    ) -> Option<ReloadTarget> {
        self.pods
            .get(label, |pod| {
                if expected_generation.is_some_and(|g| pod.generation != g) {
                    return None;
                }
                pod.window.as_ref().map(|window| ReloadTarget {
                    label: label.clone(),
                    generation: pod.generation,
                    webview: window.handle(),
                    data_dir: window.data_dir().to_path_buf(),
                })
            })
            .flatten()
    }

    /// Collects `(label, generation)` of active pods sharing the same WebView2 browser instance
    /// (matched by `browser_pid` when known, falling back to `data_dir`).
    pub fn collect_pods_in_environment(
        &self,
        data_dir: &Path,
        browser_pid: Option<u32>,
    ) -> Vec<(WidgetWebviewLabel, u64)> {
        self.pods
            .map(|(label, pod)| {
                let window = pod.window.as_ref()?;
                let same_pool = match (browser_pid, window.browser_process_id()) {
                    (Some(target_pid), Some(pod_pid)) => target_pid == pod_pid,
                    _ => window.data_dir() == data_dir,
                };
                same_pool.then(|| (label.clone(), pod.generation))
            })
            .into_iter()
            .flatten()
            .collect()
    }

    /// Collects cached native HWNDs of pods belonging to the same browser pool so visibility
    /// checks run strictly outside deployment/pod map locks.
    pub fn collect_pool_hwnds(
        &self,
        data_dir: &Path,
        browser_pid: Option<u32>,
    ) -> Vec<WindowHandle> {
        self.pods
            .map(|(_, pod)| {
                let window = pod.window.as_ref()?;
                let same_pool = match (browser_pid, window.browser_process_id()) {
                    (Some(target_pid), Some(pod_pid)) => target_pid == pod_pid,
                    _ => window.data_dir() == data_dir,
                };
                same_pool.then(|| window.cached_hwnd())
            })
            .into_iter()
            .flatten()
            .collect()
    }

    /// Collects pure metadata + cached HWND snapshots so `Window::id()` runs strictly outside locks.
    pub fn snapshot_debug_pods(&self) -> Vec<PodDebugSnapshot> {
        self.pods.map(|(_, pod)| PodDebugSnapshot {
            label: pod.label.raw.clone(),
            widget_id: pod.label.widget_id.to_string(),
            monitor_id: pod.label.monitor_id.as_ref().map(|m| m.to_string()),
            instance_id: pod.label.instance_id.map(|id| id.to_string()),
            status: *pod.status(),
            hwnd: pod.hwnd(),
        })
    }

    /// Drains all pods from this deployment so they can be dropped outside locks.
    pub fn take_all_pods(&self) -> Vec<WidgetPod> {
        self.pods.take().into_values().collect()
    }
}

#[derive(Default)]
pub struct ReconcileDelta {
    pub removed: Vec<WidgetPod>,
    pub added: Vec<RegisteredPod>,
}

pub struct RegisteredPod {
    pub label: WidgetWebviewLabel,
    pub generation: u64,
    pub owner_hwnd: Option<WindowHandle>,
}

pub struct ReloadTarget {
    pub label: WidgetWebviewLabel,
    pub generation: u64,
    pub webview: tauri::WebviewWindow,
    pub data_dir: PathBuf,
}

pub struct DestroyRecoveryTarget {
    pub webview: tauri::WebviewWindow,
    pub cached_hwnd: WindowHandle,
    pub process_failed_guard: Option<DetachedProcessFailedGuard>,
    pub respawn_if_visible: bool,
}

pub struct PodDebugSnapshot {
    pub label: String,
    pub widget_id: String,
    pub monitor_id: Option<String>,
    pub instance_id: Option<String>,
    pub status: WidgetStatus,
    pub hwnd: Option<WindowHandle>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PodSource {
    Static,
    Runtime,
}

pub struct StartClaim {
    pub label: WidgetWebviewLabel,
    pub generation: u64,
    pub suspend_epoch: u64,
    pub owner_hwnd: Option<WindowHandle>,
    pub definition: Arc<Widget>,
    pub pong_slot: Arc<LivenessPongSlot>,
}

pub struct WidgetPod {
    pub label: WidgetWebviewLabel,
    pub generation: u64,
    pub source: PodSource,

    window: Option<WidgetWebview>,
    _status: WidgetStatus,
    owner_hwnd: Option<WindowHandle>,

    pong_slot: Arc<LivenessPongSlot>,
    liveness_prove_handle: Option<tokio::task::JoinHandle<()>>,
    memory_pressure_handle: Option<tokio::task::JoinHandle<()>>,
}

impl WidgetPod {
    fn create_unregistered(
        label: WidgetWebviewLabel,
        owner_hwnd: Option<WindowHandle>,
        source: PodSource,
        generation: u64,
    ) -> Self {
        Self {
            label,
            generation,
            source,
            window: None,
            _status: WidgetStatus::Pending,
            owner_hwnd,
            pong_slot: Arc::new(LivenessPongSlot::new()),
            liveness_prove_handle: None,
            memory_pressure_handle: None,
        }
    }

    pub fn status(&self) -> &WidgetStatus {
        &self._status
    }

    pub fn hwnd(&self) -> Option<WindowHandle> {
        self.window.as_ref().map(WidgetWebview::cached_hwnd)
    }

    pub fn browser_process_id(&self) -> Option<u32> {
        self.window
            .as_ref()
            .and_then(WidgetWebview::browser_process_id)
    }

    pub fn data_dir(&self) -> Option<PathBuf> {
        self.window.as_ref().map(|w| w.data_dir().to_path_buf())
    }

    pub fn can_claim_start(&self) -> bool {
        self.window.is_none()
            && matches!(
                self._status,
                WidgetStatus::Pending | WidgetStatus::CrashedOnCreation
            )
    }

    pub fn set_status(&mut self, status: WidgetStatus) {
        log::trace!(target: &self.label.decoded, "status changed to: {status:?}");
        self._status = status;
        notify_widget_statuses_change();
    }

    pub fn is_ready(&self) -> bool {
        self.window.is_some() && self.status() == &WidgetStatus::Ready
    }

    fn attach_window(&mut self, window: WidgetWebview) {
        self.window = Some(window);
        self.set_status(WidgetStatus::Mounting);
        self.start_liveness_prove();
        self.start_memory_pressure_simulation();
    }

    fn start_memory_pressure_simulation(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let webview = window.handle();
        let cached_hwnd = window.cached_hwnd();
        let data_dir = window.data_dir().to_path_buf();
        let label = self.label.clone();
        let pod_generation = self.generation;

        let handle = get_tokio_handle().spawn(async move {
            loop {
                tokio::time::sleep(MEMORY_PRESSURE_INTERVAL).await;
                let dir_check = data_dir.clone();
                let lbl_check = label.clone();
                webview::simulate_memory_pressure(&webview, cached_hwnd, move || {
                    let browser_pid =
                        WIDGET_MANAGER.pod_browser_pid_for_generation(&lbl_check, pod_generation);
                    WIDGET_MANAGER.can_simulate_memory_pressure_for_pool(&dir_check, browser_pid)
                });
            }
        });

        self.memory_pressure_handle = Some(handle);
    }

    fn start_liveness_prove(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let cached_hwnd = window.cached_hwnd();
        let data_dir = window.data_dir().to_path_buf();
        let pong_slot = self.pong_slot.clone();
        let label = self.label.clone();
        let pod_generation = self.generation;

        let handle = get_tokio_handle().spawn(async move {
            let app = get_app_handle();
            let mut was_suspended = false;
            let mut hidden_elapsed = Duration::ZERO;
            let mount_deadline = tokio::time::Instant::now() + LIVENESS_MOUNT_GRACE_PERIOD;

            loop {
                // Poll visibility every 5s via the cached HWND (direct Win32 bit check, never
                // blocking Tokio workers on Wry `webview.hwnd()`), so hidden widgets still only
                // emit JS pings every 30s while a newly shown frozen widget is caught within 5s.
                tokio::time::sleep(LIVENESS_PROVE_INTERVAL_VISIBLE).await;

                if !crate::platform::session::is_interactive() {
                    was_suspended = true;
                    hidden_elapsed = Duration::ZERO;
                    continue;
                }

                // After session resume, allow time for `recover_all_on_session_resume` to reload.
                if was_suspended {
                    was_suspended = false;
                    hidden_elapsed = Duration::ZERO;
                    tokio::time::sleep(LIVENESS_RELOAD_GRACE_PERIOD).await;
                    continue;
                }

                let is_visible = Window::from(cached_hwnd).is_visible();
                if is_visible {
                    hidden_elapsed = Duration::ZERO;
                } else {
                    hidden_elapsed = hidden_elapsed.saturating_add(LIVENESS_PROVE_INTERVAL_VISIBLE);
                    if hidden_elapsed < LIVENESS_PROVE_INTERVAL_HIDDEN {
                        continue;
                    }
                    hidden_elapsed = Duration::ZERO;
                }

                let browser_pid =
                    WIDGET_MANAGER.pod_browser_pid_for_generation(&label, pod_generation);
                let skip = WIDGET_RECOVERY.lock().should_skip_liveness_probe(
                    &label,
                    pod_generation,
                    &data_dir,
                    browser_pid,
                    Instant::now(),
                );
                if skip {
                    continue;
                }

                // Arm the oneshot waiter strictly BEFORE emitting ping so a fast pong can never
                // race ahead and be lost.
                let ping_id = allocate_liveness_ping_id();
                let pong_rx = pong_slot.arm(ping_id);
                let _ = app.emit_to(&label.raw, "internal::liveness-ping", ping_id);

                tokio::select! {
                    res = pong_rx => {
                        if res.is_err() {
                            pong_slot.disarm(ping_id);
                        }
                    }
                    _ = tokio::time::sleep(LIVENESS_PROVE_WAIT_TIMEOUT) => {
                        pong_slot.disarm(ping_id);
                        if tokio::time::Instant::now() < mount_deadline
                            && is_mounting(&label, pod_generation)
                        {
                            log::debug!("Liveness ping missed during the initial mount of {label}");
                            continue;
                        }
                        WIDGET_MANAGER.report_liveness_timeout(&label, pod_generation, &data_dir);
                    }
                }
            }
        });

        self.liveness_prove_handle = Some(handle);
    }
}

impl Drop for WidgetPod {
    fn drop(&mut self) {
        log::trace!(target: &self.label.decoded, "dropped (gen={})", self.generation);
        if let Some(handle) = self.liveness_prove_handle.take() {
            handle.abort();
        }
        if let Some(handle) = self.memory_pressure_handle.take() {
            handle.abort();
        }
    }
}

/// Performs the out-of-lock webview creation and wires its event callbacks before committing it
/// back into the pod. Safe to call without holding any deployment or pod locks.
pub fn build_webview_for_claim(claim: &StartClaim) -> crate::error::Result<WidgetWebview> {
    let mut window = WidgetWebview::create(&claim.definition, &claim.label, claim.owner_hwnd)?;

    let pong_slot = claim.pong_slot.clone();
    window
        .inner
        .listen("internal::liveness-pong", move |event| {
            let pong_id = serde_json::from_str::<Option<u64>>(event.payload())
                .ok()
                .flatten();
            pong_slot.resolve(pong_id);
        });

    let pf_label = claim.label.clone();
    let pf_generation = claim.generation;
    let pf_data_dir = window.data_dir().to_path_buf();
    window
        .attach_process_failed_handler(move |info| {
            let label = pf_label.clone();
            let data_dir = pf_data_dir.clone();
            // Dispatch off the WebView2 UI thread so recovery never blocks STA message pumping.
            std::thread::spawn(move || {
                WIDGET_MANAGER.report_process_failed(&label, pf_generation, &data_dir, info);
            });
        })
        .log_error();

    let label = claim.label.clone();
    let pod_generation = claim.generation;
    let is_lazy = claim.definition.lazy;
    window.inner.on_window_event(move |event| {
        if let tauri::WindowEvent::Destroyed = event {
            // Defer handoff and any replacement window creation off the UI message-loop thread
            // to avoid re-entrant ZwUserDestroyWindow hangs.
            let label = label.clone();
            std::thread::spawn(move || {
                WIDGET_MANAGER.handle_pod_destroyed(&label, pod_generation, is_lazy);
            });
        }
    });

    if claim.definition.debug {
        window.inner.open_devtools();
    }

    Ok(window)
}

fn is_mounting(label: &WidgetWebviewLabel, pod_generation: u64) -> bool {
    WIDGET_MANAGER
        .deployments
        .get(&label.widget_id, |deploy| {
            deploy.pods.get(label, |pod| {
                pod.generation == pod_generation && pod.status() == &WidgetStatus::Mounting
            })
        })
        .flatten()
        .unwrap_or(false)
}
