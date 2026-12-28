use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use russh::keys::ssh_key::{private::Ed25519Keypair, Cipher, Kdf, LineEnding};
use russh::keys::PrivateKey;
use russh_server::{server, MethodKind, MethodSet};
use serde_json::{json, Value};

use crate::commands::lifecycle::reserve_resource;
use crate::commands::session::{ssh_auth_cancel, ssh_auth_respond};
use crate::error::AppResult;
use crate::models::{Credential, CredentialType};
use crate::state::{AppState, SessionKind, SessionOwner};

use super::auth::{authenticate, decode_key_with_prompt};
use super::client::{default_client_config, null_logger, ssh_connect_stream, DialCtx, SshHandler};
use super::held_passphrase::HeldPassphrase;
use super::prompt::AuthCtx;
use super::test_support::headless_host;

const PASSPHRASE: &str = "correct test passphrase";
const CACHE_KEY: &str = "cred:test-encrypted-key";
const PROMPT: &str = "Enter passphrase for test key: ";
const TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn test_key() -> PrivateKey {
    Ed25519Keypair::from_seed(&[7; 32]).into()
}

fn encrypted_key() -> PrivateKey {
    test_key()
        .encrypt_with(
            Cipher::Aes256Ctr,
            Kdf::Bcrypt {
                salt: vec![11; 16],
                rounds: 1,
            },
            0x1234_5678,
            PASSPHRASE,
        )
        .unwrap()
}

fn encrypted_pem() -> String {
    encrypted_key()
        .to_openssh(LineEnding::LF)
        .unwrap()
        .to_string()
}

fn cached_passphrase(state: &AppState) -> Option<String> {
    state
        .passphrase_cache
        .lock()
        .unwrap()
        .get(CACHE_KEY)
        .map(|value| value.copy().to_string())
}

fn terminal_feedback(event: (String, Value), session_id: &str) -> Vec<u8> {
    assert_eq!(event.0, format!("ssh:data:{session_id}"));
    let encoded = event
        .1
        .as_str()
        .expect("terminal byte events must contain a base64 string");
    STANDARD.decode(encoded).unwrap()
}

struct UnlockRun {
    result: AppResult<PrivateKey>,
    cache_at_prompts: Vec<Option<String>>,
    feedback: Vec<Vec<u8>>,
    cache_after: Option<String>,
}

async fn unlock(pem: &str, cached: Option<&str>, replies: &[Option<&str>]) -> UnlockRun {
    let (host, mut events) = headless_host();
    let state = host.state();
    let session_id = uuid::Uuid::new_v4().to_string();
    let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
    let _reservation =
        reserve_resource(&state, &session_id, SessionKind::Ssh, owner.clone()).unwrap();
    if let Some(cached) = cached {
        state.passphrase_cache.lock().unwrap().insert(
            CACHE_KEY.into(),
            HeldPassphrase::new(zeroize::Zeroizing::new(cached.to_owned())),
        );
    }
    let ctx = AuthCtx {
        app: host.clone(),
        resource_id: session_id.clone(),
        prompt_id: session_id.clone(),
        owner: owner.clone(),
    };
    let prompt_event = format!("ssh:passphrase_prompt:{session_id}");
    let mut cache_at_prompts = Vec::new();
    let mut feedback = Vec::new();
    let mut prompt_nonces = HashSet::new();
    let decoding = decode_key_with_prompt(pem, Some(CACHE_KEY), PROMPT, Some(&ctx));
    tokio::pin!(decoding);

    let result = tokio::time::timeout(TIMEOUT, async {
        loop {
            tokio::select! {
                result = &mut decoding => break result,
                event = events.recv() => {
                    let event = event.expect("host event channel closed during key decoding");
                    if event.0 != prompt_event {
                        feedback.push(terminal_feedback(event, &session_id));
                        continue;
                    }
                    assert_eq!(event.1, json!({ "prompt": PROMPT }));
                    let reply = replies.get(cache_at_prompts.len()).expect("unexpected passphrase prompt");
                    cache_at_prompts.push(cached_passphrase(&state));
                    let waiter = state.passphrase_waiters.lock().unwrap()
                        .remove(&session_id).expect("prompt must register its waiter before emitting");
                    assert_eq!(waiter.owner, owner);
                    assert!(prompt_nonces.insert(waiter.nonce), "each prompt needs a fresh nonce");
                    if let Some(reply) = reply {
                        waiter.sender.send((*reply).to_owned()).unwrap();
                    }
                    // Dropping the sender models the user's cancel action.
                }
            }
        }
    })
    .await
    .expect("private-key prompt flow timed out");

    // The final error feedback can be queued in the same poll that completes decoding.
    while let Ok(event) = events.try_recv() {
        feedback.push(terminal_feedback(event, &session_id));
    }
    assert!(state.passphrase_waiters.lock().unwrap().is_empty());
    UnlockRun {
        result,
        cache_at_prompts,
        feedback,
        cache_after: cached_passphrase(&state),
    }
}

