#[cfg(windows)]
mod windows;

#[cfg(windows)]
use self::windows as imp;

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use base64::Engine;
use seelen_core::{
    Rect,
    resource::WidgetId,
    state::{Widget, WidgetLoader, WidgetPreset},
    system_state::{AppBarEdge, MonitorId, WindowHandle},
};

use tauri::Manager;

use crate::{
    app::get_app_handle,
    error::{Result, ResultLogExt},
    platform::{shell, window::Window},
    state::FULL_STATE,
    utils::constants::SEELEN_COMMON,
    widgets::recovery::ProcessFailedInfo,
};

pub struct WidgetWebview {
    pub inner: tauri::WebviewWindow,
    cached_hwnd: WindowHandle,
    data_dir: PathBuf,
    browser_pid: Arc<AtomicU32>,
    #[cfg(windows)]
    process_failed_guard: Option<imp::ProcessFailedGuard>,
}

/// Opaque RAII handle holding the WebView2 `ProcessFailed` COM subscription so callers can
/// explicitly detach and unregister it BEFORE `tauri::WebviewWindow::destroy()` clears the window.
pub struct DetachedProcessFailedGuard {
    #[cfg(windows)]
    _guard: imp::ProcessFailedGuard,
}

impl WidgetWebview {
    pub fn create(
        widget: &Widget,
        label: &WidgetWebviewLabel,
        owner_hwnd: Option<WindowHandle>,
    ) -> Result<Self> {
        let state = FULL_STATE.load();
        let title = widget.metadata.display_name.get(state.locale());

        let env_override = std::env::var("SEELEN_WEBVIEW_PROCESS_PER_SITE").ok();
        let (unstable_optimizations, unstable_source) = resolve_unstable_optimizations(
            state.settings.unstable_optimizations,
            env_override.as_deref(),
        );
        let args = WebviewArgs::create(
            state.settings.hardware_acceleration || widget.force_hardware_acceleration,
            unstable_optimizations,
        );
        static LOG_WEBVIEW_MODE: std::sync::Once = std::sync::Once::new();
        LOG_WEBVIEW_MODE.call_once(|| {
            log::info!(
                "WebView2 process-per-site mode: unstable_optimizations={} (source={}), data_dir={}",
                unstable_optimizations,
                unstable_source,
                args.data_directory().display()
            );
        });

        let url = match widget.loader {
            WidgetLoader::Legacy => {
                return Err("Legacy widgets are not supported by the new widget loader".into());
            }
            WidgetLoader::InternalReact => {
                let resource_name = widget
                    .id
                    .resource_name()
                    .ok_or("Can't get internal resource path")?;
                tauri::WebviewUrl::App(format!("react/{resource_name}/index.html").into())
            }
            WidgetLoader::Internal => {
                let resource_name = widget
                    .id
                    .resource_name()
                    .ok_or("Can't get internal resource path")?;
                tauri::WebviewUrl::App(format!("svelte/{resource_name}/index.html").into())
            }
            WidgetLoader::ThirdParty => {
                tauri::WebviewUrl::App("vanilla/third_party/index.html".into())
            }
        };

        let mut builder = tauri::WebviewWindowBuilder::new(get_app_handle(), &label.raw, url)
            .title(title)
            .transparent(true)
            .visible(false);

        if matches!(
            widget.preset,
            WidgetPreset::Desktop | WidgetPreset::Overlay | WidgetPreset::Popup
        ) {
            builder = builder
                .decorations(false)
                .shadow(false)
                .skip_taskbar(true)
                .minimizable(false)
                .maximizable(false)
                .closable(false);
        }

        if matches!(widget.preset, WidgetPreset::Desktop | WidgetPreset::Overlay) {
            builder = builder.focusable(false).focused(false);
        }

        match widget.preset {
            WidgetPreset::Desktop => {
                builder = builder.always_on_bottom(true);
            }
            WidgetPreset::Overlay | WidgetPreset::Popup => {
                // the window manager overlay is not topmost, its z-order is handled by the wm hook
                let always_on_top = widget.id != WidgetId::known_wm();
                builder = builder.always_on_top(always_on_top).resizable(false);
            }
            _ => {}
        }

        if let Some(owner) = owner_hwnd {
            builder = imp::set_owner(builder, &Window::from(owner));
        }

        let data_dir = args.data_directory();
        let window = builder
            // wry silently denies new windows if no handler is set, so `target="_blank"` links
            // and `window.open` did nothing (tauri-plugin-shell used to intercept these clicks).
            // External links are opened on the default handler instead.
            .on_new_window(|url, _features| {
                if matches!(url.scheme(), "http" | "https" | "mailto" | "tel") {
                    shell::open(url.as_str()).log_error();
                }
                tauri::webview::NewWindowResponse::Deny
            })
            .data_directory(data_dir.clone())
            .additional_browser_args(&args.to_string())
            .build()?;

        // Widgets handle their own show/hide animations, avoid the ones from the system.
        imp::disable_system_transitions(&window).log_error();
        let cached_hwnd = match imp::native_window(&window) {
            Ok(native) => native.handle(),
            Err(err) => {
                // Clean up the unmanaged Tauri window explicitly so it never leaks on error.
                let _ = window.destroy();
                return Err(err);
            }
        };
        Ok(Self {
            inner: window,
            cached_hwnd,
            data_dir,
            browser_pid: Arc::new(AtomicU32::new(0)),
            #[cfg(windows)]
            process_failed_guard: None,
        })
    }

