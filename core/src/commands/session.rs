use serde_json::json;

use crate::error::{locked, AppError, AppResult};
use crate::models::{AwsSsmSshOptions, Credential, Profile};
use crate::secret::cred_secret_key;
use crate::ssh::client;
use crate::state::{AppState, SessionKind, SessionOwner};

/// 把 SecretStore 里的 secret 灌到 Credential 上。
fn load_secrets(state: &AppState, c: &mut Credential) -> AppResult<()> {
    c.secret = state.secret_store.get(&cred_secret_key(&c.id))?;
    Ok(())
}

#[derive(serde::Deserialize)]
pub struct AwsSshTarget {
    source_id: String,
    region: String,
    instance_id: String,
    account_id: String,
    #[serde(flatten)]
    options: AwsSsmSshOptions,
}

impl AwsSshTarget {
    fn target_port(&self) -> Option<u16> {
        self.options.port_number.or_else(|| {
            (self.options.document_name == AwsSsmSshOptions::STANDARD_DOCUMENT).then_some(22)
        })
    }

    /// The logical host is used for known_hosts and transfer identity only;
    /// the SSM document selects the actual destination.
    fn profile(&self) -> AppResult<Profile> {
        super::aws_ssm::validate_target(&self.region, &self.instance_id, &self.account_id)?;
        self.options.validate()?;
        // Custom documents can choose an unknown fixed port. Keep their
        // default endpoint distinct from an explicit port on the same document.
        let (scope, port) = match self.target_port() {
            Some(port) => ("port", port),
            None => ("document-default", 22),
        };
        let host = format!(
            "{}.{}.{}.{}.{}.ssm",
            self.instance_id, self.region, self.account_id, self.options.document_name, scope
        );
        Ok(Profile {
            id: format!("aws:{host}:{port}:{}", self.options.credential_id),
            name: self.instance_id.clone(),
            host,
            port,
            credential_id: self.options.credential_id.clone(),
            bastion_profile_id: None,
            init_command: None,
            group_id: None,
            terminal_encoding: Default::default(),
            algorithms: Default::default(),
        })
    }

    async fn connect(
        self,
        params: client::ConnectParams,
        operation: &crate::resource::PendingOperation,
    ) -> AppResult<(String, client::SessionHandle)> {
        let target_port = self.target_port();
        let (stream, cleanup) = crate::aws::ssm::open_port_stream(
            params.app.state().aws_auth.clone(),
            &self.source_id,
            &self.region,
            &self.instance_id,
            &self.account_id,
            &self.options.document_name,
            self.options.port_number,
            operation,
        )
        .await
        .map_err(|error| match error {
            AppError::Other(mut details)
                if details.code == "aws_api_failed" && details.params["service"] == "ssm" =>
            {
                details.code = "aws_ssh_document_failed";
                details.params["document"] = self.options.document_name.into();
                AppError::Other(details)
            }
            other => other,
        })?;
        // The worker may be waiting for a host key or passphrase. Cancel its
        // future when the owner closes the session or disconnects mid-invoke.
        let (_guard, cancelled) = tokio::sync::oneshot::channel::<()>();
        let username = params.credential.username.clone();
        let tunnel = (stream, cleanup, target_port);
        let connect = client::run_blocking_ssh(move || async move {
            tokio::select! {
                _ = cancelled => Err(AppError::ssh("ssh_task_cancelled", json!({}))),
                result = client::connect_with_stream(params, Some(tunnel)) => result,
            }
        });
        tokio::select! {
            biased;
            _ = operation.cancelled() => Err(AppError::ssh("ssh_task_cancelled", json!({}))),
            result = connect => result.map(|r| (r.session_id, r.handle)).map_err(|error| match error.code() {
                "ssh_auth_rejected" => AppError::ssh("aws_ssh_auth_rejected", json!({"username": username})),
                _ => error,
            }),
        }
    }
}

pub enum SshTarget {
    Profile(String),
    Aws(AwsSshTarget),
}

