pub mod cli;
pub mod lifecycle;
pub mod loader;
pub mod manager;
pub mod permissions;
pub mod popups;
pub mod recovery;
pub mod task_switcher;
pub mod toolbar;
pub mod wallpaper_manager;
pub mod webview;
pub mod weg;
pub mod window_manager;

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use seelen_core::{
    Rect,
    handlers::SeelenEvent,
    resource::{ResourceId, WidgetId},
    state::{
        Alignment, WidgetDebugInfo, WidgetInstanceMode, WidgetStatus, WidgetTriggerPayload,
        context_menu::ContextMenu, dialog::Dialog,
    },
    system_state::{AppBarEdge, MonitorId, WindowHandle, WindowIdentity, ZOrder},
};
use tauri::Manager;

use crate::{
    app::{emit_to_webviews, get_app_handle},
    error::Result,
    platform::{cursor, shell},
    resources::RESOURCES,
    state::FULL_STATE,
    system_modules::monitors::MonitorManager,
    utils::{atomic_write_file, constants::SEELEN_COMMON},
    widgets::{
        lifecycle::{
            CloseRollbackOutcome, CloseTimeoutOutcome, DrainContinueOutcome,
            ExistingTriggerDecision, IdleCloseDecision, ReadyDrainOutcome, SetInhibitOutcome,
            TriggerDecision, WIDGET_LIFECYCLE,
        },
        manager::{GAME_MODE_ACTIVE, WIDGET_MANAGER, schedule_taskbar_popup_prewarm},
        webview::WidgetWebviewLabel,
    },
};

/// Ensures the ids needed to address a widget instance are present, according to its instance mode.
fn validate_instance_args(
    mode: &WidgetInstanceMode,
    monitor_id: Option<&MonitorId>,
    instance_id: Option<&uuid::Uuid>,
) -> Result<()> {
    match mode {
        WidgetInstanceMode::Single => {}
        WidgetInstanceMode::ReplicaByMonitor => {
            if monitor_id.is_none() {
                return Err("Monitor id is required for replica by monitor widgets".into());
            }
        }
        WidgetInstanceMode::Multiple => {
            if instance_id.is_none() {
                return Err("Instance id is required for multiple instance widgets".into());
            }
        }
    }
    Ok(())
}

fn trigger_widget_inner(
    mut payload: WidgetTriggerPayload,
    owner_hwnd: Option<WindowHandle>,
) -> Result<()> {
    if GAME_MODE_ACTIVE.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Widgets are suspended during game mode".into());
    }
    let suspend_epoch = WIDGET_MANAGER.current_suspend_epoch();

    let state = FULL_STATE.load();
    if !state.is_widget_enabled(&payload.id) {
        return Err("Can't trigger a disabled widget".into());
    }

    let widget = RESOURCES
        .widgets
        .read_sync(&payload.id, |_, w| w.clone())
        .ok_or("Widget not found")?;

    if !WIDGET_MANAGER.has_deployment(&payload.id) {
        return Err("Widget deployment is not active".into());
    }

    let monitor_id = payload.monitor_id.as_ref().map(|id| id.to_string());
    let label = WidgetWebviewLabel::new(
        &payload.id,
        monitor_id.as_deref(),
        payload.instance_id.as_ref(),
    );

    validate_instance_args(
        &widget.instances,
        payload.monitor_id.as_ref(),
        payload.instance_id.as_ref(),
    )?;
    if let (WidgetInstanceMode::ReplicaByMonitor, Some(target_monitor)) =
        (&widget.instances, payload.monitor_id.as_ref())
    {
        let connected = MonitorManager::instance().get_cached_ids();
        if !connected.contains(target_monitor)
            || !state.is_widget_enable_on_monitor(&payload.id, target_monitor)
        {
            WIDGET_LIFECYCLE.lock().prune_if_inactive(&label);
            return Err("Widget is not enabled on the requested monitor".into());
        }
    }

    match &mut payload.desired_position {
        None => payload.desired_position = cursor::position().ok(),
        // `i32::MIN` marks an axis as unset, so it falls back to the cursor position on
        // that axis while keeping the caller-provided value on the other.
        Some(pos) if pos.x == i32::MIN || pos.y == i32::MIN => {
            if let Ok(cursor) = cursor::position() {
                if pos.x == i32::MIN {
                    pos.x = cursor.x;
                }
                if pos.y == i32::MIN {
                    pos.y = cursor.y;
                }
            }
        }
        Some(_) => {}
    }

    // Atomic fast path for any existing slot (Ready / Draining / Closing / Running / Pending):
    // validates suspend epoch atomically and eliminates `is_closing` TOCTOU.
    let existing = WIDGET_LIFECYCLE.lock().decide_trigger_if_existing(
        &label,
        payload,
        owner_hwnd,
        suspend_epoch,
        Instant::now(),
    );

    let decision = match existing {
        ExistingTriggerDecision::RejectedSuspended => {
            return Err("Widgets were suspended before trigger could dispatch".into());
        }
        ExistingTriggerDecision::Decided(decision) => decision,
        ExistingTriggerDecision::NoActiveSlot { payload } => {
            if GAME_MODE_ACTIVE.load(std::sync::atomic::Ordering::Acquire)
                || WIDGET_MANAGER.current_suspend_epoch() != suspend_epoch
            {
                return Err("Widgets were suspended before trigger could start".into());
            }

            match widget.instances {
                WidgetInstanceMode::Single | WidgetInstanceMode::ReplicaByMonitor => {
                    if !WIDGET_MANAGER.has_pod(&label) {
                        WIDGET_MANAGER.reconcile_widget(&payload.id);
                        if !WIDGET_MANAGER.has_pod(&label) {
                            WIDGET_LIFECYCLE.lock().prune_if_inactive(&label);
                            return Err("Widget pod is not available".into());
                        }
                    }
                }
                WidgetInstanceMode::Multiple => {
                    let instance_id = payload.instance_id.as_ref().expect("validated instance_id");
                    if !WIDGET_MANAGER.ensure_runtime_instance(&payload.id, instance_id, owner_hwnd)
                    {
                        WIDGET_LIFECYCLE.lock().prune_if_inactive(&label);
                        return Err("Widget deployment is not active".into());
                    }
                }
            }

            WIDGET_LIFECYCLE.lock().decide_trigger(
                &label,
                payload,
                owner_hwnd,
                suspend_epoch,
                Instant::now(),
            )
        }
    };

    match decision {
        TriggerDecision::RejectedSuspended => {
            return Err("Widgets were suspended before trigger could dispatch".into());
        }
        TriggerDecision::Drain {
            generation,
            doc_epoch,
            document_id,
            batch,
        } => {
            log::trace!("Dispatching triggers in FIFO order for gen {generation}: {label}");
            drain_pending_triggers(
                &label,
                generation,
                doc_epoch,
                suspend_epoch,
                document_id,
                batch,
            )?;
        }
        TriggerDecision::QueuedWhileDraining => {
            log::trace!("Trigger queued behind active Ready drain: {label}");
        }
        TriggerDecision::QueuedForNextGeneration => {
            log::trace!("Trigger queued for next generation while active instance closes: {label}");
        }
        TriggerDecision::QueuedWhileStarting => {
            log::trace!("Trigger queued while widget instance is starting: {label}");
        }
        TriggerDecision::QueuedStartNeeded => {
            log::trace!("Trigger postponed, starting widget instance: {label}");
            WIDGET_MANAGER.start_webview_for_label(&label);
        }
    }
    Ok(())
}

