use tauri::{AppHandle, Manager};

#[cfg(linux)]
mod linux;
#[cfg(linux)]
pub(super) use linux::{available, install};
#[cfg(macos)]
mod macos;
#[cfg(macos)]
pub(super) use macos::{available, install};

fn quit_label() -> &'static str {
    let locale = sys_locale::get_locale().unwrap_or_default();
    if locale
        .split('-')
        .next()
        .is_some_and(|lang| lang.eq_ignore_ascii_case("zh"))
    {
        "退出"
    } else {
        "Quit"
    }
}

pub(super) fn restore_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        if let Err(error) = window
            .show()
            .and_then(|_| window.unminimize())
            .and_then(|_| window.set_focus())
        {
            log::warn!("Failed to restore the RSSH window: {error}");
        }
    }
}

fn quit(app: &AppHandle) {
    // Destroy bypasses close-to-tray and runs each window's session cleanup.
    // The native event loop exits after the final window is destroyed.
    for window in app.webview_windows().into_values() {
        if let Err(error) = window.destroy() {
            log::error!("Failed to close window {}: {error}", window.label());
        }
    }
}

#[cfg(windows)]
const TRAY_ID: &str = "rssh";

#[cfg(windows)]
pub(super) fn available(app: &AppHandle) -> bool {
    // Explorer can reject NIM_ADD while Tauri retains the icon for a later restart.
    // NIM_MODIFY also succeeds for registered icons in the collapsed overflow area.
    app.tray_by_id(TRAY_ID)
        .is_some_and(|tray| tray.set_tooltip(Some("RSSH")).is_ok())
}

#[cfg(windows)]
pub(super) fn install(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let quit_item = MenuItem::with_id(app, "rssh-tray-quit", quit_label(), true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&quit_item])?;
    let icon = app
        .default_window_icon()
        .ok_or("Missing RSSH application icon")?;
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon.clone())
        .tooltip("RSSH")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                restore_main_window(tray.app_handle());
            }
        })
        .on_menu_event(move |app, event| {
            if event.id() == quit_item.id() {
                quit(app);
            }
        })
        .build(app)?;
    Ok(())
}
