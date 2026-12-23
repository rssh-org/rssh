//! 认证 — password / private-key / agent / kbd-interactive 各路径。
//!
//! `authenticate` 用 none 查询服务器接受的认证方式，再按凭证选择。
//! 终端问答走 `AuthCtx`，保存的登录密码只在后端使用。
//!
//! 默认密钥 fallback 模仿 `ssh -G` 的优先级：id_rsa → id_ecdsa → ecdsa_sk
//! → ed25519 → ed25519_sk。RSA 签名算法选择走 RFC 8308 server-sig-algs，
//! 与 OpenSSH 一致。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use russh::client::{self, AuthResult};
use russh::keys::agent::AgentIdentity;
use russh::keys::{Algorithm, HashAlg, PrivateKey, PrivateKeyWithHashAlg};
use russh::MethodKind;
use serde_json::json;

use crate::error::{locked, AppError, AppResult};
use crate::models::{Credential, CredentialType};

use super::client::SshHandler;
use super::prompt::{prompt_passphrase, AuthCtx};

const MAX_PASSPHRASE_RETRIES: usize = 3;
const SECOND_FACTOR_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) fn check_auth_result(result: AuthResult) -> AppResult<()> {
    if result.success() {
        Ok(())
    } else {
        Err(AppError::ssh("ssh_auth_rejected", json!({})))
    }
}

fn require_terminal(ctx: Option<&AuthCtx>) -> AppResult<&AuthCtx> {
    ctx.ok_or_else(|| AppError::ssh("ssh_interactive_requires_terminal", json!({})))
}

fn offered(result: &AuthResult, method: MethodKind) -> bool {
    matches!(result, AuthResult::Failure { remaining_methods, .. } if remaining_methods.contains(&method))
}

// Background connections can still use a second key when both are offered.
fn try_next_key(result: &AuthResult, has_terminal: bool) -> bool {
    offered(result, MethodKind::PublicKey) && !(has_terminal && needs_interactive(result))
}

fn needs_interactive(result: &AuthResult) -> bool {
    matches!(
        result,
        AuthResult::Failure {
            partial_success: true,
            ..
        }
    ) && offered(result, MethodKind::KeyboardInteractive)
}

async fn finish_auth(
    handle: &mut client::Handle<SshHandler>,
    username: String,
    result: AuthResult,
    ctx: Option<&AuthCtx>,
) -> AppResult<()> {
    if !needs_interactive(&result) {
        return check_auth_result(result);
    }
    let ctx = require_terminal(ctx)?;
    check_auth_result(timed_interactive(handle, &username, ctx, &mut None).await?)
}

fn emit_passphrase_error(ctx: &AuthCtx, remaining: usize) {
    let msg = if remaining > 0 {
        format!("\x1b[31mIncorrect passphrase, {remaining} attempt(s) left.\x1b[0m\r\n")
    } else {
        "\x1b[31mIncorrect passphrase.\x1b[0m\r\n".to_string()
    };
    let _ = ctx
        .app
        .emit_bytes(&format!("ssh:data:{}", ctx.prompt_id), msg.as_bytes());
}

// Only classify decryption failures after the initial parse confirmed encryption.
// Crypto can also indicate malformed input when no passphrase has been supplied.
fn is_passphrase_error(error: &russh::keys::Error) -> bool {
    matches!(
        error,
        russh::keys::Error::KeyIsEncrypted
            | russh::keys::Error::SshKey(russh::keys::ssh_key::Error::Crypto)
            | russh::keys::Error::Unpad(_)
    )
}

