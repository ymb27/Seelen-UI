use std::{
    path::{Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::sleep,
    time::{Duration, Instant},
};

use seelen_core::{
    resource::WidgetId,
    state::{WidgetLoader, WidgetStatus},
    system_state::{PowerMode, WindowHandle},
};
use tauri::Manager;
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use uuid::Uuid;

use crate::{
    app::get_app_handle,
    error::{Result, ResultLogExt},
    platform::window::Window,
    resources::RESOURCES,
    state::FULL_STATE,
    system_modules::{
        monitors::MonitorManager,
        power::{PowerEvent, PowerManager},
    },
    utils::lock_free::SyncHashMap,
    widgets::{
        WidgetWebviewLabel,
        lifecycle::{
            DestroyHandoffOutcome, RegisterPodOutcome, WIDGET_LIFECYCLE, allocate_pod_generation,
        },
        loader::{
            PodDebugSnapshot, PodSource, ReloadTarget, WidgetDeployment, WidgetPod,
            build_webview_for_claim,
        },
        recovery::{
            FaultSource, ProcessFailedInfo, ProcessFailedKind, RECOVERY_MAX_FAULTS_IN_WINDOW,
            RecoveryDecision, SessionResumeDecision, WIDGET_RECOVERY, widget_recovery_priority,
        },
        webview,
    },
};

pub static WIDGET_MANAGER: LazyLock<WidgetManager> = LazyLock::new(WidgetManager::create);
pub static GAME_MODE_ACTIVE: AtomicBool = AtomicBool::new(false);
pub static SUSPEND_EPOCH: AtomicU64 = AtomicU64::new(0);
static PREWARM_GENERATION: AtomicU64 = AtomicU64::new(0);

// Only prewarm high-frequency taskbar popups whose hover/overflow interaction
// depends on an already-warm webview; lower-frequency toolbar popups stay lazy
// and spawn on first click to avoid keeping 6 idle WebView2 renderers resident.
const BUILT_IN_TASKBAR_POPUPS: &[(&str, &str)] = &[
    ("@seelen/weg", "@seelen/weg-preview"),
    ("@seelen/fancy-toolbar", "@seelen/system-tray"),
];
const PREWARM_STAGGER: Duration = Duration::from_millis(500);
const ENV_RECOVERY_STAGGER: Duration = Duration::from_millis(200);

pub struct WidgetManager {
    /// group of widgets instances by widget resource id
    pub deployments: SyncHashMap<WidgetId, WidgetDeployment>,
}

impl WidgetManager {
    fn create() -> Self {
        let sub_id = MonitorManager::subscribe(|_event| {
            WIDGET_MANAGER.reconcile().log_error();
        });
        MonitorManager::set_event_handler_priority(&sub_id, 1);

        PowerManager::subscribe(|event| {
            if let PowerEvent::ModeChanged { mode } = event
                && FULL_STATE.load().settings.suspend_on_game_mode
            {
                match mode {
                    PowerMode::GameMode => WIDGET_MANAGER.suspend_all(),
                    _ => WIDGET_MANAGER.resume_all().log_error(),
                }
            }
        });
        // events are only emitted once the manager exists
        PowerManager::instance();
        let suspend_on_game_mode = FULL_STATE.load().settings.suspend_on_game_mode;
        GAME_MODE_ACTIVE.store(
            suspend_on_game_mode && PowerManager::instance().mode() == PowerMode::GameMode,
            Ordering::Release,
        );

        Self {
            deployments: SyncHashMap::new(),
        }
    }

    pub fn current_suspend_epoch(&self) -> u64 {
        SUSPEND_EPOCH.load(Ordering::Acquire)
    }

    pub fn has_deployment(&self, widget_id: &WidgetId) -> bool {
        self.deployments.contains_key(widget_id)
    }

    pub fn has_pod(&self, label: &WidgetWebviewLabel) -> bool {
        self.deployments
            .get(&label.widget_id, |deploy| deploy.pods.contains_key(label))
            .unwrap_or(false)
    }

    /// Returns a cloned immutable handle to the exact `tauri::WebviewWindow` bound to `generation`.
    pub fn pod_webview_for_generation(
        &self,
        label: &WidgetWebviewLabel,
        generation: u64,
    ) -> Option<tauri::WebviewWindow> {
        self.deployments
            .get(&label.widget_id, |deploy| {
                deploy.webview_handle_for_generation(label, generation)
            })
            .flatten()
    }

    pub fn pod_browser_pid_for_generation(
        &self,
        label: &WidgetWebviewLabel,
        generation: u64,
    ) -> Option<u32> {
        self.deployments
            .get(&label.widget_id, |deploy| {
                deploy
                    .pods
                    .get(label, |pod| {
                        (pod.generation == generation)
                            .then(|| pod.browser_process_id())
                            .flatten()
                    })
                    .flatten()
            })
            .flatten()
    }

    pub fn pod_data_dir_for_generation(
        &self,
        label: &WidgetWebviewLabel,
        generation: u64,
    ) -> Option<PathBuf> {
        self.deployments
            .get(&label.widget_id, |deploy| {
                deploy
                    .pods
                    .get(label, |pod| {
                        (pod.generation == generation)
                            .then(|| pod.data_dir())
                            .flatten()
                    })
                    .flatten()
            })
            .flatten()
    }

    /// Returns `true` only when every widget window sharing the same WebView2 browser pool is
    /// currently hidden so CDP `Memory.simulatePressureNotification(critical)` never impacts a
    /// visible sibling widget. Visibility checks run strictly outside map locks.
    pub fn can_simulate_memory_pressure_for_pool(
        &self,
        data_dir: &Path,
        browser_pid: Option<u32>,
    ) -> bool {
        let mut hwnds = Vec::new();
        self.deployments.for_each(|(_, deploy)| {
            hwnds.extend(deploy.collect_pool_hwnds(data_dir, browser_pid));
        });
        hwnds
            .into_iter()
            .all(|hwnd| !Window::from(hwnd).is_visible())
    }

    /// Matches a caller native HWND (resolved outside locks) against the cached HWND of the
    /// current pod for `label` to obtain its generation without Win32 calls under locks.
    pub fn pod_generation_for_hwnd(
        &self,
        label: &WidgetWebviewLabel,
        caller_hwnd: WindowHandle,
    ) -> Option<u64> {
        self.deployments
            .get(&label.widget_id, |deploy| {
                deploy
                    .pods
                    .get(label, |pod| {
                        (pod.hwnd() == Some(caller_hwnd)).then_some(pod.generation)
                    })
                    .flatten()
            })
            .flatten()
    }

    pub fn is_widget_lazy(&self, widget_id: &WidgetId) -> bool {
        self.deployments
            .get(widget_id, |deploy| deploy.definition.lazy)
            .unwrap_or(true)
    }

    pub fn set_status_if_generation(
        &self,
        label: &WidgetWebviewLabel,
        generation: u64,
        status: WidgetStatus,
    ) -> bool {
        self.deployments
            .get(&label.widget_id, |deploy| {
                deploy
                    .pods
                    .get(label, |instance| {
                        if instance.generation == generation {
                            instance.set_status(status);
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }

    /// Reconciles one deployment under a short lock, then drops removed pods, registers
    /// newly added pods into `WIDGET_LIFECYCLE`, and resumes any lazy pod that already has
    /// queued first-click triggers waiting from the initial publish gap.
    pub fn reconcile_widget(&self, widget_id: &WidgetId) {
        let delta = self
            .deployments
            .get(widget_id, |deploy| deploy.reconcile())
            .unwrap_or_default();

        let mut resume_labels = Vec::new();
        if !delta.removed.is_empty() || !delta.added.is_empty() {
            let mut arbiter = WIDGET_LIFECYCLE.lock();
            for pod in &delta.removed {
                arbiter.prune_if_generation_idle(&pod.label, pod.generation, pod.hwnd());
            }
            for added in &delta.added {
                if matches!(
                    arbiter.register_pod(&added.label, added.generation, added.owner_hwnd),
                    RegisterPodOutcome::Registered {
                        has_pending_triggers: true
                    }
                ) {
                    resume_labels.push(added.label.clone());
                }
            }
        }
        if !delta.removed.is_empty() {
            let now = Instant::now();
            let mut recovery = WIDGET_RECOVERY.lock();
            for pod in &delta.removed {
                recovery.on_pod_destroyed(
                    &pod.label,
                    pod.generation,
                    matches!(pod.source, PodSource::Runtime),
                    now,
                );
            }
        }
        drop(delta.removed);

        if !GAME_MODE_ACTIVE.load(Ordering::Acquire) {
            for label in resume_labels {
                self.start_webview_for_label(&label);
            }
        }
    }

    /// Ensures a runtime pod exists for a `Multiple` widget, registering it outside map locks.
    pub fn ensure_runtime_instance(
        &self,
        widget_id: &WidgetId,
        instance_id: &Uuid,
        owner_hwnd: Option<WindowHandle>,
    ) -> bool {
        let result = self.deployments.get(widget_id, |deploy| {
            deploy.ensure_runtime_instance(instance_id, owner_hwnd)
        });
        let Some(maybe_added) = result else {
            return false;
        };
        if let Some(added) = maybe_added {
            let resume = matches!(
                WIDGET_LIFECYCLE.lock().register_pod(
                    &added.label,
                    added.generation,
                    added.owner_hwnd
                ),
                RegisterPodOutcome::Registered {
                    has_pending_triggers: true
                }
            );
            if resume && !GAME_MODE_ACTIVE.load(Ordering::Acquire) {
                self.start_webview_for_label(&added.label);
            }
        }
        true
    }

    /// Exclusively claims a registered `Pending` generation in `WIDGET_LIFECYCLE` BEFORE
    /// transitioning `pod` to `Creating`, builds its WebView2 completely outside locks,
    /// verifies game-mode/suspend-epoch gates before committing, and immediately activates
    /// if an atomic early `Ready` (with optional `document_id`) arrived between build and commit.
    pub fn start_webview_for_label(&self, label: &WidgetWebviewLabel) {
        if GAME_MODE_ACTIVE.load(Ordering::Acquire) {
            return;
        }
        let suspend_epoch = self.current_suspend_epoch();

        // Read-only inspection: never mutate `pod._status` until `WIDGET_LIFECYCLE` grants
        // an exclusive start lease for an already-registered generation.
        let (target_valid, invalid_gen, candidate_gen) = self
            .deployments
            .get(&label.widget_id, |deploy| {
                let valid = deploy.is_target_valid(label);
                if valid {
                    (true, None, deploy.peek_startable_generation(label))
                } else {
                    let pod_gen = deploy.pods.get(label, |pod| pod.generation);
                    (false, pod_gen, None)
                }
            })
            .unwrap_or((false, None, None));

        if !target_valid {
            let mut arbiter = WIDGET_LIFECYCLE.lock();
            if let Some(gen_id) = invalid_gen {
                arbiter.cancel_generation_if_unstarted(label, gen_id);
            } else {
                arbiter.prune_if_inactive(label);
            }
            return;
        }

        let Some(candidate_gen) = candidate_gen else {
            return;
        };

        let start_claimed =
            WIDGET_LIFECYCLE
                .lock()
                .claim_start_for_generation(label, candidate_gen, suspend_epoch);
        if !start_claimed {
            return;
        }

        let claim = self
            .deployments
            .get(&label.widget_id, |deploy| {
                deploy.claim_pod_for_generation(label, candidate_gen, suspend_epoch)
            })
            .flatten();

        let Some(claim) = claim else {
            WIDGET_LIFECYCLE
                .lock()
                .mark_creation_failed(label, candidate_gen, None);
            return;
        };

        match build_webview_for_claim(&claim) {
            Ok(window) => {
                let committed_hwnd = window.cached_hwnd();
                if GAME_MODE_ACTIVE.load(Ordering::Acquire)
                    || self.current_suspend_epoch() != claim.suspend_epoch
                {
                    log::trace!(
                        "Dropping webview {} created across suspend boundary",
                        claim.label
                    );
                    WIDGET_LIFECYCLE.lock().mark_creation_failed(
                        &claim.label,
                        claim.generation,
                        Some(committed_hwnd),
                    );
                    self.deployments.get(&claim.label.widget_id, |deploy| {
                        deploy.fail_claimed_start(&claim.label, claim.generation);
                    });
                    drop(window);
                    return;
                }

                // Keep ownership of `window` outside the map lock so even if the deployment
                // disappeared concurrently (closure not invoked), the window drops strictly outside locks.
                let mut window_slot = Some(window);
                self.deployments.get(&claim.label.widget_id, |deploy| {
                    if let Some(w) = window_slot.take() {
                        window_slot = deploy.commit_created_webview(&claim, w);
                    }
                });

                if let Some(orphan) = window_slot {
                    WIDGET_LIFECYCLE
                        .lock()
                        .clear_early_ready_for_hwnd(&claim.label, committed_hwnd);
                    drop(orphan);
                    return;
                }

                crate::widgets::activate_early_ready_if_buffered(
                    &claim.label,
                    claim.generation,
                    committed_hwnd,
                )
                .log_error();
            }
            Err(err) => {
                log::error!("Failed to create webview {}: {}", claim.label, err);
                self.deployments.get(&claim.label.widget_id, |deploy| {
                    deploy.fail_claimed_start(&claim.label, claim.generation);
                });
                WIDGET_LIFECYCLE
                    .lock()
                    .mark_creation_failed(&claim.label, claim.generation, None);
            }
        }
    }

    /// Starts all startable pods of a widget, performing every webview build outside locks.
    pub fn start_all_webviews_for_widget(&self, widget_id: &WidgetId) {
        if GAME_MODE_ACTIVE.load(Ordering::Acquire) {
            return;
        }
        let labels = self
            .deployments
            .get(widget_id, |deploy| deploy.collect_startable_labels())
            .unwrap_or_default();
        for label in labels {
            if GAME_MODE_ACTIVE.load(Ordering::Acquire) {
                return;
            }
            self.start_webview_for_label(&label);
        }
    }

    /// Reports a liveness ping timeout into the unified recovery arbiter.
    pub fn report_liveness_timeout(
        &self,
        label: &WidgetWebviewLabel,
        generation: u64,
        data_dir: &Path,
    ) {
        let browser_pid = self.pod_browser_pid_for_generation(label, generation);
        self.handle_fault_recovery(
            label,
            generation,
            data_dir.to_path_buf(),
            FaultSource::LivenessTimeout,
            browser_pid,
        );
    }

    /// Reports a native WebView2 `ProcessFailed` event into the unified recovery arbiter.
    pub fn report_process_failed(
        &self,
        label: &WidgetWebviewLabel,
        generation: u64,
        data_dir: &Path,
        info: ProcessFailedInfo,
    ) {
        log::warn!(
            "WebView2 ProcessFailed for {label} (gen={generation}, kind={:?}, reason={:?}, exit_code={:?}, pid={:?})",
            info.kind,
            info.reason,
            info.exit_code,
            info.browser_process_id
        );
        self.handle_fault_recovery(
            label,
            generation,
            data_dir.to_path_buf(),
            FaultSource::ProcessFailed(info.kind),
            info.browser_process_id,
        );
    }

    fn handle_fault_recovery(
        &self,
        label: &WidgetWebviewLabel,
        generation: u64,
        data_dir: PathBuf,
        source: FaultSource,
        browser_pid: Option<u32>,
    ) {
        let suspend_epoch = self.current_suspend_epoch();
        let game_mode = GAME_MODE_ACTIVE.load(Ordering::Acquire);
        // shortcut: a pod still in `build_webview_for_claim` before `commit_created_webview` may
        // miss this initial environment snapshot and fall back to its own liveness probe (5-30s);
        // upgrade to pre-commit early-fault queuing only if real-world crashes hit that window.
        let affected_pods = if matches!(
            source,
            FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited)
        ) {
            let mut pods = Vec::new();
            self.deployments.for_each(|(_, deploy)| {
                pods.extend(deploy.collect_pods_in_environment(&data_dir, browser_pid));
            });
            pods
        } else {
            Vec::new()
        };

        let decision = WIDGET_RECOVERY.lock().evaluate_fault(
            label,
            generation,
            data_dir.clone(),
            source,
            browser_pid,
            &affected_pods,
            suspend_epoch,
            game_mode,
            Instant::now(),
        );

        match decision {
            RecoveryDecision::ReloadPod {
                attempt_id,
                attempt,
                delay,
            } => {
                log::warn!(
                    "Scheduling pod reload for {label} (gen={generation}, source={source:?}, attempt={attempt}/{RECOVERY_MAX_FAULTS_IN_WINDOW}, delay={}s)",
                    delay.as_secs()
                );
                let lbl = label.clone();
                std::thread::spawn(move || {
                    if !delay.is_zero() {
                        sleep(delay);
                    }
                    let can_run = WIDGET_RECOVERY.lock().can_execute_pod_attempt(
                        &lbl,
                        generation,
                        attempt_id,
                        suspend_epoch,
                        GAME_MODE_ACTIVE.load(Ordering::Acquire),
                    );
                    if !can_run {
                        return;
                    }
                    let target = WIDGET_MANAGER
                        .deployments
                        .get(&lbl.widget_id, |deploy| {
                            deploy.reload_target_for_label(&lbl, Some(generation))
                        })
                        .flatten();
                    let reloaded = target.is_some_and(execute_reload_target);
                    let pending_native = WIDGET_RECOVERY.lock().finish_pod_attempt(
                        &lbl,
                        generation,
                        attempt_id,
                        reloaded,
                        Instant::now(),
                    );
                    if let Some(kind) = pending_native {
                        WIDGET_MANAGER.handle_fault_recovery(
                            &lbl,
                            generation,
                            data_dir,
                            FaultSource::ProcessFailed(kind),
                            None,
                        );
                    }
                });
            }
            RecoveryDecision::RecreatePod {
                attempt_id,
                attempt,
                delay,
            } => {
                log::warn!(
                    "Escalating pod recovery to recreate for {label} (gen={generation}, source={source:?}, attempt={attempt}/{RECOVERY_MAX_FAULTS_IN_WINDOW}, delay={}s)",
                    delay.as_secs()
                );
                let lbl = label.clone();
                std::thread::spawn(move || {
                    if !delay.is_zero() {
                        sleep(delay);
                    }
                    let can_run = WIDGET_RECOVERY.lock().can_execute_pod_attempt(
                        &lbl,
                        generation,
                        attempt_id,
                        suspend_epoch,
                        GAME_MODE_ACTIVE.load(Ordering::Acquire),
                    );
                    if !can_run {
                        return;
                    }
                    let destroyed = destroy_pod_webview_for_generation(&lbl, generation);
                    if !destroyed {
                        let _ = WIDGET_RECOVERY.lock().finish_pod_attempt(
                            &lbl,
                            generation,
                            attempt_id,
                            false,
                            Instant::now(),
                        );
                    }
                });
            }
            RecoveryDecision::RecreateEnvironment {
                attempt_id,
                data_dir,
                targets,
                attempt,
                delay,
            } => {
                log::error!(
                    "Scheduling environment recovery for {} ({} pods, attempt={attempt}/{RECOVERY_MAX_FAULTS_IN_WINDOW}, delay={}s)",
                    data_dir.display(),
                    targets.len(),
                    delay.as_secs()
                );
                std::thread::spawn(move || {
                    if !delay.is_zero() {
                        sleep(delay);
                    }
                    let can_run = WIDGET_RECOVERY.lock().can_execute_environment_attempt(
                        &data_dir,
                        attempt_id,
                        suspend_epoch,
                        GAME_MODE_ACTIVE.load(Ordering::Acquire),
                    );
                    if !can_run {
                        return;
                    }
                    for (idx, (lbl, gen_id)) in targets.into_iter().enumerate() {
                        if idx > 0 {
                            sleep(ENV_RECOVERY_STAGGER);
                        }
                        if GAME_MODE_ACTIVE.load(Ordering::Acquire)
                            || WIDGET_MANAGER.current_suspend_epoch() != suspend_epoch
                        {
                            break;
                        }
                        let _ = destroy_pod_webview_for_generation(&lbl, gen_id);
                    }
                    WIDGET_RECOVERY.lock().finish_environment_attempt(
                        &data_dir,
                        attempt_id,
                        Instant::now(),
                    );
                });
            }
            RecoveryDecision::Exhausted {
                attempts,
                show_dialog,
            } => {
                log::error!(
                    "Recovery budget exhausted for {label} (gen={generation}, source={source:?}, attempts={attempts}); entering cooldown"
                );
                if show_dialog {
                    show_recovery_exhausted_dialog(label);
                }
            }
            RecoveryDecision::Suppressed(reason) => {
                log::trace!(
                    "Suppressed recovery for {label} (gen={generation}, source={source:?}, reason={reason:?})"
                );
            }
        }
    }

    /// Reloads all active pods on Windows session resume in Shell-first order through the unified
    /// recovery arbiter (does not consume fault budget; skips in-flight/cooldown pods).
    pub fn recover_all_on_session_resume(&self) {
        if GAME_MODE_ACTIVE.load(Ordering::Acquire) {
            return;
        }
        let suspend_epoch = self.current_suspend_epoch();
        let mut targets: Vec<ReloadTarget> = Vec::new();
        self.deployments.for_each(|(_, deploy)| {
            targets.extend(deploy.collect_reload_targets());
        });
        targets.sort_by_key(|target| widget_recovery_priority(&target.label.widget_id));

        for target in targets {
            let game_mode = GAME_MODE_ACTIVE.load(Ordering::Acquire);
            let decision = WIDGET_RECOVERY.lock().request_session_resume_reload(
                &target.label,
                target.generation,
                &target.data_dir,
                suspend_epoch,
                game_mode,
                Instant::now(),
            );
            if let SessionResumeDecision::Reload { attempt_id } = decision {
                let lbl = target.label.clone();
                let gen_id = target.generation;
                let data_dir = target.data_dir.clone();
                let reloaded = execute_reload_target(target);
                let pending_native = WIDGET_RECOVERY.lock().finish_pod_attempt(
                    &lbl,
                    gen_id,
                    attempt_id,
                    reloaded,
                    Instant::now(),
                );
                if let Some(kind) = pending_native {
                    self.handle_fault_recovery(
                        &lbl,
                        gen_id,
                        data_dir,
                        FaultSource::ProcessFailed(kind),
                        None,
                    );
                }
            }
        }
    }

    /// Snapshots pure debug metadata + cached HWNDs under short locks so `Window::id()`
    /// (which queries process PID / creation time) runs outside locks.
    pub fn snapshot_debug_pods(&self) -> Vec<PodDebugSnapshot> {
        let mut snapshots = Vec::new();
        self.deployments.for_each(|(_, deploy)| {
            snapshots.extend(deploy.snapshot_debug_pods());
        });
        snapshots
    }

    /// Single ordered handoff for a destroyed webview generation:
    /// 1. Confirm native destruction to settle any pending close waiters (even if suspended/removed).
    /// 2. Acquire unique retirement lease in `WIDGET_LIFECYCLE`.
    /// 3. Atomically swap out old pod and install unregistered replacement in `pods`, drop old outside lock.
    /// 4. Atomically bind next generation and read the final queue to decide respawn.
    pub fn handle_pod_destroyed(
        &self,
        label: &WidgetWebviewLabel,
        destroyed_generation: u64,
        is_lazy: bool,
    ) {
        let claimed = {
            let mut arbiter = WIDGET_LIFECYCLE.lock();
            arbiter.confirm_native_destroyed(label, destroyed_generation);
            arbiter.begin_destroyed_handoff(label, destroyed_generation)
        };
        if !claimed {
            log::trace!(
                target: &label.decoded,
                "ignoring duplicate/stale Destroyed callback for generation {destroyed_generation}"
            );
            return;
        }

        let game_mode = GAME_MODE_ACTIVE.load(Ordering::Acquire);
        let candidate_gen = (!game_mode).then(allocate_pod_generation);

        let (retired, replaced) = self
            .deployments
            .get(&label.widget_id, |deploy| {
                deploy.swap_destroyed_pod_for_handoff(label, destroyed_generation, candidate_gen)
            })
            .unwrap_or((None, false));
        let destroyed_hwnd = retired.as_ref().and_then(WidgetPod::hwnd);
        let is_runtime_ephemeral = retired
            .as_ref()
            .is_some_and(|pod| matches!(pod.source, PodSource::Runtime));
        drop(retired);

        if is_runtime_ephemeral {
            crate::server::events::remove_token(&label.raw);
        }

        WIDGET_RECOVERY.lock().on_pod_destroyed(
            label,
            destroyed_generation,
            is_runtime_ephemeral,
            Instant::now(),
        );

        let next_generation = replaced.then_some(candidate_gen).flatten();

        let outcome = WIDGET_LIFECYCLE.lock().finalize_destroyed_handoff(
            label,
            destroyed_generation,
            destroyed_hwnd,
            next_generation,
            is_lazy,
            game_mode,
        );

        let should_respawn_visible = WIDGET_RECOVERY
            .lock()
            .take_respawn_after_destroy(label, destroyed_generation);

        match outcome {
            DestroyHandoffOutcome::HandedOff {
                should_start: true, ..
            } => {
                if !GAME_MODE_ACTIVE.load(Ordering::Acquire) {
                    self.start_webview_for_label(label);
                }
            }
            DestroyHandoffOutcome::HandedOff {
                should_start: false,
                ..
            } if should_respawn_visible => {
                if !GAME_MODE_ACTIVE.load(Ordering::Acquire) {
                    self.start_webview_for_label(label);
                }
            }
            DestroyHandoffOutcome::NeedsRuntimeInstance { owner_hwnd } => {
                if !GAME_MODE_ACTIVE.load(Ordering::Acquire)
                    && let Some(instance_id) = label.instance_id.as_ref()
                    && self.ensure_runtime_instance(&label.widget_id, instance_id, owner_hwnd)
                {
                    self.start_webview_for_label(label);
                }
            }
            DestroyHandoffOutcome::HandedOff {
                should_start: false,
                ..
            }
            | DestroyHandoffOutcome::Retired
            | DestroyHandoffOutcome::Stale => {}
        }
    }

    pub fn suspend_all(&self) {
        PREWARM_GENERATION.fetch_add(1, Ordering::AcqRel);
        let new_epoch = SUSPEND_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
        GAME_MODE_ACTIVE.store(true, Ordering::Release);
        WIDGET_LIFECYCLE.lock().clear_all_for_suspend(new_epoch);
        WIDGET_RECOVERY.lock().on_suspend(new_epoch);

        let mut removed_pods: Vec<WidgetPod> = Vec::new();
        self.deployments.for_each(|(_, deploy)| {
            removed_pods.extend(deploy.take_all_pods());
        });
        if !removed_pods.is_empty() {
            let now = Instant::now();
            {
                let mut recovery = WIDGET_RECOVERY.lock();
                for pod in &removed_pods {
                    recovery.on_pod_destroyed(
                        &pod.label,
                        pod.generation,
                        matches!(pod.source, PodSource::Runtime),
                        now,
                    );
                }
            }
            for pod in &removed_pods {
                if matches!(pod.source, PodSource::Runtime) {
                    crate::server::events::remove_token(&pod.label.raw);
                }
            }
        }
        // Drop pods outside locks; any pending idle-close waiters will ONLY settle `true`
        // when native `WindowEvent::Destroyed` confirms actual OS destruction.
        drop(removed_pods);
    }

    pub fn resume_all(&self) -> Result<()> {
        GAME_MODE_ACTIVE.store(false, Ordering::Release);
        self.reconcile()
    }

    pub fn reconcile(&self) -> Result<()> {
        PREWARM_GENERATION.fetch_add(1, Ordering::AcqRel);
        let ready_host = [WidgetId::known_toolbar(), WidgetId::known_weg()]
            .into_iter()
            .find(|host| {
                self.deployments
                    .get(host, |deployment| {
                        deployment.pods.any(|(_, pod)| pod.is_ready())
                    })
                    .unwrap_or(false)
            });

        let deleted_keys: Vec<WidgetId> = self
            .deployments
            .map(|(key, _)| (!RESOURCES.widgets.contains_sync(key)).then(|| key.clone()))
            .into_iter()
            .flatten()
            .collect();
        let mut removed_deployments = Vec::new();
        for key in deleted_keys {
            if let Some(dep) = self.deployments.remove(&key) {
                removed_deployments.push(dep);
            }
        }

        let mut filtered = Vec::new();
        RESOURCES.widgets.iter_sync(|k, w| {
            if w.loader != WidgetLoader::Legacy {
                filtered.push((k.clone(), w.clone()));
            }
            true
        });

        let state = FULL_STATE.load();
        for (id, widget) in filtered {
            if !state.is_widget_enabled(&id) {
                if let Some(dep) = self.deployments.remove(&id) {
                    removed_deployments.push(dep);
                }
                continue;
            }

            if !self.deployments.contains_key(&id) {
                self.deployments
                    .upsert(id.clone(), WidgetDeployment::new(widget));
            }
        }

        // Prune arbiter entries for removed deployments outside map locks before dropping pods.
        // Pending idle-close waiters remain unsettled until native `WindowEvent::Destroyed` fires.
        if !removed_deployments.is_empty() {
            let mut removed_pods = Vec::new();
            for dep in &removed_deployments {
                removed_pods.extend(dep.take_all_pods());
            }
            {
                let mut arbiter = WIDGET_LIFECYCLE.lock();
                for pod in &removed_pods {
                    arbiter.cancel_generation(&pod.label, pod.generation, pod.hwnd());
                }
            }
            {
                let now = Instant::now();
                let mut recovery = WIDGET_RECOVERY.lock();
                for pod in &removed_pods {
                    recovery.on_pod_destroyed(
                        &pod.label,
                        pod.generation,
                        matches!(pod.source, PodSource::Runtime),
                        now,
                    );
                }
            }
            drop(removed_pods);
            drop(removed_deployments);
        }

        // lazy creation of webviews to reduce startup time
        std::thread::spawn(move || {
            fn reconcile_and_maybe_start(widget_id: &WidgetId) {
                WIDGET_MANAGER.reconcile_widget(widget_id);
                let should_start = !WIDGET_MANAGER.is_widget_lazy(widget_id)
                    && !GAME_MODE_ACTIVE.load(Ordering::Acquire);
                if should_start {
                    WIDGET_MANAGER.start_all_webviews_for_widget(widget_id);
                }
            }

            let priority_ids = [
                WidgetId::known_wall(),
                WidgetId::known_toolbar(),
                WidgetId::known_weg(),
            ];
            for priority in &priority_ids {
                if WIDGET_MANAGER.has_deployment(priority) {
                    reconcile_and_maybe_start(priority);
                }
            }

            let all_ids: Vec<WidgetId> = WIDGET_MANAGER
                .deployments
                .map(|(id, _)| id.clone())
                .into_iter()
                .filter(|id| !priority_ids.contains(id))
                .collect();
            for id in all_ids {
                reconcile_and_maybe_start(&id);
            }

            if let Some(host) = ready_host {
                schedule_taskbar_popup_prewarm(&host);
            }
        });

        Ok(())
    }
}

fn execute_reload_target(target: ReloadTarget) -> bool {
    let accepted = WIDGET_LIFECYCLE
        .lock()
        .mark_restarting(&target.label, target.generation);
    if !accepted {
        return false;
    }
    WIDGET_MANAGER.set_status_if_generation(
        &target.label,
        target.generation,
        WidgetStatus::Restarting,
    );
    target.webview.reload().log_error();
    true
}

/// Destroys the exact native webview owned by `(label, generation)`, letting the standard
/// `WindowEvent::Destroyed -> handle_pod_destroyed` handoff replace and respawn it safely.
/// Detaches and drops `ProcessFailedGuard` BEFORE `destroy()` so COM token unregistration runs
/// while the WebView2 controller is still live. For visible static non-Popup windows (e.g. an open
/// `@seelen/settings`), marks auto-respawn; transient `Popup` / `Runtime` widgets stay `Pending` /
/// `Retired` until re-triggered with fresh anchor context.
fn destroy_pod_webview_for_generation(label: &WidgetWebviewLabel, generation: u64) -> bool {
    let Some(target) = WIDGET_MANAGER
        .deployments
        .get(&label.widget_id, |deploy| {
            deploy.take_destroy_target_for_generation(label, generation)
        })
        .flatten()
    else {
        return false;
    };
    // Unregister COM ProcessFailed token strictly outside map locks and BEFORE `destroy()`.
    drop(target.process_failed_guard);

    let Some(current) = get_app_handle().get_webview_window(&label.raw) else {
        return false;
    };
    if !webview::same_native_window(&target.webview, &current) {
        return false;
    }
    let mark_respawn = target.respawn_if_visible && Window::from(target.cached_hwnd).is_visible();
    if mark_respawn {
        WIDGET_RECOVERY
            .lock()
            .mark_respawn_after_destroy(label, generation);
    }
    if let Err(err) = target.webview.destroy() {
        log::warn!("Failed to destroy pod {label} (gen={generation}) during recovery: {err}");
        if mark_respawn {
            let _ = WIDGET_RECOVERY
                .lock()
                .take_respawn_after_destroy(label, generation);
        }
        return false;
    }
    true
}

fn show_recovery_exhausted_dialog(label: &WidgetWebviewLabel) {
    let lang = rust_i18n::locale();
    let widget_name = RESOURCES
        .widgets
        .read_sync(&label.widget_id, |_, w| {
            w.metadata.display_name.get(&lang).to_string()
        })
        .unwrap_or_else(|| label.widget_id.to_string());
    get_app_handle()
        .dialog()
        .message(t!(
            "widget_liveness.failed_description",
            widget_name = widget_name
        ))
        .title(t!("widget_liveness.failed_title"))
        .kind(MessageDialogKind::Error)
        .buttons(MessageDialogButtons::Ok)
        .show(|_| {});
}

pub fn schedule_taskbar_popup_prewarm(host: &WidgetId) {
    if *host != WidgetId::known_toolbar() && *host != WidgetId::known_weg() {
        return;
    }

    let generation = PREWARM_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    std::thread::spawn(move || {
        for (position, (popup_host, popup)) in BUILT_IN_TASKBAR_POPUPS.iter().enumerate() {
            if position > 0 {
                sleep(PREWARM_STAGGER);
            }
            if generation != PREWARM_GENERATION.load(Ordering::Acquire)
                || GAME_MODE_ACTIVE.load(Ordering::Acquire)
                || !crate::platform::session::is_interactive()
            {
                return;
            }

            let host_id = WidgetId::from(*popup_host);
            if !WIDGET_MANAGER
                .deployments
                .get(&host_id, |deployment| {
                    deployment.pods.any(|(_, pod)| pod.is_ready())
                })
                .unwrap_or(false)
            {
                continue;
            }

            WIDGET_MANAGER.start_all_webviews_for_widget(&WidgetId::from(*popup));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prewarm_only_targets_high_frequency_builtin_taskbar_popups() {
        assert_eq!(
            BUILT_IN_TASKBAR_POPUPS,
            &[
                ("@seelen/weg", "@seelen/weg-preview"),
                ("@seelen/fancy-toolbar", "@seelen/system-tray"),
            ]
        );
    }

    #[test]
    fn prewarm_excludes_lower_frequency_toolbar_popups() {
        for deferred in [
            "@seelen/calendar-popup",
            "@seelen/bluetooth-popup",
            "@seelen/network-popup",
            "@seelen/media-popup",
            "@seelen/notifications",
            "@seelen/quick-settings",
        ] {
            assert!(
                !BUILT_IN_TASKBAR_POPUPS
                    .iter()
                    .any(|(_, popup)| *popup == deferred),
                "lower-frequency popup {deferred} should load on demand instead of startup prewarm"
            );
        }
    }

    #[test]
    fn suspend_epoch_advances_monotonically_for_cross_suspend_gating() {
        let before = SUSPEND_EPOCH.load(Ordering::Acquire);
        let after = SUSPEND_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
        assert!(after > before);
    }
}
