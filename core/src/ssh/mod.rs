pub mod algorithms;
pub mod auth;
pub mod bastion;
pub mod client;
mod encoding;
pub mod forward;
pub mod held_passphrase;
pub mod known_hosts;
pub mod prompt;
pub mod proxy;
pub mod sftp;
pub mod transfer;

#[cfg(test)]
mod auth_tests;
#[cfg(test)]
mod proxy_tests;

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use crate::emitter::Host;
    use crate::state::AppState;

    fn client_key() -> russh::keys::PrivateKey {
        russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[11; 32]).into()
    }

    pub fn echo_ssh_credential() -> crate::models::Credential {
        crate::models::Credential {
            id: "echo-key".into(),
            name: "EC2 test key".into(),
            username: "ec2-user".into(),
            credential_type: crate::models::CredentialType::Key,
            secret: Some(
                client_key()
                    .to_openssh(russh::keys::ssh_key::LineEnding::LF)
                    .unwrap()
                    .to_string(),
            ),
            save_to_remote: false,
        }
    }

    pub fn serve_echo_ssh(
        stream: tokio::io::DuplexStream,
        known_hosts: &std::path::Path,
        host: &str,
        port: u16,
    ) -> tokio::task::JoinHandle<()> {
        use russh::server::{self, Session};
        struct Echo;
        impl server::Handler for Echo {
            type Error = russh::Error;

            async fn auth_publickey(
                &mut self,
                user: &str,
                key: &russh::keys::PublicKey,
            ) -> Result<server::Auth, Self::Error> {
                Ok(if user == "ec2-user" && key == client_key().public_key() {
                    server::Auth::Accept
                } else {
                    server::Auth::reject()
                })
            }

            async fn channel_open_session(
                &mut self,
                _: russh::Channel<server::Msg>,
                reply: server::ChannelOpenHandle,
                _: &mut Session,
            ) -> Result<(), Self::Error> {
                reply.accept().await;
                Ok(())
            }

            async fn data(
                &mut self,
                id: russh::ChannelId,
                bytes: &[u8],
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                if bytes == b"exit\n" {
                    session.close(id)
                } else {
                    session.data(id, bytes.to_vec())
                }
            }
        }

        let key: russh::keys::PrivateKey =
            russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[22; 32]).into();
        russh::keys::known_hosts::learn_known_hosts_path(host, port, key.public_key(), known_hosts)
            .unwrap();
        tokio::spawn(async move {
            let config = Arc::new(server::Config {
                keys: vec![key],
                ..Default::default()
            });
            let running = server::run_stream(config, stream, Echo).await.unwrap();
            let _ = running.await;
        })
    }

    pub fn headless_host() -> (
        Host,
        tokio::sync::mpsc::UnboundedReceiver<(String, serde_json::Value)>,
    ) {
        let db = Arc::new(crate::db::Db::open_in_memory().unwrap());
        let secret_store: Arc<dyn crate::secret::SecretStore> =
            Arc::new(crate::secret::DbStore::new(db.clone()));
        let state = Arc::new(AppState {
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
            secret_store,
            db,
            lifecycle_sessions: Default::default(),
            sessions: Mutex::new(HashMap::new()),
            #[cfg(any(windows, macos, linux, ohos))]
            pty_sessions: Mutex::new(HashMap::new()),
            #[cfg(any(windows, macos, linux, ohos))]
            serial_sessions: Mutex::new(HashMap::new()),
            #[cfg(any(windows, macos, linux, ohos))]
            serial_backend: crate::terminal::serial::native_backend().unwrap(),
            telnet_sessions: Mutex::new(HashMap::new()),
            ssm_sessions: Mutex::new(HashMap::new()),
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
        });
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let host = Host::new(
            state,
            Arc::new(move |event, payload| tx.send((event.to_owned(), payload)).is_ok()),
        );
        (host, rx)
    }
}
