//! Session 生命周期管理：前端 reconcile + 窗口销毁清理。

mod command_target;
mod registry;
pub(crate) use command_target::{owned_command_target, CommandTarget};
pub use registry::SessionRegistry;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::error::{locked, AppError, AppResult};
use crate::resource::{CleanupHandle, PendingOperation, ResourceCleanup};
use crate::state::AppState;
use crate::state::ResourceState;
use crate::state::{AiSessionRecord, SessionKind, SessionOwner, SessionPhase, SessionRecord};

/// 前端启动 / 重连后调用：把不在 `active_ids` 列表里的所有 session 全部清掉。
///
/// `active_ids` 是前端当前持有的所有 ID（不区分 ssh / sftp / forward —
/// UUID 不会撞）。返回被清理的总数。
pub async fn reconcile_sessions(
    owner: crate::state::SessionOwner,
    state: &AppState,
    active_ids: Vec<String>,
) -> AppResult<usize> {
    reconcile_sessions_impl(&state, &owner, active_ids).await
}

/// Resolve a frontend-reserved session identity. Pre-reservation lets the UI
/// subscribe before a fast transport emits its first byte; using that same id
/// everywhere keeps existing consumers (AI, lifecycle, close/write) coherent.
pub fn resolve_session_id(requested: Option<String>) -> AppResult<String> {
    match requested {
        Some(id) => match uuid::Uuid::parse_str(&id) {
            Ok(parsed) if parsed.to_string() == id => Ok(id),
            _ => Err(AppError::config(
                "session_id_invalid",
                serde_json::json!({}),
            )),
        },
        None => Ok(uuid::Uuid::new_v4().to_string()),
    }
}

/// Observe cleanup completion without starting, retrying or removing resources.
/// Ownership is checked even for closed tombstones; a caller cannot query a
/// different host's resources by guessing their identities.
pub fn session_cleanup_status(
    owner: SessionOwner,
    state: &AppState,
    session_ids: Vec<String>,
) -> AppResult<Vec<String>> {
    const MAX_IDS: usize = 256;
    if session_ids.len() > MAX_IDS {
        return Err(AppError::config(
            "session_cleanup_batch_too_large",
            serde_json::json!({"max": MAX_IDS}),
        ));
    }
    let mut unique = HashSet::new();
    let mut ids = Vec::with_capacity(session_ids.len());
    for id in session_ids {
        let id = resolve_session_id(Some(id))?;
        if unique.insert(id.clone()) {
            ids.push(id);
        }
    }
    let registry = locked(&state.lifecycle_sessions)?;
    let mut completed = Vec::new();
    for id in ids {
        if registry
            .owned(&id, &owner)?
            .is_none_or(|record| record.phase() == SessionPhase::Closed)
        {
            completed.push(id);
        }
    }
    Ok(completed)
}

pub struct ResourceReservation<'a> {
    state: &'a AppState,
    session_id: String,
    nonce: uuid::Uuid,
    kind: SessionKind,
    armed: bool,
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct AtomicCleanupProbe {
    failures: std::sync::atomic::AtomicUsize,
    calls: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl AtomicCleanupProbe {
    fn close(&self) -> AppResult<()> {
        use std::sync::atomic::Ordering;
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self
            .failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            Err(AppError::pty(
                "serial_op_failed",
                serde_json::json!({"err": "native close refused"}),
            ))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
impl crate::resource::Cleanup for AtomicCleanupProbe {
    fn close(&self) -> crate::resource::CleanupFuture<'_> {
        Box::pin(async move { AtomicCleanupProbe::close(self) })
    }
}

pub struct AiOwnerReservation<'a> {
    state: &'a AppState,
    tab_id: String,
    owner: SessionOwner,
    nonce: uuid::Uuid,
    armed: bool,
}

impl Drop for AiOwnerReservation<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut owners) = self.state.ai_session_owners.lock() {
            if owners.get(&self.tab_id).is_some_and(|record| {
                record.owner == self.owner
                    && record.nonce == self.nonce
                    && record.phase == SessionPhase::Pending
            }) {
                owners.remove(&self.tab_id);
            }
        }
    }
}

impl AiOwnerReservation<'_> {
    pub fn instance_id(&self) -> uuid::Uuid {
        self.nonce
    }

    /// Atomically lease a conversation before loading or creating its row.
    /// The lease lives in the owner record, so pending startup, a running actor,
    /// and stopping cleanup all share one source of truth.
    pub fn claim_conversation(&mut self, conversation_id: &str) -> AppResult<()> {
        let mut owners = locked(&self.state.ai_session_owners)?;
        let Some(record) = owners.get(&self.tab_id) else {
            return Err(AppError::not_found(
                "session_reservation_lost",
                serde_json::json!({ "id": self.tab_id }),
            ));
        };
        if record.owner != self.owner
            || record.nonce != self.nonce
            || record.phase != SessionPhase::Pending
        {
            return Err(AppError::not_found(
                "session_reservation_lost",
                serde_json::json!({ "id": self.tab_id }),
            ));
        }
        if record.conversation_id.as_deref() == Some(conversation_id) {
            return Ok(());
        }
        if record.conversation_id.is_some()
            || owners.iter().any(|(tab_id, existing)| {
                tab_id != &self.tab_id
                    && existing.conversation_id.as_deref() == Some(conversation_id)
            })
        {
            return Err(AppError::other(
                "conversation_in_use",
                serde_json::json!({}),
            ));
        }
        owners
            .get_mut(&self.tab_id)
            .expect("AI owner was validated")
            .conversation_id = Some(conversation_id.to_owned());
        Ok(())
    }

    pub fn activate(self, pending: crate::ai::session::PendingSession) -> AppResult<()> {
        let conversation_id = pending.info().conversation_id.clone();
        self.activate_after_validation(&conversation_id, |instance_id| pending.launch(instance_id))
    }

    fn activate_after_validation(
        mut self,
        conversation_id: &str,
        launch: impl FnOnce(uuid::Uuid) -> crate::ai::session::DiagnoseSession,
    ) -> AppResult<()> {
        let mut owners = locked(&self.state.ai_session_owners)?;
        if !owners.get(&self.tab_id).is_some_and(|record| {
            record.owner == self.owner
                && record.nonce == self.nonce
                && record.phase == SessionPhase::Pending
                && record.conversation_id.as_deref() == Some(conversation_id)
        }) {
            return Err(AppError::not_found(
                "session_reservation_lost",
                serde_json::json!({ "id": self.tab_id }),
            ));
        }
        if owners.iter().any(|(tab_id, existing)| {
            tab_id != &self.tab_id && existing.conversation_id.as_deref() == Some(conversation_id)
        }) {
            return Err(AppError::other(
                "conversation_in_use",
                serde_json::json!({}),
            ));
        }
        let mut sessions = locked(&self.state.ai_sessions)?;
        if sessions.contains_key(&self.tab_id) {
            return Err(AppError::other(
                "session_already_exists",
                serde_json::json!({ "tab_id": self.tab_id }),
            ));
        }
        // Launch is the first actor-side effect. All reservation and registry
        // checks must succeed before it can run; a loser is dropped unlaunched.
        let session = launch(self.nonce);
        sessions.insert(self.tab_id.clone(), session);
        drop(sessions);
        let record = owners
            .get_mut(&self.tab_id)
            .expect("AI owner was validated");
        record.phase = SessionPhase::Ready;
        drop(owners);
        self.armed = false;
        Ok(())
    }
}

pub fn reserve_ai_owner(
    state: &AppState,
    tab_id: String,
    owner: SessionOwner,
) -> AppResult<AiOwnerReservation<'_>> {
    let mut owners = locked(&state.ai_session_owners)?;
    if owners.contains_key(&tab_id) || locked(&state.ai_sessions)?.contains_key(&tab_id) {
        return Err(AppError::other(
            "session_already_exists",
            serde_json::json!({ "tab_id": tab_id }),
        ));
    }
    let nonce = uuid::Uuid::new_v4();
    owners.insert(
        tab_id.clone(),
        AiSessionRecord {
            nonce,
            owner: owner.clone(),
            phase: SessionPhase::Pending,
            conversation_id: None,
        },
    );
    drop(owners);
    Ok(AiOwnerReservation {
        state,
        tab_id,
        owner,
        nonce,
        armed: true,
    })
}

fn spawn_ai_stop(
    owners: std::sync::Arc<Mutex<HashMap<String, AiSessionRecord>>>,
    tab_id: String,
    owner: SessionOwner,
    nonce: uuid::Uuid,
    session: crate::ai::session::DiagnoseSession,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        session.stop().await;
        let Ok(mut owners) = owners.lock() else {
            log::warn!("AI owner cleanup lock poisoned for tab {tab_id}");
            return;
        };
        if owners.get(&tab_id).is_some_and(|record| {
            record.owner == owner && record.nonce == nonce && record.phase == SessionPhase::Closed
        }) {
            owners.remove(&tab_id);
        }
    })
}

pub async fn prepare_ai_session_stop(
    state: &AppState,
    tab_id: &str,
    expected_owner: &SessionOwner,
    expected_instance_id: Option<&str>,
) -> AppResult<Vec<crate::ai::session::AiTerminalMutation>> {
    let (mut actor_done, terminal_mutations) = {
        let owners = locked(&state.ai_session_owners)?;
        let record = owners
            .get(tab_id)
            .ok_or_else(|| AppError::not_found("ai_session_not_found", serde_json::json!({})))?;
        if &record.owner != expected_owner
            || record.phase != SessionPhase::Ready
            || expected_instance_id.is_some_and(|expected| expected != record.nonce.to_string())
        {
            return Err(AppError::not_found(
                "ai_session_not_found",
                serde_json::json!({}),
            ));
        }
        let sessions = locked(&state.ai_sessions)?;
        let session = sessions.get(tab_id).ok_or_else(|| {
            AppError::other(
                "session_registry_inconsistent",
                serde_json::json!({ "id": tab_id }),
            )
        })?;
        state.agent_bridge.close_ai_session(
            expected_owner,
            tab_id,
            &session.instance_id.to_string(),
        )?;
        session.request_stop();
        (
            session.actor_done_rx.clone(),
            session.terminal_mutations.clone(),
        )
    };

    // This is the explicit actor/event drain barrier. Never hold either
    // registry mutex while waiting: full stop and owner cleanup need them.
    loop {
        if *actor_done.borrow_and_update() {
            break;
        }
        if actor_done.changed().await.is_err() {
            // Sender drop means the actor task terminated abnormally. It still
            // cannot emit another mutation, so the snapshot is final.
            break;
        }
    }

    let snapshot = locked(&terminal_mutations)?.clone();
    Ok(snapshot)
}

pub async fn close_ai_session(
    state: &AppState,
    tab_id: &str,
    expected_owner: &SessionOwner,
    expected_instance_id: Option<&str>,
) -> AppResult<()> {
    let (nonce, session) = {
        let mut owners = locked(&state.ai_session_owners)?;
        let record = owners
            .get(tab_id)
            .ok_or_else(|| AppError::not_found("ai_session_not_found", serde_json::json!({})))?;
        if &record.owner != expected_owner
            || record.phase == SessionPhase::Closed
            || expected_instance_id.is_some_and(|expected| expected != record.nonce.to_string())
        {
            return Err(AppError::not_found(
                "ai_session_not_found",
                serde_json::json!({}),
            ));
        }
        let nonce = record.nonce;
        let phase = record.phase;

        state
            .agent_bridge
            .close_ai_session(expected_owner, tab_id, &nonce.to_string())?;

        if phase == SessionPhase::Pending {
            owners.remove(tab_id);
            return Ok(());
        }

        let session = locked(&state.ai_sessions)?.remove(tab_id).ok_or_else(|| {
            AppError::other(
                "session_registry_inconsistent",
                serde_json::json!({ "id": tab_id }),
            )
        })?;
        owners
            .get_mut(tab_id)
            .expect("AI owner was validated")
            .phase = SessionPhase::Closed;
        (nonce, session)
    };

    // Cleanup owns the actor and tombstone in a detached task. Awaiting its
    // JoinHandle gives explicit close a barrier; if the caller disappears, the
    // task still finishes and releases the lease instead of stranding Closed.
    let cleanup = spawn_ai_stop(
        state.ai_session_owners.clone(),
        tab_id.to_owned(),
        expected_owner.clone(),
        nonce,
        session,
    );
    let _ = cleanup.await;
    Ok(())
}

fn close_owned_ai(
    state: &AppState,
    owner: &SessionOwner,
    active: Option<&HashSet<String>>,
) -> AppResult<usize> {
    let mut owners = locked(&state.ai_session_owners)?;
    let ids: Vec<String> = owners
        .iter()
        .filter(|(id, record)| {
            &record.owner == owner && active.is_none_or(|active| !active.contains(*id))
        })
        .map(|(id, _)| id.clone())
        .collect();
    let mut sessions = locked(&state.ai_sessions)?;
    for id in &ids {
        let is_ready = owners
            .get(id)
            .is_some_and(|record| record.phase == SessionPhase::Ready);
        if sessions.contains_key(id) != is_ready {
            return Err(AppError::other(
                "session_registry_inconsistent",
                serde_json::json!({ "id": id }),
            ));
        }
    }
    let mut removed = Vec::new();
    let mut closed_count = 0;
    for id in &ids {
        let phase = owners
            .get(id)
            .expect("id came from AI owner registry")
            .phase;
        let record = owners.get(id).expect("id came from AI owner registry");
        state
            .agent_bridge
            .close_ai_session(owner, id, &record.nonce.to_string())?;
        match phase {
            SessionPhase::Pending => {
                owners.remove(id);
                closed_count += 1;
            }
            SessionPhase::Ready => {
                let session = sessions.remove(id).expect("ready AI session was validated");
                let record = owners.get_mut(id).expect("AI owner was validated");
                record.phase = SessionPhase::Closed;
                removed.push((id.clone(), record.owner.clone(), record.nonce, session));
                closed_count += 1;
            }
            // An explicit close already owns the cleanup task. Leave its
            // tombstone alone; owner shutdown must not reopen the ABA window.
            SessionPhase::Closing | SessionPhase::Closed => {}
        }
    }
    drop(sessions);
    drop(owners);
    for (id, session_owner, nonce, session) in removed {
        drop(spawn_ai_stop(
            state.ai_session_owners.clone(),
            id,
            session_owner,
            nonce,
            session,
        ));
    }
    Ok(closed_count)
}

fn remove_owned_waiters<T>(
    waiters: &Mutex<HashMap<String, crate::state::OwnedWaiter<T>>>,
    owner: &SessionOwner,
    active: Option<&HashSet<String>>,
) -> AppResult<usize> {
    let mut waiters = locked(waiters)?;
    let before = waiters.len();
    waiters.retain(|id, waiter| {
        &waiter.owner != owner || active.is_some_and(|active| active.contains(id))
    });
    Ok(before - waiters.len())
}

