use std::collections::HashMap;
use std::sync::{
    Arc, LazyLock,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

use seelen_core::{
    Rect,
    system_state::{AppBarEdge, WindowHandle, ZOrder},
};
use slu_utils::windows::{AppBarData, AppBarEdge as NativeEdge};
use tauri::Manager;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PROCESS_FAILED_KIND, COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_PPAPI_BROKER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_PPAPI_PLUGIN_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
    COREWEBVIEW2_PROCESS_FAILED_KIND_SANDBOX_HELPER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_UTILITY_PROCESS_EXITED, COREWEBVIEW2_PROCESS_FAILED_REASON,
    ICoreWebView2ProcessFailedEventArgs2,
};
use windows::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::{
        MONITOR_DEFAULTTOPRIMARY, MonitorFromRect, MonitorFromWindow, RDW_ALLCHILDREN, RDW_ERASE,
        RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow,
    },
    UI::WindowsAndMessaging::{GW_HWNDNEXT, GetTopWindow, GetWindow, SWP_ASYNCWINDOWPOS},
};
use windows_core::Interface;

use crate::{
    app::get_app_handle,
    error::{Result, ResultLogExt},
    platform::{
        hook::{HookManager, WindowEvent},
        window::Window,
    },
    utils::lock_free::TracedMutex,
    utils::spawn_named_thread,
    widgets::recovery::{ProcessFailedInfo, ProcessFailedKind},
    windows_api::WindowsApi,
};

const WINUI_WINDOW_CLASS: &str = "WinUIDesktopWin32WindowClass";

/// Queue of the app bar requests. They are applied on a single thread that owns the
/// reservations: `SHAppBarMessage` waits on Explorer, which can take long to answer while it
/// restarts, so no lock is held around it and the requests of each bar keep their order.
static APP_BAR_QUEUE: LazyLock<crossbeam_channel::Sender<AppBarRequest>> = LazyLock::new(|| {
    let (tx, rx) = crossbeam_channel::unbounded();
    spawn_named_thread("AppBarQueue", move || process_app_bar_requests(rx));
    tx
});

enum AppBarRequest {
    Register {
        label: String,
        reservation: BarReservation,
    },
    Unregister {
        label: String,
        hwnd: isize,
    },
    /// Explorer was restarted (`TaskbarCreated`), so it lost every reservation.
    RestoreAll,
}

struct BarReservation {
    hwnd: isize,
    rect: RECT,
    edge: NativeEdge,
    confirmed_shell: Option<isize>,
}

impl BarReservation {
    fn apply(&mut self) -> Result<()> {
        let shell = WindowsApi::find_window(None, None, None, Some("Shell_TrayWnd"))
            .inspect_err(|_| self.confirmed_shell = None)?;
        let app_bar = AppBarData::from_handle(HWND(self.hwnd as _))
            .with_rect(self.rect)
            .with_edge(self.edge);
        self.confirm_registration(shell.0 as isize, app_bar.register())?;
        app_bar.set_pos();
        Ok(())
    }

    fn confirm_registration(&mut self, shell: isize, registered: bool) -> Result<()> {
        // ABM_NEW also returns false for a duplicate. Only a prior success for
        // this window on this shell lets us interpret it as already registered.
        if !registered && self.confirmed_shell != Some(shell) {
            self.confirmed_shell = None;
            return Err("Failed to register App Bar".into());
        }
        self.confirmed_shell = Some(shell);
        Ok(())
    }
}

/// RAII guard for a WebView2 `ICoreWebView2::add_ProcessFailed` subscription.
/// Stores only the COM event registration token (never the handler) and unregisters on `Drop`
/// before native window destruction, synchronizing async registration vs `Drop` via
/// `ProcessFailedRegistration` so neither ordering leaks a token.
pub struct ProcessFailedGuard {
    webview: tauri::WebviewWindow,
    registration: Arc<ProcessFailedRegistration>,
}

