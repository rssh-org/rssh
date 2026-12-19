// dirs::home_dir follows HOME on Unix. Windows uses the account profile directory.
#![cfg(any(macos, linux))]

use serde_json::Value;
use std::process::Command;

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