fn close_owned_waiters(
    state: &AppState,
    owner: &SessionOwner,
    active: Option<&HashSet<String>>,
) -> AppResult<usize> {
    Ok(remove_owned_waiters(&state.auth_waiters, owner, active)?
        + remove_owned_waiters(&state.passphrase_waiters, owner, active)?
        + remove_owned_waiters(&state.host_key_waiters, owner, active)?)
}

fn remove_owned_waiter_id<T>(
    waiters: &Mutex<HashMap<String, crate::state::OwnedWaiter<T>>>,
    session_id: &str,
    owner: &SessionOwner,
) -> AppResult<()> {
    let mut waiters = locked(waiters)?;
    if waiters
        .get(session_id)
        .is_some_and(|waiter| &waiter.owner == owner)
    {
        waiters.remove(session_id);
    }
    Ok(())
}

fn close_waiters_for_resource(
    state: &AppState,
    session_id: &str,
    owner: &SessionOwner,
) -> AppResult<()> {
    remove_owned_waiter_id(&state.auth_waiters, session_id, owner)?;
    remove_owned_waiter_id(&state.passphrase_waiters, session_id, owner)?;
    remove_owned_waiter_id(&state.host_key_waiters, session_id, owner)
}

/// Atomically verify that an SSH connection attempt is still Pending and
/// publish one of its prompt waiters. The registry lock is deliberately held
/// until after insertion: close paths take the same lock first and then remove
/// waiters, so a prompt can neither appear after cancellation nor be missed by
/// concurrent cleanup.
pub(crate) fn register_prompt_waiter<T>(
    state: &AppState,
    waiters: &Mutex<HashMap<String, crate::state::OwnedWaiter<T>>>,
    resource_id: &str,
    prompt_id: &str,
    owner: &SessionOwner,
    event_prefix: &str,
    nonce: uuid::Uuid,
    sender: tokio::sync::oneshot::Sender<T>,
) -> AppResult<()> {
    let registry = locked(&state.lifecycle_sessions)?;
    let pending = registry.get(resource_id).is_some_and(|record| {
        record.kind == SessionKind::Ssh
            && &record.owner == owner
            && record.phase() == SessionPhase::Pending
    });
    if !pending {
        return Err(AppError::not_found(
            "session_reservation_lost",
            serde_json::json!({ "id": resource_id }),
        ));
    }

    let mut waiters = locked(waiters)?;
    if waiters.contains_key(prompt_id) {
        return Err(AppError::other(
            "ssh_prompt_already_pending",
            serde_json::json!({ "prompt_id": prompt_id, "channel": event_prefix }),
        ));
    }
    waiters.insert(
        prompt_id.to_owned(),
        crate::state::OwnedWaiter {
            nonce,
            owner: owner.clone(),
            sender,
        },
    );
    drop(waiters);
    drop(registry);
    Ok(())
}

pub enum ReadySession {
    Ssh(crate::ssh::client::SessionHandle),
    Ssm(crate::aws::ssm::SsmHandle),
    #[cfg(any(windows, macos, linux, ohos))]
    Pty(crate::terminal::pty::PtyHandle),
    #[cfg(any(windows, macos, linux, ohos))]
    Serial(crate::terminal::serial::SerialHandle),
    Telnet(crate::terminal::telnet::TelnetHandle),
    Sftp(std::sync::Arc<crate::ssh::sftp::SftpHandle>),
    Forward(crate::ssh::forward::ForwardHandle),
    #[cfg(test)]
    CleanupProbe {
        kind: SessionKind,
        cleaned: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
}

impl ReadySession {
    fn kind(&self) -> SessionKind {
        match self {
            Self::Ssh(_) => SessionKind::Ssh,
            Self::Ssm(_) => SessionKind::Ssm,
            #[cfg(any(windows, macos, linux, ohos))]
            Self::Pty(_) => SessionKind::Pty,
            #[cfg(any(windows, macos, linux, ohos))]
            Self::Serial(_) => SessionKind::Serial,
            Self::Telnet(_) => SessionKind::Telnet,
            Self::Sftp(_) => SessionKind::Sftp,
            Self::Forward(_) => SessionKind::Forward,
            #[cfg(test)]
            Self::CleanupProbe { kind, .. } => *kind,
        }
    }

    fn close_command_output(&self) {
        match self {
            Self::Ssh(handle) => handle.output.close(),
            Self::Ssm(handle) => handle.capture.close(),
            #[cfg(any(windows, macos, linux, ohos))]
            Self::Pty(handle) => handle.output.close(),
            #[cfg(any(windows, macos, linux, ohos))]
            Self::Serial(handle) => handle.output.close(),
            Self::Telnet(handle) => handle.output.close(),
            _ => {}
        }
    }

    fn cleanup(&self) -> Option<CleanupHandle> {
        match self {
            Self::Ssh(handle) => handle.tunnel_cleanup.clone(),
            Self::Ssm(handle) => Some(handle.cleanup()),
            #[cfg(any(windows, macos, linux, ohos))]
            Self::Serial(handle) => crate::terminal::serial::cleanup(handle),
            _ => None,
        }
    }

    fn close(self) {
        match self {
            Self::Ssh(handle) => handle.force_disconnect(),
            Self::Ssm(handle) => handle.cancel(),
            Self::Forward(handle) => handle.stop(),
            #[cfg(test)]
            Self::CleanupProbe { cleaned, .. } => {
                cleaned.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            #[cfg(any(windows, macos, linux, ohos))]
            Self::Pty(_) => {}
            #[cfg(any(windows, macos, linux, ohos))]
            Self::Serial(_) => {}
            Self::Telnet(_) | Self::Sftp(_) => {}
        }
    }
}

impl ResourceReservation<'_> {
    pub fn id(&self) -> &str {
        &self.session_id
    }

    /// Register cancellation before beginning an asynchronous native open. The
    /// same registry lock orders registration against close and activation.
    pub fn pending_operation(&self) -> AppResult<PendingOperation> {
        let mut registry = locked(&self.state.lifecycle_sessions)?;
        let record = registry.get_mut(&self.session_id).ok_or_else(|| {
            AppError::not_found(
                "session_reservation_lost",
                serde_json::json!({ "id": self.session_id }),
            )
        })?;
        if record.nonce != self.nonce
            || record.kind != self.kind
            || record.phase() != SessionPhase::Pending
        {
            return Err(AppError::not_found(
                "session_reservation_lost",
                serde_json::json!({ "id": self.session_id }),
            ));
        }
        if matches!(record.state, ResourceState::Pending(Some(_))) {
            return Err(AppError::other(
                "session_registry_inconsistent",
                serde_json::json!({ "id": self.session_id }),
            ));
        }
        let (operation, pending) = PendingOperation::new();
        record.state = ResourceState::Pending(Some(pending));
        Ok(operation)
    }

    #[cfg(test)]
    pub fn ensure_pending(&self) -> AppResult<()> {
        let registry = locked(&self.state.lifecycle_sessions)?;
        match registry.get(&self.session_id) {
            Some(record)
                if record.nonce == self.nonce
                    && record.kind == self.kind
                    && record.phase() == SessionPhase::Pending =>
            {
                Ok(())
            }
            _ => Err(AppError::not_found(
                "session_reservation_lost",
                serde_json::json!({ "id": self.session_id }),
            )),
        }
    }

    pub fn activate(mut self, handle: ReadySession) -> AppResult<()> {
        if handle.kind() != self.kind {
            handle.close();
            return Err(AppError::config(
                "session_kind_mismatch",
                serde_json::json!({ "id": self.session_id }),
            ));
        }
        let mut registry = match locked(&self.state.lifecycle_sessions) {
            Ok(registry) => registry,
            Err(error) => {
                handle.close();
                return Err(error);
            }
        };
        let Some(record) = registry.get_mut(&self.session_id) else {
            drop(registry);
            handle.close();
            return Err(AppError::not_found(
                "session_reservation_lost",
                serde_json::json!({ "id": self.session_id }),
            ));
        };
        if record.nonce != self.nonce
            || record.kind != self.kind
            || record.phase() != SessionPhase::Pending
        {
            drop(registry);
            handle.close();
            return Err(AppError::not_found(
                "session_reservation_lost",
                serde_json::json!({ "id": self.session_id }),
            ));
        }
        insert_ready_handle(self.state, &self.session_id, handle)?;
        record.state = ResourceState::Ready;
        self.armed = false;
        Ok(())
    }

    pub fn activate_returned(self, returned_id: &str, handle: ReadySession) -> AppResult<()> {
        if returned_id != self.session_id {
            handle.close();
            return Err(AppError::other(
                "session_id_mismatch",
                serde_json::json!({
                    "reserved": &self.session_id,
                    "returned": returned_id,
                }),
            ));
        }
        self.activate(handle)
    }
}

fn insert_unique<T>(
    sessions: &Mutex<HashMap<String, T>>,
    session_id: &str,
    handle: T,
) -> AppResult<()> {
    let mut sessions = locked(sessions)?;
    if sessions.contains_key(session_id) {
        return Err(AppError::config(
            "session_id_conflict",
            serde_json::json!({ "id": session_id }),
        ));
    }
    sessions.insert(session_id.to_owned(), handle);
    Ok(())
}

fn insert_ready_handle(state: &AppState, session_id: &str, handle: ReadySession) -> AppResult<()> {
    match handle {
        ReadySession::Ssh(handle) => {
            let mut sessions = match locked(&state.sessions) {
                Ok(sessions) => sessions,
                Err(error) => {
                    handle.force_disconnect();
                    return Err(error);
                }
            };
            if sessions.contains_key(session_id) {
                handle.force_disconnect();
                return Err(AppError::config(
                    "session_id_conflict",
                    serde_json::json!({ "id": session_id }),
                ));
            }
            sessions.insert(session_id.to_owned(), handle);
            Ok(())
        }
        #[cfg(any(windows, macos, linux, ohos))]
        ReadySession::Pty(handle) => insert_unique(&state.pty_sessions, session_id, handle),
        #[cfg(any(windows, macos, linux, ohos))]
        ReadySession::Serial(handle) => insert_unique(&state.serial_sessions, session_id, handle),
        ReadySession::Telnet(handle) => insert_unique(&state.telnet_sessions, session_id, handle),
        ReadySession::Ssm(handle) => insert_unique(&state.ssm_sessions, session_id, handle),
        ReadySession::Sftp(handle) => insert_unique(&state.sftp_sessions, session_id, handle),
        ReadySession::Forward(handle) => insert_unique(&state.active_forwards, session_id, handle),
        #[cfg(test)]
        ReadySession::CleanupProbe { cleaned, .. } => {
            cleaned.store(true, std::sync::atomic::Ordering::SeqCst);
            Err(AppError::other(
                "test_cleanup_probe_cannot_activate",
                serde_json::json!({}),
            ))
        }
    }
}

impl Drop for ResourceReservation<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(mut registry) = self.state.lifecycle_sessions.lock() else {
            return;
        };
        if let Some(record) = registry.get_mut(&self.session_id) {
            if record.nonce == self.nonce && record.phase() == SessionPhase::Pending {
                if let Ok((_, Some(cleanup))) =
                    begin_resource_close(self.state, &self.session_id, record)
                {
                    cleanup.start();
                }
            }
        }
    }
}

pub fn reserve_resource<'a>(
    state: &'a AppState,
    session_id: &str,
    kind: SessionKind,
    owner: SessionOwner,
) -> AppResult<ResourceReservation<'a>> {
    let nonce = uuid::Uuid::new_v4();
    let mut registry = locked(&state.lifecycle_sessions)?;
    registry.before_reserve();
    if registry.has_id(session_id)? {
        return Err(AppError::config(
            "session_id_conflict",
            serde_json::json!({ "id": session_id }),
        ));
    }
    registry.insert(
        session_id.to_owned(),
        SessionRecord {
            nonce,
            kind,
            owner,
            state: ResourceState::Pending(None),
            parent: None,
        },
    );
    drop(registry);
    Ok(ResourceReservation {
        state,
        session_id: session_id.to_owned(),
        nonce,
        kind,
        armed: true,
    })
}

pub fn reserve_generated_resource(
    state: &AppState,
    kind: SessionKind,
    owner: SessionOwner,
) -> AppResult<ResourceReservation<'_>> {
    loop {
        let candidate = uuid::Uuid::new_v4().to_string();
        match reserve_resource(state, &candidate, kind, owner.clone()) {
            Ok(reservation) => return Ok(reservation),
            Err(error) if error.code() == "session_id_conflict" => continue,
            Err(error) => return Err(error),
        }
    }
}

pub fn reserve_sftp_child<'a>(
    state: &'a AppState,
    parent_id: &str,
    requester: &SessionOwner,
) -> AppResult<(ResourceReservation<'a>, crate::ssh::client::SshHandle)> {
    let mut registry = locked(&state.lifecycle_sessions)?;
    registry.before_reserve();
    let parent = registry
        .get(parent_id)
        .ok_or_else(|| AppError::not_found("ssh_session_not_found_msg", serde_json::json!({})))?;
    if parent.kind != SessionKind::Ssh || parent.phase() != SessionPhase::Ready {
        return Err(AppError::not_found(
            "ssh_session_not_found_msg",
            serde_json::json!({}),
        ));
    }
    if &parent.owner != requester {
        return Err(AppError::config(
            "session_owner_mismatch",
            serde_json::json!({ "id": parent_id }),
        ));
    }
    let owner = parent.owner.clone();
    let ssh_handle = locked(&state.sessions)?
        .get(parent_id)
        .ok_or_else(|| {
            AppError::other(
                "session_registry_inconsistent",
                serde_json::json!({ "id": parent_id }),
            )
        })?
        .ssh_handle()
        .clone();
    let session_id = loop {
        let candidate = uuid::Uuid::new_v4().to_string();
        if !registry.has_id(&candidate)? {
            break candidate;
        }
    };
    let nonce = uuid::Uuid::new_v4();
    registry.insert(
        session_id.clone(),
        SessionRecord {
            nonce,
            kind: SessionKind::Sftp,
            owner,
            state: ResourceState::Pending(None),
            parent: Some(parent_id.to_owned()),
        },
    );
    drop(registry);
    Ok((
        ResourceReservation {
            state,
            session_id,
            nonce,
            kind: SessionKind::Sftp,
            armed: true,
        },
        ssh_handle,
    ))
}

/// A live terminal target after its lifecycle owner has been verified. AI
/// start/rebind needs a small, typed subset of the transport handles, so keep
/// that lookup here with the lifecycle lock held before the concrete map.
pub enum OwnedAiTarget {
    Ssh {
        handle: crate::ssh::client::SshHandle,
    },
    #[cfg(any(windows, macos, linux, ohos))]
    Pty,
    #[cfg(any(windows, macos, linux, ohos))]
    Serial,
    Telnet,
    Ssm,
}