    pub fn cached_hwnd(&self) -> WindowHandle {
        self.cached_hwnd
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn browser_process_id(&self) -> Option<u32> {
        let pid = self.browser_pid.load(Ordering::Acquire);
        (pid != 0).then_some(pid)
    }

    /// Registers a native WebView2 `ProcessFailed` listener owned by this `WidgetWebview`.
    /// Unregistered automatically before native window destruction on `Drop`.
    pub fn attach_process_failed_handler<F>(&mut self, on_failed: F) -> Result<()>
    where
        F: Fn(ProcessFailedInfo) + Send + Sync + 'static,
    {
        #[cfg(windows)]
        {
            self.process_failed_guard = Some(imp::register_process_failed_handler(
                &self.inner,
                self.browser_pid.clone(),
                on_failed,
            )?);
        }
        #[cfg(not(windows))]
        let _ = on_failed;
        Ok(())
    }

    /// Detaches and returns the `ProcessFailed` COM registration guard so callers can drop it
    /// strictly outside map locks and strictly BEFORE calling `tauri::WebviewWindow::destroy()`.
    pub fn take_process_failed_guard(&mut self) -> Option<DetachedProcessFailedGuard> {
        #[cfg(windows)]
        {
            self.process_failed_guard
                .take()
                .map(|_guard| DetachedProcessFailedGuard { _guard })
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    /// Handle to the underlying webview, cheap to clone, safe to hold outside
    /// this struct's lifetime (unlike `WidgetWebview` itself, which destroys the
    /// native window on drop).
    pub fn handle(&self) -> tauri::WebviewWindow {
        self.inner.clone()
    }
}

/// Starts the OS workarounds that keep the widgets z-order healthy (e.g. always-on-top widgets
/// losing their topmost effect because of third-party apps).
pub fn start_z_order_guard() {
    imp::start_topmost_guard();
}

pub fn listen_for_shell_restart() {
    imp::listen_for_shell_restart();
}

/// Native window of a webview, to use the generic window operations on it.
pub fn native_window(webview: &tauri::WebviewWindow) -> Result<Window> {
    imp::native_window(webview)
}

/// Checks whether two Tauri webview handles refer to the exact same native OS window.
pub fn same_native_window(a: &tauri::WebviewWindow, b: &tauri::WebviewWindow) -> bool {
    match (imp::native_window(a), imp::native_window(b)) {
        (Ok(wa), Ok(wb)) => wa.handle() == wb.handle(),
        _ => false,
    }
}

/// Moves and resizes the webview window, redrawing its content.
pub fn set_position(webview: &tauri::WebviewWindow, rect: &Rect) -> Result<()> {
    imp::set_position(webview, rect)
}

/// Reserves the area of the screen edge occupied by the webview (toolbar, dock), so maximized
/// windows of other apps don't cover it.
pub fn register_app_bar(
    webview: &tauri::WebviewWindow,
    rect: &Rect,
    edge: AppBarEdge,
) -> Result<()> {
    imp::register_app_bar(webview, rect, edge)
}

pub fn unregister_app_bar(webview: &tauri::WebviewWindow) -> Result<()> {
    imp::unregister_app_bar(webview)
}

/// Makes the webview render 1 CSS px = 1 physical px (`devicePixelRatio` = 1) on every monitor.
pub fn lock_rasterization_scale_to_one(webview: &tauri::WebviewWindow) -> Result<()> {
    imp::lock_rasterization_scale_to_one(webview)
}

/// Makes the webview release unused memory when both it and its shared browser pool are hidden.
/// Uses the pre-cached `WindowHandle` to avoid blocking Tokio workers on Wry `webview.hwnd()`.
pub fn simulate_memory_pressure<F>(
    webview: &tauri::WebviewWindow,
    cached_hwnd: WindowHandle,
    can_fire: F,
) where
    F: Fn() -> bool + Send + Sync + 'static,
{
    imp::simulate_memory_pressure(webview, cached_hwnd, can_fire)
}

impl Drop for WidgetWebview {
    fn drop(&mut self) {
        // Unregister COM ProcessFailed token BEFORE destroying `self.inner` so `with_webview`
        // still reaches the live WebView2 controller instead of being skipped after window removal.
        #[cfg(windows)]
        drop(self.process_failed_guard.take());

        // Only destroy if Tauri's manager still holds this exact native window.
        // Matching by handle (not only by label) prevents a late Drop from an older
        // generation from destroying a newly created replacement with the same label,
        // and avoids re-entrant ZwUserDestroyWindow after WindowEvent::Destroyed.
        let label = self.inner.label().to_owned();
        if let Some(current) = get_app_handle().get_webview_window(&label)
            && same_native_window(&self.inner, &current)
        {
            let _ = self.inner.destroy();
        }
    }
}

// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WidgetWebviewLabel {
    /// this should be used as the real webview label
    pub raw: String,
    /// this is the decoded label, useful for debugging and logging
    pub decoded: String,
    /// widget id from this label was created
    pub widget_id: WidgetId,
    pub monitor_id: Option<MonitorId>,
    pub instance_id: Option<uuid::Uuid>,
}

impl WidgetWebviewLabel {
    pub fn new(
        widget_id: &WidgetId,
        monitor_id: Option<&str>,
        instance_id: Option<&uuid::Uuid>,
    ) -> Self {
        let mut label = widget_id.to_string();
        let with_monitor_id = monitor_id.is_some();
        let with_instance_id = instance_id.is_some();
        if with_monitor_id || with_instance_id {
            label.push('?');
        }

        if let Some(monitor_id) = monitor_id {
            label.push_str(&format!("monitorId={}", urlencoding::encode(monitor_id)));
        }

        if let Some(instance_id) = instance_id {
            if with_monitor_id {
                label.push('&');
            }
            label.push_str(&format!(
                "instanceId={}",
                urlencoding::encode(&instance_id.to_string())
            ));
        }

        Self {
            raw: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&label),
            decoded: label,
            widget_id: widget_id.clone(),
            monitor_id: monitor_id.map(MonitorId::from),
            instance_id: instance_id.cloned(),
        }
    }

    pub fn try_from_raw(raw: &str) -> Result<Self> {
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw)?;
        let decoded = String::from_utf8(decoded)?;

        let mut parts = decoded.splitn(2, '?');
        let widget_id = WidgetId::from(parts.next().expect("Invalid label"));

        let mut monitor_id = None;
        let mut instance_id = None;
        if let Some(query) = parts.next() {
            for param in query.split('&') {
                if let Some(value) = param.strip_prefix("monitorId=") {
                    let decoded_value = urlencoding::decode(value).unwrap_or_default();
                    monitor_id = Some(MonitorId::from(decoded_value.as_ref()));
                } else if let Some(value) = param.strip_prefix("instanceId=") {
                    let decoded_value = urlencoding::decode(value).unwrap_or_default();
                    instance_id = decoded_value.parse::<uuid::Uuid>().ok();
                }
            }
        }

        Ok(Self {
            raw: raw.to_string(),
            decoded,
            widget_id,
            monitor_id,
            instance_id,
        })
    }
}

