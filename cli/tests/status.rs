// dirs::home_dir follows HOME on Unix. Windows uses the account profile directory.
#![cfg(any(macos, linux))]

use serde_json::Value;
use std::process::Command;

#[tokio::test]
async fn stale_endpoints_are_quiet_for_status_but_still_reported_by_mcp() {
    use rssh_core::mcp_control::{self, native_transport, ControlDescriptor};
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};

    let home = tempfile::tempdir().unwrap();
    let data = home.path().join(".rssh");
    let descriptor = || {
        let instance_id = uuid::Uuid::new_v4().to_string();
        ControlDescriptor {
            version: mcp_control::CONTROL_VERSION,
            endpoint: native_transport().endpoint(&instance_id).unwrap(),
            instance_id,
            pid: std::process::id(),
            host: "desktop".into(),
        }
    };
    let missing = descriptor();
    let refused = descriptor();
    drop(native_transport().bind(&missing.endpoint).await.unwrap());
    // Simulate a crashed host that left a socket on disk without a listener.
    drop(UnixListener::bind(&refused.endpoint).unwrap());
    std::fs::set_permissions(&refused.endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    mcp_control::publish_descriptor(&data, &missing).unwrap();
    mcp_control::publish_descriptor(&data, &refused).unwrap();

    let run = |args: [&str; 2]| {
        let output = Command::new(env!("CARGO_BIN_EXE_rssh-cli"))
            .env("HOME", home.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["error"]["code"], "mcp_target_not_found");
        value
    };
    let status = run(["status", "--json"]);
    let mcp = run(["mcp", "status"]);
    std::fs::remove_file(&refused.endpoint).unwrap();
    assert_eq!(mcp["warnings"].as_array().unwrap().len(), 2);
    assert!(status.get("ignored_instances").is_none(), "{status}");
    assert_eq!(
        mcp_control::read_descriptors(&data)
            .unwrap()
            .descriptors
            .len(),
        2
    );

    std::fs::write(mcp_control::descriptor_dir(&data).join("bad.json"), "{").unwrap();
    assert_eq!(run(["status", "--json"])["ignored_instances"], 1);
}

#[test]
fn status_without_a_host_reports_json_errors_without_creating_a_database() {
    let home = tempfile::tempdir().unwrap();
    for (args, code) in [
        (vec!["status", "--json"], "mcp_target_not_found"),
        (
            vec![
                "status",
                "--json",
                "--instance",
                "ssh://user:private@example.org",
            ],
            "invalid_arguments",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_rssh-cli"))
            .env("HOME", home.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["error"]["code"], code);
        assert!(!value.to_string().contains("private"));
        assert!(output.stderr.is_empty());
    }
    let output = Command::new(env!("CARGO_BIN_EXE_rssh-cli"))
        .env("HOME", home.path())
        .args(["status", "--instance", "private"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.contains("status --help"));
    assert!(!message.contains("private"));
    assert!(!home.path().join(".rssh").exists());
}
