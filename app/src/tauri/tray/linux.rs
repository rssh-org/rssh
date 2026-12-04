use std::sync::Mutex;
use std::time::Duration;

use gtk::prelude::GtkWindowExt;
use ksni::{menu::StandardItem, TrayMethods};
use tauri::{image::Image, AppHandle, Manager};
use tokio::sync::watch;

use super::{quit, quit_label, restore_main_window};

#[derive(Default)]
struct TrayHost(Mutex<Option<watch::Receiver<bool>>>);

impl TrayHost {
    fn available(&self) -> bool {
        self.0.lock().unwrap().as_ref().is_some_and(|online| {
            // A dropped sender also means that the D-Bus service stopped.
            online.has_changed().is_ok() && *online.borrow()
        })
    }
}

struct Tray {
    app: AppHandle,
    icon: ksni::Icon,
    online: watch::Sender<bool>,
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "rssh".into()
    }

    fn title(&self) -> String {
        "RSSH".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![self.icon.clone()]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let Some(main) = self.app.get_webview_window("main") else {
            return;
        };
        let token = ksni::current_xdg_activation_token().or_else(|| {
            // A Wayland panel can deliver its activation token just after the click.
            std::thread::sleep(std::time::Duration::from_millis(1));
            ksni::current_xdg_activation_token()
        });
        if let Err(error) = self
            .app
            .run_on_main_thread(move || match main.gtk_window() {
                Ok(window) => {
                    if let Some(token) = token {
                        window.set_startup_id(&token);
                    }
                    window.present();
                }
                Err(error) => log::warn!("Failed to restore the RSSH window: {error}"),
            })
        {
            log::warn!("Failed to schedule main window activation: {error}");
        }
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        vec![StandardItem {
            label: quit_label().into(),
            activate: Box::new(|tray: &mut Self| quit(&tray.app)),
            ..Default::default()
        }
        .into()]
    }

    fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
        self.online.send_replace(false);
        log::warn!("System tray host went offline: {reason:?}");
        // A fresh registration will verify the next host before permitting close-to-tray.
        false
    }
}

fn recover_hidden_window(app: &AppHandle) {
    // Serialize recovery with a close request already being handled on the UI thread.
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        if let Some(window) = handle.get_webview_window("main") {
            match window.is_visible() {
                Ok(false) => restore_main_window(&handle),
                Ok(true) => {}
                Err(error) => log::warn!("Failed to check main window visibility: {error}"),
            }
        }
    }) {
        log::warn!("Failed to schedule main window recovery: {error}");
    }
}

fn status_notifier_icon(image: &Image<'_>) -> ksni::Icon {
    let mut data = image.rgba().to_vec();
    for pixel in data.chunks_exact_mut(4) {
        pixel.rotate_right(1); // RGBA to network-order ARGB
    }
    ksni::Icon {
        width: image.width() as i32,
        height: image.height() as i32,
        data,
    }
}

pub(crate) fn install(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let icon = app
        .default_window_icon()
        .ok_or("Missing RSSH window icon")?;
    let icon = status_notifier_icon(icon);
    app.manage(TrayHost::default());
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            let (sender, mut online) = watch::channel(true);
            let tray = Tray {
                app: app.clone(),
                icon: icon.clone(),
                online: sender,
            };
            match tray.spawn().await {
                Ok(handle) => {
                    // Publish only after both registration and the host check succeed.
                    *app.state::<TrayHost>().0.lock().unwrap() = Some(online.clone());
                    let _ = online.wait_for(|ready| !ready).await;
                    *app.state::<TrayHost>().0.lock().unwrap() = None;
                    recover_hidden_window(&app);
                    handle.shutdown().await;
                }
                Err(error) => log::debug!("System tray registration unavailable: {error}"),
            }
            // A panel may be enabled or started after RSSH.
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    Ok(())
}

pub(crate) fn available(app: &AppHandle) -> bool {
    app.try_state::<TrayHost>()
        .is_some_and(|host| host.available())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_live_registered_host_allows_hiding_the_window() {
        let host = TrayHost::default();
        let (first, online) = watch::channel(true);
        assert!(!host.available()); // D-Bus registration is still pending.
        *host.0.lock().unwrap() = Some(online);
        assert!(host.available());
        first.send_replace(false);
        assert!(!host.available());

        let (second, online) = watch::channel(true);
        *host.0.lock().unwrap() = Some(online);
        assert!(host.available());
        drop(second);
        assert!(!host.available());
    }

    #[test]
    fn status_notifier_pixmap_keeps_transparency_and_channel_order() {
        let image = Image::new(&[1, 2, 3, 255, 4, 5, 6, 0], 2, 1);
        let icon = status_notifier_icon(&image);
        assert_eq!((icon.width, icon.height), (2, 1));
        assert_eq!(icon.data, [255, 1, 2, 3, 0, 4, 5, 6]);
    }
}
