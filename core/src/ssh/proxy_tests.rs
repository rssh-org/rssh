use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::models::{Credential, CredentialType, Profile};
use crate::ssh::client::{establish_via_chain, null_logger};
use crate::ssh::{bastion, client, proxy, test_support};

fn profile(listener: &TcpListener, kind: &str) -> Profile {
    serde_json::from_value(json!({
        "id":"test", "name":"test", "host":"ssh.internal.invalid", "port":2222,
        "credential_id":"ssh", "proxy":{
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

fn password() -> Credential {
    Credential {
        id: "pc".into(),
        name: "Proxy".into(),
        username: "user".into(),
        credential_type: CredentialType::Password,
        secret: Some("pass".into()),
        save_to_remote: false,
    }
}

async fn expect_bytes(s: &mut TcpStream, expected: &[u8]) {
    let mut actual = vec![0; expected.len()];
    s.read_exact(&mut actual).await.unwrap();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn http_connect_preserves_ipv6_authority_basic_auth_and_pipelined_banner() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut proxy = profile(&listener, "http").proxy.unwrap();
    proxy.credential_id = Some("pc".into());
    let responder = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        expect_bytes(&mut s, b"CONNECT [2001:db8::1]:62222 HTTP/1.1\r\nHost: [2001:db8::1]:62222\r\nProxy-Authorization: Basic dXNlcjpwYXNz\r\n\r\n").await;
        s.write_all(b"HTTP/1.1 200 OK\r\nX-Proxy: 1\r\n\r\nSSH-2.0-test\r\n")
            .await
            .unwrap();
    });
    let mut stream = proxy::connect(&proxy, Some(&password()), "2001:db8::1", 62222, 2)
        .await
        .unwrap();
    let mut banner = String::new();
    stream.read_to_string(&mut banner).await.unwrap();
    assert_eq!(banner, "SSH-2.0-test\r\n");
    responder.await.unwrap();
}

#[tokio::test]
async fn socks_password_and_ipv4_connect_denial() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut proxy = profile(&listener, "socks5").proxy.unwrap();
    proxy.credential_id = Some("pc".into());
    let responder = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        expect_bytes(&mut s, &[5, 2, 0, 2]).await;
        s.write_all(&[5, 2]).await.unwrap();
        expect_bytes(&mut s, b"\x01\x04user\x04pass").await;
        s.write_all(&[1, 0]).await.unwrap();
        expect_bytes(&mut s, &[5, 1, 0, 1, 192, 0, 2, 1, 0x08, 0xae]).await;
        s.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
    });
    let error = proxy::connect(&proxy, Some(&password()), "192.0.2.1", 2222, 2)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "ssh_proxy_connect_failed");
    assert!(!error.to_string().contains("pass"));
    responder.await.unwrap();
}

#[tokio::test]
async fn stalled_proxy_is_bounded_by_connect_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = profile(&listener, "socks5").proxy.unwrap();
    let error = proxy::connect(&proxy, None, "target", 22, 1)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "ssh_proxy_timeout");
}

#[tokio::test]
async fn proxy_auth_and_malformed_http_responses_fail_without_echoing_headers() {
    for (reply, code) in [
        (
            "HTTP/1.1 407 Auth\r\nX: sensitive\r\n\r\n".to_string(),
            "ssh_proxy_auth_failed",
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
        let proxy = profile(&listener, "http").proxy.unwrap();
        let responder = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            expect_bytes(
                &mut s,
                b"CONNECT target:22 HTTP/1.1\r\nHost: target:22\r\n\r\n",
            )
            .await;
            s.write_all(reply.as_bytes()).await.unwrap();
        });
        let error = proxy::connect(&proxy, None, "target", 22, 2)
            .await
            .unwrap_err();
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
async fn imported_proxy_needs_local_approval_before_reading_a_password() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, _) = test_support::headless_host();
    let state = app.state();
    let mut p = profile(&listener, "http");
    crate::commands::profile::create_credential(state, password()).unwrap();
    p.proxy.as_mut().unwrap().credential_id = Some("pc".into());
    let import = |p: &Profile| {
        let mut item = json!(p);
        item["proxy_confirmed"] = json!(true);
        crate::sync::config::merge_import(
            &state.db,
            state.secret_store.as_ref(),
            &state.data_dir,
            &json!({"profiles":[item]}),
        )
        .unwrap();
    };
    let load = || {
        let saved = crate::db::profile::get(&state.db, "test").unwrap();
        bastion::load_route(state, &saved).map(|route| route.proxy_credential.is_some())
    };
    import(&p);
    assert_eq!(load().unwrap_err().code(), "ssh_proxy_review_required");
    let mut legacy = json!(p);
    legacy.as_object_mut().unwrap().remove("proxy");
    crate::commands::profile::update_profile(state, serde_json::from_value(legacy).unwrap())
        .unwrap();
    assert_eq!(load().unwrap_err().code(), "ssh_proxy_review_required");
    crate::commands::profile::update_profile(state, serde_json::from_value(json!(p)).unwrap())
        .unwrap();
    assert!(load().unwrap());
    p.name = "renamed".into();
    import(&p);
    assert!(load().unwrap());
    let approved = p.clone();
    p.proxy.as_mut().unwrap().host = "new-proxy.invalid".into();
    import(&p);
    assert_eq!(load().unwrap_err().code(), "ssh_proxy_review_required");
    crate::db::profile::update(&state.db, &p).unwrap();
    assert!(load().unwrap());
    assert!(bastion::load_route(state, &approved).is_err());
    p.proxy.as_mut().unwrap().credential_id = None;
    import(&p);
    assert!(!load().unwrap());
}