impl Drop for ProcessFailedGuard {
    fn drop(&mut self) {
        if let Some(token) = self.registration.begin_drop() {
            let _ = self.webview.with_webview(move |platform_webview| {
                if let Ok(core_webview) = unsafe { platform_webview.controller().CoreWebView2() } {
                    let _ = unsafe { core_webview.remove_ProcessFailed(token) };
                }
            });
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessFailedRegState {
    Pending,
    Registered(i64),
    Dropped,
}

struct ProcessFailedRegistration {
    dropped: AtomicBool,
    state: TracedMutex<ProcessFailedRegState>,
}

impl ProcessFailedRegistration {
    fn new() -> Self {
        Self {
            dropped: AtomicBool::new(false),
            state: TracedMutex::new(ProcessFailedRegState::Pending),
        }
    }

    fn is_dropped(&self) -> bool {
        self.dropped.load(Ordering::Acquire)
    }

    /// Commits a registered COM token; returns `true` if `Drop` won the race so the caller must
    /// immediately call `remove_ProcessFailed(token)` on the UI thread.
    fn commit_token(&self, token: i64) -> bool {
        let mut state = self.state.lock();
        match *state {
            ProcessFailedRegState::Pending => {
                *state = ProcessFailedRegState::Registered(token);
                false
            }
            ProcessFailedRegState::Registered(_) | ProcessFailedRegState::Dropped => true,
        }
    }

    fn begin_drop(&self) -> Option<i64> {
        self.dropped.store(true, Ordering::Release);
        let mut state = self.state.lock();
        match std::mem::replace(&mut *state, ProcessFailedRegState::Dropped) {
            ProcessFailedRegState::Registered(token) => Some(token),
            ProcessFailedRegState::Pending | ProcessFailedRegState::Dropped => None,
        }
    }
}

/// Workaround for microsoft/microsoft-ui-xaml#9990 (Seelen UI #2020).
///
/// Since Windows App SDK 1.6, creating a WinUI 3 window (`WinUIDesktopWin32WindowClass`, e.g.
/// WhatsApp) corrupts the z-order of every always-on-top window of any process: they keep
/// `WS_EX_TOPMOST` but end up below normal windows until they are activated again. Per the
/// WinUI team, it comes from WinUI attaching its `DesktopWindowXamlSource` to the host window
/// during `WM_NCCREATE` instead of `WM_CREATE`. The fix is on its way upstream, but each affected
/// app has to ship the updated runtime.
///
/// The z-order only breaks on the creation of a WinUI 3 window, so on each one this re-asserts
/// topmost on all our visible topmost widgets, keeping their relative order. No detection is done:
/// at creation time the WinUI window is still hidden, so a "normal window above a topmost one"
/// check would miss it.
pub fn start_topmost_guard() {
    HookManager::subscribe(|(event, origin)| {
        if event == WindowEvent::Created && origin.class() == WINUI_WINDOW_CLASS {
            restore_broken_topmost();
        }
    });
}

fn restore_broken_topmost() {
    let mut pending: Vec<HWND> = get_app_handle()
        .webview_windows()
        .values()
        .filter_map(|webview| hwnd(webview).ok())
        .filter(|hwnd| {
            let window = Window::from(*hwnd);
            window.is_visible() && window.is_always_on_top()
        })
        .collect();

    if pending.is_empty() {
        return;
    }

    // Single walk of the z-order from top to bottom, until all our topmost widgets are found.
    let mut ordered = Vec::with_capacity(pending.len());
    let mut current = unsafe { GetTopWindow(None) }.ok();
    while let Some(hwnd) = current {
        if hwnd.is_invalid() {
            break;
        }

        if let Some(idx) = pending.iter().position(|w| *w == hwnd) {
            pending.swap_remove(idx);
            ordered.push(hwnd);
            if pending.is_empty() {
                break;
            }
        }

        current = unsafe { GetWindow(hwnd, GW_HWNDNEXT) }.ok();
    }

    log::debug!("WinUI 3 window created, restoring the topmost widgets");
    // bottom to top, so the originally highest one ends on top again
    for hwnd in ordered.into_iter().rev() {
        Window::from(hwnd).set_z_order(ZOrder::TopMost).log_error();
    }
}

pub fn native_window(webview: &tauri::WebviewWindow) -> Result<Window> {
    Ok(Window::from(hwnd(webview)?))
}

pub fn set_owner<'a, R: tauri::Runtime, M: tauri::Manager<R>>(
    builder: tauri::WebviewWindowBuilder<'a, R, M>,
    owner: &Window,
) -> tauri::WebviewWindowBuilder<'a, R, M> {
    // SAFETY: HWND in windows 0.61 (tauri) and 0.62 (ours) share the same memory layout
    #[allow(clippy::missing_transmute_annotations)]
    builder.owner_raw(unsafe { std::mem::transmute(owner.handle()) })
}

pub fn disable_system_transitions(webview: &tauri::WebviewWindow) -> Result<()> {
    WindowsApi::set_system_transitions_disabled(hwnd(webview)?, true)
}

pub fn set_position(webview: &tauri::WebviewWindow, rect: &Rect) -> Result<()> {
    let hwnd = hwnd(webview)?;
    let rect = to_win32_rect(rect);
    let current = WindowsApi::get_outer_window_rect(hwnd)?;
    if current == rect {
        return Ok(());
    }

    // pre set position for resize in case of multiples dpi
    let current_monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY) };
    let target_monitor = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTOPRIMARY) };
    let different_dpi = if current_monitor == target_monitor {
        false
    } else {
        match (
            WindowsApi::get_monitor_scale_factor(current_monitor),
            WindowsApi::get_monitor_scale_factor(target_monitor),
        ) {
            (Ok(current), Ok(target)) => current != target,
            _ => true,
        }
    };
    if different_dpi {
        WindowsApi::move_window(hwnd, &rect)?;
    }
    WindowsApi::set_position(hwnd, None, &rect, SWP_ASYNCWINDOWPOS)?;
    if different_dpi {
        unsafe {
            let _ = RedrawWindow(
                Some(hwnd),
                None,
                None,
                RDW_INVALIDATE | RDW_UPDATENOW | RDW_ALLCHILDREN | RDW_FRAME | RDW_ERASE,
            );
        }
    } else if current.right - current.left != rect.right - rect.left
        || current.bottom - current.top != rect.bottom - rect.top
    {
        unsafe {
            let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ALLCHILDREN);
        }
    }
    Ok(())
}

