use std::sync::Arc;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::error::{locked, AppError, AppResult};
use crate::models::{Credential, CredentialType};
use crate::ssh::sftp::{FileStat, RemoteEntry, SftpHandle, WalkEntry};
use crate::state::AppState;
use crate::state::SessionKind;

/// Unregister a transfer on every exit, including cancellation.
pub struct CancelGuard<'a> {
    state: &'a AppState,
    transfer_id: String,
}

impl<'a> CancelGuard<'a> {
    pub fn register(
        state: &'a AppState,
        transfer_id: String,
    ) -> AppResult<(Self, CancellationToken)> {
        let token = CancellationToken::new();
        let mut cancels = locked(&state.transfer_cancels)?;
        if cancels.contains_key(&transfer_id) {
            return Err(AppError::sftp("transfer_busy", json!({})));
        }
        cancels.insert(transfer_id.clone(), token.clone());
        Ok((Self { state, transfer_id }, token))
    }
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut m) = locked(&self.state.transfer_cancels) {
            m.remove(&self.transfer_id);
        }
    }
}

pub async fn sftp_connect(
    owner: crate::state::SessionOwner,
    state: &AppState,
    host: String,
    port: u16,
    username: String,
    auth_type: String,
    secret: Option<String>,
) -> AppResult<String> {
    let reservation =
        crate::commands::lifecycle::reserve_generated_resource(&state, SessionKind::Sftp, owner)?;
    let id = reservation.id().to_owned();
    let cred = Credential {
        id: String::new(),
        name: String::new(),
        username,
        credential_type: CredentialType::from_str(&auth_type),
        secret,
        save_to_remote: false,
    };

    let timeout_secs: u64 = crate::db::settings::get(&state.db, "connect_timeout")?
        .and_then(|v| v.parse().ok())
        .unwrap_or(crate::ssh::client::DEFAULT_CONNECT_TIMEOUT);

    let known_hosts_path = crate::ssh::known_hosts::path_for(&state.data_dir);
    let handle = crate::ssh::client::run_blocking_ssh(move || async move {
        SftpHandle::connect(host, port, cred, known_hosts_path, timeout_secs).await
    })
    .await?;
    reservation.activate(crate::commands::lifecycle::ReadySession::Sftp(Arc::new(
        handle,
    )))?;

    Ok(id)
}

/// Connect SFTP by reusing an active SSH session (no re-authentication).
pub async fn sftp_connect_session(
    owner: crate::state::SessionOwner,
    state: &AppState,
    session_id: String,
    transfer_id: Option<String>,
) -> AppResult<String> {
    if let Some(transfer_id) = transfer_id {
        let identity = super::sftp_transfer::session_identity(state, &owner, &session_id)?;
        state
            .sftp_transfers
            .validate_rebind(&owner, &transfer_id, &identity)?;
        state.sftp_transfers.begin_attempt(&owner, &transfer_id)?;
    }
    let (reservation, ssh_handle) =
        crate::commands::lifecycle::reserve_sftp_child(&state, &session_id, &owner)?;
    let id = reservation.id().to_owned();

    let parent = session_id.clone();
    let handle = crate::ssh::client::run_blocking_ssh(move || async move {
        SftpHandle::from_handle(&ssh_handle, parent).await
    })
    .await?;
    reservation.activate(crate::commands::lifecycle::ReadySession::Sftp(Arc::new(
        handle,
    )))?;

    Ok(id)
}

/// 从 Mutex 中 clone 出 Arc<SftpHandle>，释放锁后再 await。
pub fn get_sftp(state: &AppState, sftp_id: &str) -> AppResult<Arc<SftpHandle>> {
    locked(&state.sftp_sessions)?
        .get(sftp_id)
        .cloned()
        .ok_or_else(|| AppError::not_found("sftp_session_not_found", json!({})))
}

pub async fn sftp_home(state: &AppState, sftp_id: String) -> AppResult<String> {
    let h = get_sftp(&state, &sftp_id)?;
    let _operation = h.reserve_operation()?;
    h.home_dir().await
}

pub async fn sftp_list(
    state: &AppState,
    sftp_id: String,
    path: String,
) -> AppResult<Vec<RemoteEntry>> {
    let h = get_sftp(&state, &sftp_id)?;
    let _operation = h.reserve_operation()?;
    h.list_dir(&path).await
}

/// Recursively list every file under a remote directory (symlink-to-file is
/// followed, symlink-to-dir is skipped to prevent cycles). The frontend queues
/// each returned entry as an independent Transfer; the directory abstraction
/// exists only inside this command.
pub async fn sftp_walk_remote_dir(
    state: &AppState,
    sftp_id: String,
    remote_root: String,
) -> AppResult<Vec<WalkEntry>> {
    let h = get_sftp(&state, &sftp_id)?;
    let _operation = h.reserve_operation()?;
    h.walk_files(&remote_root).await
}

pub async fn sftp_close(
    owner: crate::state::SessionOwner,
    state: &AppState,
    sftp_id: String,
) -> AppResult<()> {
    crate::commands::lifecycle::close_resource(&state, &sftp_id, SessionKind::Sftp, &owner)
}

pub async fn sftp_remove(state: &AppState, sftp_id: String, path: String) -> AppResult<()> {
    let h = get_sftp(&state, &sftp_id)?;
    let _operation = h.reserve_operation()?;
    h.remove(&path).await
}

pub async fn sftp_rename(
    state: &AppState,
    sftp_id: String,
    old_path: String,
    new_path: String,
) -> AppResult<()> {
    let h = get_sftp(&state, &sftp_id)?;
    let _operation = h.reserve_operation()?;
    h.rename(&old_path, &new_path).await
}

pub async fn sftp_stat(state: &AppState, sftp_id: String, path: String) -> AppResult<FileStat> {
    let h = get_sftp(&state, &sftp_id)?;
    let _operation = h.reserve_operation()?;
    h.stat(&path).await
}

/// Wake the active copy even if its next packet never arrives.
pub fn sftp_cancel_transfer(
    state: &AppState,
    owner: &crate::state::SessionOwner,
    transfer_id: String,
) -> AppResult<()> {
    state.sftp_transfers.cancel(state, owner, &transfer_id)
}
