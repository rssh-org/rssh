use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use gtk::prelude::GtkWindowExt;
use ksni::{menu::StandardItem, TrayMethods};
use tauri::{image::Image, AppHandle, Manager};

use super::{quit, quit_label, restore_main_window};

struct TrayHost(Arc<AtomicBool>);

struct Tray {
    app: AppHandle,
    icon: ksni::Icon,
    online: Arc<AtomicBool>,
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
        self.online.store(false, Ordering::Release);
        log::warn!("System tray host went offline: {reason:?}");

        // Serialize recovery with a close request already being handled on the UI thread.
        let app = self.app.clone();
        if let Err(error) = self.app.run_on_main_thread(move || {
            if let Some(window) = app.get_webview_window("main") {
                match window.is_visible() {
                    Ok(false) => restore_main_window(&app),
                    Ok(true) => {}
                    Err(error) => log::warn!("Failed to check main window visibility: {error}"),
                }
            }
        }) {
            log::warn!("Failed to schedule main window recovery: {error}");
        }
        true
    }

    fn watcher_online(&self) {
        self.online.store(true, Ordering::Release);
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
    let online = Arc::new(AtomicBool::new(true));
    let tray = Tray {
        app: app.clone(),
        icon: status_notifier_icon(icon),
        online: online.clone(),
    };
    tauri::async_runtime::block_on(tray.spawn())?;
    app.manage(TrayHost(online));
    Ok(())
}

pub(crate) fn available(app: &AppHandle) -> bool {
    app.try_state::<TrayHost>()
        .is_some_and(|host| host.0.load(Ordering::Acquire))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_notifier_pixmap_keeps_transparency_and_channel_order() {
        let image = Image::new(&[1, 2, 3, 255, 4, 5, 6, 0], 2, 1);
        let icon = status_notifier_icon(&image);
        assert_eq!((icon.width, icon.height), (2, 1));
        assert_eq!(icon.data, [255, 1, 2, 3, 0, 4, 5, 6]);
    }
}