/// 解析私钥，遇加密时按需向终端索取 passphrase。
///
/// `cache_key` 唯一标识这把私钥在本次进程内的 passphrase 缓存项：
/// 存储凭证用 `cred:{credential_id}`，默认密钥文件用绝对路径，临时直连凭证
/// 没缓存。`prompt_label` 是直接显示给用户的提示行（含末尾冒号空格）。
pub(crate) async fn decode_key_with_prompt(
    pem: &str,
    cache_key: Option<&str>,
    prompt_label: &str,
    ctx: Option<&AuthCtx>,
) -> AppResult<PrivateKey> {
    use russh::keys::Error::KeyIsEncrypted;

    // 第一次：试无密码（未加密的 key 直接通过；加密的 key 才进入下面流程）
    match russh::keys::decode_secret_key(pem, None) {
        Ok(k) => return Ok(k),
        Err(KeyIsEncrypted) => {}
        Err(e) => {
            return Err(AppError::ssh(
                "ssh_privkey_parse_failed",
                json!({ "err": e.to_string() }),
            ))
        }
    }

    // 命中缓存 → 直接重试；不命中或失败再走交互
    if let (Some(key), Some(ctx)) = (cache_key, ctx) {
        let cached: Option<zeroize::Zeroizing<String>> = {
            let state = ctx.app.state();
            locked(&state.passphrase_cache)
                .ok()
                .and_then(|m| m.get(key).cloned())
        };
        if let Some(pw) = cached {
            match russh::keys::decode_secret_key(pem, Some(pw.as_str())) {
                Ok(k) => return Ok(k),
                Err(e) if is_passphrase_error(&e) => {
                    // 缓存的 passphrase 不再匹配（用户改了密码）— 清掉再走交互
                    let state = ctx.app.state();
                    if let Ok(mut m) = locked(&state.passphrase_cache) {
                        m.remove(key);
                    };
                }
                Err(e) => {
                    return Err(AppError::ssh(
                        "ssh_privkey_parse_failed",
                        json!({ "err": e.to_string() }),
                    ))
                }
            }
        }
    }

    // 必须有 ctx 才能交互；否则该流程拒绝加密私钥（forward / SFTP 等）
    let ctx = ctx.ok_or_else(|| AppError::ssh("ssh_privkey_encrypted_no_ctx", json!({})))?;

    // 最多 N 次重试
    for attempt in 0..MAX_PASSPHRASE_RETRIES {
        let pw = prompt_passphrase(ctx, prompt_label).await?;
        match russh::keys::decode_secret_key(pem, Some(&pw)) {
            Ok(k) => {
                if let Some(key) = cache_key {
                    let state = ctx.app.state();
                    if let Ok(mut m) = locked(&state.passphrase_cache) {
                        m.insert(key.to_string(), zeroize::Zeroizing::new(pw));
                    };
                }
                return Ok(k);
            }
            Err(e) if is_passphrase_error(&e) => {
                let remaining = MAX_PASSPHRASE_RETRIES - attempt - 1;
                emit_passphrase_error(ctx, remaining);
            }
            Err(e) => {
                return Err(AppError::ssh(
                    "ssh_privkey_parse_failed",
                    json!({ "err": e.to_string() }),
                ))
            }
        }
    }

    Err(AppError::ssh("ssh_passphrase_too_many", json!({})))
}