#[allow(clippy::too_many_arguments)] // Flat fields preserve the existing invoke wire contract.
pub async fn ssh_connect(
    app: crate::emitter::Host,
    owner: crate::state::SessionOwner,
    state: &AppState,
    target: SshTarget,
    // 前端 tab ID，用于发送连接日志
    log_session_id: Option<String>,
    cols: u32,
    rows: u32,
    session_id: Option<String>,
) -> AppResult<String> {
    let requested_session_id = session_id.clone();
    let session_id = crate::commands::lifecycle::resolve_session_id(session_id)?;
    let reservation = crate::commands::lifecycle::reserve_resource(
        &state,
        &session_id,
        SessionKind::Ssh,
        owner.clone(),
    )?;
    let profile = match &target {
        SshTarget::Profile(id) => crate::db::profile::get(&state.db, id)?,
        SshTarget::Aws(target) => target.profile()?,
    };
    let mut credential =
        crate::db::credential::get(&state.db, &profile.credential_id).map_err(|e| match e {
            AppError::NotFound(_) => AppError::not_found("profile_cred_not_found", json!({})),
            other => other,
        })?;
    load_secrets(&state, &mut credential)?;

    // 解析整条堡垒机链 + 给每一跳加载凭证（含 secret）
    let chain_profiles = crate::ssh::bastion::resolve_chain(&state.db, &profile)?;
    let mut chain: Vec<(Profile, Credential)> = Vec::with_capacity(chain_profiles.len());
    for hop in chain_profiles {
        let mut bc =
            crate::db::credential::get(&state.db, &hop.credential_id).map_err(|e| match e {
                AppError::NotFound(_) => AppError::not_found(
                    "bastion_cred_not_found",
                    json!({ "name": hop.name.clone() }),
                ),
                other => other,
            })?;
        load_secrets(&state, &mut bc)?;
        chain.push((hop, bc));
    }

    // 检查 verbose log + 录制设置 + 连接超时
    let verbose_log = crate::db::settings::get(&state.db, "verbose_log")?
        .map(|v| v == "true")
        .unwrap_or(true);
    let timeout_secs: u64 = crate::db::settings::get(&state.db, "connect_timeout")?
        .and_then(|v| v.parse().ok())
        .unwrap_or(crate::ssh::client::DEFAULT_CONNECT_TIMEOUT);
    let recording_path = crate::commands::settings::recording_path_for(&state, &profile.name)?;

    // Only pass log_session_id if verbose logging is enabled
    let prompt_session_id = requested_session_id
        .map(|_| session_id.clone())
        .or_else(|| log_session_id.clone());
    let effective_log_id = if verbose_log {
        prompt_session_id.clone()
    } else {
        None
    };

    let known_hosts_path = crate::ssh::known_hosts::path_for(&state.data_dir);
    let init_command = profile.init_command.clone();
    let params = client::ConnectParams {
        session_id,
        profile,
        credential,
        bastion_chain: chain,
        cols,
        rows,
        app,
        owner,
        recording_path,
        log_session_id: effective_log_id,
        prompt_session_id,
        known_hosts_path,
        timeout_secs,
    };

    if let SshTarget::Aws(target) = target {
        let operation = reservation.pending_operation()?;
        let open = target.connect(params, &operation).await;
        return operation
            .finish_open(open)
            .await?
            .activate(|id, handle| {
                reservation.activate_returned(id, super::lifecycle::ReadySession::Ssh(handle))
            })
            .await;
    }

    let result = client::run_blocking_ssh(move || client::connect(params)).await?;

    // 执行初始命令（shell 已就绪，直接写入）
    if let Some(ref cmd) = init_command {
        if !cmd.is_empty() {
            result.handle.write(format!("{}\n", cmd).as_bytes())?;
        }
    }

    let session_id = result.session_id;
    reservation.activate_returned(
        &session_id,
        crate::commands::lifecycle::ReadySession::Ssh(result.handle),
    )?;

    Ok(session_id)
}

pub async fn ssh_write(
    owner: &SessionOwner,
    state: &AppState,
    session_id: String,
    data: Vec<u8>,
) -> AppResult<()> {
    owned_session(owner, state, &session_id)?.write(&data)
}

pub async fn ssh_resize(
    owner: &SessionOwner,
    state: &AppState,
    session_id: String,
    cols: u32,
    rows: u32,
) -> AppResult<()> {
    owned_session(owner, state, &session_id)?.resize(cols, rows)
}

/// `tab_id` 只为未预留 session id 的旧客户端保留；新客户端的 prompt waiter
/// 直接以 `session_id` 为 key。
pub async fn ssh_disconnect(
    owner: crate::state::SessionOwner,
    state: &AppState,
    session_id: String,
    tab_id: Option<String>,
) -> AppResult<()> {
    crate::commands::lifecycle::close_resource_and_wait(
        state,
        &session_id,
        SessionKind::Ssh,
        &owner,
    )
    .await?;

    // New callers were cleaned with the resource above. `tab_id` is only a
    // compatibility fallback for clients that connected without pre-reserving.
    if let Some(tid) = tab_id.as_deref() {
        if tid != session_id {
            let _ = remove_owned_waiter(&state.auth_waiters, tid, &owner);
            let _ = remove_owned_waiter(&state.passphrase_waiters, tid, &owner);
            let _ = remove_owned_waiter(&state.host_key_waiters, tid, &owner);
        }
    }
    Ok(())
}

/// 用户在 keyboard-interactive prompt 前关 tab 时调用，drop sender 让
/// authenticate_interactive 立即报错退出。与 ssh_passphrase_cancel /
/// ssh_host_key_cancel 对称。
pub async fn ssh_auth_cancel(
    owner: crate::state::SessionOwner,
    state: &AppState,
    tab_id: String,
) -> AppResult<()> {
    remove_owned_waiter(&state.auth_waiters, &tab_id, &owner)?;
    Ok(())
}

pub async fn ssh_auth_respond(
    owner: crate::state::SessionOwner,
    state: &AppState,
    tab_id: String,
    responses: Vec<String>,
) -> AppResult<()> {
    let tx = take_owned_waiter(&state.auth_waiters, &tab_id, &owner, "no_pending_auth")?;
    tx.send(responses)
        .map_err(|_| AppError::other("auth_channel_closed", json!({})))?;
    Ok(())
}

