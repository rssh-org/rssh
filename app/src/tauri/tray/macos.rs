use dispatch2::MainThreadBound;
use objc2::{define_class, msg_send, rc::Retained, sel, AnyThread, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSEventMask, NSEventModifierFlags, NSEventType, NSImage, NSMenu, NSMenuItem,
    NSSquareStatusItemLength, NSStatusBar, NSStatusBarButton, NSStatusItem,
};
use objc2_foundation::{ns_string, MainThreadMarker, NSData, NSObject, NSPoint, NSSize, NSString};
use tauri::{AppHandle, Manager};

struct StatusItemState {
    app: AppHandle,
    _item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = StatusItemState]
    struct RsshStatusItemActions;

    impl RsshStatusItemActions {
        #[unsafe(method(statusItemClicked:))]
        fn clicked(&self, button: &NSStatusBarButton) {
            let event = NSApplication::sharedApplication(self.mtm()).currentEvent();
            if event.is_some_and(|e| secondary_click(e.r#type(), e.modifierFlags())) {
                self.ivars().menu.popUpMenuPositioningItem_atLocation_inView(
                    None, NSPoint::ZERO, Some(button),
                );
            } else {
                super::restore_main_window(&self.ivars().app);
            }
        }

        #[unsafe(method(quitRssh:))]
        fn quit(&self, _item: &NSMenuItem) {
            super::quit(&self.ivars().app);
        }
    }
);

fn secondary_click(kind: NSEventType, modifiers: NSEventModifierFlags) -> bool {
    kind == NSEventType::RightMouseUp
        || (kind == NSEventType::LeftMouseUp && modifiers.contains(NSEventModifierFlags::Control))
}

pub(in crate::tauri_host) fn install(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let mtm = MainThreadMarker::new().ok_or("The RSSH status item requires the main thread")?;
    let image = NSImage::initWithData(
        NSImage::alloc(),
        &NSData::with_bytes(include_bytes!("../../../../icons/macos-status-bar.png")),
    )
    .ok_or("Invalid RSSH status icon")?;
    image.setSize(NSSize::new(18.0, 18.0));
    image.setTemplate(false);
    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSSquareStatusItemLength);
    let button = item.button(mtm).ok_or("Missing RSSH status button")?;
    button.setImage(Some(&image));
    button.setToolTip(Some(ns_string!("RSSH")));

    // Attaching a menu to NSStatusItem makes AppKit open it for the default
    // button action, including a trackpad tap or accessibility press.
    let menu = NSMenu::new(mtm);
    let actions = RsshStatusItemActions::alloc(mtm).set_ivars(StatusItemState {
        app: app.clone(),
        _item: item,
        menu: menu.clone(),
    });
    // NSObject.init has no subclass-specific preconditions.
    let actions: Retained<RsshStatusItemActions> = unsafe { msg_send![super(actions), init] };
    // Both selectors are implemented by the target class above.
    unsafe {
        let quit = menu.addItemWithTitle_action_keyEquivalent(
            &NSString::from_str(super::quit_label()),
            Some(sel!(quitRssh:)),
            ns_string!(""),
        );
        quit.setTarget(Some(&actions));
        button.setTarget(Some(&actions));
        button.setAction(Some(sel!(statusItemClicked:)));
    }
    button.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
    // NSControl and NSMenuItem both keep weak action targets.
    app.manage(MainThreadBound::new(actions, mtm));
    Ok(())
}

pub(in crate::tauri_host) fn available(app: &AppHandle) -> bool {
    app.try_state::<MainThreadBound<Retained<RsshStatusItemActions>>>()
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_secondary_clicks_open_the_status_menu() {
        let plain = NSEventModifierFlags::empty();
        assert!(!secondary_click(NSEventType::LeftMouseUp, plain));
        assert!(secondary_click(NSEventType::RightMouseUp, plain));
        assert!(secondary_click(
            NSEventType::LeftMouseUp,
            NSEventModifierFlags::Control
        ));
        assert!(!secondary_click(
            NSEventType::KeyUp,
            NSEventModifierFlags::Control
        ));
    }
}