pub fn register_app_bar(
    webview: &tauri::WebviewWindow,
    rect: &Rect,
    edge: AppBarEdge,
) -> Result<()> {
    let reservation = BarReservation {
        hwnd: hwnd(webview)?.0 as isize,
        rect: to_win32_rect(rect),
        edge: to_native_edge(edge),
        confirmed_shell: None,
    };
    send_app_bar_request(AppBarRequest::Register {
        label: webview.label().to_owned(),
        reservation,
    })
}

pub fn unregister_app_bar(webview: &tauri::WebviewWindow) -> Result<()> {
    send_app_bar_request(AppBarRequest::Unregister {
        label: webview.label().to_owned(),
        hwnd: hwnd(webview)?.0 as isize,
    })
}

pub fn listen_for_shell_restart() {
    use crate::windows_api::event_window::{TASKBAR_CREATED, subscribe_to_background_window};
    let taskbar_created = *TASKBAR_CREATED;
    if taskbar_created == 0 {
        log::error!("Could not register TaskbarCreated for app bar recovery");
        return;
    }
    subscribe_to_background_window(move |msg, _, _| {
        if msg == taskbar_created {
            send_app_bar_request(AppBarRequest::RestoreAll)?;
        }
        Ok(())
    });
}

fn send_app_bar_request(request: AppBarRequest) -> Result<()> {
    if APP_BAR_QUEUE.send(request).is_err() {
        return Err("The app bar queue is closed".into());
    }
    Ok(())
}