/// Builds the single-path JS snippet evaluated directly on the immutable target
/// `tauri::WebviewWindow` instance (never routing by reusable string label).
///
/// Mirrors Tauri 2.12.0's `emit_to(EventTarget::AnyLabel { label })` matching semantics
/// (`tauri-2.12.0/src/manager/mod.rs:597-602` & `src/event/mod.rs:176-240`):
/// 1. When `document_id` is bound, exits immediately if `globalThis.__SLU_ACTIVE_DOC_ID !== d`
///    (drops stale triggers after a same-HWND reload).
/// 2. Delivers strictly through Tauri's non-enumerable `widget::triggered` listener map
///    (`Object.getOwnPropertyNames(m)`) matching ONLY `target.kind === 'Any'` or
///    `(Window | Webview | WebviewWindow | AnyLabel) && target.label === target_label`
///    (excluding `App` and foreign labels), skipping unregistered callbacks.
///    This single path guarantees every SDK copy (including multiple bundles on one page,
///    older bundled SDKs, and direct `widget::triggered` subscribers) receives each trigger once.
fn encode_trigger_eval_script(
    target_label: &str,
    payload: Option<&WidgetTriggerPayload>,
    document_id: Option<&str>,
) -> Result<String> {
    let payload_json = serde_json::to_string(&payload)?
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let doc_json = serde_json::to_string(&document_id)?
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let label_json = serde_json::to_string(target_label)?;
    let event_json = serde_json::to_string(if payload.is_some() {
        SeelenEvent::WidgetTriggered
    } else {
        SeelenEvent::WidgetDismissed
    })?;
    Ok(format!(
        "(function(p,d,lbl){{\
if(d!==null&&globalThis.__SLU_ACTIVE_DOC_ID!==d)return;\
var w=globalThis.window||globalThis;\
var r=w['__internal_unstable_listeners_object_id__'];\
var m=r&&r[{event_json}];\
var i=w.__TAURI_INTERNALS__;\
if(!m||!i||typeof i.runCallback!=='function')return;\
var ks=Object.getOwnPropertyNames(m);\
for(var idx=0;idx<ks.length;idx++){{\
var k=ks[idx];\
var l=m[k];\
if(!l||!l.target||typeof l.target!=='object')continue;\
var t=l.target;\
var ok=t.kind==='Any'||((t.kind==='Window'||t.kind==='Webview'||t.kind==='WebviewWindow'||t.kind==='AnyLabel')&&t.label===lbl);\
if(!ok)continue;\
if(i.callbacks&&typeof i.callbacks.has==='function'&&!i.callbacks.has(l.handlerId))continue;\
i.runCallback(l.handlerId,{{event:{event_json},id:Number(k),payload:p}});\
}}\
}})({payload_json},{doc_json},{label_json});"
    ))
}

