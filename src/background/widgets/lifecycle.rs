use std::{
    collections::HashMap,
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use seelen_core::{
    resource::{TriggerSource, WidgetTriggerPayload},
    system_state::WindowHandle,
};
use tokio::sync::oneshot;

use crate::{utils::lock_free::TracedMutex, widgets::WidgetWebviewLabel};

/// Fallback guard when a caller omits explicit `completed_triggers` confirmation.
const FALLBACK_TRIGGER_CLOSE_GRACE_PERIOD: Duration = Duration::from_secs(2);

/// Upper bound on queued non-hover triggers for a single widget label.
/// Excess non-hover triggers are rejected (never folded as assumed toggles) so
/// non-canceling actions like Alt+Tab `next` keep exact ordering.
const MAX_PENDING_TRIGGERS_PER_LABEL: usize = 16;

static NEXT_POD_GENERATION: AtomicU64 = AtomicU64::new(1);

pub static WIDGET_LIFECYCLE: LazyLock<TracedMutex<PodLifecycleArbiter>> =
    LazyLock::new(|| TracedMutex::new(PodLifecycleArbiter::new()));

/// Lock-free monotonic generation allocator so pod construction never needs to nest
/// `WIDGET_LIFECYCLE` under deployment/pod locks.
pub fn allocate_pod_generation() -> u64 {
    NEXT_POD_GENERATION.fetch_add(1, Ordering::Relaxed)
}

pub struct PodLifecycleArbiter {
    suspend_epoch: u64,
    slots: HashMap<WidgetWebviewLabel, SlotState>,
    early_ready_hwnds: HashMap<(WidgetWebviewLabel, WindowHandle), EarlyReady>,
    /// Close waiters indexed by `(label, generation)` so `true` is ONLY ever sent when
    /// native `WindowEvent::Destroyed` (or confirmed absence from Tauri) settles that generation,
    /// even if `suspend_all` or deployment removal cleared `slots` earlier.
    pending_close_waiters: HashMap<(WidgetWebviewLabel, u64), Vec<oneshot::Sender<bool>>>,
}

impl PodLifecycleArbiter {
    pub fn new() -> Self {
        Self {
            suspend_epoch: 0,
            slots: HashMap::new(),
            early_ready_hwnds: HashMap::new(),
            pending_close_waiters: HashMap::new(),
        }
    }

    /// Registers a newly created pod for `label` only if `generation` is strictly newer
    /// than any currently tracked generation and never overwrites an in-flight `Closing` handoff.
    /// Reports whether queued triggers are already waiting so the caller can immediately start it.
    pub fn register_pod(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        owner_hwnd: Option<WindowHandle>,
    ) -> RegisterPodOutcome {
        let slot = self.slots.entry(label.clone()).or_default();
        if slot.phase == SlotPhase::Closing {
            return RegisterPodOutcome::Ignored;
        }
        if slot.active_generation.is_some_and(|cur| generation <= cur) {
            return RegisterPodOutcome::Ignored;
        }
        slot.active_generation = Some(generation);
        slot.phase = SlotPhase::Pending;
        slot.handoff_claimed = false;
        slot.active_close = None;
        slot.idle_close_inhibited = false;
        slot.inhibit_seq = 0;
        slot.doc_epoch = slot.doc_epoch.saturating_add(1);
        slot.active_document_id = None;
        slot.emitted_triggers = 0;
        slot.trigger_grace_until = None;
        if owner_hwnd.is_some() {
            slot.pending_owner_hwnd = owner_hwnd;
        }
        RegisterPodOutcome::Registered {
            has_pending_triggers: !slot.pending_triggers.is_empty(),
        }
    }

    /// Exclusive start claim for an already-registered `Pending` generation.
    /// Called BEFORE mutating `pod._status = Creating` so an unregistered pod or losing racer
    /// never leaves a pod stuck in `Creating` / `CrashedOnCreation`.
    pub fn claim_start_for_generation(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        expected_suspend_epoch: u64,
    ) -> bool {
        if expected_suspend_epoch != self.suspend_epoch {
            return false;
        }
        let Some(slot) = self.slots.get_mut(label) else {
            return false;
        };
        if slot.active_generation != Some(generation) || slot.phase != SlotPhase::Pending {
            return false;
        }
        slot.phase = SlotPhase::Running;
        slot.active_close = None;
        slot.idle_close_inhibited = false;
        slot.inhibit_seq = 0;
        slot.doc_epoch = slot.doc_epoch.saturating_add(1);
        slot.active_document_id = None;
        slot.emitted_triggers = 0;
        slot.trigger_grace_until = None;
        true
    }

    /// Marks the active pod as restarting (e.g. `soft_restart` / reload) so new triggers
    /// queue safely until the reloaded page reports Ready again.
    pub fn mark_restarting(&mut self, label: &WidgetWebviewLabel, generation: u64) -> bool {
        let Some(slot) = self.slots.get_mut(label) else {
            return false;
        };
        if slot.active_generation != Some(generation) || slot.phase == SlotPhase::Closing {
            return false;
        }
        slot.phase = SlotPhase::Running;
        slot.active_close = None;
        slot.idle_close_inhibited = false;
        slot.inhibit_seq = 0;
        slot.doc_epoch = slot.doc_epoch.saturating_add(1);
        slot.active_document_id = None;
        slot.emitted_triggers = 0;
        slot.trigger_grace_until = None;
        true
    }

    /// Reverts the active pod out of `Running` when webview creation fails so a subsequent
    /// user trigger can retry creation. Only removes early-ready state for the exact `failed_hwnd`.
    pub fn mark_creation_failed(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        failed_hwnd: Option<WindowHandle>,
    ) {
        if let Some(hwnd) = failed_hwnd {
            self.clear_early_ready_for_hwnd(label, hwnd);
        }
        let Some(slot) = self.slots.get_mut(label) else {
            return;
        };
        if slot.active_generation == Some(generation) && slot.phase == SlotPhase::Running {
            slot.phase = SlotPhase::Pending;
            slot.active_close = None;
            slot.active_document_id = None;
            slot.emitted_triggers = 0;
            slot.trigger_grace_until = None;
            slot.pending_triggers.clear();
        }
    }

    /// Atomically buffers an early `Ready` (bound to the starting `(generation, doc_epoch)` and
    /// carrying its optional `document_id`) that arrived after `WebviewWindowBuilder::build()`
    /// returned but before `commit_created_webview`.
    pub fn record_early_ready(
        &mut self,
        label: &WidgetWebviewLabel,
        hwnd: WindowHandle,
        document_id: Option<String>,
        now: Instant,
    ) -> bool {
        let Some((starting_gen, starting_doc_epoch)) = self.slots.get(label).and_then(|slot| {
            (slot.phase == SlotPhase::Running)
                .then(|| slot.active_generation.map(|g| (g, slot.doc_epoch)))
                .flatten()
        }) else {
            return false;
        };
        self.early_ready_hwnds.insert(
            (label.clone(), hwnd),
            EarlyReady {
                generation: starting_gen,
                doc_epoch: starting_doc_epoch,
                document_id,
                _received_at: now,
            },
        );
        true
    }

    /// Atomically consumes a buffered early `Ready` for `(label, hwnd)` AND activates `generation`
    /// under ONE lock acquisition — ONLY if `generation` is still in `SlotPhase::Running` at the
    /// exact same `doc_epoch` where the early `Ready` was recorded.
    /// Prevents both same-thread relock and stale doc-A overwriting an already-activated doc-B.
    pub fn consume_early_ready_and_begin_drain(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        hwnd: WindowHandle,
        now: Instant,
    ) -> Option<ReadyDrainOutcome> {
        let early = self.early_ready_hwnds.remove(&(label.clone(), hwnd))?;
        let still_valid = self.slots.get(label).is_some_and(|slot| {
            slot.active_generation == Some(generation)
                && early.generation == generation
                && slot.doc_epoch == early.doc_epoch
                && slot.phase == SlotPhase::Running
        });
        if !still_valid {
            return None;
        }
        Some(self.begin_ready_drain(label, generation, early.document_id, now))
    }

    /// Removes buffered early-ready entry ONLY for the exact `(label, hwnd)`.
    pub fn clear_early_ready_for_hwnd(&mut self, label: &WidgetWebviewLabel, hwnd: WindowHandle) {
        self.early_ready_hwnds.remove(&(label.clone(), hwnd));
    }

    /// Single atomic transition for document publish + Ready + trigger-count reset!
    /// Accepts `Running`, `Ready`, or `Draining` of the active `generation` (supporting initial
    /// load and same-HWND self-reload even mid-drain), advancing `doc_epoch`, binding
    /// `document_id`, resetting `emitted_triggers` ONCE, and starting ordered drain.
    pub fn begin_ready_drain(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        document_id: Option<String>,
        now: Instant,
    ) -> ReadyDrainOutcome {
        let Some(slot) = self.slots.get_mut(label) else {
            return ReadyDrainOutcome::Stale;
        };
        if slot.active_generation != Some(generation) || slot.phase == SlotPhase::Closing {
            return ReadyDrainOutcome::Stale;
        }

        slot.doc_epoch = slot.doc_epoch.saturating_add(1);
        slot.active_document_id = document_id;
        slot.emitted_triggers = 0;
        slot.idle_close_inhibited = false;
        slot.inhibit_seq = 0;
        let doc_epoch = slot.doc_epoch;
        let active_doc = slot.active_document_id.clone();

        let batch = std::mem::take(&mut slot.pending_triggers);
        if batch.is_empty() {
            slot.phase = SlotPhase::Ready;
            slot.trigger_grace_until = None;
            ReadyDrainOutcome::ReadyImmediately
        } else {
            slot.phase = SlotPhase::Draining;
            slot.emitted_triggers = batch.len() as u64;
            slot.trigger_grace_until = Some(now + FALLBACK_TRIGGER_CLOSE_GRACE_PERIOD);
            ReadyDrainOutcome::DrainBatch {
                doc_epoch,
                document_id: active_doc,
                batch,
            }
        }
    }

    /// Drop undispatched triggers without starting a pod. During a drain, order the
    /// dismissal after the in-flight batch but before any later trigger.
    pub fn dismiss(&mut self, label: &WidgetWebviewLabel) -> Option<(u64, u64, Option<String>)> {
        let slot = self.slots.get_mut(label)?;
        slot.pending_triggers.clear();
        match slot.phase {
            SlotPhase::Ready => {
                let generation = slot.active_generation?;
                slot.phase = SlotPhase::DismissPending;
                Some((generation, slot.doc_epoch, slot.active_document_id.clone()))
            }
            SlotPhase::Draining => {
                slot.phase = SlotPhase::DismissPending;
                None
            }
            _ => None,
        }
    }

    /// Called after emitting a drained batch: only continues if `(generation, doc_epoch)` is
    /// still the active document in `Draining` phase.
    pub fn continue_or_finish_drain(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        doc_epoch: u64,
        now: Instant,
    ) -> DrainContinueOutcome {
        let Some(slot) = self.slots.get_mut(label) else {
            return DrainContinueOutcome::Stale;
        };
        if slot.active_generation != Some(generation) || slot.doc_epoch != doc_epoch {
            return DrainContinueOutcome::Stale;
        }
        if slot.phase == SlotPhase::DismissPending {
            slot.phase = SlotPhase::Draining;
            return DrainContinueOutcome::Dismiss;
        }
        if slot.phase != SlotPhase::Draining {
            return DrainContinueOutcome::Stale;
        }

        let batch = std::mem::take(&mut slot.pending_triggers);
        if batch.is_empty() {
            slot.phase = SlotPhase::Ready;
            slot.trigger_grace_until = Some(now + FALLBACK_TRIGGER_CLOSE_GRACE_PERIOD);
            DrainContinueOutcome::Finished
        } else {
            slot.emitted_triggers = slot.emitted_triggers.saturating_add(batch.len() as u64);
            slot.trigger_grace_until = Some(now + FALLBACK_TRIGGER_CLOSE_GRACE_PERIOD);
            DrainContinueOutcome::More {
                document_id: slot.active_document_id.clone(),
                batch,
            }
        }
    }

    /// Re-queues unsent items from a failed emit back at the front of the queue and exits `Draining`
    /// into `Ready` (with non-empty `pending_triggers`, forcing the next trigger to `Drain`).
    pub fn abort_drain_requeue(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        doc_epoch: u64,
        mut unsent: Vec<WidgetTriggerPayload>,
    ) -> bool {
        let Some(slot) = self.slots.get_mut(label) else {
            return false;
        };
        if slot.active_generation != Some(generation)
            || slot.doc_epoch != doc_epoch
            || !matches!(slot.phase, SlotPhase::Draining | SlotPhase::DismissPending)
        {
            return false;
        }
        slot.emitted_triggers = slot.emitted_triggers.saturating_sub(unsent.len() as u64);
        // A concurrent dismiss supersedes the failed batch. Let the drain deliver it.
        if slot.phase == SlotPhase::DismissPending {
            return true;
        }
        unsent.append(&mut slot.pending_triggers);
        slot.pending_triggers = unsent;
        slot.phase = SlotPhase::Ready;
        false
    }

    /// Atomic trigger arbitration for an existing active slot under `expected_suspend_epoch`.
    pub fn decide_trigger_if_existing(
        &mut self,
        label: &WidgetWebviewLabel,
        payload: WidgetTriggerPayload,
        owner_hwnd: Option<WindowHandle>,
        expected_suspend_epoch: u64,
        now: Instant,
    ) -> ExistingTriggerDecision {
        if expected_suspend_epoch != self.suspend_epoch {
            return ExistingTriggerDecision::RejectedSuspended;
        }
        let Some(slot) = self.slots.get_mut(label) else {
            return ExistingTriggerDecision::NoActiveSlot { payload };
        };
        let Some(generation) = slot.active_generation else {
            return ExistingTriggerDecision::NoActiveSlot { payload };
        };
        if owner_hwnd.is_some() {
            slot.pending_owner_hwnd = owner_hwnd;
        }
        ExistingTriggerDecision::Decided(decide_on_slot(slot, generation, payload, now))
    }

    /// Trigger arbitration after caller has verified/installed a valid pod under `expected_suspend_epoch`.
    pub fn decide_trigger(
        &mut self,
        label: &WidgetWebviewLabel,
        payload: WidgetTriggerPayload,
        owner_hwnd: Option<WindowHandle>,
        expected_suspend_epoch: u64,
        now: Instant,
    ) -> TriggerDecision {
        if expected_suspend_epoch != self.suspend_epoch {
            return TriggerDecision::RejectedSuspended;
        }
        let slot = self.slots.entry(label.clone()).or_default();
        if owner_hwnd.is_some() {
            slot.pending_owner_hwnd = owner_hwnd;
        }
        match slot.active_generation {
            Some(generation) => decide_on_slot(slot, generation, payload, now),
            None => {
                enqueue_trigger(&mut slot.pending_triggers, payload);
                TriggerDecision::QueuedStartNeeded
            }
        }
    }

    /// Synchronizes a frontend idle-close inhibitor lease with the backend arbiter at the same
    /// lock point as `decide_idle_close` and `commit_close_destroy`:
    /// - When `inhibited == true`:
    ///   - If the active generation/document is `Ready`/`Draining`/`Running`, marks it inhibited
    ///     and returns `Granted`.
    ///   - If it is `Closing` with `CloseAttemptState::Scheduled` (NOT yet committed to destroy),
    ///     atomically cancels the unsubmitted close so the close worker's `commit_close_destroy`
    ///     returns `false` and never destroys the window!
    ///   - If `DestroySubmitted` or `handoff_claimed` (destruction already committed), returns
    ///     `Rejected` so callers NEVER obtain a fake protection lease on a dying window.
    /// - Enforces monotonic `seq` per document so out-of-order older IPCs cannot overwrite newer state.
    pub fn set_idle_close_inhibited(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        document_id: &str,
        inhibited: bool,
        seq: u64,
        now: Instant,
    ) -> SetInhibitOutcome {
        let Some(slot) = self.slots.get_mut(label) else {
            return SetInhibitOutcome::Rejected;
        };
        if slot.active_generation != Some(generation)
            || slot.active_document_id.as_deref() != Some(document_id)
        {
            return SetInhibitOutcome::Rejected;
        }
        if seq < slot.inhibit_seq {
            return SetInhibitOutcome::IgnoredStale;
        }

        if inhibited {
            if slot.handoff_claimed {
                return SetInhibitOutcome::Rejected;
            }
            if slot.phase == SlotPhase::Closing {
                let is_scheduled = slot
                    .active_close
                    .is_some_and(|c| c.state == CloseAttemptState::Scheduled);
                if !is_scheduled {
                    return SetInhibitOutcome::Rejected;
                }
                slot.inhibit_seq = seq;
                slot.idle_close_inhibited = true;
                slot.active_close = None;
                if let Some(waiters) = self
                    .pending_close_waiters
                    .remove(&(label.clone(), generation))
                {
                    for waiter in waiters {
                        let _ = waiter.send(false);
                    }
                }
                let batch = std::mem::take(&mut slot.pending_triggers);
                return if batch.is_empty() {
                    slot.phase = SlotPhase::Ready;
                    SetInhibitOutcome::Granted
                } else {
                    slot.phase = SlotPhase::Draining;
                    slot.emitted_triggers =
                        slot.emitted_triggers.saturating_add(batch.len() as u64);
                    slot.trigger_grace_until = Some(now + FALLBACK_TRIGGER_CLOSE_GRACE_PERIOD);
                    SetInhibitOutcome::GrantedCancelledCloseAndDrain {
                        doc_epoch: slot.doc_epoch,
                        document_id: slot.active_document_id.clone(),
                        batch,
                    }
                };
            }
            slot.inhibit_seq = seq;
            slot.idle_close_inhibited = true;
            SetInhibitOutcome::Granted
        } else {
            slot.inhibit_seq = seq;
            slot.idle_close_inhibited = false;
            SetInhibitOutcome::Granted
        }
    }

    /// Single arbitration point for an opt-in idle-close request from a hidden widget.
    /// Enforces exact document identity (`document_id == active_document_id` when bound),
    /// active inhibitor / `inhibit_seq` agreement, and exact trigger completion equality
    /// (`completed_triggers == emitted_triggers`).
    /// Waiters are indexed by `(label, generation)` and ONLY settled `true` upon native Destroyed.
    #[allow(clippy::too_many_arguments)]
    pub fn decide_idle_close_with_inhibit_seq(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        is_visible: bool,
        completed_triggers: Option<u64>,
        document_id: Option<&str>,
        inhibit_seq: Option<u64>,
        close_waiter: Option<oneshot::Sender<bool>>,
        now: Instant,
    ) -> IdleCloseDecision {
        let Some(slot) = self.slots.get_mut(label) else {
            return IdleCloseDecision::RejectStale;
        };
        if slot.active_generation != Some(generation) {
            return IdleCloseDecision::RejectStale;
        }
        if let Some(active_doc) = slot.active_document_id.as_deref()
            && document_id != Some(active_doc)
        {
            return IdleCloseDecision::RejectStale;
        }
        if slot.idle_close_inhibited || inhibit_seq.is_some_and(|seq| seq != slot.inhibit_seq) {
            return IdleCloseDecision::RejectInhibited;
        }
        if slot.phase != SlotPhase::Ready {
            return IdleCloseDecision::RejectNotReady;
        }
        if is_visible {
            return IdleCloseDecision::RejectVisible;
        }
        if !slot.pending_triggers.is_empty() {
            return IdleCloseDecision::RejectTriggerInFlight;
        }

        let count_mismatch = match completed_triggers {
            Some(done) => done != slot.emitted_triggers,
            None => slot.trigger_grace_until.is_some_and(|until| now < until),
        };
        if count_mismatch {
            return IdleCloseDecision::RejectTriggerInFlight;
        }

        slot.close_seq = slot.close_seq.saturating_add(1);
        let close_token = slot.close_seq;
        slot.phase = SlotPhase::Closing;
        slot.active_close = Some(ActiveClose {
            token: close_token,
            state: CloseAttemptState::Scheduled,
        });
        slot.trigger_grace_until = None;
        if let Some(tx) = close_waiter {
            self.pending_close_waiters
                .entry((label.clone(), generation))
                .or_default()
                .push(tx);
        }
        IdleCloseDecision::ApproveClose {
            generation,
            close_token,
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn decide_idle_close(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        is_visible: bool,
        completed_triggers: Option<u64>,
        document_id: Option<&str>,
        close_waiter: Option<oneshot::Sender<bool>>,
        now: Instant,
    ) -> IdleCloseDecision {
        self.decide_idle_close_with_inhibit_seq(
            label,
            generation,
            is_visible,
            completed_triggers,
            document_id,
            None,
            close_waiter,
            now,
        )
    }

    /// Atomically commits a scheduled idle-close attempt right before invoking `webview.destroy()`
    /// (or when marking an absent/replaced window as awaiting native `Destroyed`).
    /// Returns `false` if the timeout path already cancelled this unsubmitted attempt, ensuring a
    /// paused worker thread can NEVER destroy a reopened window.
    pub fn commit_close_destroy(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        close_token: u64,
    ) -> bool {
        let Some(slot) = self.slots.get_mut(label) else {
            return false;
        };
        if slot.active_generation != Some(generation)
            || slot.phase != SlotPhase::Closing
            || slot.handoff_claimed
        {
            return false;
        }
        match slot.active_close {
            Some(ref mut close)
                if close.token == close_token && close.state == CloseAttemptState::Scheduled =>
            {
                close.state = CloseAttemptState::DestroySubmitted;
                true
            }
            _ => false,
        }
    }

    /// Handles `request_idle_close` timeout:
    /// - If `close_token` has NOT yet been committed (`Scheduled`), cancels it atomically and
    ///   restores `Ready` / drains queued triggers so any paused worker later sees `commit_close_destroy() == false`.
    /// - If `close_token` was ALREADY submitted (`DestroySubmitted`), keeps `Closing` intact so
    ///   queued clicks remain reserved for the next generation instead of replaying onto a dying window.
    pub fn cancel_unsubmitted_close_on_timeout(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        close_token: u64,
        now: Instant,
    ) -> CloseTimeoutOutcome {
        self.prune_closed_close_waiters(label, generation);
        let Some(slot) = self.slots.get_mut(label) else {
            return CloseTimeoutOutcome::Stale;
        };
        if slot.active_generation != Some(generation)
            || slot.phase != SlotPhase::Closing
            || slot.handoff_claimed
        {
            return CloseTimeoutOutcome::Stale;
        }
        let Some(close) = slot.active_close else {
            return CloseTimeoutOutcome::Stale;
        };
        if close.token != close_token {
            return CloseTimeoutOutcome::Stale;
        }
        if close.state == CloseAttemptState::DestroySubmitted {
            return CloseTimeoutOutcome::AlreadySubmittedKeepClosing;
        }

        slot.active_close = None;
        if let Some(waiters) = self
            .pending_close_waiters
            .remove(&(label.clone(), generation))
        {
            for waiter in waiters {
                let _ = waiter.send(false);
            }
        }
        let batch = std::mem::take(&mut slot.pending_triggers);
        if batch.is_empty() {
            slot.phase = SlotPhase::Ready;
            CloseTimeoutOutcome::CancelledRestoredReady
        } else {
            slot.phase = SlotPhase::Draining;
            slot.emitted_triggers = slot.emitted_triggers.saturating_add(batch.len() as u64);
            slot.trigger_grace_until = Some(now + FALLBACK_TRIGGER_CLOSE_GRACE_PERIOD);
            CloseTimeoutOutcome::CancelledRestoredAndDrain {
                doc_epoch: slot.doc_epoch,
                document_id: slot.active_document_id.clone(),
                batch,
            }
        }
    }

    /// Reverts an approved `Closing` transition when HWND verification failed (`Scheduled`) or
    /// `webview.destroy()` explicitly returned `Err` (`DestroySubmitted`). Settles pending close
    /// waiters with `false` and returns any triggers queued during `Closing` for ordered draining.
    pub fn rollback_failed_close(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        close_token: u64,
        now: Instant,
    ) -> CloseRollbackOutcome {
        let Some(slot) = self.slots.get_mut(label) else {
            return CloseRollbackOutcome::Stale;
        };
        if slot.active_generation != Some(generation)
            || slot.phase != SlotPhase::Closing
            || slot.handoff_claimed
            || !slot
                .active_close
                .is_some_and(|close| close.token == close_token)
        {
            return CloseRollbackOutcome::Stale;
        }

        slot.active_close = None;
        if let Some(waiters) = self
            .pending_close_waiters
            .remove(&(label.clone(), generation))
        {
            for waiter in waiters {
                let _ = waiter.send(false);
            }
        }

        let batch = std::mem::take(&mut slot.pending_triggers);
        if batch.is_empty() {
            slot.phase = SlotPhase::Ready;
            CloseRollbackOutcome::RestoredReady
        } else {
            slot.phase = SlotPhase::Draining;
            slot.emitted_triggers = slot.emitted_triggers.saturating_add(batch.len() as u64);
            slot.trigger_grace_until = Some(now + FALLBACK_TRIGGER_CLOSE_GRACE_PERIOD);
            CloseRollbackOutcome::RestoredAndDrain {
                doc_epoch: slot.doc_epoch,
                document_id: slot.active_document_id.clone(),
                batch,
            }
        }
    }

    /// Settles close waiters for `(label, generation)` with `true` ONLY when native
    /// `WindowEvent::Destroyed` (or confirmed window absence) arrives—even if `suspend_all`
    /// or deployment removal already cleared the active slot earlier.
    pub fn confirm_native_destroyed(&mut self, label: &WidgetWebviewLabel, generation: u64) {
        if let Some(waiters) = self
            .pending_close_waiters
            .remove(&(label.clone(), generation))
        {
            for waiter in waiters {
                let _ = waiter.send(true);
            }
        }
    }

    /// Cleans up already-dropped close waiters (e.g. after timeout) so `pending_close_waiters`
    /// never accumulates stale entries if an OS destroy event never arrives.
    pub fn prune_closed_close_waiters(&mut self, label: &WidgetWebviewLabel, generation: u64) {
        let key = (label.clone(), generation);
        if let Some(waiters) = self.pending_close_waiters.get_mut(&key) {
            waiters.retain(|tx| !tx.is_closed());
            if waiters.is_empty() {
                self.pending_close_waiters.remove(&key);
            }
        }
    }

    /// Step 1 of destroyed handoff: acquires the single unique retirement lease for `generation`.
    pub fn begin_destroyed_handoff(&mut self, label: &WidgetWebviewLabel, generation: u64) -> bool {
        let Some(slot) = self.slots.get_mut(label) else {
            return false;
        };
        if slot.active_generation != Some(generation) || slot.handoff_claimed {
            return false;
        }
        slot.handoff_claimed = true;
        slot.phase = SlotPhase::Closing;
        slot.active_close = None;
        slot.trigger_grace_until = None;
        true
    }

    /// Step 2 of destroyed handoff, called strictly AFTER the old pod has been retired and
    /// dropped outside locks, and any replacement pod (`next_generation`) has been installed.
    pub fn finalize_destroyed_handoff(
        &mut self,
        label: &WidgetWebviewLabel,
        destroyed_generation: u64,
        destroyed_hwnd: Option<WindowHandle>,
        next_generation: Option<u64>,
        is_lazy: bool,
        game_mode_active: bool,
    ) -> DestroyHandoffOutcome {
        if let Some(hwnd) = destroyed_hwnd {
            self.clear_early_ready_for_hwnd(label, hwnd);
        }
        let Some(slot) = self.slots.get_mut(label) else {
            return DestroyHandoffOutcome::Stale;
        };
        if slot.active_generation != Some(destroyed_generation) || !slot.handoff_claimed {
            return DestroyHandoffOutcome::Stale;
        }

        let has_queued_triggers = !slot.pending_triggers.is_empty();
        let owner_hwnd = slot.pending_owner_hwnd;
        let should_respawn = !game_mode_active && (!is_lazy || has_queued_triggers);

        if let Some(next_gen) = next_generation {
            slot.active_generation = Some(next_gen);
            slot.phase = SlotPhase::Pending;
            slot.handoff_claimed = false;
            slot.active_close = None;
            slot.doc_epoch = slot.doc_epoch.saturating_add(1);
            slot.active_document_id = None;
            slot.emitted_triggers = 0;
            slot.trigger_grace_until = None;
            return DestroyHandoffOutcome::HandedOff {
                next_generation: next_gen,
                should_start: should_respawn,
            };
        }

        slot.active_generation = None;
        slot.phase = SlotPhase::Pending;
        slot.handoff_claimed = false;
        slot.active_close = None;
        slot.idle_close_inhibited = false;
        slot.inhibit_seq = 0;
        slot.doc_epoch = slot.doc_epoch.saturating_add(1);
        slot.active_document_id = None;
        slot.emitted_triggers = 0;
        slot.trigger_grace_until = None;

        if should_respawn && has_queued_triggers {
            DestroyHandoffOutcome::NeedsRuntimeInstance { owner_hwnd }
        } else {
            self.slots.remove(label);
            DestroyHandoffOutcome::Retired
        }
    }

    /// Cancels a slot ONLY when it still tracks `generation`.
    /// Deliberately leaves any `pending_close_waiters` untouched so they ONLY settle `true`
    /// when native `WindowEvent::Destroyed` confirms actual OS destruction.
    pub fn cancel_generation(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        hwnd: Option<WindowHandle>,
    ) {
        if let Some(hwnd) = hwnd {
            self.clear_early_ready_for_hwnd(label, hwnd);
        }
        let should_remove = self
            .slots
            .get(label)
            .is_some_and(|slot| slot.active_generation == Some(generation));
        if should_remove {
            self.slots.remove(label);
        }
    }

    /// Cancels a slot ONLY when it matches `generation` and is still unstarted (`Pending`),
    /// preventing a stale invalid-target snapshot from deleting a newly reconnected G2 Pending.
    pub fn cancel_generation_if_unstarted(&mut self, label: &WidgetWebviewLabel, generation: u64) {
        let should_remove = self.slots.get(label).is_some_and(|slot| {
            slot.active_generation == Some(generation)
                && slot.phase == SlotPhase::Pending
                && !slot.handoff_claimed
        });
        if should_remove {
            self.slots.remove(label);
        }
    }

    /// Removes slot state for a specific widget generation if still active and without queued
    /// triggers (e.g. monitor disconnected).
    pub fn prune_if_generation_idle(
        &mut self,
        label: &WidgetWebviewLabel,
        generation: u64,
        hwnd: Option<WindowHandle>,
    ) {
        if let Some(hwnd) = hwnd {
            self.clear_early_ready_for_hwnd(label, hwnd);
        }
        let should_remove = self.slots.get(label).is_some_and(|slot| {
            slot.active_generation == Some(generation)
                && slot.phase != SlotPhase::Closing
                && !slot.handoff_claimed
                && slot.pending_triggers.is_empty()
        });
        if should_remove {
            self.slots.remove(label);
        }
    }

    /// Removes an empty slot that never acquired an active pod.
    pub fn prune_if_inactive(&mut self, label: &WidgetWebviewLabel) {
        let should_remove = self.slots.get(label).is_some_and(|slot| {
            slot.active_generation.is_none() && slot.pending_triggers.is_empty()
        });
        if should_remove {
            self.slots.remove(label);
        }
    }

    /// Advances suspend epoch and clears all tracked slot state (used by `suspend_all()`).
    /// Deliberately leaves `pending_close_waiters` pending until native `WindowEvent::Destroyed`
    /// actually confirms OS window destruction (never falsely settles `true` on Wry enqueue).
    pub fn clear_all_for_suspend(&mut self, new_suspend_epoch: u64) {
        self.suspend_epoch = new_suspend_epoch;
        self.slots.clear();
        self.early_ready_hwnds.clear();
    }
}

#[derive(Debug)]
struct EarlyReady {
    generation: u64,
    doc_epoch: u64,
    document_id: Option<String>,
    _received_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseAttemptState {
    Scheduled,
    DestroySubmitted,
}

#[derive(Debug, Clone, Copy)]
struct ActiveClose {
    token: u64,
    state: CloseAttemptState,
}

#[derive(Debug, Default)]
struct SlotState {
    active_generation: Option<u64>,
    phase: SlotPhase,
    handoff_claimed: bool,
    close_seq: u64,
    active_close: Option<ActiveClose>,
    idle_close_inhibited: bool,
    inhibit_seq: u64,
    doc_epoch: u64,
    active_document_id: Option<String>,
    emitted_triggers: u64,
    trigger_grace_until: Option<Instant>,
    pending_triggers: Vec<WidgetTriggerPayload>,
    pending_owner_hwnd: Option<WindowHandle>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum SlotPhase {
    #[default]
    Pending,
    Running,
    Draining,
    DismissPending,
    Ready,
    Closing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterPodOutcome {
    Registered { has_pending_triggers: bool },
    Ignored,
}

#[derive(Debug)]
pub enum ReadyDrainOutcome {
    Stale,
    ReadyImmediately,
    DrainBatch {
        doc_epoch: u64,
        document_id: Option<String>,
        batch: Vec<WidgetTriggerPayload>,
    },
}

#[derive(Debug)]
pub enum DrainContinueOutcome {
    Dismiss,
    Stale,
    More {
        document_id: Option<String>,
        batch: Vec<WidgetTriggerPayload>,
    },
    Finished,
}

#[derive(Debug)]
pub enum ExistingTriggerDecision {
    RejectedSuspended,
    Decided(TriggerDecision),
    NoActiveSlot { payload: WidgetTriggerPayload },
}

#[derive(Debug)]
pub enum TriggerDecision {
    RejectedSuspended,
    Drain {
        generation: u64,
        doc_epoch: u64,
        document_id: Option<String>,
        batch: Vec<WidgetTriggerPayload>,
    },
    QueuedWhileDraining,
    QueuedForNextGeneration,
    QueuedWhileStarting,
    QueuedStartNeeded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleCloseDecision {
    ApproveClose { generation: u64, close_token: u64 },
    RejectStale,
    RejectInhibited,
    RejectNotReady,
    RejectVisible,
    RejectTriggerInFlight,
}

#[derive(Debug)]
pub enum SetInhibitOutcome {
    Granted,
    IgnoredStale,
    Rejected,
    GrantedCancelledCloseAndDrain {
        doc_epoch: u64,
        document_id: Option<String>,
        batch: Vec<WidgetTriggerPayload>,
    },
}

#[derive(Debug)]
pub enum CloseTimeoutOutcome {
    Stale,
    AlreadySubmittedKeepClosing,
    CancelledRestoredReady,
    CancelledRestoredAndDrain {
        doc_epoch: u64,
        document_id: Option<String>,
        batch: Vec<WidgetTriggerPayload>,
    },
}

#[derive(Debug)]
pub enum CloseRollbackOutcome {
    Stale,
    RestoredReady,
    RestoredAndDrain {
        doc_epoch: u64,
        document_id: Option<String>,
        batch: Vec<WidgetTriggerPayload>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestroyHandoffOutcome {
    Stale,
    HandedOff {
        next_generation: u64,
        should_start: bool,
    },
    NeedsRuntimeInstance {
        owner_hwnd: Option<WindowHandle>,
    },
    Retired,
}

fn decide_on_slot(
    slot: &mut SlotState,
    generation: u64,
    payload: WidgetTriggerPayload,
    now: Instant,
) -> TriggerDecision {
    match slot.phase {
        SlotPhase::Ready => {
            // Claim the drain before releasing the lock so another monitor's dismiss
            // cannot overtake the first trigger in the gap before webview.eval().
            enqueue_trigger(&mut slot.pending_triggers, payload);
            let batch = std::mem::take(&mut slot.pending_triggers);
            slot.phase = SlotPhase::Draining;
            slot.emitted_triggers = slot.emitted_triggers.saturating_add(batch.len() as u64);
            slot.trigger_grace_until = Some(now + FALLBACK_TRIGGER_CLOSE_GRACE_PERIOD);
            TriggerDecision::Drain {
                generation,
                doc_epoch: slot.doc_epoch,
                document_id: slot.active_document_id.clone(),
                batch,
            }
        }
        SlotPhase::Draining | SlotPhase::DismissPending => {
            enqueue_trigger(&mut slot.pending_triggers, payload);
            TriggerDecision::QueuedWhileDraining
        }
        SlotPhase::Closing => {
            enqueue_trigger(&mut slot.pending_triggers, payload);
            TriggerDecision::QueuedForNextGeneration
        }
        SlotPhase::Running => {
            enqueue_trigger(&mut slot.pending_triggers, payload);
            TriggerDecision::QueuedWhileStarting
        }
        SlotPhase::Pending => {
            enqueue_trigger(&mut slot.pending_triggers, payload);
            TriggerDecision::QueuedStartNeeded
        }
    }
}

fn enqueue_trigger(queue: &mut Vec<WidgetTriggerPayload>, payload: WidgetTriggerPayload) {
    let is_hover = payload.source == Some(TriggerSource::Hover);
    if is_hover
        && queue
            .last()
            .is_some_and(|last| last.source == Some(TriggerSource::Hover))
    {
        if let Some(last) = queue.last_mut() {
            *last = payload;
        }
        return;
    }

    if queue.len() >= MAX_PENDING_TRIGGERS_PER_LABEL {
        log::warn!(
            "Dropping overflow trigger for {} (queue len={})",
            payload.id,
            queue.len()
        );
        return;
    }
    queue.push(payload);
}

#[cfg(test)]
mod tests {
    use super::*;
    use seelen_core::resource::WidgetId;
    use uuid::Uuid;

    fn calendar_label() -> WidgetWebviewLabel {
        WidgetWebviewLabel::new(&WidgetId::from("@seelen/calendar-popup"), None, None)
    }

    fn runtime_context_menu_label(id: Uuid) -> WidgetWebviewLabel {
        WidgetWebviewLabel::new(&WidgetId::from("@seelen/context-menu"), None, Some(&id))
    }

    fn click_payload(x: i32) -> WidgetTriggerPayload {
        let mut payload = WidgetTriggerPayload::new("@seelen/calendar-popup".into());
        payload.source = Some(TriggerSource::Click);
        payload.desired_position = Some(seelen_core::Point { x, y: 40 });
        payload
    }

    fn hover_payload(x: i32) -> WidgetTriggerPayload {
        let mut payload = WidgetTriggerPayload::new("@seelen/calendar-popup".into());
        payload.source = Some(TriggerSource::Hover);
        payload.desired_position = Some(seelen_core::Point { x, y: 40 });
        payload
    }

    #[test]
    fn dismiss_cancels_cold_preview_and_orders_reopens_after_active_drain() {
        let mut arbiter = PodLifecycleArbiter::new();
        let label = calendar_label();
        let now = Instant::now();
        let generation = allocate_pod_generation();
        assert!(arbiter.dismiss(&label).is_none());
        assert!(arbiter.slots.is_empty());
        arbiter.register_pod(&label, generation, None);
        arbiter.decide_trigger(&label, hover_payload(1), None, 0, now);
        assert!(arbiter.dismiss(&label).is_none());
        assert!(matches!(
            arbiter.begin_ready_drain(&label, generation, Some("doc".into()), now),
            ReadyDrainOutcome::ReadyImmediately
        ));
        let (g, epoch, doc) = arbiter.dismiss(&label).unwrap();
        assert_eq!((g, doc.as_deref()), (generation, Some("doc")));
        assert!(matches!(
            arbiter.continue_or_finish_drain(&label, g, epoch, now),
            DrainContinueOutcome::Dismiss
        ));
        arbiter.decide_trigger(&label, click_payload(2), None, 0, now);
        assert!(arbiter.dismiss(&label).is_none());
        arbiter.decide_trigger(&label, click_payload(3), None, 0, now);
        assert!(matches!(
            arbiter.continue_or_finish_drain(&label, g, epoch, now),
            DrainContinueOutcome::Dismiss
        ));
        let DrainContinueOutcome::More { batch, .. } =
            arbiter.continue_or_finish_drain(&label, g, epoch, now)
        else {
            panic!("expected reopen")
        };
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].desired_position.as_ref().unwrap().x, 3);
        assert_eq!(arbiter.slots[&label].emitted_triggers, 1);
        assert!(arbiter.dismiss(&label).is_none());
        assert!(arbiter.abort_drain_requeue(&label, g, epoch, batch));
        assert!(matches!(
            arbiter.continue_or_finish_drain(&label, g, epoch, now),
            DrainContinueOutcome::Dismiss
        ));
        assert!(matches!(
            arbiter.continue_or_finish_drain(&label, g, epoch, now),
            DrainContinueOutcome::Finished
        ));
        assert_eq!(arbiter.slots[&label].emitted_triggers, 0);
    }

    #[test]
    fn another_monitor_cannot_dismiss_a_ready_preview_before_its_claimed_trigger() {
        let mut arbiter = PodLifecycleArbiter::new();
        let label = calendar_label();
        let now = Instant::now();
        let g = allocate_pod_generation();
        arbiter.register_pod(&label, g, None);
        arbiter.begin_ready_drain(&label, g, None, now);
        let TriggerDecision::Drain { doc_epoch, .. } =
            arbiter.decide_trigger(&label, hover_payload(10), None, 0, now)
        else {
            panic!("expected ready trigger")
        };
        assert!(arbiter.dismiss(&label).is_none());
        assert!(matches!(
            arbiter.continue_or_finish_drain(&label, g, doc_epoch, now),
            DrainContinueOutcome::Dismiss
        ));
        assert!(matches!(
            arbiter.continue_or_finish_drain(&label, g, doc_epoch, now),
            DrainContinueOutcome::Finished
        ));
    }

    #[test]
    fn unregistered_pod_cannot_claim_start_so_registering_thread_exclusively_starts_first_click() {
        let mut arbiter = PodLifecycleArbiter::new();
        let label = calendar_label();
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();

        // First-click arrives before reconcile finishes `register_pod(g1)`.
        assert!(matches!(
            arbiter.decide_trigger(&label, click_payload(11), None, 0, t0),
            TriggerDecision::QueuedStartNeeded
        ));

        // First-click thread tries to claim start BEFORE `register_pod(g1)`: rejected cleanly
        // without ever mutating pod status to Creating!
        assert!(!arbiter.claim_start_for_generation(&label, g1, 0));

        // Registering thread publishes g1, sees `has_pending_triggers = true`, and exclusively wins start claim.
        assert_eq!(
            arbiter.register_pod(&label, g1, None),
            RegisterPodOutcome::Registered {
                has_pending_triggers: true
            }
        );
        assert!(arbiter.claim_start_for_generation(&label, g1, 0));
        // Any second racer loses exclusively.
        assert!(!arbiter.claim_start_for_generation(&label, g1, 0));
    }

    #[test]
    fn atomic_ready_with_document_prevents_double_reset_and_unscoped_drain() {
        let mut arbiter = PodLifecycleArbiter::new();
        let label = calendar_label();
        let hwnd = WindowHandle::from(202_isize);
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();

        arbiter.register_pod(&label, g1, None);
        assert!(arbiter.claim_start_for_generation(&label, g1, 0));
        arbiter.decide_trigger(&label, click_payload(10), None, 0, t0);

        // Pre-commit early Ready carries `doc-a` atomically and activates under one single lock.
        assert!(arbiter.record_early_ready(&label, hwnd, Some("doc-a".to_string()), t0));
        let old_epoch = match arbiter.consume_early_ready_and_begin_drain(&label, g1, hwnd, t0) {
            Some(ReadyDrainOutcome::DrainBatch {
                doc_epoch,
                document_id,
                batch,
            }) => {
                assert_eq!(document_id.as_deref(), Some("doc-a"));
                assert_eq!(batch.len(), 1);
                doc_epoch
            }
            other => panic!("expected Some(DrainBatch), got {other:?}"),
        };

        // Self-reload mid-drain publishes `doc-b` + Ready + count reset in ONE atomic call.
        assert!(matches!(
            arbiter.begin_ready_drain(&label, g1, Some("doc-b".to_string()), t0),
            ReadyDrainOutcome::ReadyImmediately
        ));
        assert!(matches!(
            arbiter.continue_or_finish_drain(&label, g1, old_epoch, t0),
            DrainContinueOutcome::Stale
        ));

        // Stale doc-a close rejected; overshot count (5 != 0) rejected; exact (doc-b, 0) approved.
        assert_eq!(
            arbiter.decide_idle_close(&label, g1, false, Some(0), Some("doc-a"), None, t0),
            IdleCloseDecision::RejectStale
        );
        assert_eq!(
            arbiter.decide_idle_close(&label, g1, false, Some(5), Some("doc-b"), None, t0),
            IdleCloseDecision::RejectTriggerInFlight
        );
        assert!(matches!(
            arbiter.decide_idle_close(&label, g1, false, Some(0), Some("doc-b"), None, t0),
            IdleCloseDecision::ApproveClose { generation, .. } if generation == g1
        ));
    }

    #[test]
    fn stale_early_ready_doc_a_cannot_overwrite_already_activated_doc_b() {
        let mut arbiter = PodLifecycleArbiter::new();
        let label = calendar_label();
        let hwnd = WindowHandle::from(303_isize);
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();

        arbiter.register_pod(&label, g1, None);
        assert!(arbiter.claim_start_for_generation(&label, g1, 0));
        assert!(arbiter.record_early_ready(&label, hwnd, Some("doc-a".to_string()), t0));

        // Reloaded doc-B activates first before doc-A's buffered early Ready is consumed.
        assert!(matches!(
            arbiter.begin_ready_drain(&label, g1, Some("doc-b".to_string()), t0),
            ReadyDrainOutcome::ReadyImmediately
        ));
        let ExistingTriggerDecision::Decided(TriggerDecision::Drain {
            document_id,
            doc_epoch,
            ..
        }) = arbiter.decide_trigger_if_existing(&label, click_payload(12), None, 0, t0)
        else {
            panic!("expected ready trigger")
        };
        assert_eq!(document_id.as_deref(), Some("doc-b"));
        assert!(matches!(
            arbiter.continue_or_finish_drain(&label, g1, doc_epoch, t0),
            DrainContinueOutcome::Finished
        ));

        // Atomic early-Ready consumer sees doc-B already moved slot out of Running / advanced doc_epoch:
        // discards doc-A without touching doc-B's document_id or emitted count (=1).
        assert!(
            arbiter
                .consume_early_ready_and_begin_drain(&label, g1, hwnd, t0)
                .is_none()
        );
        assert_eq!(
            arbiter.decide_idle_close(&label, g1, false, Some(0), Some("doc-a"), None, t0),
            IdleCloseDecision::RejectStale
        );
        assert_eq!(
            arbiter.decide_idle_close(&label, g1, false, Some(0), Some("doc-b"), None, t0),
            IdleCloseDecision::RejectTriggerInFlight
        );
        assert!(matches!(
            arbiter.decide_idle_close(&label, g1, false, Some(1), Some("doc-b"), None, t0),
            IdleCloseDecision::ApproveClose { generation, .. } if generation == g1
        ));
    }

    #[test]
    fn close_waiter_settles_true_only_after_native_destroyed_even_across_suspend_or_cancel() {
        let mut arbiter = PodLifecycleArbiter::new();
        let label = calendar_label();
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();
        let (tx, mut rx) = oneshot::channel();

        arbiter.register_pod(&label, g1, None);
        assert!(arbiter.claim_start_for_generation(&label, g1, 0));
        arbiter.begin_ready_drain(&label, g1, Some("doc-1".to_string()), t0);
        assert!(matches!(
            arbiter.decide_idle_close(&label, g1, false, Some(0), Some("doc-1"), Some(tx), t0),
            IdleCloseDecision::ApproveClose { generation, .. } if generation == g1
        ));

        // Even after `clear_all_for_suspend` (which only enqueues Wry destroy on Drop),
        // the waiter MUST stay pending (never prematurely `true`).
        arbiter.clear_all_for_suspend(1);
        assert!(rx.try_recv().is_err());

        // Only when native `WindowEvent::Destroyed` confirms destruction does waiter settle `true`.
        arbiter.confirm_native_destroyed(&label, g1);
        assert_eq!(rx.try_recv().ok(), Some(true));

        // Same invariant holds for `cancel_generation` (deployment removal/disable):
        let g2 = allocate_pod_generation();
        let (tx2, mut rx2) = oneshot::channel();
        arbiter.register_pod(&label, g2, None);
        assert!(arbiter.claim_start_for_generation(&label, g2, 1));
        arbiter.begin_ready_drain(&label, g2, Some("doc-2".to_string()), t0);
        assert!(matches!(
            arbiter.decide_idle_close(&label, g2, false, Some(0), Some("doc-2"), Some(tx2), t0),
            IdleCloseDecision::ApproveClose { generation, .. } if generation == g2
        ));
        arbiter.cancel_generation(&label, g2, None);
        assert!(rx2.try_recv().is_err());
        arbiter.confirm_native_destroyed(&label, g2);
        assert_eq!(rx2.try_recv().ok(), Some(true));
    }

    #[test]
    fn timeout_cancels_unsubmitted_close_so_paused_worker_cannot_destroy_reopened_window() {
        let mut arbiter = PodLifecycleArbiter::new();
        let label = calendar_label();
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();
        let (tx, mut rx) = oneshot::channel();

        arbiter.register_pod(&label, g1, None);
        assert!(arbiter.claim_start_for_generation(&label, g1, 0));
        arbiter.begin_ready_drain(&label, g1, Some("doc-1".to_string()), t0);
        let close_token = match arbiter.decide_idle_close(
            &label,
            g1,
            false,
            Some(0),
            Some("doc-1"),
            Some(tx),
            t0,
        ) {
            IdleCloseDecision::ApproveClose {
                generation,
                close_token,
            } => {
                assert_eq!(generation, g1);
                close_token
            }
            other => panic!("expected ApproveClose, got {other:?}"),
        };

        // User clicks while close worker is paused before `commit_close_destroy`.
        assert!(matches!(
            arbiter.decide_trigger_if_existing(&label, click_payload(77), None, 0, t0),
            ExistingTriggerDecision::Decided(TriggerDecision::QueuedForNextGeneration)
        ));

        // 5s timeout fires BEFORE worker committed destroy: cancels close & replays click on g1.
        match arbiter.cancel_unsubmitted_close_on_timeout(&label, g1, close_token, t0) {
            CloseTimeoutOutcome::CancelledRestoredAndDrain {
                doc_epoch, batch, ..
            } => {
                assert_eq!(batch.len(), 1);
                assert_eq!(batch[0].desired_position.as_ref().unwrap().x, 77);
                assert!(matches!(
                    arbiter.continue_or_finish_drain(&label, g1, doc_epoch, t0),
                    DrainContinueOutcome::Finished
                ));
            }
            other => panic!("expected CancelledRestoredAndDrain, got {other:?}"),
        }
        assert_eq!(rx.try_recv().ok(), Some(false));

        // Paused worker wakes up after 6s and tries to commit destroy: MUST be rejected so it
        // never calls `webview.destroy()` on the reopened window!
        assert!(!arbiter.commit_close_destroy(&label, g1, close_token));
    }

    #[test]
    fn timeout_after_destroy_submitted_keeps_closing_and_preserves_queued_clicks_for_next_gen() {
        let mut arbiter = PodLifecycleArbiter::new();
        let label = calendar_label();
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();
        let g2 = allocate_pod_generation();

        arbiter.register_pod(&label, g1, None);
        assert!(arbiter.claim_start_for_generation(&label, g1, 0));
        arbiter.begin_ready_drain(&label, g1, Some("doc-1".to_string()), t0);
        let close_token =
            match arbiter.decide_idle_close(&label, g1, false, Some(0), Some("doc-1"), None, t0) {
                IdleCloseDecision::ApproveClose { close_token, .. } => close_token,
                other => panic!("expected ApproveClose, got {other:?}"),
            };

        // Worker commits `webview.destroy()` first.
        assert!(arbiter.commit_close_destroy(&label, g1, close_token));
        // User clicks while Wry is slowly destroying g1.
        assert!(matches!(
            arbiter.decide_trigger_if_existing(&label, click_payload(99), None, 0, t0),
            ExistingTriggerDecision::Decided(TriggerDecision::QueuedForNextGeneration)
        ));

        // Timeout fires while destroy is already submitted: MUST NOT roll back to Ready or replay on dying g1.
        assert!(matches!(
            arbiter.cancel_unsubmitted_close_on_timeout(&label, g1, close_token, t0),
            CloseTimeoutOutcome::AlreadySubmittedKeepClosing
        ));

        // When native Destroyed finally arrives, queued click hands off intact to g2.
        assert!(arbiter.begin_destroyed_handoff(&label, g1));
        assert_eq!(
            arbiter.finalize_destroyed_handoff(&label, g1, None, Some(g2), true, false),
            DestroyHandoffOutcome::HandedOff {
                next_generation: g2,
                should_start: true,
            }
        );
        assert!(arbiter.claim_start_for_generation(&label, g2, 0));
        match arbiter.begin_ready_drain(&label, g2, Some("doc-2".to_string()), t0) {
            ReadyDrainOutcome::DrainBatch { batch, .. } => {
                assert_eq!(batch.len(), 1);
                assert_eq!(batch[0].desired_position.as_ref().unwrap().x, 99);
            }
            other => panic!("expected DrainBatch on g2, got {other:?}"),
        }
    }

    #[test]
    fn g1_delayed_failure_or_orphan_cleanup_cannot_wipe_g2_buffered_early_ready() {
        let mut arbiter = PodLifecycleArbiter::new();
        let label = calendar_label();
        let hwnd_g1 = WindowHandle::from(101_isize);
        let hwnd_g2 = WindowHandle::from(202_isize);
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();
        let g2 = allocate_pod_generation();

        arbiter.register_pod(&label, g2, None);
        assert!(arbiter.claim_start_for_generation(&label, g2, 0));
        assert!(arbiter.record_early_ready(&label, hwnd_g2, Some("doc-g2".to_string()), t0));

        arbiter.mark_creation_failed(&label, g1, Some(hwnd_g1));
        arbiter.mark_creation_failed(&label, g1, None);
        arbiter.clear_early_ready_for_hwnd(&label, hwnd_g1);

        assert!(matches!(
            arbiter.consume_early_ready_and_begin_drain(&label, g2, hwnd_g2, t0),
            Some(ReadyDrainOutcome::ReadyImmediately)
        ));
        assert!(matches!(
            arbiter.decide_idle_close(&label, g2, false, Some(0), Some("doc-g2"), None, t0),
            IdleCloseDecision::ApproveClose { generation, .. } if generation == g2
        ));
    }

    #[test]
    fn rollback_failed_close_settles_waiter_false_and_releases_traced_mutex_before_draining() {
        let mutex = TracedMutex::new(PodLifecycleArbiter::new());
        let label = calendar_label();
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();
        let (tx, mut rx) = oneshot::channel();

        let close_token = {
            let mut a = mutex.lock();
            a.register_pod(&label, g1, None);
            assert!(a.claim_start_for_generation(&label, g1, 0));
            assert!(matches!(
                a.begin_ready_drain(&label, g1, None, t0),
                ReadyDrainOutcome::ReadyImmediately
            ));
            let token = match a.decide_idle_close(&label, g1, false, Some(0), None, Some(tx), t0) {
                IdleCloseDecision::ApproveClose {
                    generation,
                    close_token,
                } => {
                    assert_eq!(generation, g1);
                    close_token
                }
                other => panic!("expected ApproveClose, got {other:?}"),
            };
            assert!(a.commit_close_destroy(&label, g1, token));
            assert!(matches!(
                a.decide_trigger(&label, click_payload(88), None, 0, t0),
                TriggerDecision::QueuedForNextGeneration
            ));
            token
        };

        let outcome = mutex
            .lock()
            .rollback_failed_close(&label, g1, close_token, t0);
        assert_eq!(rx.try_recv().ok(), Some(false));
        match outcome {
            CloseRollbackOutcome::RestoredAndDrain {
                doc_epoch, batch, ..
            } => {
                assert_eq!(batch.len(), 1);
                assert_eq!(batch[0].desired_position.as_ref().unwrap().x, 88);
                assert!(matches!(
                    mutex
                        .lock()
                        .continue_or_finish_drain(&label, g1, doc_epoch, t0),
                    DrainContinueOutcome::Finished
                ));
            }
            other => panic!("expected RestoredAndDrain, got {other:?}"),
        }
    }

    #[test]
    fn next_click_after_aborted_drain_cannot_overtake_unsent_queue() {
        let mut arbiter = PodLifecycleArbiter::new();
        let label = calendar_label();
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();

        arbiter.register_pod(&label, g1, None);
        assert!(arbiter.claim_start_for_generation(&label, g1, 0));
        arbiter.decide_trigger(&label, click_payload(10), None, 0, t0);
        arbiter.decide_trigger(&label, click_payload(20), None, 0, t0);
        arbiter.decide_trigger(&label, click_payload(30), None, 0, t0);

        let (doc_epoch, batch) = match arbiter.begin_ready_drain(&label, g1, None, t0) {
            ReadyDrainOutcome::DrainBatch {
                doc_epoch, batch, ..
            } => (doc_epoch, batch),
            other => panic!("expected DrainBatch, got {other:?}"),
        };
        let unsent = batch.into_iter().skip(1).collect();
        arbiter.abort_drain_requeue(&label, g1, doc_epoch, unsent);

        match arbiter.decide_trigger_if_existing(&label, click_payload(40), None, 0, t0) {
            ExistingTriggerDecision::Decided(TriggerDecision::Drain {
                generation,
                doc_epoch: retry_epoch,
                batch,
                ..
            }) => {
                assert_eq!(generation, g1);
                let xs: Vec<i32> = batch
                    .iter()
                    .map(|p| p.desired_position.as_ref().unwrap().x)
                    .collect();
                assert_eq!(xs, vec![20, 30, 40]);
                assert!(matches!(
                    arbiter.continue_or_finish_drain(&label, g1, retry_epoch, t0),
                    DrainContinueOutcome::Finished
                ));
            }
            other => panic!("expected Drain [20, 30, 40], got {other:?}"),
        }
    }

    #[test]
    fn runtime_multiple_instance_retrigger_during_closing_preserves_owner_hwnd() {
        let mut arbiter = PodLifecycleArbiter::new();
        let id = Uuid::new_v4();
        let label = runtime_context_menu_label(id);
        let owner = WindowHandle::from(12345_isize);
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();

        arbiter.register_pod(&label, g1, Some(owner));
        assert!(arbiter.claim_start_for_generation(&label, g1, 0));
        arbiter.begin_ready_drain(&label, g1, None, t0);
        assert!(matches!(
            arbiter.decide_idle_close(&label, g1, false, Some(0), None, None, t0),
            IdleCloseDecision::ApproveClose { generation, .. } if generation == g1
        ));

        let mut payload = WidgetTriggerPayload::new("@seelen/context-menu".into());
        payload.instance_id = Some(id);
        assert!(matches!(
            arbiter.decide_trigger_if_existing(&label, payload, Some(owner), 0, t0),
            ExistingTriggerDecision::Decided(TriggerDecision::QueuedForNextGeneration)
        ));

        assert!(arbiter.begin_destroyed_handoff(&label, g1));
        assert_eq!(
            arbiter.finalize_destroyed_handoff(&label, g1, None, None, true, false),
            DestroyHandoffOutcome::NeedsRuntimeInstance {
                owner_hwnd: Some(owner),
            }
        );
    }

    #[test]
    fn stale_suspend_epoch_rejected_and_hover_coalesces_latest() {
        let mut arbiter = PodLifecycleArbiter::new();
        let label = calendar_label();
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();

        arbiter.register_pod(&label, g1, None);
        assert!(arbiter.claim_start_for_generation(&label, g1, 0));
        arbiter.begin_ready_drain(&label, g1, None, t0);

        arbiter.clear_all_for_suspend(1);
        let g2 = allocate_pod_generation();
        arbiter.register_pod(&label, g2, None);
        assert!(matches!(
            arbiter.decide_trigger_if_existing(&label, click_payload(1), None, 0, t0),
            ExistingTriggerDecision::RejectedSuspended
        ));

        assert!(arbiter.claim_start_for_generation(&label, g2, 1));
        arbiter.decide_trigger(&label, hover_payload(10), None, 1, t0);
        arbiter.decide_trigger(&label, hover_payload(30), None, 1, t0);
        let hbatch = match arbiter.begin_ready_drain(&label, g2, None, t0) {
            ReadyDrainOutcome::DrainBatch { batch, .. } => batch,
            other => panic!("expected DrainBatch, got {other:?}"),
        };
        assert_eq!(hbatch.len(), 1);
        assert_eq!(hbatch[0].desired_position.as_ref().unwrap().x, 30);
    }

    #[test]
    fn inhibit_arbitrates_atomically_against_scheduled_and_submitted_idle_close() {
        let mut arbiter = PodLifecycleArbiter::new();
        let label = calendar_label();
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();

        arbiter.register_pod(&label, g1, None);
        assert!(arbiter.claim_start_for_generation(&label, g1, 0));
        arbiter.begin_ready_drain(&label, g1, Some("doc-1".to_string()), t0);

        // 1. Inhibiting before decide_idle_close rejects close (and stale seq is also rejected).
        assert!(matches!(
            arbiter.set_idle_close_inhibited(&label, g1, "doc-1", true, 1, t0),
            SetInhibitOutcome::Granted
        ));
        assert_eq!(
            arbiter.decide_idle_close_with_inhibit_seq(
                &label,
                g1,
                false,
                Some(0),
                Some("doc-1"),
                Some(0),
                None,
                t0,
            ),
            IdleCloseDecision::RejectInhibited
        );
        // Releasing updates seq to 2; close with stale seq=0 still rejected, seq=2 approved.
        assert!(matches!(
            arbiter.set_idle_close_inhibited(&label, g1, "doc-1", false, 2, t0),
            SetInhibitOutcome::Granted
        ));
        // Out-of-order older seq=1 cannot re-inhibit (handler maps IgnoredStale to false).
        assert!(matches!(
            arbiter.set_idle_close_inhibited(&label, g1, "doc-1", true, 1, t0),
            SetInhibitOutcome::IgnoredStale
        ));
        // Wrong document_id or pre-Ready unregistered document is Rejected (handler returns false).
        assert!(matches!(
            arbiter.set_idle_close_inhibited(&label, g1, "doc-other", true, 99, t0),
            SetInhibitOutcome::Rejected
        ));
        assert_eq!(
            arbiter.decide_idle_close_with_inhibit_seq(
                &label,
                g1,
                false,
                Some(0),
                Some("doc-1"),
                Some(0),
                None,
                t0,
            ),
            IdleCloseDecision::RejectInhibited
        );

        // 2. Inhibiting AFTER decide_idle_close (Scheduled) but BEFORE commit_close_destroy cancels
        //    the unsubmitted close atomically so worker's commit_close_destroy returns false!
        let (tx, mut rx) = oneshot::channel();
        let close_token = match arbiter.decide_idle_close_with_inhibit_seq(
            &label,
            g1,
            false,
            Some(0),
            Some("doc-1"),
            Some(2),
            Some(tx),
            t0,
        ) {
            IdleCloseDecision::ApproveClose { close_token, .. } => close_token,
            other => panic!("expected ApproveClose, got {other:?}"),
        };
        assert!(matches!(
            arbiter.set_idle_close_inhibited(&label, g1, "doc-1", true, 3, t0),
            SetInhibitOutcome::Granted
        ));
        assert_eq!(rx.try_recv().ok(), Some(false));
        assert!(!arbiter.commit_close_destroy(&label, g1, close_token));

        // 3. Once commit_close_destroy has committed DestroySubmitted, acquiring a lease MUST be rejected!
        assert!(matches!(
            arbiter.set_idle_close_inhibited(&label, g1, "doc-1", false, 4, t0),
            SetInhibitOutcome::Granted
        ));
        let close_token_2 = match arbiter.decide_idle_close_with_inhibit_seq(
            &label,
            g1,
            false,
            Some(0),
            Some("doc-1"),
            Some(4),
            None,
            t0,
        ) {
            IdleCloseDecision::ApproveClose { close_token, .. } => close_token,
            other => panic!("expected ApproveClose, got {other:?}"),
        };
        assert!(arbiter.commit_close_destroy(&label, g1, close_token_2));
        assert!(matches!(
            arbiter.set_idle_close_inhibited(&label, g1, "doc-1", true, 5, t0),
            SetInhibitOutcome::Rejected
        ));
    }
}
