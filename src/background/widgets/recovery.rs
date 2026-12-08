use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use seelen_core::resource::WidgetId;
use tokio::sync::oneshot;

use crate::{utils::lock_free::TracedMutex, widgets::WidgetWebviewLabel};

/// Sliding fault window for both per-pod and per-environment recovery budgets.
pub const RECOVERY_FAULT_WINDOW: Duration = Duration::from_secs(120);
/// Maximum faults allowed within `RECOVERY_FAULT_WINDOW` before entering cooldown.
pub const RECOVERY_MAX_FAULTS_IN_WINDOW: usize = 5;
/// Attempt threshold at which per-pod recovery escalates from `ReloadPod` to `RecreatePod`.
pub const RECOVERY_RECREATE_ESCALATION_ATTEMPT: usize = 3;
/// Cooldown duration after exhausting `RECOVERY_MAX_FAULTS_IN_WINDOW`.
pub const RECOVERY_COOLDOWN_DURATION: Duration = Duration::from_secs(180);
/// Grace period after a reload completes so liveness probes do not flag a reloading page.
pub const RECOVERY_RELOAD_GRACE_PERIOD: Duration = Duration::from_secs(10);
/// Backoff delays per attempt (1-indexed: 1..=5).
const RECOVERY_BACKOFF_SECS: [u64; 5] = [0, 2, 5, 15, 30];

pub static WIDGET_RECOVERY: LazyLock<TracedMutex<RecoveryArbiter>> =
    LazyLock::new(|| TracedMutex::new(RecoveryArbiter::new()));

static NEXT_PING_ID: AtomicU64 = AtomicU64::new(1);

/// Allocates a strictly monotonic liveness ping correlation ID.
pub fn allocate_liveness_ping_id() -> u64 {
    NEXT_PING_ID.fetch_add(1, Ordering::Relaxed)
}

/// Maximum number of recently handled dead browser PIDs retained per `data_dir` so late sibling
/// `BrowserProcessExited` callbacks from the same crash never double-charge the environment budget.
const MAX_RETIRED_BROWSER_PIDS: usize = 8;
/// Short TTL for retired dead browser PIDs so late sibling callbacks from the same crash do not
/// double-charge the environment budget.
/// shortcut: Windows PID reuse within this 5s window falls back to per-pod zero-delay recreate
/// (no recovery is lost, only environment staggering); upgrade to `(pid, creation_time)` if needed.
const RETIRED_BROWSER_PID_TTL: Duration = Duration::from_secs(5);

/// Centralized, lock-free-outside-arbiter recovery coordinator unifying WebView2 `ProcessFailed`,
/// liveness timeouts, and session-resume reloads with explicit 3-state per-pod lifecycle
/// (`Idle` / `InFlight` / `Cooldown`), per-environment (`data_dir`) deduplication, Shell-first
/// priority, bounded backoff, and single-dialog cooldown protection.
pub struct RecoveryArbiter {
    suspend_epoch: u64,
    next_attempt_id: u64,
    pods: HashMap<WidgetWebviewLabel, PodRecoveryState>,
    environments: HashMap<PathBuf, EnvironmentRecoveryState>,
}

impl RecoveryArbiter {
    pub fn new() -> Self {
        Self {
            suspend_epoch: 0,
            next_attempt_id: 0,
            pods: HashMap::new(),
            environments: HashMap::new(),
        }
    }

    fn allocate_attempt_id(&mut self) -> u64 {
        self.next_attempt_id = self.next_attempt_id.saturating_add(1);
        self.next_attempt_id
    }

