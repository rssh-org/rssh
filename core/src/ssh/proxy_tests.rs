use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::models::{Profile, SshRoute};
use crate::ssh::client::{establish_via_chain, null_logger};
use crate::ssh::{bastion, client, proxy, test_support};

fn profile(listener: &TcpListener, kind: &str) -> Profile {
    serde_json::from_value(json!({
        "id":"test", "name":"test", "host":"ssh.internal.invalid", "port":2222,
        "credential_id":"ssh", "route":{
            "kind":kind, "host":"127.0.0.1", "port":listener.local_addr().unwrap().port()
        }
    }))
    .unwrap()
}

#[tokio::test]
async fn http_refusal_never_dials_the_target() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut p = profile(&proxy, "http");
    p.host = "127.0.0.1".into();
    p.port = target.local_addr().unwrap().port();
    let expected = format!(
        "CONNECT 127.0.0.1:{0} HTTP/1.1\r\nHost: 127.0.0.1:{0}\r\n\r\n",
        p.port
    );
    let responder = tokio::spawn(async move {
        let (mut s, _) = proxy.accept().await.unwrap();
        expect_bytes(&mut s, expected.as_bytes()).await;
        s.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n")
            .await
            .unwrap();
    });
    let result = establish_via_chain(
        Default::default(),
        p,
        Default::default(),
        1,
        null_logger(),
        None,
        None,
    );
    tokio::select! {
        _ = target.accept() => panic!("attempted a direct connection"),
        result = result => assert_eq!(result.err().unwrap().code(), "ssh_proxy_http_status"),
    }
    responder.await.unwrap();
}

async fn expect_bytes(s: &mut TcpStream, expected: &[u8]) {
    let mut actual = vec![0; expected.len()];
    s.read_exact(&mut actual).await.unwrap();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn http_connect_preserves_ipv6_authority_and_pipelined_banner() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = profile(&listener, "http").route;
    let responder = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        expect_bytes(
            &mut s,
            b"CONNECT [2001:db8::1]:62222 HTTP/1.1\r\nHost: [2001:db8::1]:62222\r\n\r\n",
        )
        .await;
        s.write_all(b"HTTP/1.1 200 OK\r\nX-Proxy: 1\r\n\r\nSSH-2.0-test\r\n")
            .await
            .unwrap();
    });
    let mut stream = proxy::connect(&proxy, "2001:db8::1", 62222, 2)
        .await
        .unwrap();
    let mut banner = String::new();
    stream.read_to_string(&mut banner).await.unwrap();
    assert_eq!(banner, "SSH-2.0-test\r\n");
    responder.await.unwrap();
}

#[tokio::test]
async fn socks_no_auth_and_ipv4_connect_denial() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = profile(&listener, "socks5").route;
    let responder = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        expect_bytes(&mut s, &[5, 1, 0]).await;
        s.write_all(&[5, 0]).await.unwrap();
        expect_bytes(&mut s, &[5, 1, 0, 1, 192, 0, 2, 1, 0x08, 0xae]).await;
        s.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
    });
    let error = proxy::connect(&proxy, "192.0.2.1", 2222, 2)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "ssh_proxy_connect_failed");
    responder.await.unwrap();
}

#[tokio::test]
async fn stalled_proxy_is_bounded_by_connect_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = profile(&listener, "socks5").route;
    let error = proxy::connect(&proxy, "target", 22, 1).await.unwrap_err();
    assert_eq!(error.code(), "ssh_proxy_timeout");
}

#[tokio::test]
async fn proxy_auth_and_malformed_http_responses_fail_without_echoing_headers() {
    for (reply, code) in [
        (
            "HTTP/1.1 407 Auth\r\nX: sensitive\r\n\r\n".to_string(),
            "ssh_proxy_auth_required",
        ),
        (
            "HTTP/1.1 2000 sensitive\r\n\r\n".to_string(),
            "ssh_proxy_connect_failed",
        ),
        (
            "HTTP/1.1 200 OK\r\nX: sensitive".to_string(),
            "ssh_proxy_connect_failed",
        ),
        (
            format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "x".repeat(17000)),
            "ssh_proxy_connect_failed",
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = profile(&listener, "http").route;
        let responder = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            expect_bytes(
                &mut s,
                b"CONNECT target:22 HTTP/1.1\r\nHost: target:22\r\n\r\n",
            )
            .await;
            s.write_all(reply.as_bytes()).await.unwrap();
        });
        let error = proxy::connect(&proxy, "target", 22, 2).await.unwrap_err();
        assert_eq!(error.code(), code);
        assert!(!error.to_string().contains("sensitive"));
        responder.await.unwrap();
    }
}

