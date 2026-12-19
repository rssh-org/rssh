// HOME isolates the CLI's database on Unix.
#![cfg(any(macos, linux))]

use std::io::Write;
use std::process::{Command, Stdio};

use rssh_core::db::{self, Db};
use rssh_core::models::{Credential, CredentialType};

#[tokio::test]
async fn proxy_bridge_forwards_domains_and_propagates_denial() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let route = serde_json::json!({
        "proxy": {"kind":"http", "host":"127.0.0.1", "port":listener.local_addr().unwrap().port()},
        "host":"ssh.invalid", "port":2222, "timeout":2, "jumps":[],
    });
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let expected = b"CONNECT ssh.invalid:2222 HTTP/1.1\r\nHost: ssh.invalid:2222\r\n\r\n";
        let mut request = vec![0; expected.len()];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(request, expected);
        stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n")
            .await
            .unwrap();
    });
    let output = tokio::task::spawn_blocking(move || {
        let home = tempfile::tempdir().unwrap();
        Command::new(env!("CARGO_BIN_EXE_rssh-cli"))
            .env("HOME", home.path())
            .env("RSSH_PROXY_ROUTE", route.to_string())
            .arg("ssh-proxy")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ssh_proxy_http_status"));
    server.await.unwrap();
}

#[test]
fn profile_add_edit_and_list_preserve_routes_until_explicitly_changed() {
    let home = tempfile::tempdir().unwrap();
    let db = Db::open(&home.path().join(".rssh")).unwrap();
    db::credential::insert(
        &db,
        &Credential {
            id: "login".into(),
            name: "login".into(),
            username: "alice".into(),
            credential_type: CredentialType::Agent,
            secret: None,
            save_to_remote: false,
        },
    )
    .unwrap();
    let run = |args: &[&str], input: &str, success: bool| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rssh-cli"))
            .env("HOME", home.path())
            .arg("profile")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let prompts = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.success(), success, "{prompts}");
        if args == ["add"] {
            assert!(prompts.ends_with("Proxy port [1080]: "));
        }
        String::from_utf8(output.stdout).unwrap()
    };
    let list = || run(&["list"], "", true);
    let edit = |s: &str, ok| run(&["edit", "box"], &format!("\n\n\n\n\n\n{s}\n"), ok);
    run(
        &["add"],
        "box\nbox.invalid\n2201\n1\n\n\nsocks5\nproxy.invalid\n1180\n",
        true,
    );
    assert!(list().contains("via socks5 proxy.invalid:1180"));
    edit("", true);
    edit("unknown", false);
    edit("http\nproxy.invalid\n0", false);
    assert!(list().contains("via socks5 proxy.invalid:1180"));
    edit("http\nother.invalid\n8080", true);
    assert!(list().contains("via http other.invalid:8080"));
    edit("none", true);
    assert_eq!(list().trim(), "box (alice@box.invalid:2201)");

    let mut box_profile = db::profile::list(&db).unwrap().remove(0);
    let mut gateway = box_profile.clone();
    gateway.id = "gateway".into();
    gateway.name = "gateway".into();
    db::profile::insert(&db, &gateway).unwrap();
    box_profile.bastion_profile_id = Some(gateway.id);
    db::profile::update(&db, &box_profile).unwrap();
    let saved = || db::profile::get(&db, &box_profile.id).unwrap();
    edit("", true);
    assert_eq!(saved().bastion_profile_id, box_profile.bastion_profile_id);
    for input in ["y", "y\n", "y\nsocks5", "y\nhttp\nproxy.invalid"] {
        edit(input, false);
        assert_eq!(saved().bastion_profile_id, box_profile.bastion_profile_id);
        assert!(saved().proxy.is_none());
    }
    edit("y\ndirect", true);
    assert!(saved().bastion_profile_id.is_none());
    assert!(saved().proxy.is_none());
    db::profile::update(&db, &box_profile).unwrap();
    edit("y\nsocks5\nproxy.invalid\n", true);
    assert!(saved().bastion_profile_id.is_none());
    assert_eq!(saved().proxy.unwrap().port, 1080);
}