fn process_app_bar_requests(rx: crossbeam_channel::Receiver<AppBarRequest>) {
    let mut bars: HashMap<String, BarReservation> = HashMap::new();
    for request in rx {
        match request {
            AppBarRequest::Register {
                label,
                mut reservation,
            } => {
                reservation.confirmed_shell = bars
                    .get(&label)
                    .filter(|old| old.hwnd == reservation.hwnd)
                    .and_then(|old| old.confirmed_shell);
                if let Err(error) = reservation.apply() {
                    log::error!("Failed to register app bar {label}: {error}");
                }
                bars.insert(label, reservation);
            }
            AppBarRequest::Unregister { label, hwnd } => {
                AppBarData::from_handle(HWND(hwnd as _)).remove();
                if bars.get(&label).is_some_and(|bar| bar.hwnd == hwnd) {
                    bars.remove(&label);
                }
            }
            AppBarRequest::RestoreAll => restore_app_bars(&mut bars),
        }
    }
}

fn restore_app_bars(bars: &mut HashMap<String, BarReservation>) {
    bars.retain(|label, bar| {
        // A monitor disconnect or widget reload may have destroyed the window
        // since it requested its reservation.
        let alive = get_app_handle()
            .get_webview_window(label)
            .and_then(|window| hwnd(&window).ok())
            .is_some_and(|current| current.0 as isize == bar.hwnd);
        if alive {
            match bar.apply() {
                Ok(()) => {
                    log::debug!("Reapplied app bar reservation after TaskbarCreated: {label}")
                }
                Err(error) => log::warn!("Failed to restore app bar {label}: {error}"),
            }
        }
        alive
    });
}

/// Makes the webview render 1 CSS px = 1 physical px (`devicePixelRatio` = 1) on every monitor.
///
/// By default WebView2 tracks the monitor DPI itself (`ShouldDetectMonitorScaleChanges`) and
/// updates its `RasterizationScale` asynchronously after the window crosses monitors, so any
/// zoom-based compensation done from the webview races against it (and against `WM_DPICHANGED`
/// not being delivered to hidden windows). Taking ownership of the scale and pinning it to 1.0
/// removes the race entirely: the scale never changes again, whatever monitor the window is on.
pub fn lock_rasterization_scale_to_one(webview: &tauri::WebviewWindow) -> Result<()> {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Controller3;
    use windows_core::Interface;

    webview.with_webview(|platform_webview| {
        let controller = platform_webview.controller();
        let result = (|| unsafe {
            // reset any zoom compensation applied before (zoom persists across reloads)
            controller.SetZoomFactor(1.0)?;
            let controller = controller.cast::<ICoreWebView2Controller3>()?;
            controller.SetShouldDetectMonitorScaleChanges(false)?;
            controller.SetRasterizationScale(1.0)
        })();

        if let Err(err) = result {
            log::error!("Failed to lock webview rasterization scale: {err:?}");
        }
    })?;
    Ok(())
}