    /// Evaluates a pod or environment fault under `expected_suspend_epoch` and `game_mode`.
    /// Pure state transition: never performs I/O, sleeps, or Win32 calls.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_fault(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        data_dir: PathBuf,
        source: FaultSource,
        failed_browser_pid: Option<u32>,
        affected_pods_in_env: &[(WidgetWebviewLabel, u64)],
        expected_suspend_epoch: u64,
        game_mode: bool,
        now: Instant,
    ) -> RecoveryDecision {
        self.prune_stale_ephemeral_pods(now);

        if game_mode || expected_suspend_epoch != self.suspend_epoch {
            return RecoveryDecision::Suppressed(SuppressReason::Suspended);
        }

        if let FaultSource::ProcessFailed(kind) = source
            && kind.is_auto_recovered_by_runtime()
        {
            return RecoveryDecision::Suppressed(SuppressReason::AutoRecoveredByRuntime);
        }

        if let Some(pod) = self.pods.get(label)
            && (generation < pod.latest_seen_generation
                || generation <= pod.highest_destroyed_generation)
        {
            return RecoveryDecision::Suppressed(SuppressReason::StaleGeneration);
        }

        if matches!(
            source,
            FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited)
        ) {
            return self.evaluate_environment_fault(
                label,
                generation,
                data_dir,
                failed_browser_pid,
                affected_pods_in_env,
                now,
            );
        }

        if let Some(reason) =
            self.environment_suppression_reason(&data_dir, failed_browser_pid, now)
        {
            return RecoveryDecision::Suppressed(reason);
        }

        let pod = self.pods.entry(label.clone()).or_default();
        pod.latest_seen_generation = pod.latest_seen_generation.max(generation);

        match &mut pod.phase {
            PodRecoveryPhase::Cooldown { until } => {
                if now < *until {
                    return RecoveryDecision::Suppressed(SuppressReason::Cooldown);
                }
                pod.phase = PodRecoveryPhase::Idle;
                pod.recent_faults.clear();
            }
            PodRecoveryPhase::InFlight {
                generation: active_gen,
                pending_native_fault,
                ..
            } => {
                if *active_gen == generation
                    && let FaultSource::ProcessFailed(kind) = source
                {
                    *pending_native_fault = Some(kind);
                }
                return RecoveryDecision::Suppressed(SuppressReason::InFlight);
            }
            PodRecoveryPhase::Idle => {}
        }

        if matches!(source, FaultSource::LivenessTimeout)
            && pod
                .grace_until
                .is_some_and(|until| now < until && pod.grace_generation == Some(generation))
        {
            return RecoveryDecision::Suppressed(SuppressReason::GracePeriod);
        }

        prune_fault_window(&mut pod.recent_faults, now);
        if pod.recent_faults.is_empty() {
            pod.notified_exhausted = false;
        }
        pod.recent_faults.push_back(now);
        let faults_in_window = pod.recent_faults.len();

        if faults_in_window > RECOVERY_MAX_FAULTS_IN_WINDOW {
            pod.phase = PodRecoveryPhase::Cooldown {
                until: now + RECOVERY_COOLDOWN_DURATION,
            };
            let show_dialog = !pod.notified_exhausted;
            pod.notified_exhausted = true;
            return RecoveryDecision::Exhausted {
                attempts: faults_in_window,
                show_dialog,
            };
        }

        let attempt_id = self.allocate_attempt_id();
        let delay = backoff_for_attempt(faults_in_window);
        let pod = self.pods.entry(label.clone()).or_default();
        pod.phase = PodRecoveryPhase::InFlight {
            attempt_id,
            generation,
            pending_native_fault: None,
        };

        if faults_in_window >= RECOVERY_RECREATE_ESCALATION_ATTEMPT {
            RecoveryDecision::RecreatePod {
                attempt_id,
                attempt: faults_in_window,
                delay,
            }
        } else {
            RecoveryDecision::ReloadPod {
                attempt_id,
                attempt: faults_in_window,
                delay,
            }
        }
    }

    fn evaluate_environment_fault(
        &mut self,
        trigger_label: &WidgetWebviewLabel,
        trigger_generation: u64,
        data_dir: PathBuf,
        failed_browser_pid: Option<u32>,
        affected_pods_in_env: &[(WidgetWebviewLabel, u64)],
        now: Instant,
    ) -> RecoveryDecision {
        // 1. Prune expired retired PIDs first so Windows PID reuse never collides, then handle
        //    a late sibling callback for an ALREADY-RETIRED dead browser PID without charging
        //    the environment fault budget twice.
        if let Some(env) = self.environments.get_mut(&data_dir) {
            prune_retired_browser_pids(&mut env.retired_browser_pids, now);
            if let Some(pid) = failed_browser_pid
                && env.retired_browser_pids.iter().any(|(p, _)| *p == pid)
            {
                let attempt_id = self.allocate_attempt_id();
                let pod = self.pods.entry(trigger_label.clone()).or_default();
                pod.latest_seen_generation = pod.latest_seen_generation.max(trigger_generation);
                pod.phase = PodRecoveryPhase::InFlight {
                    attempt_id,
                    generation: trigger_generation,
                    pending_native_fault: None,
                };
                return RecoveryDecision::RecreatePod {
                    attempt_id,
                    attempt: 1,
                    delay: Duration::ZERO,
                };
            }
        }

        let env = self.environments.entry(data_dir.clone()).or_default();
        // 2. Deduplicate callbacks belonging to any currently active environment incident with
        //    the SAME dying browser PID (or unknown PID), without overwriting concurrent
        //    incidents for different replacement browser PIDs!
        let same_active_incident = env.active_incidents.values().any(|active_pid| {
            match (failed_browser_pid, *active_pid) {
                (Some(pid), Some(active)) => pid == active,
                _ => true,
            }
        });
        if same_active_incident {
            return RecoveryDecision::Suppressed(SuppressReason::EnvironmentRecoveryInFlight);
        }

        if let Some(until) = env.cooldown_until {
            if now < until {
                return RecoveryDecision::Suppressed(SuppressReason::Cooldown);
            }
            env.cooldown_until = None;
            env.recent_faults.clear();
        }

        prune_fault_window(&mut env.recent_faults, now);
        if env.recent_faults.is_empty() {
            env.notified_exhausted = false;
        }
        env.recent_faults.push_back(now);
        let faults_in_window = env.recent_faults.len();

        if faults_in_window > RECOVERY_MAX_FAULTS_IN_WINDOW {
            env.cooldown_until = Some(now + RECOVERY_COOLDOWN_DURATION);
            let show_dialog = !env.notified_exhausted;
            env.notified_exhausted = true;
            return RecoveryDecision::Exhausted {
                attempts: faults_in_window,
                show_dialog,
            };
        }

        let mut seen = HashMap::<WidgetWebviewLabel, u64>::new();
        for (lbl, gen_id) in affected_pods_in_env {
            seen.entry(lbl.clone()).or_insert(*gen_id);
        }
        seen.entry(trigger_label.clone())
            .or_insert(trigger_generation);

        let mut targets: Vec<(WidgetWebviewLabel, u64)> = seen.into_iter().collect();
        targets.sort_by_key(|(lbl, _)| widget_recovery_priority(&lbl.widget_id));

        let attempt_id = self.allocate_attempt_id();
        let delay = backoff_for_attempt(faults_in_window);

        let env = self.environments.entry(data_dir.clone()).or_default();
        env.active_incidents.insert(attempt_id, failed_browser_pid);

        for (lbl, gen_id) in &targets {
            let pod = self.pods.entry(lbl.clone()).or_default();
            if *gen_id >= pod.latest_seen_generation && *gen_id > pod.highest_destroyed_generation {
                pod.latest_seen_generation = *gen_id;
                pod.phase = PodRecoveryPhase::InFlight {
                    attempt_id,
                    generation: *gen_id,
                    pending_native_fault: None,
                };
            }
        }

        RecoveryDecision::RecreateEnvironment {
            attempt_id,
            data_dir,
            targets,
            attempt: faults_in_window,
            delay,
        }
    }

    /// Requests a session-resume reload without consuming fault budget.
    /// Deduplicates against in-flight recoveries, cooldowns, active grace periods, and suspend/game mode.
    #[allow(clippy::too_many_arguments)]
    pub fn request_session_resume_reload(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        data_dir: &Path,
        expected_suspend_epoch: u64,
        game_mode: bool,
        now: Instant,
    ) -> SessionResumeDecision {
        if game_mode || expected_suspend_epoch != self.suspend_epoch {
            return SessionResumeDecision::Suppressed(SuppressReason::Suspended);
        }

        if let Some(reason) = self.environment_suppression_reason(data_dir, None, now) {
            return SessionResumeDecision::Suppressed(reason);
        }

        let pod = self.pods.entry(label.clone()).or_default();
        if generation < pod.latest_seen_generation || generation <= pod.highest_destroyed_generation
        {
            return SessionResumeDecision::Suppressed(SuppressReason::StaleGeneration);
        }
        pod.latest_seen_generation = pod.latest_seen_generation.max(generation);

        match pod.phase {
            PodRecoveryPhase::Cooldown { until } => {
                if now < until {
                    return SessionResumeDecision::Suppressed(SuppressReason::Cooldown);
                }
                pod.phase = PodRecoveryPhase::Idle;
                pod.recent_faults.clear();
            }
            PodRecoveryPhase::InFlight { .. } => {
                return SessionResumeDecision::Suppressed(SuppressReason::InFlight);
            }
            PodRecoveryPhase::Idle => {}
        }

        if pod
            .grace_until
            .is_some_and(|until| now < until && pod.grace_generation == Some(generation))
        {
            return SessionResumeDecision::Suppressed(SuppressReason::GracePeriod);
        }

        let attempt_id = self.allocate_attempt_id();
        let pod = self.pods.entry(label.clone()).or_default();
        pod.phase = PodRecoveryPhase::InFlight {
            attempt_id,
            generation,
            pending_native_fault: None,
        };
        SessionResumeDecision::Reload { attempt_id }
    }

    /// Checks whether `attempt_id` still owns `InFlight` for `(label, generation)` after a backoff
    /// sleep and that suspend/game-mode state has not changed.
    pub fn can_execute_pod_attempt(
        &self,
        label: &WidgetWebviewLabel,
        generation: u64,
        attempt_id: u64,
        expected_suspend_epoch: u64,
        game_mode: bool,
    ) -> bool {
        if game_mode || expected_suspend_epoch != self.suspend_epoch {
            return false;
        }
        self.pods.get(label).is_some_and(|pod| {
            matches!(
                pod.phase,
                PodRecoveryPhase::InFlight {
                    attempt_id: id,
                    generation: g,
                    ..
                } if id == attempt_id && g == generation
            )
        })
    }

    /// Checks whether `attempt_id` still owns environment recovery for `data_dir`.
    pub fn can_execute_environment_attempt(
        &self,
        data_dir: &Path,
        attempt_id: u64,
        expected_suspend_epoch: u64,
        game_mode: bool,
    ) -> bool {
        if game_mode || expected_suspend_epoch != self.suspend_epoch {
            return false;
        }
        self.environments
            .get(data_dir)
            .is_some_and(|env| env.active_incidents.contains_key(&attempt_id))
    }

    /// Completes a pod recovery attempt. If `arm_grace` is true and this exact `attempt_id` still
    /// owns `InFlight`, arms `RECOVERY_RELOAD_GRACE_PERIOD`. Returns any native `ProcessFailedKind`
    /// that arrived while a softer attempt (e.g. `SessionResume`) was in flight so it can be
    /// re-evaluated without being dropped.
    pub fn finish_pod_attempt(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        attempt_id: u64,
        arm_grace: bool,
        now: Instant,
    ) -> Option<ProcessFailedKind> {
        let pod = self.pods.get_mut(label)?;
        let pending = match pod.phase {
            PodRecoveryPhase::InFlight {
                attempt_id: id,
                generation: g,
                pending_native_fault,
            } if id == attempt_id && g == generation => pending_native_fault,
            _ => return None,
        };
        pod.phase = PodRecoveryPhase::Idle;
        if arm_grace {
            pod.grace_until = Some(now + RECOVERY_RELOAD_GRACE_PERIOD);
            pod.grace_generation = Some(generation);
        }
        pending
    }

    /// Marks that `(label, generation)` was visible when recovery initiated its destruction, so
    /// even if the widget is `lazy` (e.g. an open Settings window), `handle_pod_destroyed` will
    /// immediately respawn it instead of leaving it `Pending`.
    pub fn mark_respawn_after_destroy(&mut self, label: &WidgetWebviewLabel, generation: u64) {
        let pod = self.pods.entry(label.clone()).or_default();
        pod.respawn_after_destroy_generation = Some(generation);
    }

    /// Consumes the visible-window respawn marker for `(label, generation)`.
    pub fn take_respawn_after_destroy(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
    ) -> bool {
        let Some(pod) = self.pods.get_mut(label) else {
            return false;
        };
        if pod.respawn_after_destroy_generation == Some(generation) {
            pod.respawn_after_destroy_generation = None;
            true
        } else {
            false
        }
    }

    /// Completes an environment recovery attempt, records its dead `browser_pid` in
    /// `retired_browser_pids` with a short TTL so late sibling callbacks do not double-charge
    /// the environment budget (while Windows PID reuse later is unaffected), and releases
    /// `InFlight` on any pods still owned by `attempt_id`.
    pub fn finish_environment_attempt(&mut self, data_dir: &Path, attempt_id: u64, now: Instant) {
        if let Some(env) = self.environments.get_mut(data_dir)
            && let Some(browser_pid) = env.active_incidents.remove(&attempt_id)
            && let Some(pid) = browser_pid
        {
            prune_retired_browser_pids(&mut env.retired_browser_pids, now);
            env.retired_browser_pids.retain(|(p, _)| *p != pid);
            if env.retired_browser_pids.len() >= MAX_RETIRED_BROWSER_PIDS {
                env.retired_browser_pids.pop_front();
            }
            env.retired_browser_pids.push_back((pid, now));
        }
        for pod in self.pods.values_mut() {
            if matches!(pod.phase, PodRecoveryPhase::InFlight { attempt_id: id, .. } if id == attempt_id)
            {
                pod.phase = PodRecoveryPhase::Idle;
            }
        }
    }

    /// Called when a pod generation reaches `Ready`: updates generation tracking and resets both
    /// pod and environment `notified_exhausted` flags once their fault windows are healthy again.
    /// Deliberately does NOT clear an active `InFlight` attempt so a main-frame `Ready` cannot
    /// cancel a backoff subframe recovery or drop a reload grace period before `finish_pod_attempt`.
    pub fn on_pod_ready(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        data_dir: Option<&Path>,
        now: Instant,
    ) {
        if let Some(pod) = self.pods.get_mut(label)
            && generation >= pod.latest_seen_generation
            && generation > pod.highest_destroyed_generation
        {
            pod.latest_seen_generation = generation;
            if let PodRecoveryPhase::Cooldown { until } = pod.phase
                && now >= until
            {
                pod.phase = PodRecoveryPhase::Idle;
                pod.recent_faults.clear();
            }
            prune_fault_window(&mut pod.recent_faults, now);
            if pod.recent_faults.is_empty() && matches!(pod.phase, PodRecoveryPhase::Idle) {
                pod.notified_exhausted = false;
            }
        }

        if let Some(dir) = data_dir
            && let Some(env) = self.environments.get_mut(dir)
        {
            if env.cooldown_until.is_some_and(|until| now >= until) {
                env.cooldown_until = None;
                env.recent_faults.clear();
            }
            prune_fault_window(&mut env.recent_faults, now);
            if env.recent_faults.is_empty()
                && env.active_incidents.is_empty()
                && env.cooldown_until.is_none()
            {
                env.notified_exhausted = false;
            }
        }
    }

    /// Called when a pod generation is destroyed or removed: advances `highest_destroyed_generation`
    /// and clears any `InFlight` attempt for that generation while preserving sliding fault history
    /// and cooldowns so crash loops cannot bypass throttling across generations.
    pub fn on_pod_destroyed(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        is_runtime_ephemeral: bool,
        now: Instant,
    ) {
        if let Some(pod) = self.pods.get_mut(label) {
            pod.highest_destroyed_generation = pod.highest_destroyed_generation.max(generation);
            if is_runtime_ephemeral {
                pod.is_runtime_ephemeral = true;
            }
            if matches!(
                pod.phase,
                PodRecoveryPhase::InFlight { generation: g, .. } if g <= generation
            ) {
                pod.phase = PodRecoveryPhase::Idle;
            }
            if pod.grace_generation.is_some_and(|g| g <= generation) {
                pod.grace_until = None;
                pod.grace_generation = None;
            }
            if pod
                .respawn_after_destroy_generation
                .is_some_and(|g| g < generation)
            {
                pod.respawn_after_destroy_generation = None;
            }
        }
        self.prune_stale_ephemeral_pods(now);
    }

    /// Prunes retired ephemeral runtime-UUID pod entries whose fault window and cooldown have
    /// fully expired so repeated creation/failure/close of dynamic widgets never leaks memory.
    pub fn prune_stale_ephemeral_pods(&mut self, now: Instant) {
        self.pods.retain(|_, pod| {
            if !pod.is_runtime_ephemeral {
                return true;
            }
            if let PodRecoveryPhase::Cooldown { until } = pod.phase
                && now >= until
            {
                pod.phase = PodRecoveryPhase::Idle;
                pod.recent_faults.clear();
            }
            prune_fault_window(&mut pod.recent_faults, now);
            !(matches!(pod.phase, PodRecoveryPhase::Idle)
                && pod.recent_faults.is_empty()
                && pod.respawn_after_destroy_generation.is_none())
        });
    }

    /// Synchronizes with `WIDGET_MANAGER.suspend_all`: advances `suspend_epoch` and cancels all
    /// in-flight attempts so pre-suspend backoff tasks cannot act after resume.
    pub fn on_suspend(&mut self, new_suspend_epoch: u64) {
        self.suspend_epoch = new_suspend_epoch;
        for pod in self.pods.values_mut() {
            if matches!(pod.phase, PodRecoveryPhase::InFlight { .. }) {
                pod.phase = PodRecoveryPhase::Idle;
            }
        }
        for env in self.environments.values_mut() {
            env.active_incidents.clear();
        }
    }

    /// Returns whether `label` is currently inside a reload grace period or in-flight/cooldown so
    /// the liveness loop can skip noisy pings without racing recovery.
    pub fn should_skip_liveness_probe(
        &self,
        label: &WidgetWebviewLabel,
        generation: u64,
        data_dir: &Path,
        browser_pid: Option<u32>,
        now: Instant,
    ) -> bool {
        if self
            .environment_suppression_reason(data_dir, browser_pid, now)
            .is_some()
        {
            return true;
        }
        let Some(pod) = self.pods.get(label) else {
            return false;
        };
        if generation <= pod.highest_destroyed_generation {
            return true;
        }
        match pod.phase {
            PodRecoveryPhase::InFlight { .. } => return true,
            PodRecoveryPhase::Cooldown { until } if now < until => return true,
            PodRecoveryPhase::Cooldown { .. } | PodRecoveryPhase::Idle => {}
        }
        pod.grace_until
            .is_some_and(|until| now < until && pod.grace_generation == Some(generation))
    }

    fn environment_suppression_reason(
        &self,
        data_dir: &Path,
        pod_browser_pid: Option<u32>,
        now: Instant,
    ) -> Option<SuppressReason> {
        self.environments.get(data_dir).and_then(|env| {
            let matching_active_incident = env.active_incidents.values().any(|active_pid| {
                match (pod_browser_pid, *active_pid) {
                    (Some(pid), Some(active)) => pid == active,
                    _ => true,
                }
            });
            if matching_active_incident {
                Some(SuppressReason::EnvironmentRecoveryInFlight)
            } else if env.cooldown_until.is_some_and(|until| now < until) {
                Some(SuppressReason::Cooldown)
            } else {
                None
            }
        })
    }
}