#[tokio::test]
async fn proxy_connections_authenticate_ssh_only_against_the_target_key() {
    for kind in ["http", "socks5"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = profile(&listener, kind);
        let dir = tempfile::tempdir().unwrap();
        let known_hosts = dir.path().join("known_hosts");
        let (mut relay, server) = tokio::io::duplex(65536);
        let ssh = test_support::serve_echo_ssh(server, &known_hosts, &p.host, p.port);
        let responder = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            if kind == "http" {
                expect_bytes(&mut s, b"CONNECT ssh.internal.invalid:2222 HTTP/1.1\r\nHost: ssh.internal.invalid:2222\r\n\r\n").await;
                s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            } else {
                expect_bytes(&mut s, &[5, 1, 0]).await;
                s.write_all(&[5, 0]).await.unwrap();
                expect_bytes(&mut s, b"\x05\x01\x00\x03\x14ssh.internal.invalid\x08\xae").await;
                s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            }
            let _ = tokio::io::copy_bidirectional(&mut s, &mut relay).await;
        });
        let (mut h, _) = establish_via_chain(
            Default::default(),
            p,
            known_hosts,
            5,
            null_logger(),
            None,
            None,
        )
        .await
        .unwrap();
        client::authenticate(&mut h, test_support::echo_ssh_credential(), None)
            .await
            .unwrap();
        let mut channel = h.channel_open_session().await.unwrap().into_stream();
        channel.write_all(b"through proxy").await.unwrap();
        let mut buf = [0; 13];
        channel.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"through proxy");
        responder.abort();
        ssh.abort();
    }
}

#[tokio::test]
async fn proxy_transport_rejects_non_proxy_routes() {
    for route in [
        SshRoute::Direct {},
        SshRoute::Bastion {
            profile_id: "jump".into(),
        },
    ] {
        let err = proxy::connect(&route, "target.invalid", 22, 2)
            .await
            .unwrap_err();
        assert_eq!(err.code(), "ssh_route_invalid");
    }
}

#[tokio::test]
async fn unresolved_bastion_never_dials_the_target() {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let profile = serde_json::from_value(json!({
        "id":"leaf", "name":"leaf", "host":"127.0.0.1", "port":target.local_addr().unwrap().port(),
        "credential_id":"ssh", "route":{"kind":"bastion","profile_id":"missing"}
    }))
    .unwrap();
    let result = establish_via_chain(
        Vec::new(),
        profile,
        Default::default(),
        1,
        null_logger(),
        None,
        None,
    );
    tokio::select! {
        _ = target.accept() => panic!("attempted a direct connection"),
        result = result => assert_eq!(result.err().unwrap().code(), "ssh_route_invalid"),
    }
}

#[tokio::test]
async fn proxy_is_only_used_for_the_first_bastion() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let entry = profile(&listener, "socks5");
    let via = |id: &str, previous: &str| -> Profile {
        serde_json::from_value(json!({
            "id":id, "name":id, "host":format!("{id}.invalid"), "port":22,
            "credential_id":"ssh", "route":{"kind":"bastion","profile_id":previous}
        }))
        .unwrap()
    };
    let mid = via("mid", &entry.id);
    let target = via("leaf", &mid.id);
    let db = crate::db::Db::open_in_memory().unwrap();
    crate::db::profile::insert(&db, &entry).unwrap();
    crate::db::profile::insert(&db, &mid).unwrap();
    let chain = bastion::resolve_chain(&db, &target).unwrap();
    assert_eq!(chain, [entry, mid]);
    let responder = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        expect_bytes(&mut s, &[5, 1, 0]).await;
        s.write_all(&[5, 0xff]).await.unwrap();
    });
    let result = establish_via_chain(
        chain
            .into_iter()
            .map(|p| (p, test_support::echo_ssh_credential()))
            .collect(),
        target,
        Default::default(),
        2,
        null_logger(),
        None,
        None,
    )
    .await;
    assert_eq!(result.err().unwrap().code(), "ssh_proxy_auth_required");
    responder.await.unwrap();
}

#[tokio::test]
async fn endpoints_reject_urls_userinfo_headers_and_invalid_ports() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let p = profile(&listener, "http");
    for bad in [
        "user:pass@proxy",
        "socks5://proxy",
        "a\r\nX: b",
        "proxy:80",
        "",
    ] {
        let mut invalid = p.clone();
        invalid.route = SshRoute::Http {
            host: bad.into(),
            port: 8080,
        };
        assert!(proxy::validate(&invalid).is_err());
        invalid = p.clone();
        invalid.host = bad.into();
        assert!(proxy::validate(&invalid).is_err());
    }
    let mut invalid = p.clone();
    invalid.port = 0;
    assert!(proxy::validate(&invalid).is_err());
    invalid = p;
    invalid.route = SshRoute::Http {
        host: "proxy".into(),
        port: 0,
    };
    assert!(proxy::validate(&invalid).is_err());
}
