//! ArkUI window creation and rollback. Shared callers see one completed operation.

#[cfg(ohos)]
use rssh_host::platform::host::AppWindowPurpose;

pub(crate) fn native_title(_requested: &str) -> &str {
    // HarmonyOS main-window setWindowTitle also calls SetMissionLabel. Page or
    // terminal titles would replace the application name in Recent Tasks.
    "RSSH"
}

fn check_window_capabilities(
    desktop_device: bool,
    multi_window: bool,
    local_pty: bool,
    requires_pty: bool,
) -> Result<(), String> {
    if !desktop_device || !multi_window {
        return Err("Additional windows are unavailable on this device".into());
    }
    if requires_pty && !local_pty {
        return Err("Local analysis requires a working local terminal".into());
    }
    Ok(())
}

#[cfg(ohos)]
pub(crate) async fn ensure_available(purpose: AppWindowPurpose) -> Result<(), String> {
    let device = crate::device::query().await.map_err(|error| {
        log::warn!("Cannot query native window capabilities: {error}");
        "HarmonyOS system services are unavailable; restart RSSH and try again".to_string()
    })?;
    let desktop_device = device.class() == crate::device::DeviceClass::Desktop;
    let requires_pty = matches!(purpose, AppWindowPurpose::LocalAnalysis);
    let local_pty = desktop_device
        && device.multi_window
        && requires_pty
        && crate::device::local_pty_available().await;
    check_window_capabilities(desktop_device, device.multi_window, local_pty, requires_pty)
}

#[cfg(ohos)]
pub(crate) fn close_main_to_tray(main: tauri::WebviewWindow) -> crate::error::AppResult<()> {
    use openharmony_ability_plugin_window::{ManagedWindowCommand, WindowExt};
    use std::sync::Arc;
    use tokio::sync::Mutex;

    let client = Arc::new(Mutex::new(
        crate::app()?.window().map_err(crate::native_error)?,
    ));
    let window = main.clone();
    main.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let Ok(client) = client.clone().try_lock_owned() else {
                return;
            };
            let window = window.clone();
            tauri::async_runtime::spawn(async move {
                // Tauri's minimize() only queues the command. Await the result from ArkUI.
                let minimize = client.update_managed_window(ManagedWindowCommand {
                    window_id: 0,
                    operation: "minimized".into(),
                    value: Some(true),
                    text: None,
                    x: None,
                    y: None,
                });
                finish_tray_close(minimize, || {
                    if let Err(error) = window.destroy() {
                        log::error!("Failed to close the main window: {error}");
                    }
                })
                .await;
            });
        }
    });
    Ok(())
}

async fn finish_tray_close<E: std::fmt::Display>(
    minimize: impl std::future::Future<Output = Result<(), E>>,
    close: impl FnOnce(),
) {
    if let Err(error) = minimize.await {
        log::warn!("Failed to minimize the main window, closing it: {error}");
        close();
    }
}

#[cfg(ohos)]
pub(crate) async fn confirm_creation(window: tauri::WebviewWindow) -> Result<(), String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let registered = window.with_webview(move |native| {
        native.on_created(move |result| {
            let _ = sender.send(result);
        });
    });
    confirm_native_creation(
        registered.map_err(|error| error.to_string()),
        receiver,
        move || {
            // build() reserves the logical Tauri window before ArkUI/ArkWeb finish.
            // Failure or cancellation must remove that reservation and its surface.
            if let Err(error) = window.destroy() {
                log::error!("Failed to remove an unsuccessful native window: {error}");
            }
        },
    )
    .await
}

struct PendingWindow<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for PendingWindow<F> {
    fn drop(&mut self) {
        if let Some(rollback) = self.0.take() {
            rollback();
        }
    }
}