pub fn owned_ready_ai_target(
    state: &AppState,
    id: &str,
    kind: SessionKind,
    expected_owner: &SessionOwner,
) -> AppResult<OwnedAiTarget> {
    let registry = locked(&state.lifecycle_sessions)?;
    let record = registry
        .owned(id, expected_owner)?
        .ok_or_else(|| AppError::not_found("session_not_found", serde_json::json!({ "id": id })))?;
    if record.kind != kind || record.phase() != SessionPhase::Ready {
        return Err(AppError::not_found(
            "session_not_found",
            serde_json::json!({ "id": id }),
        ));
    }

    // Keep `lifecycle_sessions -> concrete handle` ordering. Resource close
    // uses the same ordering, so an owned lookup cannot race a close into a
    // borrowed handle from a different lifecycle epoch.
    match kind {
        SessionKind::Ssh => locked(&state.sessions)?
            .get(id)
            .map(|session| OwnedAiTarget::Ssh {
                handle: session.ssh_handle().clone(),
            })
            .ok_or_else(|| {
                AppError::other(
                    "session_registry_inconsistent",
                    serde_json::json!({ "id": id }),
                )
            }),
        #[cfg(any(windows, macos, linux, ohos))]
        SessionKind::Pty => locked(&state.pty_sessions)?
            .contains_key(id)
            .then_some(OwnedAiTarget::Pty)
            .ok_or_else(|| {
                AppError::other(
                    "session_registry_inconsistent",
                    serde_json::json!({ "id": id }),
                )
            }),
        #[cfg(any(windows, macos, linux, ohos))]
        SessionKind::Serial => locked(&state.serial_sessions)?
            .contains_key(id)
            .then_some(OwnedAiTarget::Serial)
            .ok_or_else(|| {
                AppError::other(
                    "session_registry_inconsistent",
                    serde_json::json!({ "id": id }),
                )
            }),
        SessionKind::Telnet => locked(&state.telnet_sessions)?
            .contains_key(id)
            .then_some(OwnedAiTarget::Telnet)
            .ok_or_else(|| {
                AppError::other(
                    "session_registry_inconsistent",
                    serde_json::json!({ "id": id }),
                )
            }),
        SessionKind::Ssm => locked(&state.ssm_sessions)?
            .contains_key(id)
            .then_some(OwnedAiTarget::Ssm)
            .ok_or_else(|| {
                AppError::other(
                    "session_registry_inconsistent",
                    serde_json::json!({ "id": id }),
                )
            }),
        SessionKind::Sftp | SessionKind::Forward => Err(AppError::config(
            "session_kind_mismatch",
            serde_json::json!({ "id": id }),
        )),
    }
}

fn take_ready_handle(
    state: &AppState,
    session_id: &str,
    kind: SessionKind,
) -> AppResult<Option<ReadySession>> {
    Ok(match kind {
        SessionKind::Ssh => locked(&state.sessions)?
            .remove(session_id)
            .map(ReadySession::Ssh),
        #[cfg(any(windows, macos, linux, ohos))]
        SessionKind::Pty => locked(&state.pty_sessions)?
            .remove(session_id)
            .map(ReadySession::Pty),
        #[cfg(any(windows, macos, linux, ohos))]
        SessionKind::Serial => locked(&state.serial_sessions)?
            .remove(session_id)
            .map(ReadySession::Serial),
        SessionKind::Telnet => locked(&state.telnet_sessions)?
            .remove(session_id)
            .map(ReadySession::Telnet),
        SessionKind::Ssm => locked(&state.ssm_sessions)?
            .remove(session_id)
            .map(ReadySession::Ssm),
        SessionKind::Sftp => locked(&state.sftp_sessions)?
            .remove(session_id)
            .map(ReadySession::Sftp),
        SessionKind::Forward => locked(&state.active_forwards)?
            .remove(session_id)
            .map(ReadySession::Forward),
    })
}

fn close_removed(mut removed: Vec<ReadySession>) {
    removed.sort_by_key(|handle| match handle.kind() {
        SessionKind::Sftp => 0,
        SessionKind::Ssh => 2,
        _ => 1,
    });
    for handle in removed {
        handle.close();
    }
}

/// Ensure a transport is closed. Missing or already released resources are
/// successful no-ops; retained records still enforce their owner and kind.
pub fn close_resource(
    state: &AppState,
    session_id: &str,
    expected_kind: SessionKind,
    expected_owner: &SessionOwner,
) -> AppResult<()> {
    if expected_kind == SessionKind::Ssh {
        return close_ssh_tree(state, session_id, expected_owner);
    }
    let (removed, cleanup) =
        take_closed_resource(state, session_id, expected_kind, expected_owner)?;
    if let Some(handle) = removed {
        handle.close();
    }
    if let Some(cleanup) = cleanup {
        cleanup.start();
    }
    close_waiters_for_resource(state, session_id, expected_owner)?;
    Ok(())
}

/// Close an exclusive transport and wait until its native port is released.
/// Pending opens acknowledge completion only after their own cancellation
/// cleanup; Ready handles are taken under the same lock that validates owner.
pub async fn close_resource_and_wait(
    state: &AppState,
    session_id: &str,
    expected_kind: SessionKind,
    expected_owner: &SessionOwner,
) -> AppResult<()> {
    if expected_kind == SessionKind::Ssh {
        for cleanup in start_closing_ssh_tree(state, session_id, expected_owner)? {
            cleanup.finish().await?;
        }
        return Ok(());
    }
    let (removed, cleanup) =
        take_closed_resource(state, session_id, expected_kind, expected_owner)?;
    let waiter_result = close_waiters_for_resource(state, session_id, expected_owner);
    if let Some(handle) = removed {
        handle.close();
    }
    if let Some(cleanup) = cleanup {
        cleanup.finish().await?;
    }

    waiter_result
}

fn take_closed_resource(
    state: &AppState,
    session_id: &str,
    expected_kind: SessionKind,
    expected_owner: &SessionOwner,
) -> AppResult<(Option<ReadySession>, Option<Arc<ResourceCleanup>>)> {
    let mut registry = locked(&state.lifecycle_sessions)?;
    let Some(record) = registry.get_mut(session_id) else {
        registry.check_retired(session_id, expected_owner, Some(expected_kind))?;
        // A frontend may cancel before its opening command was dispatched.
        return Ok((None, None));
    };
    if record.kind != expected_kind {
        return Err(AppError::config(
            "session_kind_mismatch",
            serde_json::json!({ "id": session_id }),
        ));
    }
    if &record.owner != expected_owner {
        return Err(AppError::config(
            "session_owner_mismatch",
            serde_json::json!({ "id": session_id }),
        ));
    }
    begin_resource_close(state, session_id, record)
}

fn begin_resource_close(
    state: &AppState,
    session_id: &str,
    record: &mut SessionRecord,
) -> AppResult<(Option<ReadySession>, Option<Arc<ResourceCleanup>>)> {
    state
        .agent_bridge
        .close_session(&record.owner, session_id)?;
    let cleanup = match &mut record.state {
        ResourceState::Closing(cleanup) => return Ok((None, Some(cleanup.clone()))),
        ResourceState::Pending(operation) => operation.take().map(ResourceCleanup::pending),
        ResourceState::Ready => {
            let handle = take_ready_handle(state, session_id, record.kind)?.ok_or_else(|| {
                AppError::other(
                    "session_registry_inconsistent",
                    serde_json::json!({"id": session_id}),
                )
            })?;
            handle.close_command_output();
            let cleanup = handle.cleanup().map(ResourceCleanup::ready);
            record.state = match &cleanup {
                Some(cleanup) => ResourceState::Closing(cleanup.clone()),
                None => ResourceState::Closed,
            };
            return Ok((Some(handle), cleanup));
        }
        ResourceState::Closed => None,
    };
    record.state = match &cleanup {
        Some(cleanup) => ResourceState::Closing(cleanup.clone()),
        None => ResourceState::Closed,
    };
    Ok((None, cleanup))
}

pub fn close_ssh_tree(
    state: &AppState,
    session_id: &str,
    expected_owner: &SessionOwner,
) -> AppResult<()> {
    start_closing_ssh_tree(state, session_id, expected_owner).map(drop)
}

fn start_closing_ssh_tree(
    state: &AppState,
    session_id: &str,
    expected_owner: &SessionOwner,
) -> AppResult<Vec<Arc<ResourceCleanup>>> {
    let mut registry = locked(&state.lifecycle_sessions)?;
    let Some(parent) = registry.get(session_id) else {
        registry.check_retired(session_id, expected_owner, Some(SessionKind::Ssh))?;
        return Ok(Vec::new());
    };
    if parent.kind != SessionKind::Ssh {
        return Err(AppError::config(
            "session_kind_mismatch",
            serde_json::json!({ "id": session_id }),
        ));
    }
    if &parent.owner != expected_owner {
        return Err(AppError::config(
            "session_owner_mismatch",
            serde_json::json!({ "id": session_id }),
        ));
    }
    let child_ids: Vec<String> = registry
        .iter()
        .filter(|(_, record)| {
            record.parent.as_deref() == Some(session_id) && record.phase() != SessionPhase::Closed
        })
        .map(|(id, _)| id.clone())
        .collect();
    let mut removed = Vec::new();
    let mut cleanups = Vec::new();
    for id in child_ids
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(session_id))
    {
        let record = registry.get_mut(id).expect("resource was validated");
        if id != session_id && record.kind != SessionKind::Sftp {
            return Err(AppError::other(
                "session_registry_inconsistent",
                serde_json::json!({"id": id}),
            ));
        }
        let (handle, cleanup) = begin_resource_close(state, id, record)?;
        removed.extend(handle);
        cleanups.extend(cleanup);
    }
    drop(registry);
    close_removed(removed);
    for cleanup in &cleanups {
        cleanup.start();
    }
    close_waiters_for_resource(state, session_id, expected_owner)?;
    Ok(cleanups)
}

fn remove_owned_resources(
    state: &AppState,
    owner: &SessionOwner,
    active_ids: Option<&HashSet<String>>,
) -> AppResult<(usize, Vec<ReadySession>, Vec<Arc<ResourceCleanup>>)> {
    let mut registry = locked(&state.lifecycle_sessions)?;
    let mut ids: Vec<String> = registry
        .iter()
        .filter(|(id, record)| {
            record.owner == *owner
                && record.phase() != SessionPhase::Closed
                && active_ids.is_none_or(|active| !active.contains(*id))
        })
        .map(|(id, _)| id.clone())
        .collect();
    let closing_parents: HashSet<String> = ids
        .iter()
        .filter(|id| {
            registry
                .get(*id)
                .is_some_and(|record| record.kind == SessionKind::Ssh)
        })
        .cloned()
        .collect();
    let child_ids: Vec<String> = registry
        .iter()
        .filter(|(id, record)| {
            !ids.contains(id)
                && record.phase() != SessionPhase::Closed
                && record
                    .parent
                    .as_ref()
                    .is_some_and(|parent| closing_parents.contains(parent))
        })
        .map(|(id, _)| id.clone())
        .collect();
    ids.extend(child_ids);
    let mut removed = Vec::new();
    let mut cleanups = Vec::new();
    for id in &ids {
        let record = registry.get_mut(id).expect("id came from registry");
        let (handle, cleanup) = begin_resource_close(state, id, record)?;
        removed.extend(handle);
        cleanups.extend(cleanup);
    }
    Ok((ids.len(), removed, cleanups))
}

pub async fn reconcile_owner(
    state: &AppState,
    owner: &SessionOwner,
    active_ids: Vec<String>,
) -> AppResult<usize> {
    let active: HashSet<String> = active_ids.into_iter().collect();
    let (closed, removed, cleanups) = remove_owned_resources(state, owner, Some(&active))?;
    close_removed(removed);
    // The application owns recovery even if the requesting WebView disappears.
    // The caller still waits for release before opening replacement resources.
    for cleanup in &cleanups {
        cleanup.start();
    }
    let closed_ai = close_owned_ai(state, owner, Some(&active));
    let closed_waiters = close_owned_waiters(state, owner, Some(&active));
    futures_util::future::try_join_all(cleanups.iter().map(|cleanup| cleanup.finish())).await?;
    Ok(closed + closed_ai? + closed_waiters?)
}

pub fn close_owner(state: &AppState, owner: &SessionOwner) {
    if let Err(error) = state.agent_bridge.stop_endpoint(owner) {
        log::warn!("close owner agent bridge failed: {error}");
    }
    match remove_owned_resources(state, owner, None) {
        Ok((_, removed, cleanups)) => {
            close_removed(removed);
            for cleanup in cleanups {
                cleanup.start();
            }
        }
        Err(error) => log::warn!("close owner sessions failed: {error}"),
    }
    if let Err(error) = close_owned_ai(state, owner, None) {
        log::warn!("close owner AI sessions failed: {error}");
    }
    if let Err(error) = close_owned_waiters(state, owner, None) {
        log::warn!("close owner prompt waiters failed: {error}");
    }
}

pub async fn reconcile_sessions_impl(
    state: &AppState,
    owner: &SessionOwner,
    active_ids: Vec<String>,
) -> AppResult<usize> {
    reconcile_owner(state, owner, active_ids).await
}