impl std::fmt::Display for WidgetWebviewLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.decoded)
    }
}

// =============================================================================

pub struct WebviewArgs {
    args: Vec<String>,
    with_gpu: bool,
    unstable: bool,
}

impl WebviewArgs {
    const BASE_ARGS: &[&str] = &[
        "--disable-features=translate,msWebOOUI,msPdfOOUI,msSmartScreenProtection,RendererAppContainer,BackForwardCache,InterestCohort,SharedArrayBuffer,CalculateNativeWinOcclusion,OptimizationHints,AutofillServerCommunication,PaintHolding",
        "--no-first-run",
        "--disable-site-isolation-trials",
        "--disk-cache-size=0",
        "--disable-application-cache",
        "--media-cache-size=0",
        "--disable-extensions",
        "--disable-component-extensions-with-background-pages",
        "--disable-ipc-flooding-protection",
        "--disable-breakpad",
        "--disable-crash-reporter",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-backgrounding-occluded-windows",
        // prevents the browser from lowering the CPU priority of invisible windows, oposite of what we want
        // "--disable-renderer-backgrounding"
        "--disable-sync",
        "--no-pings",
        // maybe causes more resources than it reduces
        // "--aggressive-cache-discard",
    ];

    const GPU_ARGS: &[&str] = &[
        "--enable-gpu",
        "--enable-accelerated-video-decode",
        "--enable-gpu-rasterization",
        "--enable-zero-copy",
        "--enable-native-gpu-memory-buffers",
        "--enable-oop-rasterization",
        "--use-angle=d3d11", // Media Foundation + DXVA + D3D11 in windows is the most optimized
    ];

