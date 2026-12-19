//! Outbound transport for the first SSH hop. The proxy resolves destination names.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::{timeout, Duration};
use tokio_socks::tcp::Socks5Stream;

use crate::db::{self, Db};
use crate::error::{AppError, AppResult};
use crate::models::{Credential, CredentialType, Profile, SshProxy, SshProxyKind};
use crate::secret::{cred_secret_key, SecretStore};

pub fn validate(profile: &Profile) -> AppResult<()> {
    let Some(proxy) = &profile.proxy else {
        return Ok(());
    };
    if profile.bastion_profile_id.is_some() {
        return Err(AppError::config("ssh_proxy_bastion_conflict", json!({})));
    }
    if proxy.credential_id.as_ref() == Some(&profile.credential_id) {
        return Err(AppError::config("ssh_proxy_login_credential", json!({})));
    }
    validate_endpoints(proxy, &profile.host, profile.port)
}

fn validate_endpoints(proxy: &SshProxy, host: &str, port: u16) -> AppResult<()> {
    // Only a host, never a URL or an authority with userinfo, a port or headers.
    let valid = |name: &str| {
        name.parse::<std::net::Ipv6Addr>().is_ok()
            || (!name.is_empty()
                && name.len() <= 255
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_')))
    };
    if !valid(host) || !valid(&proxy.host) || port == 0 || proxy.port == 0 {
        return Err(AppError::config("ssh_proxy_invalid", json!({})));
    }
    if proxy
        .credential_id
        .as_ref()
        .is_some_and(|id| id.trim().is_empty())
    {
        return Err(invalid_credential());
    }
    Ok(())
}

fn invalid_credential() -> AppError {
    AppError::config("ssh_proxy_credential_invalid", json!({}))
}

pub fn load_credential(
    db: &Db,
    store: &dyn SecretStore,
    entry: &Profile,
) -> AppResult<Option<Credential>> {
    let Some(id) = entry.proxy.as_ref().and_then(|p| p.credential_id.as_ref()) else {
        return Ok(None);
    };
    // Proxy authentication precedes SSH host-key verification. An import
    // must never authorize sending a saved password to a new endpoint.
    if !db::profile::proxy_confirmed(db, entry)? {
        return Err(AppError::config(
            "ssh_proxy_review_required",
            json!({ "name": entry.name }),
        ));
    }
    let mut c = db::credential::get(db, id).map_err(|e| match e {
        AppError::NotFound(_) => invalid_credential(),
        other => other,
    })?;
    if c.credential_type != CredentialType::Password {
        return Err(invalid_credential());
    }
    // A sync can replace credential metadata but withhold the secret. Never
    // send a previous key file as a proxy password.
    c.secret = Some(
        store
            .get(&cred_secret_key(id))?
            .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']))
            .ok_or_else(invalid_credential)?,
    );
    Ok(Some(c))
}

fn failed(e: impl std::fmt::Display) -> AppError {
    AppError::ssh("ssh_proxy_connect_failed", json!({"err": e.to_string()}))
}

pub async fn connect(
    proxy: &SshProxy,
    credential: Option<&Credential>,
    host: &str,
    port: u16,
    timeout_secs: u64,
) -> AppResult<BufReader<TcpStream>> {
    validate_endpoints(proxy, host, port)?;
    let auth = match (&proxy.credential_id, credential) {
        (None, None) => None,
        (Some(id), Some(c))
            if *id == c.id
                && c.credential_type == CredentialType::Password
                && !c.username.is_empty() =>
        {
            let password = c
                .secret
                .as_deref()
                .filter(|p| !p.is_empty())
                .ok_or_else(invalid_credential)?;
            if proxy.kind == SshProxyKind::Http && c.username.contains(':') {
                return Err(invalid_credential());
            }
            Some((c.username.as_str(), password))
        }
        _ => return Err(invalid_credential()),
    };

    timeout(Duration::from_secs(timeout_secs), async {
        let socket = TcpStream::connect((proxy.host.as_str(), proxy.port))
            .await
            .map_err(failed)?;
        match proxy.kind {
            SshProxyKind::Socks5 => socks_connect(socket, host, port, auth).await,
            SshProxyKind::Http => http_connect(socket, host, port, auth).await,
        }
    })
    .await
    .map_err(|_| AppError::ssh("ssh_proxy_timeout", json!({"secs": timeout_secs})))?
}

async fn socks_connect(
    socket: TcpStream,
    host: &str,
    port: u16,
    auth: Option<(&str, &str)>,
) -> AppResult<BufReader<TcpStream>> {
    use tokio_socks::Error;
    let target = (host, port);
    let stream = match auth {
        Some((user, password)) => {
            Socks5Stream::connect_with_password_and_socket(socket, target, user, password).await
        }
        None => Socks5Stream::connect_with_socket(socket, target).await,
    }
    .map_err(|e| match e {
        Error::PasswordAuthFailure(_)
        | Error::AuthorizationRequired
        | Error::NoAcceptableAuthMethods => AppError::ssh("ssh_proxy_auth_failed", json!({})),
        Error::InvalidAuthValues(_) => invalid_credential(),
        other => failed(other),
    })?;
    Ok(BufReader::new(stream.into_inner()))
}

async fn http_connect(
    socket: TcpStream,
    host: &str,
    port: u16,
    auth: Option<(&str, &str)>,
) -> AppResult<BufReader<TcpStream>> {
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some((user, pass)) = auth {
        let value = STANDARD.encode(format!("{user}:{pass}"));
        request.push_str(&format!("Proxy-Authorization: Basic {value}\r\n"));
    }
    request.push_str("\r\n");
    let mut stream = BufReader::new(socket);
    stream.write_all(request.as_bytes()).await.map_err(failed)?;

    // The very first read can already contain the SSH identification string.
    // Bound only the response head and give russh the same buffered stream.
    let mut reader = (&mut stream).take(16 * 1024);
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if reader.read_until(b'\n', &mut head).await.map_err(failed)? == 0 {
            return Err(failed(std::io::ErrorKind::InvalidData));
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 100];
    let mut response = httparse::Response::new(&mut headers);
    if response.parse(&head).map_err(failed)? != httparse::Status::Complete(head.len()) {
        return Err(failed(std::io::ErrorKind::InvalidData));
    }
    match response.code {
        Some(200..=299) => Ok(stream),
        Some(407) => Err(AppError::ssh("ssh_proxy_auth_failed", json!({}))),
        Some(status) => Err(AppError::ssh(
            "ssh_proxy_http_status",
            json!({"status": status}),
        )),
        None => Err(failed(std::io::ErrorKind::InvalidData)),
    }
}