#[tokio::test]
async fn wrong_passphrase_can_retry_and_caches_only_the_successful_reply() {
    let run = unlock(
        &encrypted_pem(),
        None,
        &[Some("wrong passphrase"), Some(PASSPHRASE)],
    )
    .await;

    assert_eq!(run.result.unwrap().public_key(), test_key().public_key());
    assert_eq!(run.cache_at_prompts, vec![None, None]);
    assert_eq!(run.cache_after.as_deref(), Some(PASSPHRASE));
    assert_eq!(
        run.feedback,
        vec![b"\x1b[31mIncorrect passphrase, 2 attempt(s) left.\x1b[0m\r\n".to_vec()]
    );
}

#[tokio::test]
async fn stale_cached_passphrase_is_removed_before_prompting_and_replaced_on_success() {
    let run = unlock(
        &encrypted_pem(),
        Some("outdated passphrase"),
        &[Some(PASSPHRASE)],
    )
    .await;

    assert_eq!(run.result.unwrap().public_key(), test_key().public_key());
    assert_eq!(run.cache_at_prompts, vec![None]);
    assert_eq!(run.cache_after.as_deref(), Some(PASSPHRASE));
    assert!(run.feedback.is_empty());
}

#[tokio::test]
async fn three_wrong_passphrases_exhaust_retries_without_caching_or_leaking_waiters() {
    let run = unlock(&encrypted_pem(), None, &[Some("wrong passphrase"); 3]).await;

    assert_eq!(run.result.unwrap_err().code(), "ssh_passphrase_too_many");
    assert_eq!(run.cache_at_prompts, vec![None, None, None]);
    assert_eq!(run.cache_after, None);
    assert_eq!(
        run.feedback,
        vec![
            b"\x1b[31mIncorrect passphrase, 2 attempt(s) left.\x1b[0m\r\n".to_vec(),
            b"\x1b[31mIncorrect passphrase, 1 attempt(s) left.\x1b[0m\r\n".to_vec(),
            b"\x1b[31mIncorrect passphrase.\x1b[0m\r\n".to_vec(),
        ]
    );
}

#[tokio::test]
async fn correct_cached_passphrase_unlocks_without_prompting() {
    let run = unlock(&encrypted_pem(), Some(PASSPHRASE), &[]).await;

    assert_eq!(run.result.unwrap().public_key(), test_key().public_key());
    assert!(run.cache_at_prompts.is_empty());
    assert!(run.feedback.is_empty());
    assert_eq!(run.cache_after.as_deref(), Some(PASSPHRASE));
}

#[tokio::test]
async fn cancelling_a_passphrase_prompt_does_not_retry() {
    let run = unlock(&encrypted_pem(), None, &[None]).await;

    assert_eq!(
        run.result.unwrap_err().code(),
        "ssh_user_cancelled_passphrase"
    );
    assert_eq!(run.cache_at_prompts, vec![None]);
    assert!(run.feedback.is_empty());
    assert_eq!(run.cache_after, None);
}