    const PERFORMANCE_ARGS: &[&str] = &[
        // unstable flag that causes more issues than it solves
        // "--enable-low-end-device-mode",
        // this completely removes the gpu process
        "--in-process-gpu",
        "--disable-gpu",
        "--disable-gpu-compositing",
        "--disable-gpu-shader-disk-cache",
        "--disable-accelerated-video-encode",
        "--disable-gpu-rasterization",
        "--disable-software-rasterizer",
    ];

    const UNSTABLE_OPTIMIZATIONS: &[&str] = &[
        // this reduces ram usage but if a widget crashes it will crash
        // all widgets with the same loader, so it's not worth it
        "--process-per-site",
    ];

    pub fn create(with_gpu: bool, unstable_optimizations: bool) -> Self {
        let mut args: Vec<String> = Self::BASE_ARGS.iter().map(|s| s.to_string()).collect();

        if with_gpu {
            args.extend(Self::GPU_ARGS.iter().map(|s| s.to_string()));
        } else {
            args.extend(Self::PERFORMANCE_ARGS.iter().map(|s| s.to_string()));
        };

        if unstable_optimizations {
            args.extend(Self::UNSTABLE_OPTIMIZATIONS.iter().map(|s| s.to_string()));
        }

        Self {
            args,
            with_gpu,
            unstable: unstable_optimizations,
        }
    }

    pub fn data_directory(&self) -> PathBuf {
        let foldername = match (self.with_gpu, self.unstable) {
            (true, true) => "gpu-unstable",
            (true, false) => "gpu",
            (false, true) => "no-gpu-unstable",
            (false, false) => "no-gpu",
        };

        SEELEN_COMMON.app_cache_dir().join(foldername)
    }
}

impl std::fmt::Display for WebviewArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.args.join(" "))
    }
}

fn resolve_unstable_optimizations(
    setting: bool,
    env_override: Option<&str>,
) -> (bool, &'static str) {
    match env_override.map(str::trim) {
        Some(v) if v == "1" || v.eq_ignore_ascii_case("true") => {
            (true, "env:SEELEN_WEBVIEW_PROCESS_PER_SITE")
        }
        Some(v) if v == "0" || v.eq_ignore_ascii_case("false") => {
            (false, "env:SEELEN_WEBVIEW_PROCESS_PER_SITE")
        }
        _ => (setting, "settings"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_unstable_optimizations_respects_env_override_and_falls_back() {
        assert_eq!(
            resolve_unstable_optimizations(false, Some("1")),
            (true, "env:SEELEN_WEBVIEW_PROCESS_PER_SITE")
        );
        assert_eq!(
            resolve_unstable_optimizations(false, Some(" true ")),
            (true, "env:SEELEN_WEBVIEW_PROCESS_PER_SITE")
        );
        assert_eq!(
            resolve_unstable_optimizations(true, Some("0")),
            (false, "env:SEELEN_WEBVIEW_PROCESS_PER_SITE")
        );
        assert_eq!(
            resolve_unstable_optimizations(true, Some("FALSE")),
            (false, "env:SEELEN_WEBVIEW_PROCESS_PER_SITE")
        );
        assert_eq!(
            resolve_unstable_optimizations(true, None),
            (true, "settings")
        );
        assert_eq!(
            resolve_unstable_optimizations(false, Some("")),
            (false, "settings")
        );
        assert_eq!(
            resolve_unstable_optimizations(true, Some("invalid")),
            (true, "settings")
        );
    }
}
