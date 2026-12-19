use base64::Engine;
use tauri::webview_version;
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::{app::get_app_handle, error::Result};

use super::IntegrityError;

pub fn validate_webview_runtime() -> std::result::Result<(), IntegrityError> {
    match webview_version() {
        Ok(version) => {
            let major: u32 = version
                .split('.')
                .next()
                .unwrap_or("0")
                .parse()
                .unwrap_or(0);
            if major < 110 {
                Err(IntegrityError::WebviewRuntimeOutdated)
            } else {
                Ok(())
            }
        }
        Err(_) => Err(IntegrityError::WebviewRuntimeNotInstalled),
    }
}

pub fn show_not_installed_dialog(app: &tauri::AppHandle) -> Result<()> {
    let ok_pressed = app
        .dialog()
        .message(t!("runtime.not_found_description"))
        .title(t!("runtime.not_found"))
        .kind(MessageDialogKind::Error)
        .buttons(MessageDialogButtons::OkCustom(
            t!("runtime.download").to_string(),
        ))
        .blocking_show();
    if ok_pressed {
        open_webview2_download()?;
    }
    Ok(())
}

pub fn show_outdated_dialog(app: &tauri::AppHandle) -> Result<()> {
    let ok_pressed = app
        .dialog()
        .message(t!("runtime.outdated_description", min_version = "110"))
        .title(t!("runtime.outdated"))
        .kind(MessageDialogKind::Error)
        .buttons(MessageDialogButtons::OkCustom(
            t!("runtime.download").to_string(),
        ))
        .blocking_show();
    if ok_pressed {
        open_webview2_download()?;
    }
    Ok(())
}

fn open_webview2_download() -> Result<()> {
    let url = "https://developer.microsoft.com/en-us/microsoft-edge/webview2/?form=MA13LH#download";
    crate::platform::shell::open(url)
}

/// Try creating a webview window, tauri for some reason could panic stopping the setup hook and for some reason
/// the panic hook is not catching this so this implementation is a workaround for that.
pub async fn check_for_webview_optimal_state() -> bool {
    // The first WebView2 environment of a cold profile can take several seconds to be created.
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
    log::info!("Testing webview optimal state...");

    let (tx, rx) = tokio::sync::oneshot::channel::<Result<()>>();

    std::thread::spawn(move || {
        let _ = tx.send(create_probe_window());
    });

    await_webview_check(rx, TIMEOUT).await
}

fn create_probe_window() -> Result<()> {
    let label = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("@seelen/integrity");
    let window = tauri::WebviewWindowBuilder::new(
        get_app_handle(),
        &label,
        tauri::WebviewUrl::App("vanilla/integrity/index.html".into()),
    )
    .visible(false)
    .build()?;

    let handle_check = crate::widgets::webview::native_window(&window);
    let destroy_res = window.destroy();
    handle_check?;
    destroy_res?;
    Ok(())
}

async fn await_webview_check(
    rx: tokio::sync::oneshot::Receiver<Result<()>>,
    timeout: std::time::Duration,
) -> bool {
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(Ok(()))) => {
            log::info!("Webview optimal state confirmed.");
            true
        }
        Ok(Ok(Err(err))) => {
            log::error!("Webview optimal state check failed: {err}");
            false
        }
        // the sender was dropped: the probe thread panicked or aborted
        Ok(Err(_)) => {
            log::error!("Webview optimal state check panicked.");
            false
        }
        Err(_) => {
            log::error!("Webview optimal state check timed out after {timeout:?}.");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn webview_check_accepts_explicit_ok_only() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let (tx, rx) = tokio::sync::oneshot::channel();
            tx.send(Ok(())).unwrap();
            assert!(await_webview_check(rx, Duration::from_millis(50)).await);
        });
    }

    #[test]
    fn webview_check_rejects_error_dropped_sender_and_timeout() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            // Explicit Err from probe thread
            let (tx, rx) = tokio::sync::oneshot::channel();
            tx.send(Err("build failed".into())).unwrap();
            assert!(!await_webview_check(rx, Duration::from_millis(50)).await);

            // Sender dropped without sending (e.g. thread panic)
            let (tx, rx) = tokio::sync::oneshot::channel::<Result<()>>();
            drop(tx);
            assert!(!await_webview_check(rx, Duration::from_millis(50)).await);

            // Timeout with late send arriving after deadline
            let (tx, rx) = tokio::sync::oneshot::channel::<Result<()>>();
            assert!(!await_webview_check(rx, Duration::from_millis(10)).await);
            assert!(tx.send(Ok(())).is_err());
        });
    }
}