/// Forces the WebView2 renderer to react as if the OS was under memory pressure,
/// via the same CDP call DevTools issues internally. Because Chromium propagates
/// `Memory.simulatePressureNotification` across a shared browser process pool, `can_fire` is
/// verified both before queueing and again on the UI thread immediately before CDP dispatch.
pub fn simulate_memory_pressure<F>(
    webview: &tauri::WebviewWindow,
    cached_hwnd: WindowHandle,
    can_fire: F,
) where
    F: Fn() -> bool + Send + Sync + 'static,
{
    let window = Window::from(cached_hwnd);
    if window.is_visible() || !can_fire() {
        return;
    }

    webview
        .with_webview(move |platform_webview| {
            // Re-check both this window and its shared browser pool on the UI thread right
            // before issuing CDP so a newly shown sibling never takes a critical pressure hit.
            if window.is_visible() || !can_fire() {
                return;
            }
            let controller = platform_webview.controller();
            let core_webview = match unsafe { controller.CoreWebView2() } {
                Ok(core_webview) => core_webview,
                Err(err) => {
                    log::warn!("Failed to get ICoreWebView2 for memory pressure simulation: {err}");
                    return;
                }
            };

            let handler = webview2_com::CallDevToolsProtocolMethodCompletedHandler::create(
                Box::new(|result, _| {
                    if let Err(err) = result {
                        log::warn!("Memory.simulatePressureNotification failed: {err:?}");
                    }
                    Ok(())
                }),
            );
            let method = webview2_com::CoTaskMemPWSTR::from("Memory.simulatePressureNotification");
            let params = webview2_com::CoTaskMemPWSTR::from(r#"{"level":"critical"}"#);
            let result = unsafe {
                core_webview.CallDevToolsProtocolMethod(
                    *method.as_ref().as_pcwstr(),
                    *params.as_ref().as_pcwstr(),
                    &handler,
                )
            };

            if let Err(err) = result {
                log::warn!("Memory.simulatePressureNotification failed: {err:?}");
            }
        })
        .log_error();
}

pub fn register_process_failed_handler<F>(
    webview: &tauri::WebviewWindow,
    browser_pid: Arc<AtomicU32>,
    on_failed: F,
) -> Result<ProcessFailedGuard>
where
    F: Fn(ProcessFailedInfo) + Send + Sync + 'static,
{
    let registration = Arc::new(ProcessFailedRegistration::new());
    let reg_for_ui = registration.clone();
    let on_failed = Arc::new(on_failed);

    webview.with_webview(move |platform_webview| {
        if reg_for_ui.is_dropped() {
            return;
        }
        let core_webview = match unsafe { platform_webview.controller().CoreWebView2() } {
            Ok(core_webview) => core_webview,
            Err(err) => {
                log::warn!("Failed to get ICoreWebView2 for ProcessFailed registration: {err}");
                return;
            }
        };

        let mut pid = 0u32;
        if unsafe { core_webview.BrowserProcessId(&mut pid) }.is_ok() && pid != 0 {
            browser_pid.store(pid, Ordering::Release);
        }

        let reg_cb = reg_for_ui.clone();
        let pid_cb = browser_pid.clone();
        let on_failed_cb = on_failed.clone();
        let handler =
            webview2_com::ProcessFailedEventHandler::create(Box::new(move |sender, args| {
                if reg_cb.is_dropped() {
                    return Ok(());
                }
                let Some(args) = args else {
                    return Ok(());
                };
                let mut raw_kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                if unsafe { args.ProcessFailedKind(&mut raw_kind) }.is_err() {
                    return Ok(());
                }
                let mut reason = None;
                let mut exit_code = None;
                if let Ok(args2) = args.cast::<ICoreWebView2ProcessFailedEventArgs2>() {
                    let mut raw_reason = COREWEBVIEW2_PROCESS_FAILED_REASON::default();
                    if unsafe { args2.Reason(&mut raw_reason) }.is_ok() {
                        reason = Some(raw_reason.0);
                    }
                    let mut raw_exit_code = 0i32;
                    if unsafe { args2.ExitCode(&mut raw_exit_code) }.is_ok() {
                        exit_code = Some(raw_exit_code);
                    }
                }
                let mut current_pid = pid_cb.load(Ordering::Acquire);
                if current_pid == 0
                    && let Some(sender_wv) = sender.as_ref()
                {
                    let mut sender_pid = 0u32;
                    if unsafe { sender_wv.BrowserProcessId(&mut sender_pid) }.is_ok()
                        && sender_pid != 0
                    {
                        current_pid = sender_pid;
                        pid_cb.store(sender_pid, Ordering::Release);
                    }
                }
                on_failed_cb(ProcessFailedInfo {
                    kind: map_process_failed_kind(raw_kind),
                    reason,
                    exit_code,
                    browser_process_id: (current_pid != 0).then_some(current_pid),
                });
                Ok(())
            }));

        let mut raw_token = 0i64;
        if let Err(err) = unsafe { core_webview.add_ProcessFailed(&handler, &mut raw_token) } {
            log::warn!("Failed to register WebView2 ProcessFailed handler: {err}");
            return;
        }

        if reg_for_ui.commit_token(raw_token) {
            let _ = unsafe { core_webview.remove_ProcessFailed(raw_token) };
        }
    })?;

    Ok(ProcessFailedGuard {
        webview: webview.clone(),
        registration,
    })
}

fn map_process_failed_kind(kind: COREWEBVIEW2_PROCESS_FAILED_KIND) -> ProcessFailedKind {
    match kind {
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => {
            ProcessFailedKind::BrowserProcessExited
        }
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => {
            ProcessFailedKind::RenderProcessExited
        }
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => {
            ProcessFailedKind::RenderProcessUnresponsive
        }
        COREWEBVIEW2_PROCESS_FAILED_KIND_FRAME_RENDER_PROCESS_EXITED => {
            ProcessFailedKind::FrameRenderProcessExited
        }
        COREWEBVIEW2_PROCESS_FAILED_KIND_UTILITY_PROCESS_EXITED => {
            ProcessFailedKind::UtilityProcessExited
        }
        COREWEBVIEW2_PROCESS_FAILED_KIND_SANDBOX_HELPER_PROCESS_EXITED => {
            ProcessFailedKind::SandboxHelperProcessExited
        }
        COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED => ProcessFailedKind::GpuProcessExited,
        COREWEBVIEW2_PROCESS_FAILED_KIND_PPAPI_PLUGIN_PROCESS_EXITED => {
            ProcessFailedKind::PpapiPluginProcessExited
        }
        COREWEBVIEW2_PROCESS_FAILED_KIND_PPAPI_BROKER_PROCESS_EXITED => {
            ProcessFailedKind::PpapiBrokerProcessExited
        }
        _ => ProcessFailedKind::Unknown,
    }
}

// SAFETY: HWND in windows 0.61 (tauri) and 0.62 (ours) share the same memory layout
fn hwnd(webview: &tauri::WebviewWindow) -> Result<HWND> {
    Ok(HWND(webview.hwnd()?.0))
}

fn to_native_edge(edge: AppBarEdge) -> slu_utils::windows::AppBarEdge {
    use slu_utils::windows::AppBarEdge as Native;
    match edge {
        AppBarEdge::Left => Native::Left,
        AppBarEdge::Top => Native::Top,
        AppBarEdge::Right => Native::Right,
        AppBarEdge::Bottom => Native::Bottom,
    }
}

fn to_win32_rect(rect: &Rect) -> RECT {
    RECT {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_failed_registration_handles_drop_before_and_after_commit() {
        let reg1 = ProcessFailedRegistration::new();
        assert!(!reg1.commit_token(42));
        assert_eq!(reg1.begin_drop(), Some(42));
        assert_eq!(reg1.begin_drop(), None);

        let reg2 = ProcessFailedRegistration::new();
        assert_eq!(reg2.begin_drop(), None);
        assert!(reg2.commit_token(99));
    }

    #[test]
    fn only_a_confirmed_registration_on_the_current_shell_is_a_duplicate() {
        let mut bar = BarReservation {
            hwnd: 1,
            rect: RECT::default(),
            edge: NativeEdge::Top,
            confirmed_shell: None,
        };
        assert!(bar.confirm_registration(10, false).is_err());
        assert!(bar.confirm_registration(10, false).is_err());
        assert!(bar.confirm_registration(10, true).is_ok());
        assert!(bar.confirm_registration(10, false).is_ok());
        assert!(bar.confirm_registration(20, false).is_err());
        assert!(bar.confirm_registration(20, false).is_err());
        assert!(bar.confirm_registration(20, true).is_ok());
        assert!(bar.confirm_registration(20, false).is_ok());
    }
}