/// Consumes Credential. For RSA keys, mirror OpenSSH's publickey auth path:
/// read RFC 8308 `server-sig-algs` and use the strongest mutual RSA signature
/// hash, falling back to the base `ssh-rsa` type only when the extension is
/// absent.
///
/// 独立 SFTP / forward 没有终端，遇到交互认证时立即报错。
pub async fn authenticate(
    handle: &mut client::Handle<SshHandler>,
    mut credential: Credential,
    ctx: Option<&AuthCtx>,
) -> AppResult<()> {
    // Only probe when there is a choice. Background SFTP and forwarding
    // cannot answer questions, and explicit interactive logins stay manual.
    let mut password = None;
    let primary = match credential.credential_type {
        CredentialType::Password => {
            password = Some(credential.secret.take().unwrap_or_default());
            Some(MethodKind::Password)
        }
        CredentialType::Key | CredentialType::Agent => Some(MethodKind::PublicKey),
        CredentialType::None | CredentialType::Interactive => None,
    };
    if let (Some(ctx), Some(primary)) = (ctx, primary) {
        let mut result = probe(handle, &credential.username).await?;
        // Like OpenSSH, prefer keyboard-interactive over password when both
        // are offered: only the former can handle PAM's subsequent questions.
        if offered(&result, MethodKind::KeyboardInteractive)
            && (primary == MethodKind::Password || !offered(&result, primary))
        {
            result = timed_interactive(handle, &credential.username, ctx, &mut password).await?;
        }
        if !offered(&result, primary) {
            return check_auth_result(result);
        }
    }

    match credential.credential_type {
        CredentialType::Password => {
            // An interactive password answer consumes the only saved attempt.
            let pw = password.ok_or_else(|| AppError::ssh("ssh_auth_rejected", json!({})))?;
            let result = handle
                .authenticate_password(credential.username.as_str(), pw)
                .await
                .map_err(|e| {
                    AppError::ssh("ssh_password_auth_failed", json!({ "err": e.to_string() }))
                })?;
            finish_auth(handle, credential.username, result, ctx).await
        }
        CredentialType::Key => {
            let pem = credential
                .secret
                .as_deref()
                .ok_or_else(|| AppError::ssh("ssh_privkey_missing", json!({})))?;
            // credential.id 是 DB UUID，必非空；保留 Some(&cache_key) 因为
            // decode_key_with_prompt 还有 ssh-agent fallback 路径需要 Option<&str>。
            let cache_key = format!("cred:{}", credential.id);
            let prompt_label = format!(
                "Enter passphrase for key '{}': ",
                if credential.name.is_empty() {
                    credential.username.as_str()
                } else {
                    credential.name.as_str()
                }
            );
            let key = decode_key_with_prompt(pem, Some(&cache_key), &prompt_label, ctx).await?;
            let result = authenticate_private_key(handle, &credential.username, key).await?;
            finish_auth(handle, credential.username, result, ctx).await
        }
        CredentialType::Agent => {
            authenticate_with_agent_or_default_keys(handle, credential.username, ctx).await
        }
        CredentialType::None => check_auth_result(probe(handle, &credential.username).await?),
        CredentialType::Interactive => {
            authenticate_interactive(handle, credential.username, require_terminal(ctx)?).await
        }
    }
}

async fn probe(handle: &mut client::Handle<SshHandler>, username: &str) -> AppResult<AuthResult> {
    handle
        .authenticate_none(username)
        .await
        .map_err(|e| AppError::ssh("ssh_auth_failed", json!({ "err": e.to_string() })))
}

// ---------------------------------------------------------------------------
// 私钥认证（RSA 签名算法选择 + publickey 交互）
// ---------------------------------------------------------------------------

/// OpenSSH-compatible RSA signature selection.
///
/// For RSA keys, OpenSSH's `key_sig_algorithm()` uses `server-sig-algs`
/// when present; if the extension is absent it falls back to the key's base
/// signature type (`ssh-rsa`). `russh` represents that base type as `None`.
async fn pick_rsa_hash(
    handle: &client::Handle<SshHandler>,
    key: &PrivateKey,
) -> AppResult<Option<HashAlg>> {
    if !matches!(key.algorithm(), Algorithm::Rsa { .. }) {
        return Ok(None);
    }
    let supported = handle
        .best_supported_rsa_hash()
        .await
        .map_err(|e| AppError::ssh("ssh_rsa_sigalg_failed", json!({ "err": e.to_string() })))?;
    Ok(supported.flatten())
}

fn publickey_signature_label(key: &PrivateKey, rsa_hash: Option<HashAlg>) -> String {
    match key.algorithm() {
        Algorithm::Rsa { .. } => Algorithm::Rsa { hash: rsa_hash }.as_str().to_string(),
        a => a.as_str().to_string(),
    }
}

async fn authenticate_private_key(
    handle: &mut client::Handle<SshHandler>,
    username: &str,
    key: PrivateKey,
) -> AppResult<AuthResult> {
    let alg = pick_rsa_hash(handle, &key).await?;
    let label = publickey_signature_label(&key, alg);
    let key_with_alg = PrivateKeyWithHashAlg::new(Arc::new(key), alg);
    handle
        .authenticate_publickey(username, key_with_alg)
        .await
        .map_err(|e| {
            AppError::ssh(
                "ssh_pubkey_auth_failed",
                json!({ "label": &label, "err": e.to_string() }),
            )
        })
}

// ---------------------------------------------------------------------------
// SSH Agent 认证
// ---------------------------------------------------------------------------