/// Dispatches a trigger directly onto the immutable `tauri::WebviewWindow` instance bound to
/// `(label, generation)` via `WebviewWindow::eval`, NEVER routing through reusable string `label`.
/// When `document_id` is present, the page-side guard verifies exact document identity so triggers
/// for `doc-A` are dropped after a same-HWND reload to `doc-B`.
fn emit_trigger_to_generation(
    label: &WidgetWebviewLabel,
    generation: u64,
    expected_suspend_epoch: u64,
    document_id: Option<&str>,
    payload: Option<&WidgetTriggerPayload>,
) -> Result<()> {
    if GAME_MODE_ACTIVE.load(std::sync::atomic::Ordering::Acquire)
        || WIDGET_MANAGER.current_suspend_epoch() != expected_suspend_epoch
    {
        return Err("Widget suspended before trigger emit".into());
    }

    let Some(target_webview) = WIDGET_MANAGER.pod_webview_for_generation(label, generation) else {
        return Err("Target widget generation is no longer active".into());
    };
    let script = encode_trigger_eval_script(target_webview.label(), payload, document_id)?;
    target_webview.eval(script)?;
    Ok(())
}

fn apply_ready_drain_outcome(
    label: &WidgetWebviewLabel,
    generation: u64,
    suspend_epoch: u64,
    outcome: ReadyDrainOutcome,
) -> Result<()> {
    match outcome {
        ReadyDrainOutcome::Stale => {
            log::trace!("Ignoring stale Ready status for generation {generation} of {label}");
            Ok(())
        }
        ReadyDrainOutcome::ReadyImmediately => {
            WIDGET_MANAGER.set_status_if_generation(label, generation, WidgetStatus::Ready);
            let data_dir = WIDGET_MANAGER.pod_data_dir_for_generation(label, generation);
            recovery::WIDGET_RECOVERY.lock().on_pod_ready(
                label,
                generation,
                data_dir.as_deref(),
                Instant::now(),
            );
            schedule_taskbar_popup_prewarm(&label.widget_id);
            Ok(())
        }
        ReadyDrainOutcome::DrainBatch {
            doc_epoch,
            document_id,
            batch,
        } => {
            WIDGET_MANAGER.set_status_if_generation(label, generation, WidgetStatus::Ready);
            let data_dir = WIDGET_MANAGER.pod_data_dir_for_generation(label, generation);
            recovery::WIDGET_RECOVERY.lock().on_pod_ready(
                label,
                generation,
                data_dir.as_deref(),
                Instant::now(),
            );
            schedule_taskbar_popup_prewarm(&label.widget_id);
            drain_pending_triggers(
                label,
                generation,
                doc_epoch,
                suspend_epoch,
                document_id,
                batch,
            )
        }
    }
}

pub(crate) fn activate_ready_generation(
    label: &WidgetWebviewLabel,
    generation: u64,
    document_id: Option<String>,
) -> Result<()> {
    let suspend_epoch = WIDGET_MANAGER.current_suspend_epoch();
    let outcome =
        WIDGET_LIFECYCLE
            .lock()
            .begin_ready_drain(label, generation, document_id, Instant::now());
    apply_ready_drain_outcome(label, generation, suspend_epoch, outcome)
}

/// Shared production handoff used by BOTH the builder commit path (`manager.rs`) and the IPC
/// Dekker recheck path (`handle_widget_ready`) to atomically consume and activate buffered
/// `EarlyReady` under one single lock acquisition (no relock, no doc-A overwriting doc-B).
pub(crate) fn activate_early_ready_if_buffered(
    label: &WidgetWebviewLabel,
    generation: u64,
    hwnd: WindowHandle,
) -> Result<bool> {
    let suspend_epoch = WIDGET_MANAGER.current_suspend_epoch();
    let outcome = WIDGET_LIFECYCLE.lock().consume_early_ready_and_begin_drain(
        label,
        generation,
        hwnd,
        Instant::now(),
    );
    let Some(outcome) = outcome else {
        return Ok(false);
    };
    log::trace!("Activating early Ready for {label} (gen={generation})");
    apply_ready_drain_outcome(label, generation, suspend_epoch, outcome)?;
    Ok(true)
}

