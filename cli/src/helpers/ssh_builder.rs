//! 把 Profile + bastion 链 + 凭证编进 `Command::new("ssh")`。
//!
//! `cmd_open_ssh` 与 `cmd_open_fwd` 之前各自独立写了 ~85 行相同的"建链 +
//! 写入 -i / -o IdentityFile + -p"逻辑。提到这里走一份。

use std::io::Write;
use std::process::Command;

use rssh_core::error::{AppError, AppResult};
use rssh_core::models::{Credential, CredentialType, Profile};
use rssh_core::ssh::proxy;
use serde_json::json;

use super::cred::load_cred_secrets;
use crate::ctx::CliCtx;

/// 把 profile（含可选 bastion 链）和 leaf 凭证写进 `cmd`，返回必须挂在 `cmd`
/// 之外、活到 ssh 退出的临时 key 文件列表（caller 必须持有，否则 file 提前 drop
/// = 删，OpenSSH 读不到）。
///
/// 不包含 `forward` 标志（-L/-R/-D）和 `-N` —— 这些由 caller（`cmd_open_fwd`）追加。
/// 也不追加目标 host —— caller 决定带不带 init_command + `-t` 形态。
pub fn build_ssh_command(
    cmd: &mut Command,
    conn: &CliCtx,
    profile: &Profile,
    leaf_cred: &Credential,
) -> AppResult<Vec<tempfile::NamedTempFile>> {
    let chain = rssh_core::bastion::resolve_chain(conn, profile)?;
    let mut key_files: Vec<tempfile::NamedTempFile> = Vec::new();

    let proxied = chain.first().unwrap_or(profile).proxy.is_some();
    if !proxied && !chain.is_empty() {
        let mut hops: Vec<String> = Vec::with_capacity(chain.len());
        for hop in &chain {
            // Profile.credential_id 是必填（add/edit 入口强制），跳板机也不例外。
            // 找不到 cred = DB 数据不一致，显式报错而不是降级到"无 user@"。
            let c = load_cred_secrets(
                conn,
                rssh_core::db::credential::get(conn, &hop.credential_id)?,
            )?;
            let mut s = String::new();
            s.push_str(&c.username);
            s.push('@');
            if c.credential_type == CredentialType::Key {
                if let Some(ref secret) = c.secret {
                    let f = write_temp_key(secret)?;
                    cmd.arg("-o")
                        .arg(format!("IdentityFile={}", f.path().display()));
                    key_files.push(f);
                }
            }
            s.push_str(&hop.host);
            if hop.port != 22 {
                s = format!("{}:{}", s, hop.port);
            }
            hops.push(s);
        }
        cmd.arg("-J").arg(hops.join(","));
    }

    configure_target(
        cmd,
        conn,
        profile,
        leaf_cred,
        proxied.then_some(chain.len()),
        &mut key_files,
    )?;
    Ok(key_files)
}

fn configure_target(
    cmd: &mut Command,
    conn: &CliCtx,
    profile: &Profile,
    leaf_cred: &Credential,
    proxy_hops: Option<usize>,
    key_files: &mut Vec<tempfile::NamedTempFile>,
) -> AppResult<()> {
    if let Some(hops) = proxy_hops {
        configure_proxy(cmd, profile, hops, connect_timeout(conn)?)?;
    }
    cmd.arg("-l").arg(&leaf_cred.username);
    if leaf_cred.credential_type == CredentialType::Key {
        if let Some(ref secret) = leaf_cred.secret {
            let f = write_temp_key(secret)?;
            cmd.arg("-i").arg(f.path());
            key_files.push(f);
        }
    }

    if profile.port != 22 || proxy_hops.is_some() {
        cmd.arg("-p").arg(profile.port.to_string());
    }

    Ok(())
}

const PROXY_PROFILE: &str = "RSSH_PROXY_PROFILE";
const PROXY_ENDPOINT: &str = "RSSH_PROXY_ENDPOINT";

fn authority(profile: &Profile) -> String {
    format!("[{}]:{}", profile.host, profile.port)
}