/// Match OpenSSH's common `ssh user@host` behavior: try the configured agent
/// first, then fall back to default private-key files in ~/.ssh.
///
/// 默认密钥若加密会通过 `ctx` 在终端内索取 passphrase；ctx 为 None 时
/// 加密的默认密钥被跳过（保留旧行为，避免 forward 场景死锁）。
pub async fn authenticate_with_agent_or_default_keys(
    handle: &mut client::Handle<SshHandler>,
    username: String,
    ctx: Option<&AuthCtx>,
) -> AppResult<()> {
    let agent_err = match try_agent(handle, &username, ctx.is_some()).await {
        Ok(result) => return finish_auth(handle, username, result, ctx).await,
        Err(e) => e,
    };
    match authenticate_with_default_keys(handle, username, ctx).await {
        Ok(()) => Ok(()),
        // default keys 完全没文件可试 → fallback 没条件走，agent_err 才是真正失败原因
        // （Agent 凭证类型用户明确依赖 agent，丢掉 agent_err 会得到误导性的"默认密钥不存在"）。
        Err(key_err) if key_err.code() == "ssh_default_keys_not_found" => Err(agent_err),
        Err(key_err) => Err(key_err),
    }
}

/// 用系统 SSH agent（$SSH_AUTH_SOCK / Pageant）尝试逐个 identity 认证。
pub async fn authenticate_with_agent(
    handle: &mut client::Handle<SshHandler>,
    username: String,
) -> AppResult<()> {
    let result = try_agent(handle, &username, false).await?;
    finish_auth(handle, username, result, None).await
}

async fn try_agent(
    handle: &mut client::Handle<SshHandler>,
    username: &str,
    has_terminal: bool,
) -> AppResult<AuthResult> {
    use russh::keys::agent::client::AgentClient;
    #[cfg(unix)]
    let agent = AgentClient::connect_env()
        .await
        .map_err(|e| {
            AppError::ssh(
                "ssh_agent_unix_connect_failed",
                json!({ "err": e.to_string() }),
            )
        })?
        .dynamic();
    #[cfg(windows)]
    let agent = {
        // 优先 OpenSSH for Windows 命名管道；不通时再退到 Pageant。
        let pipe = r"\\.\pipe\openssh-ssh-agent";
        match AgentClient::connect_named_pipe(pipe).await {
            Ok(agent) => agent.dynamic(),
            Err(_) => AgentClient::connect_pageant()
                .await
                .map_err(|e| {
                    AppError::ssh("ssh_agent_pageant_failed", json!({ "err": e.to_string() }))
                })?
                .dynamic(),
        }
    };
    try_agent_identities(handle, username, agent, has_terminal).await
}

async fn try_agent_identities<S>(
    handle: &mut client::Handle<SshHandler>,
    username: &str,
    mut agent: russh::keys::agent::client::AgentClient<S>,
    has_terminal: bool,
) -> AppResult<AuthResult>
where
    S: russh::keys::agent::client::AgentStream + Send + Unpin + 'static,
{
    let identities = agent
        .request_identities()
        .await
        .map_err(|e| AppError::ssh("ssh_agent_list_failed", json!({ "err": e.to_string() })))?;

    if identities.is_empty() {
        return Err(AppError::ssh("ssh_agent_no_identity", json!({})));
    }

    let rsa_hash = if identities.iter().any(agent_identity_is_rsa) {
        handle
            .best_supported_rsa_hash()
            .await
            .map_err(|e| AppError::ssh("ssh_rsa_sigalg_failed", json!({ "err": e.to_string() })))?
            .flatten()
    } else {
        None
    };

    for identity in identities {
        let hash_alg = if agent_identity_is_rsa(&identity) {
            rsa_hash
        } else {
            None
        };
        let result = match identity {
            AgentIdentity::PublicKey { key, .. } => {
                handle
                    .authenticate_publickey_with(username, key, hash_alg, &mut agent)
                    .await
            }
            AgentIdentity::Certificate { certificate, .. } => {
                handle
                    .authenticate_certificate_with(username, certificate, hash_alg, &mut agent)
                    .await
            }
        };
        match result {
            Ok(r) if try_next_key(&r, has_terminal) => continue,
            Ok(r) => return Ok(r),
            Err(e) => log::warn!("agent identity sign failed: {e}"),
        }
    }
    Err(AppError::ssh("ssh_agent_all_rejected", json!({})))
}

