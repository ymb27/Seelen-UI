use std::{
    sync::{
        LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::sleep,
    time::Duration,
};

use seelen_core::{
    resource::WidgetId,
    state::{WidgetLoader, WidgetStatus},
    system_state::{PowerMode, WindowHandle},
};
use uuid::Uuid;

use crate::{
    error::{Result, ResultLogExt},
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
            PodDebugSnapshot, ReloadTarget, WidgetDeployment, WidgetPod, build_webview_for_claim,
        },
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

    /// Reloads a single pod strictly outside deployment/pod/arbiter locks.
    pub fn soft_restart_pod(&self, label: &WidgetWebviewLabel, expected_generation: Option<u64>) {
        let target = self
            .deployments
            .get(&label.widget_id, |deploy| {
                deploy.reload_target_for_label(label, expected_generation)
            })
            .flatten();
        if let Some(target) = target {
            execute_reload_target(target);
        }
    }

    /// Reloads all running pods (e.g. on Windows session unlock) strictly outside locks.
    pub fn soft_restart_all_pods(&self) {
        let mut targets: Vec<ReloadTarget> = Vec::new();
        self.deployments.for_each(|(_, deploy)| {
            targets.extend(deploy.collect_reload_targets());
        });
        for target in targets {
            execute_reload_target(target);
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
        drop(retired);

        let next_generation = replaced.then_some(candidate_gen).flatten();

        let outcome = WIDGET_LIFECYCLE.lock().finalize_destroyed_handoff(
            label,
            destroyed_generation,
            destroyed_hwnd,
            next_generation,
            is_lazy,
            game_mode,
        );

        match outcome {
            DestroyHandoffOutcome::HandedOff {
                should_start: true, ..
            } => {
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

        let mut removed_pods: Vec<WidgetPod> = Vec::new();
        self.deployments.for_each(|(_, deploy)| {
            removed_pods.extend(deploy.take_all_pods());
        });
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

fn execute_reload_target(target: ReloadTarget) {
    let accepted = WIDGET_LIFECYCLE
        .lock()
        .mark_restarting(&target.label, target.generation);
    if !accepted {
        return;
    }
    WIDGET_MANAGER.set_status_if_generation(
        &target.label,
        target.generation,
        WidgetStatus::Restarting,
    );
    target.webview.reload().log_error();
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