async fn confirm_native_creation(
    registered: Result<(), String>,
    created: tokio::sync::oneshot::Receiver<Result<(), String>>,
    rollback: impl FnOnce(),
) -> Result<(), String> {
    let mut pending = PendingWindow(Some(rollback));
    registered?;
    created
        .await
        .map_err(|_| "Window closed before native creation completed".to_string())??;
    pending.0.take();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tray_close_waits_for_the_native_result_before_destroying_the_window() {
        for native_result in [Ok(()), Err("window manager rejected minimize")] {
            let (send_result, result) = tokio::sync::oneshot::channel();
            let (notify_close, mut closed) = tokio::sync::oneshot::channel();
            let finish = tokio::spawn(finish_tray_close(
                async move { result.await.unwrap() },
                move || {
                    notify_close.send(()).unwrap();
                },
            ));

            tokio::task::yield_now().await;
            assert_eq!(
                closed.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            );
            send_result.send(native_result).unwrap();
            finish.await.unwrap();
            assert_eq!(closed.await.is_ok(), native_result.is_err());
        }
    }

    #[test]
    fn native_title_keeps_the_packaged_app_name_for_every_page() {
        let resources: serde_json::Value = serde_json::from_str(include_str!(
            "../app/AppScope/resources/base/element/string.json"
        ))
        .unwrap();
        let app_name = resources["string"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "app_name")
            .unwrap()["value"]
            .as_str()
            .unwrap();
        for requested in [
            "首页",
            "Settings",
            "user@host:~",
            "RSSH — Local Analysis",
            "",
        ] {
            assert_eq!(native_title(requested), app_name);
        }
    }

    #[test]
    fn native_creation_waits_and_rolls_back_native_failure() {
        use std::{
            cell::Cell,
            future::Future,
            task::{Context, Poll, Waker},
        };
        let closed = Cell::new(0);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let mut pending = Box::pin(confirm_native_creation(Ok(()), receiver, || {
            closed.set(closed.get() + 1)
        }));
        let mut context = Context::from_waker(Waker::noop());
        assert!(pending.as_mut().poll(&mut context).is_pending());
        assert_eq!(closed.get(), 0);
        sender.send(Err("OS window limit".into())).unwrap();
        assert_eq!(
            pending.as_mut().poll(&mut context),
            Poll::Ready(Err("OS window limit".into()))
        );
        drop(pending);
        assert_eq!(closed.get(), 1);
    }

    #[test]
    fn cancelled_native_creation_removes_its_logical_reservation() {
        use std::{
            cell::Cell,
            future::Future,
            task::{Context, Waker},
        };
        let closed = Cell::new(false);
        let (_sender, receiver) = tokio::sync::oneshot::channel();
        let mut pending = Box::pin(confirm_native_creation(Ok(()), receiver, || {
            closed.set(true)
        }));
        assert!(pending
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        drop(pending);
        assert!(closed.get());
    }

    #[tokio::test]
    async fn successful_native_creation_transfers_ownership_without_closing() {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        sender.send(Ok(())).unwrap();
        assert!(confirm_native_creation(Ok(()), receiver, || panic!(
            "ready window must stay open"
        ))
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn missing_native_callback_and_registration_failure_both_roll_back() {
        use std::cell::Cell;
        for registered in [Ok(()), Err("dispatcher closed".into())] {
            let closed = Cell::new(false);
            let (sender, receiver) = tokio::sync::oneshot::channel();
            drop(sender);
            assert!(
                confirm_native_creation(registered, receiver, || closed.set(true))
                    .await
                    .is_err()
            );
            assert!(closed.get());
        }
    }

    #[test]
    fn phone_tablet_and_unavailable_window_service_reject_both_entry_points() {
        for (desktop, multi_window) in [(false, false), (false, true), (true, false)] {
            for requires_pty in [false, true] {
                assert_eq!(
                    check_window_capabilities(desktop, multi_window, true, requires_pty),
                    Err("Additional windows are unavailable on this device".into()),
                );
            }
        }
    }

    #[test]
    fn pty_restrictions_block_analysis_but_not_remote_tab_windows() {
        assert!(check_window_capabilities(true, true, false, false).is_ok());
        assert_eq!(
            check_window_capabilities(true, true, false, true),
            Err("Local analysis requires a working local terminal".into()),
        );
        assert!(check_window_capabilities(true, true, true, true).is_ok());
    }
}