fn agent_identity_is_rsa(identity: &AgentIdentity) -> bool {
    let algorithm = match identity {
        AgentIdentity::PublicKey { key, .. } => key.algorithm(),
        AgentIdentity::Certificate { certificate, .. } => certificate.algorithm(),
    };
    matches!(algorithm, Algorithm::Rsa { .. })
}

// ---------------------------------------------------------------------------
// 默认密钥（~/.ssh/id_*）fallback
// ---------------------------------------------------------------------------

/// Try OpenSSH's default identity files in the order reported by `ssh -G`.
/// This keeps GUI behavior aligned with `ssh user@host` for hosts such as
/// tmate that accept only publickey auth.
///
/// 加密的默认私钥：有 ctx 则终端内索取 passphrase，无 ctx 则跳过该文件
/// 并把错误记入 errors（避免 forward 类无界面流程卡住）。
pub async fn authenticate_with_default_keys(
    handle: &mut client::Handle<SshHandler>,
    username: String,
    ctx: Option<&AuthCtx>,
) -> AppResult<()> {
    let paths = default_identity_paths();
    // 只记最后一条 (path, code) — 多个 key 都失败时，第一条与最后一条 code 一般差不多，
    // 给前端一条标量信息足够；要全量明细去看 stderr/日志。
    let mut last_path: Option<String> = None;
    let mut last_code: Option<&'static str> = None;
    let mut found = 0usize;

    for path in paths {
        let pem = match std::fs::read_to_string(&path) {
            Ok(pem) => pem,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                last_path = Some(path.display().to_string());
                last_code = Some("io_error");
                continue;
            }
        };
        found += 1;

        let cache_key = path.to_string_lossy().into_owned();
        let prompt_label = format!("Enter passphrase for {}: ", path.display());
        let key = match decode_key_with_prompt(&pem, Some(&cache_key), &prompt_label, ctx).await {
            Ok(k) => k,
            Err(e) => {
                last_path = Some(path.display().to_string());
                last_code = Some(e.code());
                continue;
            }
        };

        let code = match authenticate_private_key(handle, &username, key).await {
            Ok(result) if try_next_key(&result, ctx.is_some()) => "ssh_auth_rejected",
            Ok(result) => return finish_auth(handle, username, result, ctx).await,
            Err(e) => e.code(),
        };
        last_code = Some(code);
        last_path = Some(cache_key);
    }

    if found == 0 {
        return Err(AppError::ssh("ssh_default_keys_not_found", json!({})));
    }

    Err(AppError::ssh(
        "ssh_default_keys_unavailable",
        json!({
            "path": last_path.unwrap_or_default(),
            "code": last_code.unwrap_or("unknown"),
        }),
    ))
}

fn default_identity_paths() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let ssh_dir = home.join(".ssh");
    [
        "id_rsa",
        "id_ecdsa",
        "id_ecdsa_sk",
        "id_ed25519",
        "id_ed25519_sk",
    ]
    .into_iter()
    .map(|name| ssh_dir.join(name))
    .collect()
}

// ---------------------------------------------------------------------------
// 键盘交互认证
// ---------------------------------------------------------------------------

pub async fn authenticate_interactive(
    handle: &mut client::Handle<SshHandler>,
    username: String,
    ctx: &crate::ssh::prompt::AuthCtx,
) -> AppResult<()> {
    let result = interactive_exchange(handle, &username, ctx, &mut None).await?;
    finish_auth(handle, username, result, Some(ctx)).await
}

// A completed keyboard-interactive exchange may itself be just one
// factor. Share the timeout across exchanges and never reuse a password.
async fn timed_interactive(
    handle: &mut client::Handle<SshHandler>,
    username: &str,
    ctx: &AuthCtx,
    password: &mut Option<String>,
) -> AppResult<AuthResult> {
    tokio::time::timeout(SECOND_FACTOR_TIMEOUT, async {
        let mut result = interactive_exchange(handle, username, ctx, password).await?;
        while needs_interactive(&result) {
            result = interactive_exchange(handle, username, ctx, &mut None).await?;
        }
        Ok(result)
    })
    .await
    .map_err(|_| {
        AppError::ssh(
            "ssh_kbi_timeout",
            json!({ "secs": SECOND_FACTOR_TIMEOUT.as_secs() }),
        )
    })?
}