#[tokio::test]
async fn proxy_must_not_reuse_an_ssh_login_on_the_same_route() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (app, _) = test_support::headless_host();
    let db = &app.state().db;
    let mut entry = profile(&listener, "socks5");
    entry.proxy.as_mut().unwrap().credential_id = Some("ssh".into());
    assert_eq!(
        crate::db::profile::insert(db, &entry).unwrap_err().code(),
        "ssh_proxy_login_credential"
    );
    entry.credential_id = "jump".into();
    crate::db::profile::insert(db, &entry).unwrap();
    let mut leaf = profile(&listener, "http");
    leaf.id = "leaf".into();
    leaf.proxy = None;
    leaf.bastion_profile_id = Some(entry.id);
    assert_eq!(
        bastion::resolve_chain(db, &leaf).unwrap_err().code(),
        "ssh_proxy_login_credential"
    );
    leaf.credential_id = "other".into();
    assert_eq!(bastion::resolve_chain(db, &leaf).unwrap().len(), 1);
}

#[tokio::test]
async fn validate_route_and_load_only_the_first_hops_password() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut entry = profile(&listener, "http");
    let mut leaf = entry.clone();
    leaf.id = "leaf".into();
    leaf.bastion_profile_id = Some(entry.id.clone());
    assert_eq!(
        proxy::validate(&leaf).unwrap_err().code(),
        "ssh_proxy_bastion_conflict"
    );
    leaf.proxy = None;
    let (app, _) = test_support::headless_host();
    let state = app.state();
    let db = &state.db;
    for bad in [
        "user:pass@proxy",
        "socks5://proxy",
        "a\r\nX: b",
        "proxy:80",
        "",
    ] {
        let mut bad_entry = entry.clone();
        bad_entry.proxy.as_mut().unwrap().host = bad.into();
        assert!(crate::db::profile::insert(db, &bad_entry).is_err());
        bad_entry = entry.clone();
        bad_entry.host = bad.into();
        assert!(crate::db::profile::insert(db, &bad_entry).is_err());
    }
    entry.credential_id = test_support::echo_ssh_credential().id;
    entry.proxy.as_mut().unwrap().credential_id = Some("pc".into());
    crate::db::profile::insert(db, &entry).unwrap();
    crate::db::credential::insert(db, &test_support::echo_ssh_credential()).unwrap();
    let load = || bastion::load_route(&state, &leaf);
    assert_eq!(load().err().unwrap().code(), "ssh_proxy_credential_invalid");
    let mut cred = password();
    crate::db::credential::insert(db, &cred).unwrap();
    assert_eq!(load().err().unwrap().code(), "ssh_proxy_credential_invalid");
    state
        .secret_store
        .set(&crate::secret::cred_secret_key("pc"), "pass")
        .unwrap();
    let route = load().unwrap();
    assert_eq!(route.hops[0].0.id, entry.id);
    assert_eq!(
        route.proxy_credential.unwrap().secret.as_deref(),
        Some("pass")
    );
    // Metadata can be replaced by a sync that withheld its password.
    state
        .secret_store
        .set(
            &crate::secret::cred_secret_key("pc"),
            test_support::echo_ssh_credential()
                .secret
                .as_deref()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(load().err().unwrap().code(), "ssh_proxy_credential_invalid");
    state
        .secret_store
        .set(&crate::secret::cred_secret_key("pc"), "pass")
        .unwrap();
    cred.credential_type = CredentialType::Key;
    crate::db::credential::update(db, &cred).unwrap();
    assert_eq!(load().err().unwrap().code(), "ssh_proxy_credential_invalid");
}