pub fn close_window_sessions(state: &AppState, window_label: &str) {
    close_owner(state, &SessionOwner::Window(window_label.to_owned()));
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::*;

    struct CommandProposalClient {
        calls: std::sync::atomic::AtomicUsize,
    }

    struct StreamingClient;

    struct FileOpClient {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl crate::ai::llm::LlmClient for CommandProposalClient {
        async fn chat(
            &self,
            _req: crate::ai::llm::ChatRequest,
            _sink: crate::ai::llm::DeltaSink,
        ) -> AppResult<crate::ai::llm::ChatResponse> {
            use std::sync::atomic::Ordering;

            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(crate::ai::llm::ChatResponse {
                    text: "Checking the target".into(),
                    tool_calls: vec![crate::ai::llm::ToolCall {
                        id: "tool-call".into(),
                        name: crate::ai::tools::TOOL_RUN_COMMAND.into(),
                        input: serde_json::json!({
                            "cmd": "echo ready",
                            "explain": "wait for approval",
                            "side_effect": "none",
                            "timeout_s": 60,
                        }),
                    }],
                    stop_reason: "tool_use".into(),
                    tokens_in: None,
                    tokens_out: None,
                    reasoning_content: None,
                    codex_reasoning: None,
                    codex_messages: Some(vec![crate::ai::llm::CodexAssistantMessage {
                        content: "Checking the target".into(),
                        phase: Some("commentary".into()),
                    }]),
                });
            }

            std::future::pending().await
        }

        async fn list_models(&self) -> AppResult<Vec<crate::ai::llm::ModelInfo>> {
            Ok(Vec::new())
        }
    }

    #[async_trait]
    impl crate::ai::llm::LlmClient for StreamingClient {
        async fn chat(
            &self,
            _req: crate::ai::llm::ChatRequest,
            sink: crate::ai::llm::DeltaSink,
        ) -> AppResult<crate::ai::llm::ChatResponse> {
            sink(crate::ai::llm::ChatDelta::Text("partial response".into()));
            std::future::pending().await
        }

        async fn list_models(&self) -> AppResult<Vec<crate::ai::llm::ModelInfo>> {
            Ok(Vec::new())
        }
    }

    #[async_trait]
    impl crate::ai::llm::LlmClient for FileOpClient {
        async fn chat(
            &self,
            _req: crate::ai::llm::ChatRequest,
            _sink: crate::ai::llm::DeltaSink,
        ) -> AppResult<crate::ai::llm::ChatResponse> {
            use std::sync::atomic::Ordering;

            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(crate::ai::llm::ChatResponse {
                    text: String::new(),
                    tool_calls: vec![crate::ai::llm::ToolCall {
                        id: "file-tool".into(),
                        name: crate::ai::tools::TOOL_MATCH_FILE.into(),
                        input: serde_json::json!({
                            "path": "/tmp/test",
                            "find": "needle",
                            "before": 0,
                            "after": 0,
                        }),
                    }],
                    stop_reason: "tool_use".into(),
                    tokens_in: None,
                    tokens_out: None,
                    reasoning_content: None,
                    codex_reasoning: None,
                    codex_messages: None,
                });
            }

            std::future::pending().await
        }

        async fn list_models(&self) -> AppResult<Vec<crate::ai::llm::ModelInfo>> {
            Ok(Vec::new())
        }
    }

    fn empty_state() -> AppState {
        let db = Arc::new(crate::db::Db::open_in_memory().unwrap());
        let secret_store: Arc<dyn crate::secret::SecretStore> =
            Arc::new(crate::secret::DbStore::new(db.clone()));
        AppState {
            aws_auth: Arc::new(
                crate::aws::auth::AwsAuth::new(secret_store.clone(), PathBuf::new()).unwrap(),
            ),
            codex_auth: Arc::new(
                crate::ai::codex_auth::CodexAuth::new(
                    db.clone(),
                    secret_store.clone(),
                    PathBuf::new(),
                )
                .unwrap(),
            ),
            db,
            secret_store,
            lifecycle_sessions: Default::default(),
            sessions: Mutex::new(HashMap::new()),
            ssm_sessions: Mutex::new(HashMap::new()),
            #[cfg(any(windows, macos, linux, ohos))]
            pty_sessions: Mutex::new(HashMap::new()),
            #[cfg(any(windows, macos, linux, ohos))]
            serial_sessions: Mutex::new(HashMap::new()),
            #[cfg(any(windows, macos, linux, ohos))]
            serial_backend: crate::terminal::serial::native_backend().unwrap(),
            telnet_sessions: Mutex::new(HashMap::new()),
            sftp_sessions: Mutex::new(HashMap::new()),
            sftp_transfers: Default::default(),
            transfer_cancels: Mutex::new(HashMap::new()),
            active_forwards: Mutex::new(HashMap::new()),
            auth_waiters: Mutex::new(HashMap::new()),
            passphrase_waiters: Mutex::new(HashMap::new()),
            host_key_waiters: Mutex::new(HashMap::new()),
            passphrase_cache: Mutex::new(HashMap::new()),
            ai_sessions: Mutex::new(HashMap::new()),
            ai_session_owners: Arc::new(Mutex::new(HashMap::new())),
            agent_bridge: crate::agent::AgentBridge::default(),
            data_dir: PathBuf::new(),
        }
    }

    fn command_proposal_session(
        state: &Arc<AppState>,
        tab_id: &str,
    ) -> (
        crate::ai::session::PendingSession,
        tokio::sync::mpsc::UnboundedReceiver<(String, serde_json::Value)>,
    ) {
        let conversation_id = uuid::Uuid::new_v4().to_string();
        crate::db::ai_conversation::create(&state.db, &conversation_id, "local").unwrap();
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = crate::emitter::Host::new(
            state.clone(),
            Arc::new(move |event: &str, payload: serde_json::Value| {
                event_tx.send((event.to_owned(), payload)).is_ok()
            }),
        );
        let pending = crate::ai::session::start(
            crate::ai::session::SessionConfig {
                provider: "provider-test".into(),
                tab_id: tab_id.to_owned(),
                target_id: "target".into(),
                skill: "general".into(),
                system_prompt: "test".into(),
                response_language: "English".into(),
                user_skills_cache: Vec::new(),
                model: "test".into(),
                driver: crate::ai::session::SessionDriver::Ai(Box::new(CommandProposalClient {
                    calls: std::sync::atomic::AtomicUsize::new(0),
                })),
                redact_rules: Vec::new(),
                blacklist: crate::ai::sanitize::Blacklist::default(),
                max_output_bytes: crate::ai::sanitize::DEFAULT_MAX_OUTPUT_BYTES,
                ssh_handle: None,
                data_dir: PathBuf::new(),
                shell_kind: crate::ai::shell::ShellKind::default(),
                db: state.db.clone(),
                conversation_id,
                target_key: "local".into(),
                initial_history: Vec::new(),
                initial_audit: crate::ai::audit::AuditLog::default(),
            },
            host,
        )
        .unwrap();
        (pending, event_rx)
    }

    fn streaming_session(
        state: &Arc<AppState>,
        tab_id: &str,
    ) -> (
        crate::ai::session::PendingSession,
        tokio::sync::mpsc::UnboundedReceiver<(String, serde_json::Value)>,
    ) {
        let conversation_id = uuid::Uuid::new_v4().to_string();
        crate::db::ai_conversation::create(&state.db, &conversation_id, "local").unwrap();
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = crate::emitter::Host::new(
            state.clone(),
            Arc::new(move |event: &str, payload: serde_json::Value| {
                event_tx.send((event.to_owned(), payload)).is_ok()
            }),
        );
        let pending = crate::ai::session::start(
            crate::ai::session::SessionConfig {
                provider: "provider-test".into(),
                tab_id: tab_id.to_owned(),
                target_id: "target".into(),
                skill: "general".into(),
                system_prompt: "test".into(),
                response_language: "English".into(),
                user_skills_cache: Vec::new(),
                model: "test".into(),
                driver: crate::ai::session::SessionDriver::Ai(Box::new(StreamingClient)),
                redact_rules: Vec::new(),
                blacklist: crate::ai::sanitize::Blacklist::default(),
                max_output_bytes: crate::ai::sanitize::DEFAULT_MAX_OUTPUT_BYTES,
                ssh_handle: None,
                data_dir: PathBuf::new(),
                shell_kind: crate::ai::shell::ShellKind::default(),
                db: state.db.clone(),
                conversation_id,
                target_key: "local".into(),
                initial_history: Vec::new(),
                initial_audit: crate::ai::audit::AuditLog::default(),
            },
            host,
        )
        .unwrap();
        (pending, event_rx)
    }

    fn file_op_session(
        state: &Arc<AppState>,
        tab_id: &str,
    ) -> (
        crate::ai::session::PendingSession,
        tokio::sync::mpsc::UnboundedReceiver<(String, serde_json::Value)>,
    ) {
        let conversation_id = uuid::Uuid::new_v4().to_string();
        crate::db::ai_conversation::create(&state.db, &conversation_id, "local").unwrap();
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let host = crate::emitter::Host::new(
            state.clone(),
            Arc::new(move |event: &str, payload: serde_json::Value| {
                event_tx.send((event.to_owned(), payload)).is_ok()
            }),
        );
        let pending = crate::ai::session::start(
            crate::ai::session::SessionConfig {
                provider: "provider-test".into(),
                tab_id: tab_id.to_owned(),
                target_id: "target".into(),
                skill: "general".into(),
                system_prompt: "test".into(),
                response_language: "English".into(),
                user_skills_cache: Vec::new(),
                model: "test".into(),
                driver: crate::ai::session::SessionDriver::Ai(Box::new(FileOpClient {
                    calls: std::sync::atomic::AtomicUsize::new(0),
                })),
                redact_rules: Vec::new(),
                blacklist: crate::ai::sanitize::Blacklist::default(),
                max_output_bytes: crate::ai::sanitize::DEFAULT_MAX_OUTPUT_BYTES,
                ssh_handle: None,
                data_dir: PathBuf::new(),
                shell_kind: crate::ai::shell::ShellKind::default(),
                db: state.db.clone(),
                conversation_id,
                target_key: "local".into(),
                initial_history: Vec::new(),
                initial_audit: crate::ai::audit::AuditLog::default(),
            },
            host,
        )
        .unwrap();
        (pending, event_rx)
    }

    #[test]
    fn reserved_session_id_is_canonical() {
        let id = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(resolve_session_id(Some(id.into())).unwrap(), id);
        assert_eq!(
            resolve_session_id(Some("550E8400E29B41D4A716446655440000".into()))
                .unwrap_err()
                .code(),
            "session_id_invalid"
        );
    }

    #[tokio::test]
    async fn cleanup_status_observes_finished_cleanup_without_starting_or_retrying_it() {
        use std::sync::atomic::Ordering;

        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let probe = Arc::new(AtomicCleanupProbe::default());
        let cleanup = ResourceCleanup::ready(CleanupHandle::new(probe.clone()));
        let pending = uuid::Uuid::new_v4().to_string();
        let ready = uuid::Uuid::new_v4().to_string();
        let closing = uuid::Uuid::new_v4().to_string();
        let closed = uuid::Uuid::new_v4().to_string();
        let missing = uuid::Uuid::new_v4().to_string();
        let foreign = uuid::Uuid::new_v4().to_string();
        {
            let mut registry = state.lifecycle_sessions.lock().unwrap();
            for (id, resource) in [
                (&pending, ResourceState::Pending(None)),
                (&ready, ResourceState::Ready),
                (&closing, ResourceState::Closing(cleanup.clone())),
                (&closed, ResourceState::Closed),
            ] {
                registry.insert(
                    id.clone(),
                    SessionRecord {
                        nonce: uuid::Uuid::new_v4(),
                        kind: SessionKind::Ssm,
                        owner: owner.clone(),
                        state: resource,
                        parent: None,
                    },
                );
            }
            registry.insert(
                foreign.clone(),
                SessionRecord {
                    nonce: uuid::Uuid::new_v4(),
                    kind: SessionKind::Ssm,
                    owner: SessionOwner::Window("other".into()),
                    state: ResourceState::Closed,
                    parent: None,
                },
            );
        }
        let ids = vec![
            pending.clone(),
            ready.clone(),
            closing.clone(),
            closed.clone(),
            missing.clone(),
            closed.clone(),
        ];
        for _ in 0..2 {
            assert_eq!(
                session_cleanup_status(owner.clone(), &state, ids.clone()).unwrap(),
                vec![closed.clone(), missing.clone()]
            );
            assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
        }
        assert_eq!(
            session_cleanup_status(owner.clone(), &state, vec![missing.clone(), foreign])
                .unwrap_err()
                .code(),
            "session_owner_mismatch"
        );
        cleanup.finish().await.unwrap();
        assert_eq!(
            session_cleanup_status(owner, &state, ids).unwrap(),
            vec![closing.clone(), closed, missing]
        );
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        let registry = state.lifecycle_sessions.lock().unwrap();
        assert_eq!(registry.len(), 5);
        assert!(matches!(
            registry[&closing].state,
            ResourceState::Closing(_)
        ));
        assert_eq!(registry[&pending].phase(), SessionPhase::Pending);
        assert_eq!(registry[&ready].phase(), SessionPhase::Ready);
    }

    #[test]
    fn cleanup_status_rejects_noncanonical_ids_and_excessive_batches() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        for id in ["not-a-uuid", "550E8400E29B41D4A716446655440000"] {
            assert_eq!(
                session_cleanup_status(owner.clone(), &state, vec![id.into()])
                    .unwrap_err()
                    .code(),
                "session_id_invalid"
            );
        }
        assert_eq!(
            session_cleanup_status(
                owner.clone(),
                &state,
                vec![uuid::Uuid::new_v4().to_string(); 257]
            )
            .unwrap_err()
            .code(),
            "session_cleanup_batch_too_large"
        );
        assert!(session_cleanup_status(owner, &state, vec![])
            .unwrap()
            .is_empty());
        assert!(state.lifecycle_sessions.lock().unwrap().is_empty());
    }

    #[test]
    fn missing_session_id_is_generated_and_invalid_id_is_rejected() {
        assert!(uuid::Uuid::parse_str(&resolve_session_id(None).unwrap()).is_ok());
        assert_eq!(
            resolve_session_id(Some("not-a-uuid".into()))
                .unwrap_err()
                .code(),
            "session_id_invalid"
        );
    }

    #[test]
    fn cancelled_session_id_cannot_be_reused() {
        let state = empty_state();
        let owner = crate::state::SessionOwner::Window("main".into());
        let reservation = reserve_resource(
            &state,
            "550e8400-e29b-41d4-a716-446655440000",
            crate::state::SessionKind::Ssh,
            owner.clone(),
        )
        .unwrap();

        drop(reservation);

        let error = match reserve_resource(
            &state,
            "550e8400-e29b-41d4-a716-446655440000",
            crate::state::SessionKind::Ssh,
            owner,
        ) {
            Ok(_) => panic!("cancelled id was reused"),
            Err(error) => error,
        };
        assert_eq!(error.code(), "session_id_conflict");
    }

    #[tokio::test]
    async fn retired_sessions_release_full_records_without_allowing_reuse_or_cross_owner_close() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let other = SessionOwner::Headless(uuid::Uuid::new_v4());
        let active = reserve_generated_resource(&state, SessionKind::Ssh, owner.clone()).unwrap();
        let mut ids = Vec::new();
        for (kind, who) in [(SessionKind::Ssh, &owner), (SessionKind::Telnet, &other)] {
            let reservation = reserve_generated_resource(&state, kind, who.clone()).unwrap();
            ids.push((reservation.id().to_owned(), kind, who));
        }
        // A closed parent still needs to join an unfinished child's cleanup.
        let parent = reserve_generated_resource(&state, SessionKind::Ssh, owner.clone()).unwrap();
        let parent_id = parent.id().to_owned();
        let pending = reserve_generated_resource(&state, SessionKind::Sftp, owner.clone()).unwrap();
        let closing_id = pending.id().to_owned();
        state
            .lifecycle_sessions
            .lock()
            .unwrap()
            .get_mut(&closing_id)
            .unwrap()
            .parent = Some(parent_id.clone());
        drop(parent);
        let op = pending.pending_operation().unwrap();
        drop(pending);

        for _ in 0..1024 {
            drop(reserve_generated_resource(&state, SessionKind::Sftp, owner.clone()).unwrap());
        }
        active.ensure_pending().unwrap();
        {
            let registry = state.lifecycle_sessions.lock().unwrap();
            assert!(registry.len() < 512, "retained {} records", registry.len());
            assert_eq!(registry[&closing_id].phase(), SessionPhase::Closing);
            assert_eq!(registry[&parent_id].phase(), SessionPhase::Closed);
            assert!(ids.iter().all(|(id, _, _)| !registry.contains_key(id)));
        }

        for (id, kind, who) in ids {
            let foreign = if who == &owner { &other } else { &owner };
            assert_eq!(
                reserve_resource(&state, &id, kind, foreign.clone())
                    .err()
                    .unwrap()
                    .code(),
                "session_id_conflict"
            );
            close_resource_and_wait(&state, &id, kind, who)
                .await
                .unwrap();
            assert_eq!(
                close_resource(&state, &id, kind, foreign)
                    .unwrap_err()
                    .code(),
                "session_owner_mismatch"
            );
            assert_eq!(
                close_resource(&state, &id, SessionKind::Sftp, who)
                    .unwrap_err()
                    .code(),
                "session_kind_mismatch"
            );
            assert_eq!(
                owned_ready_ai_target(&state, &id, kind, foreign)
                    .err()
                    .unwrap()
                    .code(),
                "session_owner_mismatch"
            );
            assert_eq!(
                crate::commands::sftp_transfer::session_identity(&state, who, &id)
                    .err()
                    .unwrap()
                    .code(),
                "transfer_identity_changed"
            );
            assert_eq!(
                session_cleanup_status(foreign.clone(), &state, vec![id.clone()])
                    .unwrap_err()
                    .code(),
                "session_owner_mismatch"
            );
            assert_eq!(
                session_cleanup_status(who.clone(), &state, vec![id.clone()]).unwrap(),
                vec![id]
            );
        }
        op.complete(Ok(()));
        close_resource_and_wait(&state, &parent_id, SessionKind::Ssh, &owner)
            .await
            .unwrap();
        for _ in 0..512 {
            drop(reserve_generated_resource(&state, SessionKind::Forward, owner.clone()).unwrap());
        }
        let registry = state.lifecycle_sessions.lock().unwrap();
        assert!(!registry.contains_key(&closing_id));
        assert!(!registry.contains_key(&parent_id));
    }

    #[test]
    fn wrong_owner_or_kind_cannot_cancel_pending_session() {
        let state = empty_state();
        let owner = crate::state::SessionOwner::Window("main".into());
        let other = crate::state::SessionOwner::Window("other".into());
        let reservation = reserve_resource(
            &state,
            "550e8400-e29b-41d4-a716-446655440001",
            crate::state::SessionKind::Ssh,
            owner.clone(),
        )
        .unwrap();

        assert!(close_resource(
            &state,
            reservation.id(),
            crate::state::SessionKind::Ssh,
            &other,
        )
        .is_err());
        reservation.ensure_pending().unwrap();

        assert!(close_resource(
            &state,
            reservation.id(),
            crate::state::SessionKind::Telnet,
            &owner,
        )
        .is_err());
        reservation.ensure_pending().unwrap();

        close_resource(
            &state,
            reservation.id(),
            crate::state::SessionKind::Ssh,
            &owner,
        )
        .unwrap();
        assert_eq!(
            reservation.ensure_pending().unwrap_err().code(),
            "session_reservation_lost"
        );
    }

    #[tokio::test]
    async fn session_close_is_idempotent_before_dispatch_and_after_failed_open() {
        for kind in [SessionKind::Ssh, SessionKind::Telnet, SessionKind::Ssm] {
            let state = empty_state();
            let owner = SessionOwner::Window("rssh-clone".into());
            let id = "550e8400-e29b-41d4-a716-446655440130";

            // The pane can disappear while its event listeners are being wired,
            // before the opening command has reserved anything in the backend.
            close_resource(&state, id, kind, &owner).unwrap();
            close_resource_and_wait(&state, id, kind, &owner)
                .await
                .unwrap();
            assert!(state.lifecycle_sessions.lock().unwrap().is_empty());

            let reservation = reserve_resource(&state, id, kind, owner.clone()).unwrap();
            // A rejected open (for example SSH TCP timeout) drops its reservation
            // before the frontend requests its defensive cleanup.
            drop(reservation);
            close_resource(&state, id, kind, &owner).unwrap();
            close_resource(&state, id, kind, &owner).unwrap();
            close_resource_and_wait(&state, id, kind, &owner)
                .await
                .unwrap();
            assert_eq!(
                state.lifecycle_sessions.lock().unwrap()[id].phase(),
                SessionPhase::Closed
            );
            assert!(
                reserve_resource(&state, id, kind, owner).is_err(),
                "closed identities must stay retired"
            );
        }
    }

    #[tokio::test]
    async fn idempotent_close_keeps_owner_and_kind_checks_for_closed_records() {
        for kind in [SessionKind::Ssh, SessionKind::Telnet, SessionKind::Ssm] {
            let state = empty_state();
            let owner = SessionOwner::Window("main".into());
            let other = SessionOwner::Window("rssh-clone".into());
            let id = "550e8400-e29b-41d4-a716-446655440131";
            drop(reserve_resource(&state, id, kind, owner.clone()).unwrap());
            assert_eq!(
                close_resource(&state, id, kind, &other).unwrap_err().code(),
                "session_owner_mismatch"
            );
            assert_eq!(
                close_resource_and_wait(&state, id, kind, &other)
                    .await
                    .unwrap_err()
                    .code(),
                "session_owner_mismatch"
            );
            let other_kind = if kind == SessionKind::Ssh {
                SessionKind::Telnet
            } else {
                SessionKind::Ssh
            };
            assert_eq!(
                close_resource(&state, id, other_kind, &owner)
                    .unwrap_err()
                    .code(),
                "session_kind_mismatch"
            );
            assert_eq!(
                close_resource_and_wait(&state, id, other_kind, &owner)
                    .await
                    .unwrap_err()
                    .code(),
                "session_kind_mismatch"
            );
        }
    }

    #[test]
    fn failed_clone_cleanup_does_not_cancel_the_source_window_connection() {
        let state = empty_state();
        let source_owner = SessionOwner::Window("main".into());
        let clone_owner = SessionOwner::Window("rssh-clone".into());
        let source = reserve_resource(
            &state,
            "550e8400-e29b-41d4-a716-446655440132",
            SessionKind::Ssh,
            source_owner,
        )
        .unwrap();
        let failed_id = "550e8400-e29b-41d4-a716-446655440133";
        drop(reserve_resource(&state, failed_id, SessionKind::Ssh, clone_owner.clone()).unwrap());
        close_resource(&state, failed_id, SessionKind::Ssh, &clone_owner).unwrap();
        let retry = reserve_resource(
            &state,
            "550e8400-e29b-41d4-a716-446655440134",
            SessionKind::Ssh,
            clone_owner,
        )
        .unwrap();
        source.ensure_pending().unwrap();
        retry.ensure_pending().unwrap();
    }

    #[tokio::test]
    async fn failed_cleanup_retains_the_resource_for_close_and_owner_retry() {
        use std::sync::atomic::Ordering;

        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let id = "550e8400-e29b-41d4-a716-446655440110";
        let reservation = reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        let probe = Arc::new(AtomicCleanupProbe::default());
        probe.failures.store(2, Ordering::SeqCst);
        operation
            .retain_cleanup(CleanupHandle::new(probe.clone()))
            .unwrap();
        operation.complete(probe.close()); // Native open failed and its first cleanup failed too.

        let error = close_resource_and_wait(&state, id, SessionKind::Telnet, &owner)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "serial_op_failed");
        assert_eq!(
            state.lifecycle_sessions.lock().unwrap()[id].phase(),
            SessionPhase::Closing
        );
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        assert!(!state.telnet_sessions.lock().unwrap().contains_key(id));
        assert_eq!(
            close_resource_and_wait(
                &state,
                id,
                SessionKind::Telnet,
                &SessionOwner::Window("other".into())
            )
            .await
            .unwrap_err()
            .code(),
            "session_owner_mismatch"
        );

        let error = close_resource_and_wait(&state, id, SessionKind::Telnet, &owner)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "serial_op_failed");
        assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
        close_owner(&state, &owner);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state.lifecycle_sessions.lock().unwrap()[id].phase() != SessionPhase::Closed {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(probe.calls.load(Ordering::SeqCst), 3);
        drop(reservation);
    }

    #[tokio::test]
    async fn aborted_open_is_cleaned_by_reservation_drop_without_another_close() {
        use std::sync::atomic::Ordering;

        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let id = "550e8400-e29b-41d4-a716-446655440111";
        let reservation = reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        let probe = Arc::new(AtomicCleanupProbe::default());
        operation
            .retain_cleanup(CleanupHandle::new(probe.clone()))
            .unwrap();
        drop(operation);
        drop(reservation);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state.lifecycle_sessions.lock().unwrap()[id].phase() != SessionPhase::Closed {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn pending_reservation_drop_outside_runtime_releases_retained_resource() {
        use std::sync::atomic::Ordering;

        let state = empty_state();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let id = "550e8400-e29b-41d4-a716-446655440112";
        let probe = Arc::new(AtomicCleanupProbe::default());
        let (reservation, operation) = {
            let _entered = runtime.enter();
            let reservation = reserve_resource(
                &state,
                id,
                SessionKind::Telnet,
                SessionOwner::Window("main".into()),
            )
            .unwrap();
            let operation = reservation.pending_operation().unwrap();
            operation
                .retain_cleanup(CleanupHandle::new(probe.clone()))
                .unwrap();
            (reservation, operation)
        };

        assert!(tokio::runtime::Handle::try_current().is_err());
        drop(operation);
        drop(reservation);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            state.lifecycle_sessions.lock().unwrap()[id].phase(),
            SessionPhase::Closing
        );

        runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while state.lifecycle_sessions.lock().unwrap()[id].phase() != SessionPhase::Closed {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("retained resource cleanup must run on its original runtime");
        });
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn concurrent_pending_closes_join_the_same_cleanup() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let id = "550e8400-e29b-41d4-a716-446655440109";
        let reservation = reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        let first = close_resource_and_wait(&state, id, SessionKind::Telnet, &owner);
        tokio::pin!(first);
        tokio::select! {
            biased;
            result = &mut first => panic!("first close skipped cleanup: {result:?}"),
            _ = operation.cancelled() => {},
        }
        let second = close_resource_and_wait(&state, id, SessionKind::Telnet, &owner);
        tokio::pin!(second);
        tokio::select! {
            biased;
            result = &mut second => panic!("second close skipped cleanup: {result:?}"),
            _ = std::future::ready(()) => {},
        }
        operation.complete(Ok(()));
        first.await.unwrap();
        second.await.unwrap();
    }

    #[tokio::test]
    async fn pending_close_waits_for_cleanup_after_notifying_cancellation() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let id = "550e8400-e29b-41d4-a716-446655440101";
        let reservation = reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        let close = close_resource_and_wait(&state, id, SessionKind::Telnet, &owner);
        tokio::pin!(close);

        tokio::select! {
            biased;
            result = &mut close => panic!("close completed before native cleanup: {result:?}"),
            _ = operation.cancelled() => {},
        }
        assert_eq!(
            reservation.ensure_pending().unwrap_err().code(),
            "session_reservation_lost"
        );
        // The resource is Closing until cleanup acknowledges completion.
        // A second poll must still wait for the operation guard.
        tokio::select! {
            biased;
            result = &mut close => panic!("close skipped its cleanup barrier: {result:?}"),
            _ = std::future::ready(()) => {},
        }
        operation.complete(Ok(()));
        close.await.unwrap();
    }

    #[tokio::test]
    async fn pending_close_preserves_the_native_cleanup_error_code_and_parameters() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let id = "550e8400-e29b-41d4-a716-446655440107";
        let reservation = reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        let close = close_resource_and_wait(&state, id, SessionKind::Telnet, &owner);
        tokio::pin!(close);
        tokio::select! {
            biased;
            result = &mut close => panic!("close completed before native cleanup: {result:?}"),
            _ = operation.cancelled() => {},
        }
        let failure = AppError::pty(
            "serial_op_failed",
            serde_json::json!({ "err": "native close refused", "port": "uart-7" }),
        );
        let expected = serde_json::to_value(&failure).unwrap();
        operation.complete(Err(failure));
        let error = close.await.unwrap_err();
        assert!(matches!(&error, AppError::Pty(_)));
        assert_eq!(error.code(), "serial_op_failed");
        assert_eq!(serde_json::to_value(&error).unwrap(), expected);
    }

    #[tokio::test]
    async fn aborted_open_before_resource_registration_needs_no_native_cleanup() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let id = "550e8400-e29b-41d4-a716-446655440108";
        let reservation = reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        let close = close_resource_and_wait(&state, id, SessionKind::Telnet, &owner);
        tokio::pin!(close);
        tokio::select! {
            biased;
            result = &mut close => panic!("close completed before native cleanup: {result:?}"),
            _ = operation.cancelled() => {},
        }
        // The contract requires registration before external effects. No
        // registered resource means this task stopped before native dispatch.
        drop(operation);
        close.await.unwrap();
        assert_eq!(
            state.lifecycle_sessions.lock().unwrap()[id].phase(),
            SessionPhase::Closed
        );
    }

    #[tokio::test]
    async fn pending_close_validates_owner_and_kind_before_cancelling() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let other = SessionOwner::Window("other".into());
        let id = "550e8400-e29b-41d4-a716-446655440102";
        let reservation = reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        assert_eq!(
            close_resource_and_wait(&state, id, SessionKind::Telnet, &other)
                .await
                .unwrap_err()
                .code(),
            "session_owner_mismatch"
        );
        assert_eq!(
            close_resource_and_wait(&state, id, SessionKind::Sftp, &owner)
                .await
                .unwrap_err()
                .code(),
            "session_kind_mismatch"
        );
        tokio::select! {
            biased;
            _ = operation.cancelled() => panic!("foreign owner or kind cancelled the operation"),
            _ = std::future::ready(()) => {},
        }
        reservation.ensure_pending().unwrap();
        operation.complete(Ok(()));
    }

    #[tokio::test]
    async fn reconcile_waits_for_a_cancelled_open_to_release_its_resource() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let id = "550e8400-e29b-41d4-a716-446655440120";
        let reservation = reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        let reconcile = reconcile_owner(&state, &owner, Vec::new());
        tokio::pin!(reconcile);
        tokio::select! {
            biased;
            result = &mut reconcile => panic!("reconcile passed the pending open: {result:?}"),
            _ = operation.cancelled() => {},
        }
        assert_eq!(
            state.lifecycle_sessions.lock().unwrap()[id].phase(),
            SessionPhase::Closing
        );
        operation.complete(Ok(()));
        assert_eq!(reconcile.await.unwrap(), 1);
        assert_eq!(
            state.lifecycle_sessions.lock().unwrap()[id].phase(),
            SessionPhase::Closed
        );
    }

    #[tokio::test]
    async fn failed_reconcile_reports_the_error_and_keeps_recovering_after_owner_disappears() {
        use std::sync::atomic::Ordering;

        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let id = "550e8400-e29b-41d4-a716-446655440121";
        let reservation = reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        let probe = Arc::new(AtomicCleanupProbe::default());
        probe.failures.store(3, Ordering::SeqCst);
        operation
            .retain_cleanup(CleanupHandle::new(probe.clone()))
            .unwrap();
        drop(operation);
        assert_eq!(
            reconcile_owner(&state, &owner, Vec::new())
                .await
                .unwrap_err()
                .code(),
            "serial_op_failed"
        );
        close_owner(&state, &owner);
        drop(reservation);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while state.lifecycle_sessions.lock().unwrap()[id].phase() != SessionPhase::Closed {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(probe.calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn reconcile_reports_a_failed_close_while_another_open_still_awaits_cancellation() {
        use std::sync::atomic::Ordering;

        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let failing = reserve_resource(
            &state,
            "550e8400-e29b-41d4-a716-446655440122",
            SessionKind::Telnet,
            owner.clone(),
        )
        .unwrap();
        let opening = reserve_resource(
            &state,
            "550e8400-e29b-41d4-a716-446655440123",
            SessionKind::Telnet,
            owner.clone(),
        )
        .unwrap();
        let failure = failing.pending_operation().unwrap();
        let pending = opening.pending_operation().unwrap();
        let probe = Arc::new(AtomicCleanupProbe::default());
        probe.failures.store(usize::MAX, Ordering::SeqCst);
        failure
            .retain_cleanup(CleanupHandle::new(probe.clone()))
            .unwrap();
        drop(failure);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            reconcile_owner(&state, &owner, Vec::new()),
        )
        .await;
        // Settle both workers even when this assertion catches a regression.
        probe.failures.store(0, Ordering::SeqCst);
        pending.complete(Ok(()));
        reconcile_owner(&state, &owner, Vec::new()).await.unwrap();
        assert_eq!(
            result
                .expect("a pending permission must not hide another close failure")
                .unwrap_err()
                .code(),
            "serial_op_failed"
        );
    }

    #[tokio::test]
    async fn every_pending_close_path_notifies_the_registered_operation() {
        for action in ["close", "owner", "drop"] {
            let state = empty_state();
            let owner = SessionOwner::Window("main".into());
            let id = "550e8400-e29b-41d4-a716-446655440103";
            let reservation =
                reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
            let operation = reservation.pending_operation().unwrap();
            let mut reservation = Some(reservation);
            match action {
                "close" => close_resource(&state, id, SessionKind::Telnet, &owner).unwrap(),
                "owner" => close_owner(&state, &owner),
                "drop" => drop(reservation.take()),
                _ => unreachable!(),
            }
            tokio::select! {
                biased;
                _ = operation.cancelled() => {},
                _ = std::future::ready(()) => panic!("{action} did not cancel its pending operation"),
            }
            operation.complete(Ok(()));
        }
    }

    #[test]
    fn cancelled_reservation_cannot_register_a_new_pending_operation() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let id = "550e8400-e29b-41d4-a716-446655440104";
        let reservation = reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
        close_resource(&state, id, SessionKind::Telnet, &owner).unwrap();
        let error = match reservation.pending_operation() {
            Ok(_) => panic!("registered an operation after cancellation"),
            Err(error) => error,
        };
        assert_eq!(error.code(), "session_reservation_lost");
    }

    #[tokio::test]
    async fn late_activation_cannot_release_the_pending_close_barrier_before_cleanup() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let id = "550e8400-e29b-41d4-a716-446655440105";
        let reservation = reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        let close = close_resource_and_wait(&state, id, SessionKind::Telnet, &owner);
        tokio::pin!(close);
        tokio::select! {
            biased;
            result = &mut close => panic!("close completed before pending open: {result:?}"),
            _ = operation.cancelled() => {},
        }
        let cleaned = Arc::new(AtomicBool::new(false));
        let error = reservation
            .activate(ReadySession::CleanupProbe {
                kind: SessionKind::Telnet,
                cleaned: cleaned.clone(),
            })
            .unwrap_err();
        assert_eq!(error.code(), "session_reservation_lost");
        assert!(cleaned.load(Ordering::SeqCst));
        operation.complete(Ok(()));
        close.await.unwrap();
    }

    #[tokio::test]
    async fn ready_close_takes_the_activated_handle_instead_of_waiting_on_old_open() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let id = "550e8400-e29b-41d4-a716-446655440106";
        let reservation = reserve_resource(&state, id, SessionKind::Telnet, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (_, handle) = crate::terminal::telnet::open(
            id.into(),
            "127.0.0.1",
            listener.local_addr().unwrap().port(),
            80,
            24,
            "crlf",
            Arc::new(|_, _| {}),
        )
        .unwrap();
        let (_peer, _) = listener.accept().unwrap();
        reservation.activate(ReadySession::Telnet(handle)).unwrap();
        assert!(state.telnet_sessions.lock().unwrap().contains_key(id));

        // Keep the old opening guard alive: Ready owns a handle now, so close
        // must release that handle rather than waiting on the obsolete guard.
        close_resource_and_wait(&state, id, SessionKind::Telnet, &owner)
            .await
            .unwrap();
        assert!(!state.telnet_sessions.lock().unwrap().contains_key(id));
        assert_eq!(
            state
                .lifecycle_sessions
                .lock()
                .unwrap()
                .get(id)
                .unwrap()
                .phase(),
            SessionPhase::Closed
        );
        operation.complete(Ok(()));
    }

    #[tokio::test]
    async fn reconcile_is_scoped_to_one_owner() {
        let state = empty_state();
        let owner_a = SessionOwner::Window("a".into());
        let owner_b = SessionOwner::Window("b".into());
        let a = reserve_resource(
            &state,
            "550e8400-e29b-41d4-a716-446655440010",
            SessionKind::Ssh,
            owner_a.clone(),
        )
        .unwrap();
        let b = reserve_resource(
            &state,
            "550e8400-e29b-41d4-a716-446655440011",
            SessionKind::Ssh,
            owner_b,
        )
        .unwrap();

        assert_eq!(
            reconcile_owner(&state, &owner_a, Vec::new()).await.unwrap(),
            1
        );

        assert_eq!(
            a.ensure_pending().unwrap_err().code(),
            "session_reservation_lost"
        );
        b.ensure_pending().unwrap();
    }

    #[test]
    fn late_activation_cleans_handle_after_pending_close() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let reservation = reserve_resource(
            &state,
            "550e8400-e29b-41d4-a716-446655440020",
            SessionKind::Ssh,
            owner.clone(),
        )
        .unwrap();
        close_resource(&state, reservation.id(), SessionKind::Ssh, &owner).unwrap();
        let cleaned = Arc::new(AtomicBool::new(false));

        let error = reservation
            .activate(ReadySession::CleanupProbe {
                kind: SessionKind::Ssh,
                cleaned: cleaned.clone(),
            })
            .unwrap_err();

        assert_eq!(error.code(), "session_reservation_lost");
        assert!(cleaned.load(Ordering::SeqCst));
        assert!(state.sessions.lock().unwrap().is_empty());
    }

    #[test]
    fn prompt_cannot_register_after_pending_connection_is_closed() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let session_id = "550e8400-e29b-41d4-a716-446655440023";
        let reservation =
            reserve_resource(&state, session_id, SessionKind::Ssh, owner.clone()).unwrap();
        close_resource(&state, session_id, SessionKind::Ssh, &owner).unwrap();
        let (sender, _receiver) = tokio::sync::oneshot::channel::<String>();

        let error = register_prompt_waiter(
            &state,
            &state.passphrase_waiters,
            session_id,
            session_id,
            &owner,
            "ssh:passphrase_prompt",
            uuid::Uuid::new_v4(),
            sender,
        )
        .unwrap_err();

        assert_eq!(error.code(), "session_reservation_lost");
        assert!(state.passphrase_waiters.lock().unwrap().is_empty());
        drop(reservation);
    }

    #[test]
    fn backend_cannot_replace_reserved_session_id() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let state = empty_state();
        let reservation = reserve_resource(
            &state,
            "550e8400-e29b-41d4-a716-446655440021",
            SessionKind::Ssh,
            SessionOwner::Window("main".into()),
        )
        .unwrap();
        let cleaned = Arc::new(AtomicBool::new(false));

        let error = reservation
            .activate_returned(
                "550e8400-e29b-41d4-a716-446655440022",
                ReadySession::CleanupProbe {
                    kind: SessionKind::Ssh,
                    cleaned: cleaned.clone(),
                },
            )
            .unwrap_err();

        assert_eq!(error.code(), "session_id_mismatch");
        assert!(cleaned.load(Ordering::SeqCst));
        assert_eq!(
            state
                .lifecycle_sessions
                .lock()
                .unwrap()
                .get("550e8400-e29b-41d4-a716-446655440021")
                .unwrap()
                .phase(),
            SessionPhase::Closed
        );
    }

    fn fake_ai_session(
        tab_id: &str,
        conversation_id: &str,
    ) -> (
        crate::ai::session::DiagnoseSession,
        tokio::sync::mpsc::UnboundedReceiver<crate::ai::session::UserAction>,
    ) {
        let (action_tx, action_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let (_actor_done_tx, actor_done_rx) = tokio::sync::watch::channel(true);
        (
            crate::ai::session::DiagnoseSession {
                tab_id: tab_id.to_owned(),
                instance_id: uuid::Uuid::nil(),
                target_id: "target".to_owned(),
                skill: "general".to_owned(),
                model: "model".to_owned(),
                provider: "provider".to_owned(),
                source: crate::ai::session::SessionSource::Ai,
                shell: tokio::sync::watch::channel(Default::default()).1,
                action_tx,
                audit: Arc::new(Mutex::new(crate::ai::audit::AuditLog::default())),
                cancel_slot: Arc::new(Mutex::new(None)),
                shutdown_tx,
                actor_task: None,
                actor_done_rx,
                terminal_mutations: Arc::new(Mutex::new(Vec::new())),
                terminal_commands: Default::default(),
                conversation_id: conversation_id.to_owned(),
                target_key: "local".to_owned(),
            },
            action_rx,
        )
    }

    fn activate_fake_ai_session(
        mut reservation: AiOwnerReservation<'_>,
        session: crate::ai::session::DiagnoseSession,
    ) -> AppResult<()> {
        let conversation_id = session.conversation_id.clone();
        reservation.claim_conversation(&conversation_id)?;
        reservation.activate_after_validation(&conversation_id, |instance_id| {
            let mut session = session;
            session.instance_id = instance_id;
            session
        })
    }

    fn fake_running_ai_session(
        tab_id: &str,
        conversation_id: &str,
    ) -> (
        crate::ai::session::DiagnoseSession,
        Arc<std::sync::atomic::AtomicBool>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (action_tx, _action_rx) = tokio::sync::mpsc::unbounded_channel();
        let stream_cancel = Arc::new(tokio::sync::Notify::new());
        let stream_cancelled = Arc::new(AtomicBool::new(false));
        let actor_exited = Arc::new(AtomicBool::new(false));
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let (actor_done_tx, actor_done_rx) = tokio::sync::watch::channel(false);
        let stream_cancel_for_actor = stream_cancel.clone();
        let stream_cancelled_for_actor = stream_cancelled.clone();
        let actor_exited_for_task = actor_exited.clone();
        let actor_task = tokio::spawn(async move {
            stream_cancel_for_actor.notified().await;
            stream_cancelled_for_actor.store(true, Ordering::SeqCst);
            if !*shutdown_rx.borrow_and_update() {
                shutdown_rx.changed().await.unwrap();
            }
            assert!(*shutdown_rx.borrow());
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            actor_exited_for_task.store(true, Ordering::SeqCst);
            actor_done_tx.send_replace(true);
        });

        (
            crate::ai::session::DiagnoseSession {
                tab_id: tab_id.to_owned(),
                instance_id: uuid::Uuid::nil(),
                target_id: "target".to_owned(),
                skill: "general".to_owned(),
                model: "model".to_owned(),
                provider: "provider".to_owned(),
                source: crate::ai::session::SessionSource::Ai,
                shell: tokio::sync::watch::channel(Default::default()).1,
                action_tx,
                audit: Arc::new(Mutex::new(crate::ai::audit::AuditLog::default())),
                cancel_slot: Arc::new(Mutex::new(Some(stream_cancel))),
                shutdown_tx,
                actor_task: Some(actor_task),
                actor_done_rx,
                terminal_mutations: Arc::new(Mutex::new(Vec::new())),
                terminal_commands: Default::default(),
                conversation_id: conversation_id.to_owned(),
                target_key: "local".to_owned(),
            },
            stream_cancelled,
            actor_exited,
        )
    }

    #[test]
    fn pending_conversation_claim_blocks_delete_and_competing_start() {
        let state = empty_state();
        crate::db::ai_conversation::create(&state.db, "conversation", "local").unwrap();
        let owner = SessionOwner::Window("main".into());
        let mut first = reserve_ai_owner(&state, "tab-a".into(), owner.clone()).unwrap();
        first.claim_conversation("conversation").unwrap();

        let error =
            crate::ai::commands::ai_conversation_delete_impl(&state, "conversation").unwrap_err();
        assert_eq!(error.code(), "conversation_in_use");

        let mut competing = reserve_ai_owner(&state, "tab-b".into(), owner).unwrap();
        let error = competing.claim_conversation("conversation").unwrap_err();
        assert_eq!(error.code(), "conversation_in_use");

        drop(first);
        competing.claim_conversation("conversation").unwrap();
        drop(competing);
        crate::ai::commands::ai_conversation_delete_impl(&state, "conversation").unwrap();
    }

    #[test]
    fn legacy_timeline_fetch_without_target_remains_supported() {
        let state = empty_state();
        crate::db::ai_conversation::create(&state.db, "conversation", "ssh:profile").unwrap();
        crate::db::ai_conversation::set_timeline(&state.db, "conversation", r#"[{"role":"user"}]"#)
            .unwrap();

        let timeline =
            crate::ai::commands::ai_conversation_timeline_impl(&state, "conversation", None)
                .unwrap();

        assert_eq!(timeline, r#"[{"role":"user"}]"#);
    }

    #[tokio::test]
    async fn scoped_timeline_fetch_rejects_target_mismatch() {
        let state = empty_state();
        crate::db::ai_conversation::create(&state.db, "conversation", "ssh:profile").unwrap();
        let owner = SessionOwner::Window("main".into());
        let id = uuid::Uuid::new_v4().to_string();
        let reservation =
            reserve_resource(&state, &id, SessionKind::Telnet, owner.clone()).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (_, handle) = crate::terminal::telnet::open(
            id.clone(),
            "127.0.0.1",
            listener.local_addr().unwrap().port(),
            80,
            24,
            "crlf",
            Arc::new(|_, _| {}),
        )
        .unwrap();
        let (_peer, _) = listener.accept().unwrap();
        reservation.activate(ReadySession::Telnet(handle)).unwrap();
        let target = crate::ai::commands::AiTarget::Telnet(id.clone());

        let error = crate::ai::commands::ai_conversation_timeline_impl(
            &state,
            "conversation",
            Some(&target),
        )
        .unwrap_err();

        assert_eq!(error.code(), "conversation_target_mismatch");
        close_resource_and_wait(&state, &id, SessionKind::Telnet, &owner)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn failed_new_conversation_activation_removes_the_precreated_row() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let mut reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (pending, mut events) = command_proposal_session(&state, "tab");
        let conversation_id = pending.info().conversation_id.clone();
        crate::db::ai_conversation::delete(&state.db, &conversation_id).unwrap();
        reservation.claim_conversation(&conversation_id).unwrap();

        close_ai_session(&state, "tab", &owner, None).await.unwrap();
        let error = crate::ai::commands::activate_pending_ai_session(
            &state,
            reservation,
            pending,
            true,
            "local",
        )
        .unwrap_err();

        assert_eq!(error.code(), "session_reservation_lost");
        assert!(crate::db::ai_conversation::get(&state.db, &conversation_id)
            .unwrap()
            .is_none());
        assert!(state.ai_sessions.lock().unwrap().is_empty());
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn late_ai_activation_after_close_is_rejected_without_publishing_session() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();

        close_ai_session(&state, "tab", &owner, None).await.unwrap();
        let replacement = reserve_ai_owner(&state, "tab".into(), owner).unwrap();
        let (session, _actions) = fake_ai_session("tab", "conversation");
        let error = activate_fake_ai_session(reservation, session).unwrap_err();

        assert_eq!(error.code(), "session_reservation_lost");
        assert!(state.ai_sessions.lock().unwrap().is_empty());

        let (replacement_session, _replacement_actions) =
            fake_ai_session("tab", "replacement-conversation");
        activate_fake_ai_session(replacement, replacement_session).unwrap();
        assert!(state.ai_sessions.lock().unwrap().contains_key("tab"));
        assert_eq!(
            state
                .ai_session_owners
                .lock()
                .unwrap()
                .get("tab")
                .unwrap()
                .phase,
            SessionPhase::Ready
        );
    }

    #[tokio::test]
    async fn late_ai_activation_after_close_does_not_launch_actor() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        close_ai_session(&state, "tab", &owner, None).await.unwrap();
        let _replacement = reserve_ai_owner(&state, "tab".into(), owner).unwrap();
        let launched = Arc::new(AtomicBool::new(false));
        let (session, _actions) = fake_ai_session("tab", "conversation");
        let conversation_id = session.conversation_id.clone();

        let launched_in_argument = launched.clone();
        let error = reservation
            .activate_after_validation(&conversation_id, |instance_id| {
                launched_in_argument.store(true, Ordering::SeqCst);
                let mut session = session;
                session.instance_id = instance_id;
                session
            })
            .unwrap_err();

        assert_eq!(error.code(), "session_reservation_lost");
        assert!(!launched.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn closed_ai_tab_id_can_be_reserved_again() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (session, mut actions) = fake_ai_session("tab", "conversation");
        activate_fake_ai_session(reservation, session).unwrap();

        close_ai_session(&state, "tab", &owner, None).await.unwrap();
        assert!(matches!(
            actions.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));

        let replacement = reserve_ai_owner(&state, "tab".into(), owner).unwrap();
        drop(replacement);
        assert!(state.ai_session_owners.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn close_ai_session_cancels_stream_and_waits_for_actor_exit() {
        use std::sync::atomic::Ordering;

        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (session, stream_cancelled, actor_exited) =
            fake_running_ai_session("tab", "conversation");
        activate_fake_ai_session(reservation, session).unwrap();

        let close_state = state.clone();
        let close_owner = owner.clone();
        let close_task =
            tokio::spawn(
                async move { close_ai_session(&close_state, "tab", &close_owner, None).await },
            );

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !stream_cancelled.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown never cancelled the active stream");

        let reserve_while_stopping = reserve_ai_owner(&state, "tab".into(), owner.clone());
        assert!(matches!(
            reserve_while_stopping,
            Err(ref error) if error.code() == "session_already_exists"
        ));

        close_task.await.unwrap().unwrap();

        assert!(stream_cancelled.load(Ordering::SeqCst));
        assert!(actor_exited.load(Ordering::SeqCst));
        assert!(state.ai_sessions.lock().unwrap().is_empty());
        assert!(state.ai_session_owners.lock().unwrap().is_empty());
        let replacement = reserve_ai_owner(&state, "tab".into(), owner).unwrap();
        drop(replacement);
    }

    #[tokio::test]
    async fn stopping_session_keeps_its_conversation_lease_until_actor_exit() {
        use std::sync::atomic::Ordering;

        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let reservation = reserve_ai_owner(&state, "tab-a".into(), owner.clone()).unwrap();
        let (session, stream_cancelled, _actor_exited) =
            fake_running_ai_session("tab-a", "conversation");
        activate_fake_ai_session(reservation, session).unwrap();

        let close_state = state.clone();
        let close_owner = owner.clone();
        let close_task = tokio::spawn(async move {
            close_ai_session(&close_state, "tab-a", &close_owner, None).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !stream_cancelled.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown never reached the stopping actor");

        let competing = reserve_ai_owner(&state, "tab-b".into(), owner.clone()).unwrap();
        let (competing_session, _actions) = fake_ai_session("tab-b", "conversation");
        let error = activate_fake_ai_session(competing, competing_session).unwrap_err();
        assert_eq!(error.code(), "conversation_in_use");

        close_task.await.unwrap().unwrap();
        let replacement = reserve_ai_owner(&state, "tab-b".into(), owner).unwrap();
        let (replacement_session, _actions) = fake_ai_session("tab-b", "conversation");
        activate_fake_ai_session(replacement, replacement_session).unwrap();
    }

    #[tokio::test]
    async fn stopping_session_prevents_deleting_its_conversation() {
        use std::sync::atomic::Ordering;

        let state = Arc::new(empty_state());
        crate::db::ai_conversation::create(&state.db, "conversation", "local").unwrap();
        let owner = SessionOwner::Window("main".into());
        let reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (session, stream_cancelled, _actor_exited) =
            fake_running_ai_session("tab", "conversation");
        activate_fake_ai_session(reservation, session).unwrap();

        let close_state = state.clone();
        let close_owner = owner.clone();
        let close_task =
            tokio::spawn(
                async move { close_ai_session(&close_state, "tab", &close_owner, None).await },
            );
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !stream_cancelled.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown never reached the stopping actor");

        let error =
            crate::ai::commands::ai_conversation_delete_impl(&state, "conversation").unwrap_err();
        assert_eq!(error.code(), "conversation_in_use");

        close_task.await.unwrap().unwrap();
        crate::ai::commands::ai_conversation_delete_impl(&state, "conversation").unwrap();
        assert!(crate::db::ai_conversation::get(&state.db, "conversation")
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn close_owner_keeps_tombstone_until_background_actor_exit() {
        use std::sync::atomic::Ordering;

        let state = Arc::new(empty_state());
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (session, _stream_cancelled, actor_exited) =
            fake_running_ai_session("tab", "conversation");
        activate_fake_ai_session(reservation, session).unwrap();

        close_owner(&state, &owner);

        assert!(state.ai_sessions.lock().unwrap().is_empty());
        let record = state
            .ai_session_owners
            .lock()
            .unwrap()
            .get("tab")
            .cloned()
            .expect("stopping tombstone was released before actor exit");
        assert_eq!(record.phase, SessionPhase::Closed);
        assert_eq!(record.conversation_id.as_deref(), Some("conversation"));
        assert!(matches!(
            reserve_ai_owner(&state, "tab".into(), owner.clone()),
            Err(ref error) if error.code() == "session_already_exists"
        ));

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !actor_exited.load(Ordering::SeqCst)
                || state.ai_session_owners.lock().unwrap().contains_key("tab")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background actor cleanup never released the tombstone");

        let replacement = reserve_ai_owner(&state, "tab".into(), owner).unwrap();
        drop(replacement);
    }

    #[tokio::test]
    async fn stale_instance_id_cannot_close_current_session() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let instance_id = reservation.instance_id().to_string();
        let (session, _actions) = fake_ai_session("tab", "conversation");
        activate_fake_ai_session(reservation, session).unwrap();

        let error = close_ai_session(&state, "tab", &owner, Some("stale-instance"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "ai_session_not_found");
        assert!(state.ai_sessions.lock().unwrap().contains_key("tab"));

        close_ai_session(&state, "tab", &owner, Some(&instance_id))
            .await
            .unwrap();
        assert!(state.ai_sessions.lock().unwrap().is_empty());
    }

    #[test]
    fn stale_instance_id_cannot_target_current_actor() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let instance_id = reservation.instance_id().to_string();
        let (session, mut actions) = fake_ai_session("tab", "conversation");
        activate_fake_ai_session(reservation, session).unwrap();

        let error =
            crate::ai::commands::ai_action_sender(&state, "tab", &owner, Some("stale-instance"))
                .unwrap_err();
        assert_eq!(error.code(), "ai_session_not_found");
        assert!(matches!(
            actions.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        crate::ai::commands::ai_send_action(
            &state,
            "tab",
            &owner,
            Some(&instance_id),
            crate::ai::session::UserAction::ClearContext { ack: None },
        )
        .unwrap();
        assert!(matches!(
            actions.try_recv(),
            Ok(crate::ai::session::UserAction::ClearContext { ack: None })
        ));
    }

    #[test]
    fn stale_instance_id_cannot_read_current_audit() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let instance_id = reservation.instance_id().to_string();
        let (session, _actions) = fake_ai_session("tab", "conversation");
        activate_fake_ai_session(reservation, session).unwrap();

        let error =
            crate::ai::commands::ai_audit_handle(&state, "tab", &owner, Some("stale-instance"))
                .unwrap_err();
        assert_eq!(error.code(), "ai_session_not_found");
        crate::ai::commands::ai_audit_handle(&state, "tab", &owner, Some(&instance_id)).unwrap();
    }

    #[test]
    fn ai_runtime_owner_fence_isolates_actions_reads_lists_and_rebinds() {
        let state = empty_state();
        let owner = SessionOwner::Window("main".into());
        let other = SessionOwner::Headless(uuid::Uuid::new_v4());
        let reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (session, mut actions) = fake_ai_session("tab", "conversation");
        activate_fake_ai_session(reservation, session).unwrap();

        let action_error =
            crate::ai::commands::ai_action_sender(&state, "tab", &other, None).unwrap_err();
        assert_eq!(action_error.code(), "ai_session_not_found");
        assert!(matches!(
            actions.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        let audit_error =
            crate::ai::commands::ai_audit_handle(&state, "tab", &other, None).unwrap_err();
        assert_eq!(audit_error.code(), "ai_session_not_found");
        assert!(
            crate::ai::commands::ai_list_sessions_for_owner(&state, &other)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::ai::commands::ai_list_sessions_for_owner(&state, &owner)
                .unwrap()
                .len(),
            1
        );

        // The owner fence runs before target lookup, so another owner cannot
        // rebind the actor even when it invents a target id.
        let rebind_error = crate::ai::commands::ai_session_rebind_target_impl(
            &state,
            &other,
            "tab".into(),
            crate::ai::commands::AiTarget::Telnet("invented-target".into()),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(rebind_error.code(), "ai_session_not_found");

        state.lifecycle_sessions.lock().unwrap().insert(
            "foreign-target".into(),
            SessionRecord {
                nonce: uuid::Uuid::new_v4(),
                kind: SessionKind::Telnet,
                owner: other.clone(),
                state: ResourceState::Ready,
                parent: None,
            },
        );
        let target_error = crate::ai::commands::ai_session_rebind_target_impl(
            &state,
            &owner,
            "tab".into(),
            crate::ai::commands::AiTarget::Telnet("foreign-target".into()),
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(target_error.code(), "session_owner_mismatch");

        // instanceId remains optional for old clients, but only for the owner.
        crate::ai::commands::ai_send_action(
            &state,
            "tab",
            &owner,
            None,
            crate::ai::session::UserAction::ClearContext { ack: None },
        )
        .unwrap();
        assert!(matches!(
            actions.try_recv(),
            Ok(crate::ai::session::UserAction::ClearContext { ack: None })
        ));
        crate::ai::commands::ai_audit_handle(&state, "tab", &owner, None).unwrap();
    }

    #[tokio::test]
    async fn stop_persists_a_message_accepted_before_the_actor_runs() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let mut reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (pending, _events) = command_proposal_session(&state, "tab");
        let conversation_id = pending.info().conversation_id.clone();
        reservation.claim_conversation(&conversation_id).unwrap();

        pending
            .info()
            .action_tx
            .send(crate::ai::session::UserAction::Message {
                text: "first".into(),
                ack: None,
            })
            .expect("the command accepted the message");
        pending.info().shutdown_tx.send_replace(true);
        reservation.activate(pending).unwrap();

        close_ai_session(&state, "tab", &owner, None).await.unwrap();

        let row = crate::db::ai_conversation::get(&state.db, &conversation_id)
            .unwrap()
            .unwrap();
        let history: Vec<crate::ai::llm::ChatMessage> =
            serde_json::from_str(&row.history_json).unwrap();
        assert!(matches!(
            history.as_slice(),
            [
                crate::ai::llm::ChatMessage::User { content },
                crate::ai::llm::ChatMessage::Assistant { content: marker, .. },
            ] if content == "first" && marker == "[session closed by user]"
        ));
    }

    #[tokio::test]
    async fn stop_drains_multiple_accepted_messages_in_protocol_order() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let mut reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (pending, _events) = command_proposal_session(&state, "tab");
        let conversation_id = pending.info().conversation_id.clone();
        reservation.claim_conversation(&conversation_id).unwrap();

        for text in ["first", "second"] {
            pending
                .info()
                .action_tx
                .send(crate::ai::session::UserAction::Message {
                    text: text.into(),
                    ack: None,
                })
                .expect("the command accepted the message");
        }
        pending.info().shutdown_tx.send_replace(true);
        reservation.activate(pending).unwrap();

        close_ai_session(&state, "tab", &owner, None).await.unwrap();

        let row = crate::db::ai_conversation::get(&state.db, &conversation_id)
            .unwrap()
            .unwrap();
        let history: Vec<crate::ai::llm::ChatMessage> =
            serde_json::from_str(&row.history_json).unwrap();
        assert!(matches!(
            history.as_slice(),
            [
                crate::ai::llm::ChatMessage::User { content: first },
                crate::ai::llm::ChatMessage::Assistant { content: marker_a, .. },
                crate::ai::llm::ChatMessage::User { content: second },
                crate::ai::llm::ChatMessage::Assistant { content: marker_b, .. },
            ] if first == "first"
                && second == "second"
                && marker_a == "[session closed by user]"
                && marker_b == "[session closed by user]"
        ));
    }

    #[tokio::test]
    async fn shutdown_applies_queued_clear_context_and_acks_after_persist() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let mut reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (pending, _events) = command_proposal_session(&state, "tab");
        let conversation_id = pending.info().conversation_id.clone();
        reservation.claim_conversation(&conversation_id).unwrap();
        let (message_ack_tx, message_ack_rx) = tokio::sync::oneshot::channel();
        let (clear_ack_tx, clear_ack_rx) = tokio::sync::oneshot::channel();

        pending
            .info()
            .action_tx
            .send(crate::ai::session::UserAction::Message {
                text: "discard me".into(),
                ack: Some(message_ack_tx),
            })
            .unwrap();
        pending
            .info()
            .action_tx
            .send(crate::ai::session::UserAction::ClearContext {
                ack: Some(clear_ack_tx),
            })
            .unwrap();
        pending.info().shutdown_tx.send_replace(true);
        reservation.activate(pending).unwrap();

        message_ack_rx.await.unwrap().unwrap();
        clear_ack_rx.await.unwrap().unwrap();
        let row = crate::db::ai_conversation::get(&state.db, &conversation_id)
            .unwrap()
            .unwrap();
        let history: Vec<crate::ai::llm::ChatMessage> =
            serde_json::from_str(&row.history_json).unwrap();
        assert!(history.is_empty());

        close_ai_session(&state, "tab", &owner, None).await.unwrap();
    }

    #[tokio::test]
    async fn user_message_command_returns_only_after_history_is_persisted() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let mut reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (pending, _events) = command_proposal_session(&state, "tab");
        let conversation_id = pending.info().conversation_id.clone();
        reservation.claim_conversation(&conversation_id).unwrap();
        reservation.activate(pending).unwrap();

        crate::ai::commands::ai_user_message_impl(&state, "tab", &owner, "diagnose".into(), None)
            .await
            .unwrap();

        let row = crate::db::ai_conversation::get(&state.db, &conversation_id)
            .unwrap()
            .unwrap();
        let history: Vec<crate::ai::llm::ChatMessage> =
            serde_json::from_str(&row.history_json).unwrap();
        assert!(matches!(
            history.first(),
            Some(crate::ai::llm::ChatMessage::User { content }) if content == "diagnose"
        ));

        close_ai_session(&state, "tab", &owner, None).await.unwrap();
    }

    #[tokio::test]
    async fn processed_actions_report_rejection_while_a_tool_is_pending() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let mut reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (pending, mut events) = command_proposal_session(&state, "tab");
        reservation
            .claim_conversation(&pending.info().conversation_id)
            .unwrap();
        reservation.activate(pending).unwrap();
        crate::ai::commands::ai_user_message_impl(&state, "tab", &owner, "diagnose".into(), None)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Some((event, _)) = events.recv().await {
                if event == "ai:command_proposed:tab" {
                    return;
                }
            }
            panic!("actor exited before proposing the command");
        })
        .await
        .expect("actor never reached the approval wait");

        let message_error = crate::ai::commands::ai_user_message_impl(
            &state,
            "tab",
            &owner,
            "too soon".into(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(message_error.code(), "ai_action_rejected_pending_tool");
        let clear_error =
            crate::ai::commands::ai_session_clear_context_impl(&state, "tab", &owner, None)
                .await
                .unwrap_err();
        assert_eq!(clear_error.code(), "ai_action_rejected_pending_tool");

        close_ai_session(&state, "tab", &owner, None).await.unwrap();
    }

    #[tokio::test]
    async fn prepare_stop_commits_queued_command_result_before_releasing_lease() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let mut reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (pending, mut events) = command_proposal_session(&state, "tab");
        let conversation_id = pending.info().conversation_id.clone();
        reservation.claim_conversation(&conversation_id).unwrap();
        reservation.activate(pending).unwrap();
        crate::ai::commands::ai_user_message_impl(&state, "tab", &owner, "diagnose".into(), None)
            .await
            .unwrap();
        let command_id = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Some((event, payload)) = events.recv().await {
                if event == "ai:command_proposed:tab" {
                    assert_eq!(payload["tool_call_id"], payload["id"]);
                    return payload["id"].as_str().unwrap().to_owned();
                }
            }
            panic!("actor exited before proposing the command");
        })
        .await
        .expect("actor never reached the approval wait");

        crate::ai::commands::ai_send_action(
            &state,
            "tab",
            &owner,
            None,
            crate::ai::session::UserAction::CommandResult {
                command_id,
                exit_code: 0,
                output: "observed output".into(),
                timed_out: false,
                early_terminated: false,
                ack: None,
            },
        )
        .unwrap();
        let terminal = prepare_ai_session_stop(&state, "tab", &owner, None)
            .await
            .unwrap();
        assert!(terminal.iter().any(|mutation| {
            mutation.kind == "command_completed" && mutation.payload["output"] == "observed output"
        }));

        assert!(state.ai_sessions.lock().unwrap().contains_key("tab"));
        assert_eq!(
            state
                .ai_session_owners
                .lock()
                .unwrap()
                .get("tab")
                .unwrap()
                .phase,
            SessionPhase::Ready
        );
        let error = crate::ai::commands::ai_send_action(
            &state,
            "tab",
            &owner,
            None,
            crate::ai::session::UserAction::Message {
                text: "too late".into(),
                ack: None,
            },
        )
        .unwrap_err();
        assert_eq!(error.code(), "ai_session_stopped");
        let error = {
            let sessions = state.ai_sessions.lock().unwrap();
            crate::ai::commands::ensure_ai_running(sessions.get("tab").unwrap()).unwrap_err()
        };
        assert_eq!(error.code(), "ai_session_stopped");
        let mut competing = reserve_ai_owner(&state, "other-tab".into(), owner.clone()).unwrap();
        let error = competing.claim_conversation(&conversation_id).unwrap_err();
        assert_eq!(error.code(), "conversation_in_use");
        drop(competing);

        close_ai_session(&state, "tab", &owner, None).await.unwrap();
        assert!(!state.ai_session_owners.lock().unwrap().contains_key("tab"));
        let row = crate::db::ai_conversation::get(&state.db, &conversation_id)
            .unwrap()
            .unwrap();
        let history: Vec<crate::ai::llm::ChatMessage> =
            serde_json::from_str(&row.history_json).unwrap();
        assert!(history.iter().any(|message| matches!(
            message,
            crate::ai::llm::ChatMessage::Assistant {
                content,
                codex_messages: Some(messages),
                ..
            } if content == "Checking the target"
                && messages.len() == 1
                && messages[0].content == *content
                && messages[0].phase.as_deref() == Some("commentary")
        )));
        assert!(history.iter().any(|message| matches!(
            message,
            crate::ai::llm::ChatMessage::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == "tool-call" && content.contains("observed output")
        )));
    }

    // These actor-drain tests inject a completed transport outcome. The wire
    // command accepts UI decisions only; production output comes from the tap.
    async fn deliver_transport_result(
        state: &AppState,
        owner: &SessionOwner,
        command_id: String,
        output: &str,
    ) -> AppResult<()> {
        let (ack, processed) = tokio::sync::oneshot::channel();
        crate::ai::commands::ai_send_action(
            state,
            "tab",
            owner,
            None,
            crate::ai::session::UserAction::CommandResult {
                command_id,
                output: output.to_owned(),
                exit_code: 0,
                timed_out: false,
                early_terminated: false,
                ack: Some(ack),
            },
        )?;
        processed.await.unwrap()
    }

    #[tokio::test]
    async fn command_result_ack_follows_terminal_mutation_processing() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let mut reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (pending, mut events) = command_proposal_session(&state, "tab");
        let conversation_id = pending.info().conversation_id.clone();
        reservation.claim_conversation(&conversation_id).unwrap();
        reservation.activate(pending).unwrap();
        crate::ai::commands::ai_user_message_impl(&state, "tab", &owner, "diagnose".into(), None)
            .await
            .unwrap();
        let command_id = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Some((event, payload)) = events.recv().await {
                if event == "ai:command_proposed:tab" {
                    assert_eq!(payload["tool_call_id"], payload["id"]);
                    return payload["id"].as_str().unwrap().to_owned();
                }
            }
            panic!("actor exited before proposing the command");
        })
        .await
        .expect("actor never reached the approval wait");

        deliver_transport_result(&state, &owner, command_id, "processed output")
            .await
            .unwrap();

        let terminal = state
            .ai_sessions
            .lock()
            .unwrap()
            .get("tab")
            .unwrap()
            .terminal_mutations
            .lock()
            .unwrap()
            .clone();
        assert!(terminal.iter().any(|mutation| {
            mutation.kind == "command_completed" && mutation.payload["output"] == "processed output"
        }));

        close_ai_session(&state, "tab", &owner, None).await.unwrap();
    }

    #[tokio::test]
    async fn file_op_result_ack_precedes_prepare_without_losing_terminal_mutation() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let mut reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (pending, mut events) = file_op_session(&state, "tab");
        let conversation_id = pending.info().conversation_id.clone();
        reservation.claim_conversation(&conversation_id).unwrap();
        reservation.activate(pending).unwrap();
        crate::ai::commands::ai_user_message_impl(&state, "tab", &owner, "inspect".into(), None)
            .await
            .unwrap();

        let probe_id = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let (event, payload) = events.recv().await.expect("actor event channel closed");
                if event == "ai:internal_command:tab" {
                    assert_eq!(payload["tool_call_id"], payload["id"]);
                    return payload["id"].as_str().unwrap().to_owned();
                }
            }
        })
        .await
        .expect("actor never proposed the capability probe");
        deliver_transport_result(&state, &owner, probe_id, "py3=1 perl=0 diff=1")
            .await
            .unwrap();

        let card_id = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let (event, payload) = events.recv().await.expect("actor event channel closed");
                if event == "ai:match_proposed:tab" {
                    return payload["id"].as_str().unwrap().to_owned();
                }
            }
        })
        .await
        .expect("actor never proposed the file operation");
        let stale_error =
            deliver_transport_result(&state, &owner, "previous-step-card".into(), "stale output")
                .await
                .unwrap_err();
        assert_eq!(stale_error.code(), "ai_tool_call_not_pending");
        deliver_transport_result(&state, &owner, card_id.clone(), "invalid marker payload")
            .await
            .unwrap();

        // This is the old cancellation window: close immediately after the
        // invoke ack. The ack now proves run_file_op already recorded its
        // match_completed terminal mutation, so prepare cannot erase it.
        let terminal = prepare_ai_session_stop(&state, "tab", &owner, None)
            .await
            .unwrap();
        assert!(terminal.iter().any(|mutation| {
            mutation.kind == "match_completed" && mutation.payload["id"] == card_id
        }));

        close_ai_session(&state, "tab", &owner, None).await.unwrap();
    }

    #[tokio::test]
    async fn prepare_stop_returns_cancelled_assistant_terminal_snapshot() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let mut reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (pending, mut events) = streaming_session(&state, "tab");
        let conversation_id = pending.info().conversation_id.clone();
        reservation.claim_conversation(&conversation_id).unwrap();
        reservation.activate(pending).unwrap();
        crate::ai::commands::ai_user_message_impl(&state, "tab", &owner, "diagnose".into(), None)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Some((event, _)) = events.recv().await {
                if event == "ai:assistant_delta:tab" {
                    return;
                }
            }
            panic!("actor exited before streaming a response");
        })
        .await
        .expect("actor never started streaming");

        let terminal = prepare_ai_session_stop(&state, "tab", &owner, None)
            .await
            .unwrap();
        assert!(terminal.iter().any(|mutation| {
            mutation.kind == "assistant_message_end"
                && mutation.payload["text"] == "partial response"
                && mutation.payload["cancelled"] == true
        }));
        assert!(state.ai_sessions.lock().unwrap().contains_key("tab"));
        assert!(state
            .ai_session_owners
            .lock()
            .unwrap()
            .get("tab")
            .is_some_and(|record| record.conversation_id.as_deref() == Some(&conversation_id)));

        close_ai_session(&state, "tab", &owner, None).await.unwrap();
    }

    #[tokio::test]
    async fn clear_context_starts_a_new_terminal_snapshot_epoch() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let mut reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (pending, mut events) = streaming_session(&state, "tab");
        let conversation_id = pending.info().conversation_id.clone();
        reservation.claim_conversation(&conversation_id).unwrap();
        reservation.activate(pending).unwrap();
        crate::ai::commands::ai_user_message_impl(
            &state,
            "tab",
            &owner,
            "first epoch".into(),
            None,
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Some((event, payload)) = events.recv().await {
                if event == "ai:assistant_delta:tab" {
                    assert_eq!(payload["context_epoch"], 0);
                    return;
                }
            }
            panic!("actor exited before streaming a response");
        })
        .await
        .expect("actor never started streaming");

        let cancel = crate::ai::commands::ai_cancel_slot(&state, "tab", &owner, None)
            .unwrap()
            .lock()
            .unwrap()
            .as_ref()
            .cloned()
            .expect("stream cancel slot was not installed");
        cancel.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Some((event, payload)) = events.recv().await {
                if event == "ai:assistant_message_end:tab" {
                    assert_eq!(payload["context_epoch"], 0);
                    return;
                }
            }
            panic!("actor exited before ending the cancelled response");
        })
        .await
        .expect("cancelled response never emitted its terminal event");

        crate::ai::commands::ai_session_clear_context_impl(&state, "tab", &owner, None)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Some((event, payload)) = events.recv().await {
                if event == "ai:context_cleared:tab" {
                    assert_eq!(payload["context_epoch"], 1);
                    return;
                }
            }
            panic!("actor exited before emitting the clear epoch");
        })
        .await
        .expect("context clear event was not emitted");
        let terminal = prepare_ai_session_stop(&state, "tab", &owner, None)
            .await
            .unwrap();
        assert!(terminal.is_empty());

        close_ai_session(&state, "tab", &owner, None).await.unwrap();
    }

    #[tokio::test]
    async fn close_ai_session_exits_while_command_is_waiting_for_approval() {
        let state = Arc::new(empty_state());
        let owner = SessionOwner::Window("main".into());
        let mut reservation = reserve_ai_owner(&state, "tab".into(), owner.clone()).unwrap();
        let (pending, mut events) = command_proposal_session(&state, "tab");
        reservation
            .claim_conversation(&pending.info().conversation_id)
            .unwrap();
        reservation.activate(pending).unwrap();
        state
            .ai_sessions
            .lock()
            .unwrap()
            .get("tab")
            .unwrap()
            .action_tx
            .send(crate::ai::session::UserAction::Message {
                text: "diagnose".into(),
                ack: None,
            })
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Some((event, _)) = events.recv().await {
                if event == "ai:command_proposed:tab" {
                    return;
                }
            }
            panic!("actor exited before proposing the command");
        })
        .await
        .expect("actor never reached the approval wait");

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            close_ai_session(&state, "tab", &owner, None),
        )
        .await
        .expect("close hung while a tool was waiting for approval")
        .unwrap();

        assert!(state.ai_sessions.lock().unwrap().is_empty());
        assert!(state.ai_session_owners.lock().unwrap().is_empty());
    }

    #[test]
    fn closing_owner_does_not_cancel_another_owners_prompt() {
        let state = empty_state();
        let owner_a = SessionOwner::Headless(uuid::Uuid::new_v4());
        let owner_b = SessionOwner::Headless(uuid::Uuid::new_v4());
        let (sender_a, mut receiver_a) = tokio::sync::oneshot::channel();
        let (sender_b, mut receiver_b) = tokio::sync::oneshot::channel();
        {
            let mut waiters = state.passphrase_waiters.lock().unwrap();
            waiters.insert(
                "a".into(),
                crate::state::OwnedWaiter {
                    nonce: uuid::Uuid::new_v4(),
                    owner: owner_a.clone(),
                    sender: sender_a,
                },
            );
            waiters.insert(
                "b".into(),
                crate::state::OwnedWaiter {
                    nonce: uuid::Uuid::new_v4(),
                    owner: owner_b,
                    sender: sender_b,
                },
            );
        }

        close_owner(&state, &owner_a);

        assert!(matches!(
            receiver_a.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        assert!(state.passphrase_waiters.lock().unwrap().contains_key("b"));
        assert!(matches!(
            receiver_b.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
    }
}