fn is_password_prompt(prompts: &[client::Prompt]) -> bool {
    let [prompt] = prompts else { return false };
    let label = prompt
        .prompt
        .trim()
        .trim_end_matches([':', '：'])
        .trim_end();
    !prompt.echo && (label.eq_ignore_ascii_case("password") || label == "密码")
}

async fn ask_terminal(
    ctx: &AuthCtx,
    name: &str,
    instructions: &str,
    prompts: &[client::Prompt],
) -> AppResult<Vec<String>> {
    let prompt_data: Vec<_> = prompts
        .iter()
        .map(|p| json!({ "prompt": p.prompt, "echo": p.echo }))
        .collect();
    let state = ctx.app.state();
    crate::ssh::prompt::prompt_oneshot(
        &state.auth_waiters,
        &ctx.app,
        &ctx.resource_id,
        &ctx.prompt_id,
        &ctx.owner,
        "ssh:auth_prompt",
        json!({ "name": name, "instructions": instructions, "prompts": prompt_data }),
        "ssh_user_cancelled_auth",
    )
    .await
}

async fn interactive_exchange(
    handle: &mut client::Handle<SshHandler>,
    username: &str,
    ctx: &AuthCtx,
    password: &mut Option<String>,
) -> AppResult<AuthResult> {
    use russh::client::KeyboardInteractiveAuthResponse;

    let mut answered = false;
    let mut reply = handle
        .authenticate_keyboard_interactive_start(username, None::<String>)
        .await
        .map_err(|e| AppError::ssh("ssh_kbi_start_failed", json!({ "err": e.to_string() })))?;

    loop {
        match reply {
            KeyboardInteractiveAuthResponse::Success => return Ok(AuthResult::Success),
            KeyboardInteractiveAuthResponse::Failure {
                remaining_methods,
                partial_success,
            } => {
                if answered && !partial_success {
                    return Err(AppError::ssh("ssh_auth_rejected", json!({})));
                }
                return Ok(AuthResult::Failure {
                    remaining_methods,
                    partial_success,
                });
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                // Only the first real question may consume the saved password.
                // Never infer a password from echo=false alone (OTP, PIN, etc.).
                let saved = if !answered && is_password_prompt(&prompts) {
                    password.take().filter(|value| !value.is_empty())
                } else {
                    None
                };
                answered |= !prompts.is_empty();
                let responses = if let Some(pw) = saved {
                    // Preserve informational text without sending the password to the UI.
                    if !name.is_empty() || !instructions.is_empty() {
                        ask_terminal(ctx, &name, &instructions, &[]).await?;
                    }
                    vec![pw]
                } else {
                    ask_terminal(ctx, &name, &instructions, &prompts).await?
                };
                reply = handle
                    .authenticate_keyboard_interactive_respond(responses)
                    .await
                    .map_err(|e| {
                        AppError::ssh("ssh_kbi_response_failed", json!({ "err": e.to_string() }))
                    })?;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};

    #[test]
    fn only_unambiguous_hidden_password_prompts_match() {
        let question = |prompt: &str, echo| client::Prompt {
            prompt: prompt.into(),
            echo,
        };
        for label in ["Password: ", "password", "密码："] {
            assert!(is_password_prompt(&[question(label, false)]));
        }
        for label in ["One-time password:", "New password:", "Code:", "PIN:", ""] {
            assert!(!is_password_prompt(&[question(label, false)]));
        }
        assert!(!is_password_prompt(&[question("Password:", true)]));
        assert!(!is_password_prompt(&[
            question("Password:", false),
            question("OTP:", false)
        ]));
    }

    #[test]
    fn passphrase_errors_emit_base64_terminal_bytes() {
        let (host, mut events) = crate::ssh::test_support::headless_host();
        let session_id = uuid::Uuid::new_v4().to_string();
        let ctx = AuthCtx {
            app: host,
            resource_id: session_id.clone(),
            prompt_id: session_id.clone(),
            owner: crate::state::SessionOwner::Window("main".into()),
        };

        for (remaining, expected) in [
            (
                2,
                "\x1b[31mIncorrect passphrase, 2 attempt(s) left.\x1b[0m\r\n",
            ),
            (
                1,
                "\x1b[31mIncorrect passphrase, 1 attempt(s) left.\x1b[0m\r\n",
            ),
            (0, "\x1b[31mIncorrect passphrase.\x1b[0m\r\n"),
        ] {
            emit_passphrase_error(&ctx, remaining);
            let (event, payload) = events.try_recv().unwrap();
            assert_eq!(event, format!("ssh:data:{session_id}"));
            let encoded = payload
                .as_str()
                .expect("terminal byte events must contain a base64 string");
            assert_eq!(STANDARD.decode(encoded).unwrap(), expected.as_bytes());
        }
    }

    // ── check_auth_result ──────────────────────────────────────────

    #[test]
    fn check_auth_success() {
        assert!(check_auth_result(client::AuthResult::Success).is_ok());
    }

    #[test]
    fn check_auth_failure_maps_to_ssh_auth_rejected() {
        let result = client::AuthResult::Failure {
            remaining_methods: russh::MethodSet::empty(),
            partial_success: false,
        };
        let err = check_auth_result(result).unwrap_err();
        assert_eq!(err.code(), "ssh_auth_rejected");
    }

    #[tokio::test]
    async fn agent_uses_a_second_key_unless_it_can_prompt_for_otp() {
        use crate::ssh::auth_tests::{mfa_client, second_key, test_key};
        use russh::keys::agent::{client::AgentClient, server};
        use russh_server::MethodKind::{KeyboardInteractive, PublicKey};

        let both = &[PublicKey, KeyboardInteractive][..];
        for (next, has_terminal, expect_success) in [
            (&[PublicKey][..], true, true),
            (both, false, true),
            (both, true, false),
            (&[KeyboardInteractive], false, false),
        ] {
            let (stream, socket) = tokio::io::duplex(65_536);
            server::serve(futures_util::stream::iter([Ok(socket)]), ())
                .await
                .unwrap();
            let mut agent = AgentClient::connect(stream);
            agent.add_identity(&test_key(), &[]).await.unwrap();
            agent.add_identity(&second_key(), &[]).await.unwrap();
            let mut client = mfa_client(next).await;
            let result = try_agent_identities(&mut client, "alice", agent, has_terminal)
                .await
                .unwrap();
            assert_eq!(result.success(), expect_success, "{next:?}: {result:?}");
        }
    }

    #[test]
    fn rejected_agent_key_only_advances_if_public_key_is_still_offered() {
        for method in [MethodKind::PublicKey, MethodKind::KeyboardInteractive] {
            let result = AuthResult::Failure {
                remaining_methods: russh::MethodSet::from(&[method][..]),
                partial_success: false,
            };
            assert_eq!(try_next_key(&result, true), method == MethodKind::PublicKey);
        }
    }

    // ── default_identity_paths ─────────────────────────────────────

    #[test]
    fn default_identity_paths_match_openssh_order_when_home_present() {
        // CI 环境 HOME 不存在的话函数返回空 Vec — 那就跳过断言。
        if dirs::home_dir().is_none() {
            assert!(default_identity_paths().is_empty());
            return;
        }
        let paths = default_identity_paths();
        assert_eq!(paths.len(), 5);
        let names: Vec<_> = paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "id_rsa",
                "id_ecdsa",
                "id_ecdsa_sk",
                "id_ed25519",
                "id_ed25519_sk"
            ]
        );
        // 全部位于 .ssh/ 子目录
        for p in &paths {
            assert!(p.parent().unwrap().ends_with(".ssh"));
        }
    }

    // ── publickey_signature_label ──────────────────────────────────

    #[test]
    fn publickey_label_for_ed25519_ignores_rsa_hash() {
        let kp = russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[7u8; 32]);
        let key: PrivateKey = kp.into();
        // 即便传 SHA-512，ed25519 也走 algorithm.as_str() 那条路
        let label = publickey_signature_label(&key, Some(HashAlg::Sha512));
        assert_eq!(label, "ssh-ed25519");
        // 没传 hash 一样
        let label2 = publickey_signature_label(&key, None);
        assert_eq!(label2, "ssh-ed25519");
    }
}