fn connect_timeout(conn: &CliCtx) -> AppResult<u64> {
    Ok(rssh_core::db::settings::get(conn, "connect_timeout")?
        .and_then(|v| v.parse().ok())
        .unwrap_or(rssh_core::ssh::client::DEFAULT_CONNECT_TIMEOUT))
}

fn configure_proxy(
    cmd: &mut Command,
    profile: &Profile,
    hops: usize,
    timeout: u64,
) -> AppResult<()> {
    // OpenSSH passes ProxyCommand to a shell. Never interpolate profile data
    // or a password. A pre-existing direct ControlMaster must not bypass it.
    let exe = std::env::current_exe()?;
    #[cfg(any(linux, macos, android, ios, ohos))]
    let program = {
        cmd.env("RSSH_PROXY_BIN", exe);
        r#""$RSSH_PROXY_BIN""#
    };
    #[cfg(windows)]
    let program = format!(r#""{}""#, exe.display().to_string().replace('%', "%%"));
    // Match the host-key lookup to the exact endpoint the helper dials,
    // even if ~/.ssh/config contains a HostName or Port override.
    cmd.env(PROXY_PROFILE, &profile.id)
        .env(PROXY_ENDPOINT, authority(profile))
        .args([
            "-o",
            "ControlPath=none",
            "-o",
            "CanonicalizeHostname=no",
            "-o",
            "HostName=%h",
        ])
        .arg("-o")
        .arg(format!("ConnectTimeout={timeout}"))
        .arg("-o")
        .arg(format!("ProxyCommand={program} ssh-proxy {hops}"));
    Ok(())
}

/// OpenSSH -J cannot attach a ProxyCommand to the first jump. Reproduce
/// its ssh -W chain one hop at a time, keeping host-key checks and user
/// authentication in OpenSSH. A changed/deleted route must fail closed.
pub fn run_proxy(conn: &CliCtx, hops: usize) -> AppResult<()> {
    let invalid = || AppError::config("ssh_proxy_invalid", json!({}));
    let id = std::env::var(PROXY_PROFILE).map_err(|_| invalid())?;
    let target = rssh_core::db::profile::get(conn, &id)?;
    proxy::validate(&target)?;
    if hops > rssh_core::bastion::MAX_HOPS
        || std::env::var(PROXY_ENDPOINT) != Ok(authority(&target))
    {
        return Err(invalid());
    }
    if hops > 0 {
        let hop_id = target.bastion_profile_id.as_deref().ok_or_else(invalid)?;
        let hop = rssh_core::db::profile::get(conn, hop_id)?;
        let cred = load_cred_secrets(
            conn,
            rssh_core::db::credential::get(conn, &hop.credential_id)?,
        )?;
        let mut cmd = Command::new("ssh");
        let mut key_files = Vec::new();
        configure_target(&mut cmd, conn, &hop, &cred, Some(hops - 1), &mut key_files)?;
        let status = cmd
            .arg("-W")
            .arg(authority(&target))
            .arg("--")
            .arg(hop.host)
            .status()?;
        drop(key_files);
        std::process::exit(status.code().unwrap_or(1));
    }

    let proxy = target.proxy.as_ref().ok_or_else(invalid)?;
    let credential = if proxy.credential_id.is_some() {
        proxy::load_credential(conn, conn.secret_store().as_ref(), proxy)?
    } else {
        None
    };
    let timeout = connect_timeout(conn)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let stream = proxy::connect(
            proxy,
            credential.as_ref(),
            &target.host,
            target.port,
            timeout,
        )
        .await?;
        let (mut reader, mut writer) = tokio::io::split(stream);
        let mut input = tokio::io::stdin();
        let mut output = tokio::io::stdout();
        tokio::select! {
            result = tokio::io::copy(&mut input, &mut writer) => result?,
            result = tokio::io::copy(&mut reader, &mut output) => result?,
        };
        Ok(())
    });
    // Tokio stdin uses an uncancellable blocking read. Do not wait for it
    // after a server disconnect while OpenSSH is still holding the pipe.
    runtime.shutdown_background();
    result
}