/// Per-probe oneshot correlation slot for `internal::liveness-ping` / `internal::liveness-pong`.
/// Atomically arms `(ping_id, oneshot::Sender)` strictly BEFORE emitting ping so a fast pong can
/// never be lost, while a stale delayed pong with an older `ping_id` never wakes a newer probe.
pub struct LivenessPongSlot {
    pending: TracedMutex<Option<(u64, oneshot::Sender<()>)>>,
}

impl LivenessPongSlot {
    pub fn new() -> Self {
        Self {
            pending: TracedMutex::new(None),
        }
    }

    pub fn arm(&self, ping_id: u64) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        *self.pending.lock() = Some((ping_id, tx));
        rx
    }

    /// Resolves the armed probe when `pong_id` matches (or when `pong_id` is `None` for legacy
    /// unversioned pongs). Returns `true` if a waiting probe was woken.
    pub fn resolve(&self, pong_id: Option<u64>) -> bool {
        let tx = {
            let mut guard = self.pending.lock();
            match guard.as_ref() {
                Some((armed_id, _)) if pong_id.is_none() || pong_id == Some(*armed_id) => {
                    guard.take().map(|(_, tx)| tx)
                }
                _ => None,
            }
        };
        if let Some(tx) = tx {
            let _ = tx.send(());
            true
        } else {
            false
        }
    }

    pub fn disarm(&self, ping_id: u64) {
        let mut guard = self.pending.lock();
        if guard.as_ref().is_some_and(|(id, _)| *id == ping_id) {
            *guard = None;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessFailedKind {
    BrowserProcessExited,
    RenderProcessExited,
    RenderProcessUnresponsive,
    FrameRenderProcessExited,
    UtilityProcessExited,
    SandboxHelperProcessExited,
    GpuProcessExited,
    PpapiPluginProcessExited,
    PpapiBrokerProcessExited,
    Unknown,
}

impl ProcessFailedKind {
    /// WebView2 automatically restarts GPU, utility, sandbox helper, and plugin processes.
    pub fn is_auto_recovered_by_runtime(self) -> bool {
        matches!(
            self,
            Self::GpuProcessExited
                | Self::UtilityProcessExited
                | Self::SandboxHelperProcessExited
                | Self::PpapiPluginProcessExited
                | Self::PpapiBrokerProcessExited
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessFailedInfo {
    pub kind: ProcessFailedKind,
    pub reason: Option<i32>,
    pub exit_code: Option<i32>,
    pub browser_process_id: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultSource {
    LivenessTimeout,
    ProcessFailed(ProcessFailedKind),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryDecision {
    ReloadPod {
        attempt_id: u64,
        attempt: usize,
        delay: Duration,
    },
    RecreatePod {
        attempt_id: u64,
        attempt: usize,
        delay: Duration,
    },
    RecreateEnvironment {
        attempt_id: u64,
        data_dir: PathBuf,
        targets: Vec<(WidgetWebviewLabel, u64)>,
        attempt: usize,
        delay: Duration,
    },
    Exhausted {
        attempts: usize,
        show_dialog: bool,
    },
    Suppressed(SuppressReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionResumeDecision {
    Reload { attempt_id: u64 },
    Suppressed(SuppressReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuppressReason {
    Suspended,
    StaleGeneration,
    AutoRecoveredByRuntime,
    InFlight,
    GracePeriod,
    Cooldown,
    EnvironmentRecoveryInFlight,
}

#[derive(Debug, Default)]
enum PodRecoveryPhase {
    #[default]
    Idle,
    InFlight {
        attempt_id: u64,
        generation: u64,
        pending_native_fault: Option<ProcessFailedKind>,
    },
    Cooldown {
        until: Instant,
    },
}

#[derive(Default)]
struct PodRecoveryState {
    latest_seen_generation: u64,
    highest_destroyed_generation: u64,
    phase: PodRecoveryPhase,
    grace_until: Option<Instant>,
    grace_generation: Option<u64>,
    respawn_after_destroy_generation: Option<u64>,
    recent_faults: VecDeque<Instant>,
    notified_exhausted: bool,
    is_runtime_ephemeral: bool,
}

#[derive(Default)]
struct EnvironmentRecoveryState {
    /// Concurrent active incidents keyed by `attempt_id -> browser_pid` so a second browser PID
    /// crashing never overwrites an older incident's ownership or strands its pods in `InFlight`.
    active_incidents: HashMap<u64, Option<u32>>,
    cooldown_until: Option<Instant>,
    retired_browser_pids: VecDeque<(u32, Instant)>,
    recent_faults: VecDeque<Instant>,
    notified_exhausted: bool,
}

/// Shell-first recovery ordering so core desktop surfaces restore before secondary popups.
pub fn widget_recovery_priority(widget_id: &WidgetId) -> u8 {
    if *widget_id == WidgetId::known_wall() {
        0
    } else if *widget_id == WidgetId::known_toolbar() {
        1
    } else if *widget_id == WidgetId::known_weg() {
        2
    } else {
        3
    }
}

fn prune_retired_browser_pids(retired: &mut VecDeque<(u32, Instant)>, now: Instant) {
    while retired.front().is_some_and(|(_, retired_at)| {
        now.saturating_duration_since(*retired_at) > RETIRED_BROWSER_PID_TTL
    }) {
        retired.pop_front();
    }
}

fn prune_fault_window(faults: &mut VecDeque<Instant>, now: Instant) {
    while faults
        .front()
        .is_some_and(|t| now.saturating_duration_since(*t) > RECOVERY_FAULT_WINDOW)
    {
        faults.pop_front();
    }
}

fn backoff_for_attempt(attempt: usize) -> Duration {
    let idx = attempt
        .saturating_sub(1)
        .min(RECOVERY_BACKOFF_SECS.len() - 1);
    Duration::from_secs(RECOVERY_BACKOFF_SECS[idx])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label_for(id: &str) -> WidgetWebviewLabel {
        WidgetWebviewLabel::new(&WidgetId::from(id), None, None)
    }

    #[test]
    fn fast_pong_slot_never_misses_immediate_pong_and_rejects_stale_ids() {
        let slot = LivenessPongSlot::new();
        let mut rx1 = slot.arm(10);
        // Immediate pong arrives before caller polls `rx1`:
        assert!(slot.resolve(Some(10)));
        assert!(rx1.try_recv().is_ok());

        // Stale pong for ping 10 must NOT wake ping 11:
        let mut rx2 = slot.arm(11);
        assert!(!slot.resolve(Some(10)));
        assert!(rx2.try_recv().is_err());

        // Matching pong wakes ping 11:
        assert!(slot.resolve(Some(11)));
        assert!(rx2.try_recv().is_ok());

        // Disarm clears armed probe cleanly:
        let mut rx3 = slot.arm(12);
        slot.disarm(12);
        assert!(!slot.resolve(Some(12)));
        assert!(rx3.try_recv().is_err());
    }

    #[test]
    fn per_pod_escalation_backoff_cooldown_and_single_dialog() {
        let mut arbiter = RecoveryArbiter::new();
        let label = label_for("@seelen/calendar-popup");
        let dir = PathBuf::from("C:\\temp\\gpu");
        let t0 = Instant::now();

        // Attempts 1..=2 => ReloadPod (0s, 2s)
        for (i, expected_delay) in [(1, 0), (2, 2)] {
            let t = t0 + Duration::from_secs(i as u64);
            let id = match arbiter.evaluate_fault(
                &label,
                1,
                dir.clone(),
                FaultSource::LivenessTimeout,
                None,
                &[],
                0,
                false,
                t,
            ) {
                RecoveryDecision::ReloadPod {
                    attempt_id,
                    attempt,
                    delay,
                } => {
                    assert_eq!(attempt, i);
                    assert_eq!(delay, Duration::from_secs(expected_delay));
                    attempt_id
                }
                other => panic!("attempt {i}: expected ReloadPod, got {other:?}"),
            };
            // Duplicate fault while in flight is suppressed:
            assert_eq!(
                arbiter.evaluate_fault(
                    &label,
                    1,
                    dir.clone(),
                    FaultSource::LivenessTimeout,
                    None,
                    &[],
                    0,
                    false,
                    t,
                ),
                RecoveryDecision::Suppressed(SuppressReason::InFlight)
            );
            arbiter.finish_pod_attempt(&label, 1, id, false, t);
        }

        // Attempts 3..=5 => RecreatePod (5s, 15s, 30s)
        for (i, expected_delay) in [(3, 5), (4, 15), (5, 30)] {
            let t = t0 + Duration::from_secs(10 + i as u64);
            let id = match arbiter.evaluate_fault(
                &label,
                1,
                dir.clone(),
                FaultSource::ProcessFailed(ProcessFailedKind::RenderProcessExited),
                None,
                &[],
                0,
                false,
                t,
            ) {
                RecoveryDecision::RecreatePod {
                    attempt_id,
                    attempt,
                    delay,
                } => {
                    assert_eq!(attempt, i);
                    assert_eq!(delay, Duration::from_secs(expected_delay));
                    attempt_id
                }
                other => panic!("attempt {i}: expected RecreatePod, got {other:?}"),
            };
            arbiter.finish_pod_attempt(&label, 1, id, false, t);
        }

        // 6th fault within window => Exhausted with single dialog, then Cooldown
        let t6 = t0 + Duration::from_secs(20);
        assert_eq!(
            arbiter.evaluate_fault(
                &label,
                1,
                dir.clone(),
                FaultSource::LivenessTimeout,
                None,
                &[],
                0,
                false,
                t6,
            ),
            RecoveryDecision::Exhausted {
                attempts: 6,
                show_dialog: true,
            }
        );
        assert_eq!(
            arbiter.evaluate_fault(
                &label,
                1,
                dir.clone(),
                FaultSource::LivenessTimeout,
                None,
                &[],
                0,
                false,
                t6 + Duration::from_secs(10),
            ),
            RecoveryDecision::Suppressed(SuppressReason::Cooldown)
        );

        // After cooldown expires, recovery resumes cleanly without re-showing dialog until healthy
        let after_cd = t6 + RECOVERY_COOLDOWN_DURATION + Duration::from_secs(1);
        assert!(matches!(
            arbiter.evaluate_fault(
                &label,
                1,
                dir,
                FaultSource::LivenessTimeout,
                None,
                &[],
                0,
                false,
                after_cd,
            ),
            RecoveryDecision::ReloadPod { attempt: 1, .. }
        ));
    }

    #[test]
    fn browser_exit_deduplicates_by_pid_sorts_shell_first_and_handles_late_or_new_pid() {
        let mut arbiter = RecoveryArbiter::new();
        let dir = PathBuf::from("C:\\temp\\gpu");
        let popup = label_for("@seelen/calendar-popup");
        let weg = label_for("@seelen/weg");
        let toolbar = label_for("@seelen/fancy-toolbar");
        let wall = label_for("@seelen/wallpaper-manager");
        let t0 = Instant::now();

        let affected = vec![
            (popup.clone(), 1),
            (weg.clone(), 2),
            (toolbar.clone(), 3),
            (wall.clone(), 4),
        ];
        let attempt_id = match arbiter.evaluate_fault(
            &popup,
            1,
            dir.clone(),
            FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited),
            Some(1001),
            &affected,
            0,
            false,
            t0,
        ) {
            RecoveryDecision::RecreateEnvironment {
                attempt_id,
                targets,
                attempt: 1,
                ..
            } => {
                assert_eq!(
                    targets,
                    vec![
                        (wall.clone(), 4),
                        (toolbar.clone(), 3),
                        (weg.clone(), 2),
                        (popup, 1)
                    ]
                );
                attempt_id
            }
            other => panic!("expected RecreateEnvironment, got {other:?}"),
        };

        // Same-PID sibling browser exit & liveness timeout are suppressed while active:
        assert_eq!(
            arbiter.evaluate_fault(
                &weg,
                2,
                dir.clone(),
                FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited),
                Some(1001),
                &affected,
                0,
                false,
                t0 + Duration::from_millis(10),
            ),
            RecoveryDecision::Suppressed(SuppressReason::EnvironmentRecoveryInFlight)
        );
        assert_eq!(
            arbiter.evaluate_fault(
                &weg,
                2,
                dir.clone(),
                FaultSource::LivenessTimeout,
                None,
                &[],
                0,
                false,
                t0 + Duration::from_millis(20),
            ),
            RecoveryDecision::Suppressed(SuppressReason::EnvironmentRecoveryInFlight)
        );

        // A subframe crash on a pod running inside a DIFFERENT replacement browser PID (2002)
        // MUST NOT be swallowed while old browser PID 1001 is still staggering destruction!
        let new_pod = label_for("@seelen/weg-preview");
        assert!(matches!(
            arbiter.evaluate_fault(
                &new_pod,
                7,
                dir.clone(),
                FaultSource::ProcessFailed(ProcessFailedKind::FrameRenderProcessExited),
                Some(2002),
                &[],
                0,
                false,
                t0 + Duration::from_millis(25),
            ),
            RecoveryDecision::ReloadPod { attempt: 1, .. }
        ));
        // Once `wall` (gen 4) is destroyed by A and respawned as gen 5 on new browser PID 2002,
        // liveness probes on gen 5 (PID 2002) are NOT skipped while A (PID 1001) finishes:
        arbiter.on_pod_destroyed(&wall, 4, false, t0 + Duration::from_millis(25));
        assert!(!arbiter.should_skip_liveness_probe(
            &wall,
            5,
            &dir,
            Some(2002),
            t0 + Duration::from_millis(26),
        ));

        // A DIFFERENT replacement browser PID (2002) crashing MUST NOT overwrite PID 1001's
        // incident; both A and B keep their own `attempt_id` ownership!
        let replacement_attempt = match arbiter.evaluate_fault(
            &wall,
            5,
            dir.clone(),
            FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited),
            Some(2002),
            &[(wall.clone(), 5)],
            0,
            false,
            t0 + Duration::from_millis(30),
        ) {
            RecoveryDecision::RecreateEnvironment {
                attempt_id,
                attempt: 2,
                ..
            } => attempt_id,
            other => panic!("expected new-PID RecreateEnvironment attempt 2, got {other:?}"),
        };
        // A -> B -> A interleaving: a late sibling callback from still-active PID 1001 is
        // deduplicated by A (does NOT charge a 3rd fault or overwrite B!), and BOTH A and B pass
        // `can_execute_environment_attempt` and clean up their own pods on finish!
        assert_eq!(
            arbiter.evaluate_fault(
                &toolbar,
                3,
                dir.clone(),
                FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited),
                Some(1001),
                &affected,
                0,
                false,
                t0 + Duration::from_millis(35),
            ),
            RecoveryDecision::Suppressed(SuppressReason::EnvironmentRecoveryInFlight)
        );
        assert!(arbiter.can_execute_environment_attempt(&dir, attempt_id, 0, false));
        assert!(arbiter.can_execute_environment_attempt(&dir, replacement_attempt, 0, false));

        // Retiring PID 2002 records it with a short TTL; an immediate late sibling callback
        // recreates only that straggler pod WITHOUT charging a 3rd environment fault!
        arbiter.finish_environment_attempt(&dir, attempt_id, t0 + Duration::from_millis(40));
        arbiter.finish_environment_attempt(
            &dir,
            replacement_attempt,
            t0 + Duration::from_millis(45),
        );
        // After both finish, neither A's nor B's pods are stranded in `InFlight`:
        assert!(!arbiter.should_skip_liveness_probe(
            &wall,
            5,
            &dir,
            Some(2002),
            t0 + Duration::from_millis(46)
        ));
        let straggler = label_for("@seelen/settings");
        assert!(matches!(
            arbiter.evaluate_fault(
                &straggler,
                9,
                dir.clone(),
                FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited),
                Some(2002),
                &[(straggler.clone(), 9)],
                0,
                false,
                t0 + Duration::from_millis(50),
            ),
            RecoveryDecision::RecreatePod { attempt: 1, delay, .. } if delay.is_zero()
        ));
        assert_eq!(
            arbiter.environments.get(&dir).unwrap().recent_faults.len(),
            2
        );

        // Once RETIRED_BROWSER_PID_TTL elapses, Windows reusing PID 2002 is treated as a real
        // new environment crash (does NOT bypass environment budgets or staggering):
        let reused_t = t0 + RETIRED_BROWSER_PID_TTL + Duration::from_secs(2);
        assert!(matches!(
            arbiter.evaluate_fault(
                &wall,
                6,
                dir,
                FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited),
                Some(2002),
                &[(wall.clone(), 6)],
                0,
                false,
                reused_t,
            ),
            RecoveryDecision::RecreateEnvironment { attempt: 3, .. }
        ));
    }

    #[test]
    fn runtime_auto_recovered_kinds_and_session_resume_grace_behave_correctly() {
        let mut arbiter = RecoveryArbiter::new();
        let label = label_for("@seelen/weg");
        let dir = PathBuf::from("C:\\temp\\gpu");
        let t0 = Instant::now();

        for kind in [
            ProcessFailedKind::GpuProcessExited,
            ProcessFailedKind::UtilityProcessExited,
            ProcessFailedKind::SandboxHelperProcessExited,
            ProcessFailedKind::PpapiPluginProcessExited,
            ProcessFailedKind::PpapiBrokerProcessExited,
        ] {
            assert_eq!(
                arbiter.evaluate_fault(
                    &label,
                    1,
                    dir.clone(),
                    FaultSource::ProcessFailed(kind),
                    None,
                    &[],
                    0,
                    false,
                    t0,
                ),
                RecoveryDecision::Suppressed(SuppressReason::AutoRecoveredByRuntime)
            );
        }

        // SessionResume does not consume fault budget and arms grace period even if Ready fires early
        let sr_id = match arbiter.request_session_resume_reload(&label, 1, &dir, 0, false, t0) {
            SessionResumeDecision::Reload { attempt_id } => attempt_id,
            other => panic!("expected SessionResume Reload, got {other:?}"),
        };
        // Early Ready must NOT clear InFlight before finish_pod_attempt arms grace or preserves crash!
        arbiter.on_pod_ready(&label, 1, Some(&dir), t0 + Duration::from_millis(2));
        assert_eq!(
            arbiter.evaluate_fault(
                &label,
                1,
                dir.clone(),
                FaultSource::ProcessFailed(ProcessFailedKind::FrameRenderProcessExited),
                None,
                &[],
                0,
                false,
                t0 + Duration::from_millis(5),
            ),
            RecoveryDecision::Suppressed(SuppressReason::InFlight)
        );
        assert_eq!(
            arbiter.finish_pod_attempt(&label, 1, sr_id, true, t0 + Duration::from_millis(10)),
            Some(ProcessFailedKind::FrameRenderProcessExited)
        );

        // Liveness timeout during grace is suppressed, while native ProcessFailed is NOT
        assert_eq!(
            arbiter.evaluate_fault(
                &label,
                1,
                dir.clone(),
                FaultSource::LivenessTimeout,
                None,
                &[],
                0,
                false,
                t0 + Duration::from_secs(2),
            ),
            RecoveryDecision::Suppressed(SuppressReason::GracePeriod)
        );
        assert!(matches!(
            arbiter.evaluate_fault(
                &label,
                1,
                dir,
                FaultSource::ProcessFailed(ProcessFailedKind::FrameRenderProcessExited),
                None,
                &[],
                0,
                false,
                t0 + Duration::from_secs(2),
            ),
            RecoveryDecision::ReloadPod { attempt: 1, .. }
        ));
    }

    #[test]
    fn suspend_destroyed_respawn_marker_env_dialog_reset_and_ephemeral_pruning() {
        let mut arbiter = RecoveryArbiter::new();
        let label = label_for("@seelen/notifications");
        let dir = PathBuf::from("C:\\temp\\gpu");
        let t0 = Instant::now();

        let id = match arbiter.evaluate_fault(
            &label,
            10,
            dir.clone(),
            FaultSource::LivenessTimeout,
            None,
            &[],
            0,
            false,
            t0,
        ) {
            RecoveryDecision::ReloadPod { attempt_id, .. } => attempt_id,
            other => panic!("expected ReloadPod, got {other:?}"),
        };
        // Main-frame Ready must NOT cancel an in-flight backoff recovery:
        arbiter.on_pod_ready(&label, 10, Some(&dir), t0 + Duration::from_millis(10));
        assert!(arbiter.can_execute_pod_attempt(&label, 10, id, 0, false));

        // Visible lazy window respawn marker survives destruction and is consumed once:
        arbiter.mark_respawn_after_destroy(&label, 10);
        arbiter.on_pod_destroyed(&label, 10, false, t0);
        assert!(arbiter.take_respawn_after_destroy(&label, 10));
        assert!(!arbiter.take_respawn_after_destroy(&label, 10));

        arbiter.on_suspend(1);
        assert!(!arbiter.can_execute_pod_attempt(&label, 10, id, 0, false));
        assert_eq!(
            arbiter.evaluate_fault(
                &label,
                10,
                dir.clone(),
                FaultSource::LivenessTimeout,
                None,
                &[],
                1,
                false,
                t0,
            ),
            RecoveryDecision::Suppressed(SuppressReason::StaleGeneration)
        );

        // Environment dialog resets after cooldown + healthy Ready:
        let env_dir = PathBuf::from("C:\\temp\\env-reset");
        let pod_env = label_for("@seelen/weg");
        for i in 0..5_u32 {
            let t = t0 + Duration::from_secs(i as u64);
            let aid = match arbiter.evaluate_fault(
                &pod_env,
                20 + i as u64,
                env_dir.clone(),
                FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited),
                Some(3000 + i),
                &[(pod_env.clone(), 20 + i as u64)],
                1,
                false,
                t,
            ) {
                RecoveryDecision::RecreateEnvironment { attempt_id, .. } => attempt_id,
                other => panic!("expected RecreateEnvironment, got {other:?}"),
            };
            arbiter.finish_environment_attempt(&env_dir, aid, t + Duration::from_millis(5));
        }
        assert_eq!(
            arbiter.evaluate_fault(
                &pod_env,
                26,
                env_dir.clone(),
                FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited),
                Some(3006),
                &[(pod_env.clone(), 26)],
                1,
                false,
                t0 + Duration::from_secs(10),
            ),
            RecoveryDecision::Exhausted {
                attempts: 6,
                show_dialog: true,
            }
        );
        // Even WITHOUT a second `Ready` after a single post-cooldown fault, once the fault window
        // expires hours later, a fresh independent crash storm resets `notified_exhausted` and
        // shows the dialog again:
        let post_cd =
            t0 + Duration::from_secs(10) + RECOVERY_COOLDOWN_DURATION + Duration::from_secs(1);
        let aid_post = match arbiter.evaluate_fault(
            &pod_env,
            27,
            env_dir.clone(),
            FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited),
            Some(3010),
            &[(pod_env.clone(), 27)],
            1,
            false,
            post_cd,
        ) {
            RecoveryDecision::RecreateEnvironment { attempt_id, .. } => attempt_id,
            other => panic!("expected RecreateEnvironment post-cooldown, got {other:?}"),
        };
        arbiter.finish_environment_attempt(&env_dir, aid_post, post_cd + Duration::from_millis(5));
        let hours_later = post_cd + RECOVERY_FAULT_WINDOW + Duration::from_secs(60);
        for i in 0..5_u32 {
            let t = hours_later + Duration::from_secs(i as u64);
            let aid = match arbiter.evaluate_fault(
                &pod_env,
                30 + i as u64,
                env_dir.clone(),
                FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited),
                Some(4000 + i),
                &[(pod_env.clone(), 30 + i as u64)],
                1,
                false,
                t,
            ) {
                RecoveryDecision::RecreateEnvironment { attempt_id, .. } => attempt_id,
                other => panic!("expected RecreateEnvironment, got {other:?}"),
            };
            arbiter.finish_environment_attempt(&env_dir, aid, t + Duration::from_millis(5));
        }
        assert_eq!(
            arbiter.evaluate_fault(
                &pod_env,
                36,
                env_dir.clone(),
                FaultSource::ProcessFailed(ProcessFailedKind::BrowserProcessExited),
                Some(4006),
                &[(pod_env.clone(), 36)],
                1,
                false,
                hours_later + Duration::from_secs(10),
            ),
            RecoveryDecision::Exhausted {
                attempts: 6,
                show_dialog: true,
            }
        );

        // Ephemeral runtime UUID pod with recent fault is retained while window is active, then
        // automatically pruned once `RECOVERY_FAULT_WINDOW` expires:
        let dyn_id = uuid::Uuid::new_v4();
        let dyn_label =
            WidgetWebviewLabel::new(&WidgetId::from("@seelen/dialog"), None, Some(&dyn_id));
        let _ = arbiter.evaluate_fault(
            &dyn_label,
            100,
            dir.clone(),
            FaultSource::LivenessTimeout,
            None,
            &[],
            1,
            false,
            t0,
        );
        arbiter.on_pod_destroyed(&dyn_label, 100, true, t0 + Duration::from_secs(1));
        assert!(arbiter.pods.contains_key(&dyn_label));
        arbiter.prune_stale_ephemeral_pods(t0 + RECOVERY_FAULT_WINDOW + Duration::from_secs(2));
        assert!(!arbiter.pods.contains_key(&dyn_label));
    }
}
