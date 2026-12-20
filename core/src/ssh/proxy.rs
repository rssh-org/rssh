//! Unauthenticated outbound proxy for the first SSH hop.
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::{timeout, Duration};
use tokio_socks::tcp::Socks5Stream;

use crate::error::{AppError, AppResult};
use crate::models::{Profile, SshRoute};

pub fn validate(profile: &Profile) -> AppResult<()> {
    match &profile.route {
        SshRoute::Bastion { profile_id } if profile_id.trim().is_empty() => {
            Err(AppError::config("ssh_route_invalid", json!({})))
        }
        SshRoute::Direct {} | SshRoute::Bastion { .. } => Ok(()),
        SshRoute::Socks5 { host, port } | SshRoute::Http { host, port } => {
            validate_endpoints(host, *port, &profile.host, profile.port)
        }
    }
}

fn validate_endpoints(proxy_host: &str, proxy_port: u16, host: &str, port: u16) -> AppResult<()> {
    // Only a host, never a URL, userinfo, a port or injected HTTP headers.
    let valid = |name: &str| {
        name.parse::<std::net::Ipv6Addr>().is_ok()
            || (!name.is_empty()
                && name.len() <= 255
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_')))
    };
    if !valid(host) || !valid(proxy_host) || port == 0 || proxy_port == 0 {
        return Err(AppError::config("ssh_proxy_invalid", json!({})));
    }
    Ok(())
}

fn failed(e: impl std::fmt::Display) -> AppError {
    AppError::ssh("ssh_proxy_connect_failed", json!({"err": e.to_string()}))
}

pub async fn connect(
    route: &SshRoute,
    host: &str,
    port: u16,
    timeout_secs: u64,
) -> AppResult<BufReader<TcpStream>> {
    let Some((_, proxy_host, proxy_port)) = route.proxy() else {
        return Err(AppError::config("ssh_route_invalid", json!({})));
    };
    validate_endpoints(proxy_host, proxy_port, host, port)?;
    timeout(Duration::from_secs(timeout_secs), async {
        let socket = TcpStream::connect((proxy_host, proxy_port))
            .await
            .map_err(failed)?;
        if matches!(route, SshRoute::Http { .. }) {
            return http_connect(socket, host, port).await;
        }

        use tokio_socks::Error;
        let stream = Socks5Stream::connect_with_socket(socket, (host, port))
            .await
            .map_err(|e| match e {
                Error::AuthorizationRequired | Error::NoAcceptableAuthMethods => {
                    AppError::ssh("ssh_proxy_auth_required", json!({}))
                }
                other => failed(other),
            })?;
        Ok(BufReader::new(stream.into_inner()))
    })
    .await
    .map_err(|_| AppError::ssh("ssh_proxy_timeout", json!({"secs": timeout_secs})))?
}

async fn http_connect(socket: TcpStream, host: &str, port: u16) -> AppResult<BufReader<TcpStream>> {
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    let mut stream = BufReader::new(socket);
    stream.write_all(request.as_bytes()).await.map_err(failed)?;

    // A single read can include the SSH banner. Keep those buffered bytes
    // for russh while limiting the HTTP response head to 16 KiB.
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
        Some(407) => Err(AppError::ssh("ssh_proxy_auth_required", json!({}))),
        Some(status) => Err(AppError::ssh(
            "ssh_proxy_http_status",
            json!({"status": status}),
        )),
        None => Err(failed(std::io::ErrorKind::InvalidData)),
    }
}