#[tokio::test]
async fn encrypted_key_without_terminal_context_fails_without_waiting() {
    let pem = encrypted_pem();
    let result = tokio::time::timeout(TIMEOUT, decode_key_with_prompt(&pem, None, PROMPT, None))
        .await
        .expect("encrypted key without a terminal must not wait for a prompt");

    assert_eq!(result.unwrap_err().code(), "ssh_privkey_encrypted_no_ctx");
}

#[tokio::test]
async fn unencrypted_key_unlocks_without_prompting() {
    let pem = test_key().to_openssh(LineEnding::LF).unwrap();
    let run = unlock(&pem, None, &[]).await;

    assert_eq!(run.result.unwrap().public_key(), test_key().public_key());
    assert!(run.cache_at_prompts.is_empty());
    assert!(run.feedback.is_empty());
    assert_eq!(run.cache_after, None);
}

#[tokio::test]
async fn truncated_key_fails_parsing_without_prompting() {
    let key = test_key().to_bytes().unwrap();
    let pem = format!(
        "-----BEGIN OPENSSH PRIVATE KEY-----\n{}\n-----END OPENSSH PRIVATE KEY-----\n",
        STANDARD.encode(&key[..16]),
    );
    let run = unlock(&pem, None, &[]).await;

    assert_eq!(run.result.unwrap_err().code(), "ssh_privkey_parse_failed");
    assert!(run.cache_at_prompts.is_empty());
    assert!(run.feedback.is_empty());
    assert_eq!(run.cache_after, None);
}

#[tokio::test]
async fn malformed_encrypted_block_is_not_mistaken_for_an_incorrect_passphrase() {
    let key = encrypted_key();
    let ciphertext_len = key.key_data().encrypted().unwrap().len();
    let mut bytes = key.to_bytes().unwrap();
    // AES-CTR has no trailing authentication tag: shorten the final ciphertext
    // field and its length prefix so parsing reaches the block-size check.
    let length_offset = bytes.len() - ciphertext_len - 4;
    bytes[length_offset..length_offset + 4]
        .copy_from_slice(&((ciphertext_len - 1) as u32).to_be_bytes());
    bytes.pop();
    let pem = format!(
        "-----BEGIN OPENSSH PRIVATE KEY-----\n{}\n-----END OPENSSH PRIVATE KEY-----\n",
        STANDARD.encode(bytes.as_slice()),
    );
    assert!(matches!(
        russh::keys::decode_secret_key(&pem, None),
        Err(russh::keys::Error::SshKey(
            russh::keys::ssh_key::Error::Crypto
        ))
    ));

    let run = unlock(&pem, None, &[]).await;

    assert_eq!(run.result.unwrap_err().code(), "ssh_privkey_parse_failed");
    assert!(run.cache_at_prompts.is_empty());
    assert!(run.feedback.is_empty());
    assert_eq!(run.cache_after, None);
}

struct MfaServer {
    next: MethodSet,
    first_accepted: bool,
}

impl MfaServer {
    fn factor(&mut self, accepted: bool) -> server::Auth {
        if accepted && (self.next.is_empty() || self.first_accepted) {
            return server::Auth::Accept;
        }
        self.first_accepted = accepted;
        server::Auth::Reject {
            proceed_with_methods: Some(self.next.clone()),
            partial_success: accepted,
        }
    }
}

impl server::Handler for MfaServer {
    type Error = russh_server::Error;

    async fn auth_none(&mut self, user: &str) -> Result<server::Auth, Self::Error> {
        use MethodKind::{KeyboardInteractive, Password, PublicKey};
        let methods: &[MethodKind] = match user {
            "guest" => return Ok(server::Auth::Accept),
            "both" | "decline" => &[Password, KeyboardInteractive],
            "alice" => &[PublicKey, Password],
            _ => &[KeyboardInteractive],
        };
        Ok(server::Auth::Reject {
            proceed_with_methods: Some(MethodSet::from(methods)),
            partial_success: false,
        })
    }