/// 终端内输完私钥 passphrase 后调用，把结果回传给等待中的 decode_key_with_prompt。
pub async fn ssh_passphrase_respond(
    owner: crate::state::SessionOwner,
    state: &AppState,
    tab_id: String,
    passphrase: String,
) -> AppResult<()> {
    let tx = take_owned_waiter(
        &state.passphrase_waiters,
        &tab_id,
        &owner,
        "no_pending_passphrase",
    )?;
    tx.send(passphrase)
        .map_err(|_| AppError::other("passphrase_channel_closed", json!({})))?;
    Ok(())
}

/// 用户在终端弹窗里点取消时调用，让 decode_key_with_prompt 立即报错退出。
pub async fn ssh_passphrase_cancel(
    owner: crate::state::SessionOwner,
    state: &AppState,
    tab_id: String,
) -> AppResult<()> {
    // 直接 drop sender 即可触发等待端的 RecvError
    remove_owned_waiter(&state.passphrase_waiters, &tab_id, &owner)?;
    Ok(())
}

/// 终端中输完 host key 确认（yes / no / 指纹）后调用，把字符串送回 check_server_key。
pub async fn ssh_host_key_respond(
    owner: crate::state::SessionOwner,
    state: &AppState,
    tab_id: String,
    answer: String,
) -> AppResult<()> {
    let tx = take_owned_waiter(
        &state.host_key_waiters,
        &tab_id,
        &owner,
        "no_pending_hostkey",
    )?;
    tx.send(answer)
        .map_err(|_| AppError::other("hostkey_channel_closed", json!({})))?;
    Ok(())
}

/// 用户在终端取消（Ctrl-C / 关 tab）host key 确认时调用，让 check_server_key 立即拒绝。
pub async fn ssh_host_key_cancel(
    owner: crate::state::SessionOwner,
    state: &AppState,
    tab_id: String,
) -> AppResult<()> {
    remove_owned_waiter(&state.host_key_waiters, &tab_id, &owner)?;
    Ok(())
}

fn take_owned_waiter<T>(
    map: &std::sync::Mutex<std::collections::HashMap<String, crate::state::OwnedWaiter<T>>>,
    prompt_id: &str,
    owner: &SessionOwner,
    missing_code: &'static str,
) -> AppResult<tokio::sync::oneshot::Sender<T>> {
    let mut waiters = locked(map)?;
    if !waiters
        .get(prompt_id)
        .is_some_and(|waiter| &waiter.owner == owner)
    {
        return Err(AppError::other(missing_code, json!({})));
    }
    Ok(waiters
        .remove(prompt_id)
        .expect("waiter was validated")
        .sender)
}

fn remove_owned_waiter<T>(
    map: &std::sync::Mutex<std::collections::HashMap<String, crate::state::OwnedWaiter<T>>>,
    prompt_id: &str,
    owner: &SessionOwner,
) -> AppResult<()> {
    let mut waiters = locked(map)?;
    if waiters
        .get(prompt_id)
        .is_some_and(|waiter| &waiter.owner == owner)
    {
        waiters.remove(prompt_id);
    }
    Ok(())
}

fn owned_session(
    owner: &SessionOwner,
    state: &AppState,
    session_id: &str,
) -> AppResult<client::SessionHandle> {
    let registry = locked(&state.lifecycle_sessions)?;
    let record = registry
        .get(session_id)
        .ok_or_else(|| AppError::not_found("session_not_found", json!({})))?;
    if &record.owner != owner {
        return Err(AppError::config(
            "session_owner_mismatch",
            json!({"id":session_id}),
        ));
    }
    locked(&state.sessions)?
        .get(session_id)
        .cloned()
        .ok_or_else(|| AppError::not_found("session_not_found", json!({})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssm_host_identity_tracks_the_document_account_region_and_endpoint() {
        let mut target: AwsSshTarget = serde_json::from_value(json!({
            "source_id":uuid::Uuid::new_v4(), "instance_id":"i-0123456789abcdef0",
            "region":"ap-northeast-1", "account_id":"123456789012",
            "document_name":"ssh-session-mgmt", "credential_id":"ec2-key",
        }))
        .unwrap();
        let identity = |target: &AwsSshTarget| {
            let profile = target.profile().unwrap();
            (profile.host, profile.port)
        };
        let fixed_port = identity(&target);
        assert_eq!(target.target_port(), None);
        target.options.port_number = Some(22);
        assert_ne!(identity(&target), fixed_port);
        assert_eq!(target.target_port(), Some(22));
        target.options.document_name = AwsSsmSshOptions::STANDARD_DOCUMENT.into();
        let standard = identity(&target);
        target.options.port_number = None;
        assert_eq!(identity(&target), standard);
        assert_eq!(target.target_port(), Some(22));
        target.options.port_number = Some(2222);
        assert_ne!(identity(&target), standard);
        target.options.port_number = Some(22);
        target.region = "us-east-1".into();
        assert_ne!(identity(&target), standard);
        target.region = "ap-northeast-1".into();
        target.account_id = "210987654321".into();
        assert_ne!(identity(&target), standard);
    }
}
