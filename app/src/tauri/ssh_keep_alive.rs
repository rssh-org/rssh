use tauri::plugin::{Builder, TauriPlugin};
use tauri::{Manager, Wry};
use tokio::sync::watch;

pub(super) struct SshActivity(pub(super) watch::Sender<usize>);

pub(super) fn init() -> TauriPlugin<Wry> {
    Builder::new("ssh-keep-alive")
        .setup(|app, api| {
            let handle = api.register_android_plugin("com.rssh.app", "SshKeepAlivePlugin")?;
            let (activity, mut sessions) = watch::channel(0);
            app.manage(SshActivity(activity));
            tauri::async_runtime::spawn(async move {
                // A single consumer orders native starts and stops across concurrent dials.
                while sessions.changed().await.is_ok() {
                    let active = *sessions.borrow_and_update() != 0;
                    let args = serde_json::json!({ "active": active });
                    if let Err(error) = handle
                        .run_mobile_plugin_async::<()>("setActive", args)
                        .await
                    {
                        log::warn!("Failed to update Android SSH foreground service (active={active}): {error}");
                    }
                }
            });
            Ok(())
        })
        .build()
}