fn handle_widget_ready(webview: tauri::WebviewWindow, document_id: Option<String>) -> Result<()> {
    let label = WidgetWebviewLabel::try_from_raw(webview.label())?;
    let Ok(caller_window) = webview::native_window(&webview) else {
        return Ok(());
    };
    let caller_hwnd = caller_window.handle();
    if let Some(generation) = WIDGET_MANAGER.pod_generation_for_hwnd(&label, caller_hwnd) {
        return activate_ready_generation(&label, generation, document_id);
    }

    let recorded = WIDGET_LIFECYCLE.lock().record_early_ready(
        &label,
        caller_hwnd,
        document_id,
        Instant::now(),
    );
    if recorded {
        // Bidirectional Dekker recheck: if `commit_created_webview` + `consume_early_ready_and_begin_drain`
        // ran between our initial lookup and `record_early_ready`, claim it now so
        // Ready (together with its atomic `document_id`) can never be missed by both sides.
        if let Some(committed_gen) = WIDGET_MANAGER.pod_generation_for_hwnd(&label, caller_hwnd)
            && activate_early_ready_if_buffered(&label, committed_gen, caller_hwnd)?
        {
            return Ok(());
        }
        log::trace!("Buffered early Ready status before pod commit: {label}");
        return Ok(());
    }
    log::trace!("Ignoring Ready status from stale webview instance: {label}");
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseTargetMatch {
    SameNativeWindow,
    AbsentOrReplaced,
    QueryFailed,
}

fn classify_close_target(
    caller_hwnd: std::result::Result<WindowHandle, ()>,
    current_hwnd: Option<std::result::Result<WindowHandle, ()>>,
) -> CloseTargetMatch {
    let Ok(caller) = caller_hwnd else {
        return CloseTargetMatch::QueryFailed;
    };
    match current_hwnd {
        None => CloseTargetMatch::AbsentOrReplaced,
        Some(Err(())) => CloseTargetMatch::QueryFailed,
        Some(Ok(current)) if current == caller => CloseTargetMatch::SameNativeWindow,
        Some(Ok(_)) => CloseTargetMatch::AbsentOrReplaced,
    }
}

fn rollback_and_drain_failed_close(
    label: &WidgetWebviewLabel,
    generation: u64,
    close_token: u64,
    suspend_epoch: u64,
) {
    // Bind outcome into a local so the `TracedMutexGuard` drops BEFORE
    // `drain_pending_triggers` acquires `WIDGET_LIFECYCLE` again.
    let outcome = WIDGET_LIFECYCLE.lock().rollback_failed_close(
        label,
        generation,
        close_token,
        Instant::now(),
    );
    if let CloseRollbackOutcome::RestoredAndDrain {
        doc_epoch,
        document_id,
        batch,
    } = outcome
    {
        let _ = drain_pending_triggers(
            label,
            generation,
            doc_epoch,
            suspend_epoch,
            document_id,
            batch,
        );
    }
}

fn drain_pending_triggers(
    label: &WidgetWebviewLabel,
    generation: u64,
    doc_epoch: u64,
    expected_suspend_epoch: u64,
    mut document_id: Option<String>,
    mut batch: Vec<WidgetTriggerPayload>,
) -> Result<()> {
    let mut result = Ok(());
    loop {
        let mut iter = batch.into_iter();
        while let Some(payload) = iter.next() {
            log::trace!("Emitting queued trigger for {label} (gen={generation})");
            if let Err(err) = emit_trigger_to_generation(
                label,
                generation,
                expected_suspend_epoch,
                document_id.as_deref(),
                Some(&payload),
            ) {
                let mut unsent = Vec::with_capacity(1 + iter.len());
                unsent.push(payload);
                unsent.extend(iter);
                if WIDGET_LIFECYCLE
                    .lock()
                    .abort_drain_requeue(label, generation, doc_epoch, unsent)
                {
                    result = Err(err);
                    break;
                }
                return Err(err);
            }
        }
        let next = WIDGET_LIFECYCLE.lock().continue_or_finish_drain(
            label,
            generation,
            doc_epoch,
            Instant::now(),
        );
        match next {
            DrainContinueOutcome::Dismiss => {
                // Always finish the drain, even if the webview disappeared during dismissal.
                if let Err(err) = emit_trigger_to_generation(
                    label,
                    generation,
                    expected_suspend_epoch,
                    document_id.as_deref(),
                    None,
                ) {
                    result = Err(err);
                }
                batch = Vec::new();
            }
            DrainContinueOutcome::More {
                document_id: next_doc,
                batch: more,
            } => {
                document_id = next_doc;
                batch = more;
            }
            DrainContinueOutcome::Finished | DrainContinueOutcome::Stale => return result,
        }
    }
}

/// Trigger a dialog from backend code (no owner webview; button events are emitted globally).
pub fn trigger_dialog_backend(dialog: Dialog) -> Result<()> {
    let mut payload = WidgetTriggerPayload::new("@seelen/dialog".into());
    payload.instance_id = Some(dialog.identifier);
    payload.align_x = Some(Alignment::Center);
    payload.align_y = Some(Alignment::Center);

    payload.add_custom_arg("dialog", serde_json::to_value(&dialog)?);

    trigger_widget_inner(payload, None)
}

pub fn show_settings() -> Result<()> {
    crate::tauri_handlers::Handlers::trigger_widget(WidgetTriggerPayload::new(
        "@seelen/settings".into(),
    ))
}

pub fn show_settings_at(route: &str) -> Result<()> {
    let mut payload = WidgetTriggerPayload::new("@seelen/settings".into());
    payload.add_custom_arg("route", route);
    crate::tauri_handlers::Handlers::trigger_widget(payload)
}

fn widget_data_dir(webview: &tauri::WebviewWindow) -> Result<PathBuf> {
    let label = WidgetWebviewLabel::try_from_raw(webview.label())?;
    let data_dir = SEELEN_COMMON.app_data_dir().join("data");

    let folder = match &*label.widget_id {
        ResourceId::Local(id) => id.trim_start_matches("@").replace("/", "-"),
        ResourceId::Remote(uuid) => uuid.to_string(),
    };

    let path = data_dir.join(folder);
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

pub fn notify_widget_statuses_change() {
    std::thread::spawn(|| {
        let snapshots = WIDGET_MANAGER.snapshot_debug_pods();
        let result: Vec<WidgetDebugInfo> = snapshots
            .into_iter()
            .map(|pod| WidgetDebugInfo {
                label: pod.label,
                widget_id: pod.widget_id,
                monitor_id: pod.monitor_id,
                instance_id: pod.instance_id,
                status: pod.status,
                webview_window_id: pod
                    .hwnd
                    .map(|h| crate::platform::window::Window::from(h).id()),
            })
            .collect();
        emit_to_webviews(SeelenEvent::WidgetDebugInfoChanged, result);
    });
}

fn resolve_safe_path(base: &Path, filename: &str) -> Result<PathBuf> {
    let filename_path = PathBuf::from(filename);

    if filename_path.is_absolute() {
        return Err("Absolute paths are not allowed".into());
    }

    let joined = base.join(filename_path);
    let base_canon = base.canonicalize()?;

    let target_canon = joined.canonicalize().or_else(|_| {
        // if file does not exist, canonicalize the parent
        let parent = joined.parent().ok_or("Invalid path")?;
        let parent_canon = parent.canonicalize()?;
        Result::Ok(parent_canon.join(joined.file_name().ok_or("Invalid filename")?))
    })?;

    if !target_canon.starts_with(&base_canon) {
        return Err("Path traversal attempt detected >:(".into());
    }

    Ok(target_canon)
}

impl crate::tauri_handlers::Handlers {
    pub fn set_current_widget_status(
        webview: tauri::WebviewWindow,
        status: WidgetStatus,
    ) -> Result<()> {
        if status == WidgetStatus::Ready {
            return handle_widget_ready(webview, None);
        }
        let label = WidgetWebviewLabel::try_from_raw(webview.label())?;
        let Ok(caller_window) = webview::native_window(&webview) else {
            return Ok(());
        };
        let Some(generation) =
            WIDGET_MANAGER.pod_generation_for_hwnd(&label, caller_window.handle())
        else {
            log::trace!("Ignoring status update {status:?} from stale webview instance: {label}");
            return Ok(());
        };

        WIDGET_MANAGER.set_status_if_generation(&label, generation, status);
        Ok(())
    }

    pub fn mark_widget_ready_with_document(
        webview: tauri::WebviewWindow,
        document_id: String,
    ) -> Result<()> {
        handle_widget_ready(webview, Some(document_id))
    }

    pub fn set_idle_close_inhibited(
        webview: tauri::WebviewWindow,
        document_id: String,
        inhibited: bool,
        seq: u64,
    ) -> Result<bool> {
        let label = WidgetWebviewLabel::try_from_raw(webview.label())?;
        let Ok(caller_window) = webview::native_window(&webview) else {
            return Ok(false);
        };
        let Some(generation) =
            WIDGET_MANAGER.pod_generation_for_hwnd(&label, caller_window.handle())
        else {
            return Ok(false);
        };

        let suspend_epoch = WIDGET_MANAGER.current_suspend_epoch();
        // Bind outcome into a local so `TracedMutexGuard` drops BEFORE any trigger drain.
        let outcome = WIDGET_LIFECYCLE.lock().set_idle_close_inhibited(
            &label,
            generation,
            &document_id,
            inhibited,
            seq,
            Instant::now(),
        );
        match outcome {
            SetInhibitOutcome::Granted => Ok(true),
            SetInhibitOutcome::GrantedCancelledCloseAndDrain {
                doc_epoch,
                document_id,
                batch,
            } => {
                let _ = drain_pending_triggers(
                    &label,
                    generation,
                    doc_epoch,
                    suspend_epoch,
                    document_id,
                    batch,
                );
                Ok(true)
            }
            SetInhibitOutcome::IgnoredStale | SetInhibitOutcome::Rejected => Ok(false),
        }
    }

    pub async fn request_idle_close(
        webview: tauri::WebviewWindow,
        completed_triggers: Option<u64>,
        document_id: Option<String>,
        inhibit_seq: Option<u64>,
    ) -> Result<bool> {
        let label = WidgetWebviewLabel::try_from_raw(webview.label())?;
        let Ok(caller_window) = webview::native_window(&webview) else {
            return Ok(false);
        };
        let Some(generation) =
            WIDGET_MANAGER.pod_generation_for_hwnd(&label, caller_window.handle())
        else {
            return Ok(false);
        };

        // Resolve visibility outside all arbiter/deployment locks.
        let is_visible = caller_window.is_visible();
        let suspend_epoch = WIDGET_MANAGER.current_suspend_epoch();
        let (tx, rx) = tokio::sync::oneshot::channel::<bool>();

        let decision = WIDGET_LIFECYCLE.lock().decide_idle_close_with_inhibit_seq(
            &label,
            generation,
            is_visible,
            completed_triggers,
            document_id.as_deref(),
            inhibit_seq,
            Some(tx),
            Instant::now(),
        );

        match decision {
            IdleCloseDecision::ApproveClose {
                generation,
                close_token,
            } => {
                log::trace!("Approving idle close for {label} (gen={generation})");

                let label_for_cleanup = label.clone();
                std::thread::spawn(move || {
                    let target_match = classify_close_target(
                        webview::native_window(&webview)
                            .map(|w| w.handle())
                            .map_err(|_| ()),
                        get_app_handle()
                            .get_webview_window(webview.label())
                            .map(|current| {
                                webview::native_window(&current)
                                    .map(|w| w.handle())
                                    .map_err(|_| ())
                            }),
                    );

                    match target_match {
                        CloseTargetMatch::SameNativeWindow => {
                            let committed = WIDGET_LIFECYCLE.lock().commit_close_destroy(
                                &label,
                                generation,
                                close_token,
                            );
                            if !committed {
                                log::trace!(
                                    "Skipping idle close destroy for {label} (gen={generation}): cancelled by timeout"
                                );
                                return;
                            }
                            if let Err(err) = webview.destroy() {
                                log::warn!(
                                    "Idle close destroy failed for {label} (gen={generation}): {err}"
                                );
                                rollback_and_drain_failed_close(
                                    &label,
                                    generation,
                                    close_token,
                                    suspend_epoch,
                                );
                            }
                            // On `Ok(())`, Wry queued destruction; waiter settles to `true` ONLY when
                            // `loader.rs`'s native `WindowEvent::Destroyed` callback confirms it.
                        }
                        CloseTargetMatch::QueryFailed => {
                            log::warn!(
                                "Idle close HWND verification failed for {label} (gen={generation}); rolling back"
                            );
                            rollback_and_drain_failed_close(
                                &label,
                                generation,
                                close_token,
                                suspend_epoch,
                            );
                        }
                        CloseTargetMatch::AbsentOrReplaced => {
                            // Never destroy a replaced window and never fabricate `confirm_native_destroyed`.
                            // Mark as submitted so timeout keeps `Closing` / queued clicks intact for next gen.
                            WIDGET_LIFECYCLE.lock().commit_close_destroy(
                                &label,
                                generation,
                                close_token,
                            );
                        }
                    }
                });

                match tokio::time::timeout(Duration::from_secs(5), rx).await {
                    Ok(Ok(confirmed)) => Ok(confirmed),
                    _ => {
                        let timeout_outcome =
                            WIDGET_LIFECYCLE.lock().cancel_unsubmitted_close_on_timeout(
                                &label_for_cleanup,
                                generation,
                                close_token,
                                Instant::now(),
                            );
                        if let CloseTimeoutOutcome::CancelledRestoredAndDrain {
                            doc_epoch,
                            document_id,
                            batch,
                        } = timeout_outcome
                        {
                            let _ = drain_pending_triggers(
                                &label_for_cleanup,
                                generation,
                                doc_epoch,
                                suspend_epoch,
                                document_id,
                                batch,
                            );
                        }
                        Ok(false)
                    }
                }
            }
            _ => Ok(false),
        }
    }

    pub fn trigger_widget(payload: WidgetTriggerPayload) -> Result<()> {
        trigger_widget_inner(payload, None)
    }

    pub fn dismiss_widget(
        id: WidgetId,
        monitor_id: Option<MonitorId>,
        instance_id: Option<uuid::Uuid>,
    ) -> Result<()> {
        let instances = RESOURCES
            .widgets
            .read_sync(&id, |_, w| w.instances)
            .ok_or("Widget not found")?;
        validate_instance_args(&instances, monitor_id.as_ref(), instance_id.as_ref())?;

        let monitor_id = monitor_id.as_ref().map(|id| id.to_string());
        let label = WidgetWebviewLabel::new(&id, monitor_id.as_deref(), instance_id.as_ref());
        let suspend_epoch = WIDGET_MANAGER.current_suspend_epoch();
        let target = WIDGET_LIFECYCLE.lock().dismiss(&label);
        if let Some((generation, doc_epoch, document_id)) = target {
            drain_pending_triggers(
                &label,
                generation,
                doc_epoch,
                suspend_epoch,
                document_id,
                Vec::new(),
            )?;
        }
        Ok(())
    }

    pub fn trigger_context_menu(
        webview: tauri::WebviewWindow,
        menu: ContextMenu,
        forward_to: Option<String>,
    ) -> Result<()> {
        let owner = WidgetWebviewLabel::try_from_raw(webview.label())?;
        let owner_hwnd = webview::native_window(&webview)?.handle();

        let mut payload = WidgetTriggerPayload::new("@seelen/context-menu".into());
        payload.instance_id = Some(menu.identifier);
        payload.align_x = menu.align_x;
        payload.align_y = menu.align_y;

        payload.add_custom_arg("menu", serde_json::to_value(menu)?);
        payload.add_custom_arg("owner", serde_json::to_value(&owner.raw)?);
        payload.add_custom_arg(
            "forwardTo",
            serde_json::to_value(forward_to.unwrap_or(owner.raw))?,
        );
        trigger_widget_inner(payload, Some(owner_hwnd))
    }

    /// Trigger a dialog from within a widget (the owner webview is used for event routing).
    pub fn trigger_dialog(webview: tauri::WebviewWindow, dialog: Dialog) -> Result<()> {
        let owner = WidgetWebviewLabel::try_from_raw(webview.label())?;
        let owner_hwnd = webview::native_window(&webview)?.handle();

        let mut payload = WidgetTriggerPayload::new("@seelen/dialog".into());
        payload.instance_id = Some(dialog.identifier);

        payload.add_custom_arg("dialog", serde_json::to_value(&dialog)?);
        payload.add_custom_arg("owner", serde_json::to_value(&owner.raw)?);

        trigger_widget_inner(payload, Some(owner_hwnd))
    }

    pub fn get_self_window_handle(webview: tauri::WebviewWindow) -> Result<WindowIdentity> {
        Ok(webview::native_window(&webview)?.id())
    }

    pub fn normalize_self_device_pixel_ratio(webview: tauri::WebviewWindow) -> Result<()> {
        webview::lock_rasterization_scale_to_one(&webview)
    }

    pub fn set_self_position(webview: tauri::WebviewWindow, rect: Rect) -> Result<()> {
        webview::set_position(&webview, &rect)
    }

    pub fn set_self_z_order(webview: tauri::WebviewWindow, z_order: ZOrder) -> Result<()> {
        webview::native_window(&webview)?.set_z_order(z_order)
    }

    pub fn request_focus(webview: tauri::WebviewWindow) -> Result<()> {
        let window = webview::native_window(&webview)?;
        if !window.is_window() {
            return Ok(());
        }
        window.focus()?;
        Ok(())
    }

    pub fn show_start_menu() -> Result<()> {
        let guard = FULL_STATE.load();
        if guard.is_widget_enabled(&"@seelen/apps-menu".into()) {
            Self::trigger_widget(WidgetTriggerPayload::new("@seelen/apps-menu".into()))?;
            return Ok(());
        }
        shell::open_native_start_menu()
    }

    pub fn write_data_file(
        webview: tauri::WebviewWindow,
        filename: String,
        content: String,
    ) -> Result<()> {
        let base_path = widget_data_dir(&webview)?;
        let path = resolve_safe_path(&base_path, &filename)?;
        atomic_write_file(&path, content.as_bytes())?;
        Ok(())
    }

    pub fn read_data_file(webview: tauri::WebviewWindow, filename: String) -> Result<String> {
        let base_path = widget_data_dir(&webview)?;
        let path = resolve_safe_path(&base_path, &filename)?;
        Ok(std::fs::read_to_string(path)?)
    }

    pub fn debug_get_widgets_statuses() -> Vec<WidgetDebugInfo> {
        WIDGET_MANAGER
            .snapshot_debug_pods()
            .into_iter()
            .map(|pod| WidgetDebugInfo {
                label: pod.label,
                widget_id: pod.widget_id,
                monitor_id: pod.monitor_id,
                instance_id: pod.instance_id,
                status: pod.status,
                webview_window_id: pod
                    .hwnd
                    .map(|h| crate::platform::window::Window::from(h).id()),
            })
            .collect()
    }

    pub fn debug_open_dev_tools(label: String) -> Result<()> {
        let window = get_app_handle()
            .get_webview_window(&label)
            .ok_or("Widget window not found")?;
        window.open_devtools();
        Ok(())
    }

    pub fn register_app_bar(
        webview: tauri::WebviewWindow,
        rect: Rect,
        edge: AppBarEdge,
    ) -> Result<()> {
        let label = WidgetWebviewLabel::try_from_raw(webview.label())?;
        log::info!(target: &label.decoded, "Registering as Shell Bar");

        webview::register_app_bar(&webview, &rect, edge)
    }

    pub fn unregister_app_bar(webview: tauri::WebviewWindow) -> Result<()> {
        let label = WidgetWebviewLabel::try_from_raw(webview.label())?;
        log::info!(target: &label.decoded, "Unregistering as Shell Bar");

        webview::unregister_app_bar(&webview)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        utils::lock_free::TracedMutex,
        widgets::lifecycle::{PodLifecycleArbiter, allocate_pod_generation},
    };
    use seelen_core::{resource::WidgetId, state::TriggerSource};

    #[test]
    fn early_ready_handoff_runs_atomically_under_single_traced_mutex_lock() {
        let mutex = TracedMutex::new(PodLifecycleArbiter::new());
        let label = WidgetWebviewLabel::new(&WidgetId::from("@seelen/calendar-popup"), None, None);
        let hwnd = WindowHandle::from(404_isize);
        let t0 = Instant::now();
        let g1 = allocate_pod_generation();

        {
            let mut arbiter = mutex.lock();
            arbiter.register_pod(&label, g1, None);
            assert!(arbiter.claim_start_for_generation(&label, g1, 0));
            let mut payload = WidgetTriggerPayload::new("@seelen/calendar-popup".into());
            payload.source = Some(TriggerSource::Click);
            arbiter.decide_trigger(&label, payload, None, 0, t0);
            assert!(arbiter.record_early_ready(&label, hwnd, Some("doc-early".to_string()), t0));
        }

        // Single atomic lock acquisition (releases guard at `;` before caller touches `WIDGET_MANAGER`).
        let outcome = mutex
            .lock()
            .consume_early_ready_and_begin_drain(&label, g1, hwnd, t0);
        match outcome {
            Some(ReadyDrainOutcome::DrainBatch {
                doc_epoch,
                document_id,
                batch,
            }) => {
                assert_eq!(document_id.as_deref(), Some("doc-early"));
                assert_eq!(batch.len(), 1);
                // Re-acquiring `TracedMutex` immediately proves no guard leaked across the call.
                assert!(matches!(
                    mutex
                        .lock()
                        .continue_or_finish_drain(&label, g1, doc_epoch, t0),
                    DrainContinueOutcome::Finished
                ));
            }
            other => panic!("expected Some(DrainBatch), got {other:?}"),
        }
        assert!(
            mutex
                .lock()
                .consume_early_ready_and_begin_drain(&label, g1, hwnd, t0)
                .is_none()
        );
    }

    #[test]
    fn encode_trigger_eval_script_uses_single_tauri_path_and_strict_target_matching() {
        let mut payload = WidgetTriggerPayload::new("@seelen/calendar-popup".into());
        payload.add_custom_arg(
            "text",
            serde_json::Value::String("a\u{2028}b\u{2029}c".into()),
        );

        let scoped = encode_trigger_eval_script("lbl-cal", Some(&payload), Some("doc-42")).unwrap();
        assert!(scoped.contains("globalThis.__SLU_ACTIVE_DOC_ID!==d"));
        assert!(!scoped.contains("__SLU_DISPATCH_TRIGGER"));
        assert!(!scoped.contains("__SLU_SUPPRESS_TAURI_TRIGGER"));
        assert!(scoped.contains("__internal_unstable_listeners_object_id__"));
        assert!(scoped.contains("Object.getOwnPropertyNames(m)"));
        assert!(scoped.contains("t.kind==='Any'||((t.kind==='Window'||t.kind==='Webview'||t.kind==='WebviewWindow'||t.kind==='AnyLabel')&&t.label===lbl)"));
        assert!(scoped.ends_with(",\"doc-42\",\"lbl-cal\");"));
        assert!(!scoped.contains('\u{2028}'));
        assert!(!scoped.contains('\u{2029}'));
        assert!(scoped.contains("\\u2028"));
        assert!(scoped.contains("\\u2029"));

        let dismiss = encode_trigger_eval_script("lbl-cal", None, Some("doc-42")).unwrap();
        assert!(dismiss.contains("widget::dismissed"));
        assert!(dismiss.contains("doc-42"));
        assert!(!dismiss.contains("widget::triggered"));

        let legacy = encode_trigger_eval_script("lbl-cal", Some(&payload), None).unwrap();
        assert!(legacy.ends_with(",null,\"lbl-cal\");"));
    }

    #[test]
    fn classify_close_target_never_treats_hwnd_query_error_as_destroyed() {
        let h1 = WindowHandle::from(11_isize);
        let h2 = WindowHandle::from(22_isize);

        assert_eq!(
            classify_close_target(Ok(h1), Some(Ok(h1))),
            CloseTargetMatch::SameNativeWindow
        );
        assert_eq!(
            classify_close_target(Ok(h1), Some(Ok(h2))),
            CloseTargetMatch::AbsentOrReplaced
        );
        assert_eq!(
            classify_close_target(Ok(h1), None),
            CloseTargetMatch::AbsentOrReplaced
        );
        // Any HWND lookup failure must classify as QueryFailed (triggers rollback -> `false`),
        // NEVER as AbsentOrReplaced / confirmed destroyed.
        assert_eq!(
            classify_close_target(Err(()), Some(Ok(h1))),
            CloseTargetMatch::QueryFailed
        );
        assert_eq!(
            classify_close_target(Ok(h1), Some(Err(()))),
            CloseTargetMatch::QueryFailed
        );
        assert_eq!(
            classify_close_target(Err(()), None),
            CloseTargetMatch::QueryFailed
        );
    }
}