    async fn auth_password(&mut self, user: &str, pw: &str) -> Result<server::Auth, Self::Error> {
        // A password retry after a rejected PAM answer must fail the test,
        // even if the client maps a disconnect to an ordinary rejection.
        if user == "both" && pw == "wrong" {
            return Ok(server::Auth::Accept);
        }
        if !matches!(user, "alice" | "decline") {
            return Err(russh_server::Error::Inconsistent);
        }
        Ok(self.factor(pw == "test password"))
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<server::Auth, Self::Error> {
        let valid = key.public_key == test_key().public_key()
            || key.public_key == second_key().public_key();
        let allowed = user == "alice" || (user == "otp-first" && self.first_accepted);
        Ok(self.factor(allowed && valid))
    }

    async fn auth_keyboard_interactive(
        &mut self,
        user: &str,
        _: &str,
        response: Option<server::Response<'_>>,
    ) -> Result<server::Auth, Self::Error> {
        if user == "decline" {
            return Ok(server::Auth::Reject {
                proceed_with_methods: Some(MethodSet::from(&[MethodKind::Password][..])),
                partial_success: false,
            });
        }
        // A PAM password prompt and the OTP can share one exchange or be
        // separate keyboard-interactive methods linked by partial success.
        let response =
            if matches!(user, "pam" | "both" | "split" | "repeat") && !self.first_accepted {
                let password = || server::Auth::Partial {
                    name: "".into(),
                    instructions: "".into(),
                    prompts: vec![("Password: ".into(), false)].into(),
                };
                let Some(answers) = response else {
                    return Ok(password());
                };
                if !answers.eq(["test password"]) {
                    return Ok(server::Auth::reject());
                }
                if user == "split" {
                    return Ok(self.factor(true));
                }
                self.first_accepted = true;
                if user == "repeat" {
                    return Ok(password());
                }
                None
            } else {
                response
            };
        // An unexpected request must be distinguishable from an ordinary rejection.
        let offered = self.first_accepted && self.next.contains(&MethodKind::KeyboardInteractive);
        if !matches!(user, "interactive" | "otp-first") && !offered {
            return Err(russh_server::Error::Inconsistent);
        }
        let Some(mut answers) = response else {
            return Ok(server::Auth::Partial {
                name: "Login".into(),
                instructions: "Verify account".into(),
                prompts: vec![].into(),
            });
        };
        let Some(device) = answers.next() else {
            return Ok(server::Auth::Partial {
                name: "OTP".into(),
                instructions: "".into(),
                prompts: vec![("Device: ".into(), true), ("Code: ".into(), false)].into(),
            });
        };
        if device != "phone" || !answers.eq(["123456"]) {
            return Ok(server::Auth::reject());
        }
        if user == "otp-first" {
            return Ok(self.factor(true));
        }
        Ok(server::Auth::Accept)
    }
}

pub(super) fn second_key() -> PrivateKey {
    Ed25519Keypair::from_seed(&[8; 32]).into()
}

pub(super) async fn mfa_client(next: &[MethodKind]) -> russh::client::Handle<SshHandler> {
    let dir = tempfile::tempdir().unwrap();
    let known_hosts_path = dir.path().join("known_hosts");
    let key: PrivateKey = Ed25519Keypair::from_seed(&[22; 32]).into();
    russh::keys::known_hosts::learn_known_hosts_path(
        "mfa.test",
        22,
        key.public_key(),
        &known_hosts_path,
    )
    .unwrap();
    let (client, sshd) = tokio::io::duplex(65_536);
    let handler = MfaServer {
        next: MethodSet::from(next),
        first_accepted: false,
    };
    tokio::spawn(async move {
        let config = server::Config {
            keys: vec![key],
            auth_rejection_time: Duration::ZERO,
            ..Default::default()
        };
        let running = server::run_stream(Arc::new(config), sshd, handler)
            .await
            .unwrap();
        let _ = running.await;
    });
    let dial = DialCtx {
        config: default_client_config(),
        known_hosts_path,
        timeout_secs: TIMEOUT.as_secs(),
        log: null_logger(),
        prompt_ctx: None,
        verified_key: None,
    };
    ssh_connect_stream(dial, client, "mfa.test".into(), 22)
        .await
        .unwrap()
        .0
}

fn password_credential() -> Credential {
    Credential {
        id: "test".into(),
        name: "test".into(),
        username: "alice".into(),
        credential_type: CredentialType::Password,
        secret: Some("test password".into()),
        save_to_remote: false,
    }
}

fn key_credential() -> Credential {
    Credential {
        credential_type: CredentialType::Key,
        secret: Some(test_key().to_openssh(LineEnding::LF).unwrap().to_string()),
        ..password_credential()
    }
}

enum OtpReply {
    Code(&'static str),
    Cancel,
    CancelPassword,
    Timeout,
}

async fn terminal_login(
    credential: Credential,
    next: &[MethodKind],
    reply: Option<OtpReply>,
) -> AppResult<()> {
    let mut client = mfa_client(next).await;
    let (app, mut events) = headless_host();
    let state = app.state();
    let id = uuid::Uuid::new_v4().to_string();
    let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
    let _reservation = reserve_resource(state, &id, SessionKind::Ssh, owner.clone()).unwrap();
    let ctx = AuthCtx {
        app: app.clone(),
        resource_id: id.clone(),
        prompt_id: id.clone(),
        owner: owner.clone(),
    };
    let login = authenticate(&mut client, credential, Some(&ctx));
    let Some(reply) = reply else {
        let result = tokio::time::timeout(TIMEOUT, login).await.unwrap();
        assert!(events.try_recv().is_err());
        return result;
    };
    tokio::pin!(login);
    let mut nonces = HashSet::new();
    let rounds = if matches!(reply, OtpReply::CancelPassword) {
        vec![
            json!({"name":"", "instructions":"", "prompts":[{"prompt":"Password: ", "echo":false}]}),
        ]
    } else {
        vec![
            json!({"name":"Login", "instructions":"Verify account", "prompts":[]}),
            json!({"name":"OTP", "instructions":"", "prompts":[
                {"prompt":"Device: ", "echo":true}, {"prompt":"Code: ", "echo":false}
            ]}),
        ]
    };
    for expected in rounds {
        let (event, payload) = tokio::select! {
            result = &mut login => panic!("authentication ended before challenge: {result:?}"),
            event = tokio::time::timeout(TIMEOUT, events.recv()) => event.unwrap().unwrap(),
        };
        assert_eq!(event, format!("ssh:auth_prompt:{id}"));
        assert_eq!(payload, expected);
        assert!(nonces.insert(state.auth_waiters.lock().unwrap()[&id].nonce));
        if expected["prompts"] == json!([]) {
            ssh_auth_respond(owner.clone(), state, id.clone(), vec![])
                .await
                .unwrap();
        }
    }
    match reply {
        OtpReply::Code(code) => {
            ssh_auth_respond(owner, state, id, vec!["phone".into(), code.into()])
                .await
                .unwrap();
        }
        OtpReply::Cancel | OtpReply::CancelPassword => {
            ssh_auth_cancel(owner, state, id).await.unwrap()
        }
        OtpReply::Timeout => {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(121)).await;
        }
    }
    let result = tokio::time::timeout(TIMEOUT, login).await.unwrap();
    assert!(state.auth_waiters.lock().unwrap().is_empty());
    assert!(state.passphrase_cache.lock().unwrap().is_empty());
    assert!(events.try_recv().is_err());
    result
}

#[tokio::test]
async fn single_factor_logins_succeed_without_a_prompt() {
    for credential in [key_credential(), password_credential()] {
        terminal_login(credential, &[], None).await.unwrap();
    }
}

#[tokio::test]
async fn key_password_and_explicit_interactive_support_multiple_rounds() {
    let interactive = Credential {
        username: "interactive".into(),
        credential_type: CredentialType::Interactive,
        secret: None,
        ..password_credential()
    };
    for credential in [key_credential(), password_credential(), interactive] {
        terminal_login(
            credential,
            &[MethodKind::KeyboardInteractive],
            Some(OtpReply::Code("123456")),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn password_credential_negotiates_pam_and_only_prompts_for_the_remaining_questions() {
    for user in ["pam", "both", "split"] {
        let credential = Credential {
            username: user.into(),
            ..password_credential()
        };
        terminal_login(
            credential,
            &[MethodKind::KeyboardInteractive],
            Some(OtpReply::Code("123456")),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn interactive_partial_success_can_enable_the_configured_key() {
    let mut credential = key_credential();
    credential.username = "otp-first".into();
    terminal_login(
        credential,
        &[MethodKind::PublicKey],
        Some(OtpReply::Code("123456")),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn none_can_succeed_and_a_declined_interactive_start_can_leave_password_available() {
    for user in ["guest", "decline"] {
        let credential = Credential {
            username: user.into(),
            ..password_credential()
        };
        terminal_login(credential, &[], None).await.unwrap();
    }
}

#[tokio::test]
async fn a_saved_private_key_cannot_be_sent_as_a_password() {
    let credential = Credential {
        credential_type: CredentialType::Password,
        secret: Some(encrypted_pem()),
        ..password_credential()
    };
    let mut client = mfa_client(&[MethodKind::Password]).await;
    let err = authenticate(&mut client, credential.clone(), None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "ssh_password_is_private_key");
    let err = terminal_login(credential, &[MethodKind::KeyboardInteractive], None)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "ssh_password_is_private_key");
}

#[tokio::test]
async fn repeated_password_and_non_password_credentials_require_manual_input() {
    for credential_type in [
        CredentialType::Password,
        CredentialType::Key,
        CredentialType::Agent,
        CredentialType::Interactive,
    ] {
        let user = if credential_type == CredentialType::Password {
            "repeat"
        } else {
            "pam"
        };
        // A stale secret on any other credential type must be ignored.
        let credential = Credential {
            credential_type,
            username: user.into(),
            ..password_credential()
        };
        let err = terminal_login(credential, &[], Some(OtpReply::CancelPassword))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "ssh_user_cancelled_auth");
    }
}

#[tokio::test]
async fn pam_rejection_and_cancellation_do_not_retry_the_password() {
    let mut credential = Credential {
        username: "both".into(),
        ..password_credential()
    };
    let next = &[MethodKind::KeyboardInteractive];
    let err = terminal_login(credential.clone(), next, Some(OtpReply::Cancel))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "ssh_user_cancelled_auth");

    let err = terminal_login(credential.clone(), next, Some(OtpReply::Timeout))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "ssh_kbi_timeout");

    credential.secret = Some("wrong".into());
    let err = terminal_login(credential, next, None).await.unwrap_err();
    assert_eq!(err.code(), "ssh_auth_rejected");
}

#[tokio::test]
async fn rejection_or_missing_keyboard_interactive_does_not_start_a_challenge() {
    let mut wrong = password_credential();
    wrong.secret = Some("wrong".into());
    let mut wrong_key = key_credential();
    wrong_key.secret = super::test_support::echo_ssh_credential().secret;
    for (credential, next) in [
        (wrong, MethodKind::KeyboardInteractive),
        (wrong_key, MethodKind::KeyboardInteractive),
        (key_credential(), MethodKind::Password),
    ] {
        let err = terminal_login(credential, &[next], None).await.unwrap_err();
        assert_eq!(err.code(), "ssh_auth_rejected");
    }
}

#[tokio::test]
async fn partial_success_without_a_terminal_fails_immediately() {
    let mut client = mfa_client(&[MethodKind::KeyboardInteractive]).await;
    let err = tokio::time::timeout(TIMEOUT, authenticate(&mut client, key_credential(), None))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err.code(), "ssh_interactive_requires_terminal");
}

#[tokio::test]
async fn otp_rejection_cancellation_and_timeout_end_the_attempt() {
    for (reply, code) in [
        (OtpReply::Code("wrong"), "ssh_auth_rejected"),
        (OtpReply::Cancel, "ssh_user_cancelled_auth"),
        (OtpReply::Timeout, "ssh_kbi_timeout"),
    ] {
        assert_eq!(
            terminal_login(
                password_credential(),
                &[MethodKind::KeyboardInteractive],
                Some(reply)
            )
            .await
            .unwrap_err()
            .code(),
            code
        );
    }
}