/// Write a PEM to a temp file with 0600 perms (Unix) in a user-private dir.
/// Caller must hold the returned `NamedTempFile` until ssh exits — drop =
/// delete.
///
/// Two changes vs. the obvious `NamedTempFile::new()` + chmod sequence:
///
/// 1. **Atomic 0600**: `Builder::permissions(0o600)` passes the mode to the
///    OS `open(2)` call, so the file is born 0600. The old "create then
///    chmod" leaked a window where the PEM bytes existed on disk at 0644
///    (default umask). Short window, but reproducible on every `rssh profile open`,
///    and `/tmp` is world-traversable on shared hosts / CI runners.
///
/// 2. **User-private dir** instead of `/tmp`: even with 0600 on the file,
///    the directory listing on `/tmp` exposes filenames; we also can't
///    enumerate other users' temp keys from a 0700 dir. Mirrors the
///    `secret/master_key.rs` "atomic create with mode" pattern.
pub fn write_temp_key(pem: &str) -> AppResult<tempfile::NamedTempFile> {
    let dir = secure_key_tmpdir()?;

    let mut builder = tempfile::Builder::new();
    builder.prefix("rssh-key-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o600));
    }

    let mut f = builder.tempfile_in(&dir)?;
    f.write_all(pem.as_bytes())?;
    if !pem.ends_with('\n') {
        f.write_all(b"\n")?;
    }
    f.flush()?;
    Ok(f)
}

/// `~/.rssh/tmp/`, ensured to exist with 0700 (Unix). We set perms each
/// call rather than only on first-create — defends against a user who
/// chmodded the dir to 0755 thinking it was harmless.
fn secure_key_tmpdir() -> AppResult<std::path::PathBuf> {
    let mut dir = rssh_core::db::data_dir()?;
    dir.push("tmp");
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rssh_core::db::{self, Db};
    use serde_json::json;

    #[test]
    fn profile_and_forward_commands_use_proxy_only_on_the_outermost_hop() {
        let dir = tempfile::tempdir().unwrap();
        let conn = CliCtx {
            db: Db::open(dir.path()).unwrap().into(),
            data_dir: dir.path().into(),
            secret_store: Default::default(),
        };
        let cred = Credential {
            id: "leaf".into(),
            name: "leaf".into(),
            username: "alice".into(),
            credential_type: CredentialType::Password,
            secret: Some("secret".into()),
            save_to_remote: false,
        };
        let mut profile: Profile = serde_json::from_value(json!({
            "id": "id$(echo injected)", "name": "test", "host": "target.invalid",
            "port": 2200, "credential_id": "leaf",
        }))
        .unwrap();
        let args = |p: &Profile| {
            let mut cmd = Command::new("ssh");
            build_ssh_command(&mut cmd, &conn, p, &cred).unwrap();
            cmd.get_args()
                .map(|a| a.to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(args(&profile), ["-l", "alice", "-p", "2200"]);
        db::settings::set(&conn, "connect_timeout", "13").unwrap();
        profile.proxy = Some(
            serde_json::from_value(json!({
                "kind": "socks5", "host": "proxy.invalid", "port": 10808,
            }))
            .unwrap(),
        );
        let proxied = args(&profile);
        assert!(proxied
            .iter()
            .any(|a| a.starts_with("ProxyCommand=") && a.ends_with(" ssh-proxy 0")));
        assert!(proxied.iter().any(|a| a == "ControlPath=none"));
        assert!(proxied.iter().any(|a| a == "ConnectTimeout=13"));
        assert!(!proxied.iter().any(|a| a.contains("injected")
            || a.contains("secret")
            || a.contains("proxy.invalid")));

        db::profile::insert(&conn, &profile).unwrap();
        let mut leaf = profile.clone();
        leaf.id = "target".into();
        leaf.bastion_profile_id = Some(profile.id);
        assert!(build_ssh_command(&mut Command::new("ssh"), &conn, &leaf, &cred).is_err());
        leaf.proxy = None;
        let via_bastion = args(&leaf);
        assert!(via_bastion
            .iter()
            .any(|a| a.starts_with("ProxyCommand=") && a.ends_with(" ssh-proxy 1")));
        assert!(!via_bastion.iter().any(|a| a == "-J"));
    }
}
