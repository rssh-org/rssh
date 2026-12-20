//! 把 Profile + bastion 链 + 凭证编进 `Command::new("ssh")`。
//!
//! `cmd_open_ssh` 与 `cmd_open_fwd` 之前各自独立写了 ~85 行相同的"建链 +
//! 写入 -i / -o IdentityFile + -p"逻辑。提到这里走一份。

use std::io::Write;
use std::process::Command;

use rssh_core::error::{AppError, AppResult};
use rssh_core::models::{Credential, CredentialType, Profile, SshRoute};
use serde::{Deserialize, Serialize};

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
    let entry = chain.first().unwrap_or(profile).route.clone();
    let via_proxy = entry.proxy().is_some();
    let mut key_files = Vec::new();
    let mut jumps = Vec::new();
    let mut hops = Vec::new();
    for hop in chain {
        let c = load_cred_secrets(
            conn,
            rssh_core::db::credential::get(conn, &hop.credential_id)?,
        )?;
        let key = c
            .secret
            .as_deref()
            .filter(|_| c.credential_type == CredentialType::Key)
            .map(|pem| write_temp_key(conn, pem))
            .transpose()?;
        if via_proxy {
            jumps.push(Jump {
                host: hop.host,
                port: hop.port,
                username: c.username,
                key: key.as_ref().map(|f| f.path().to_owned()),
            });
        } else {
            if let Some(f) = &key {
                cmd.arg("-o")
                    .arg(format!("IdentityFile={}", f.path().display()));
            }
            let mut address = format!("{}@{}", c.username, hop.host);
            if hop.port != 22 {
                address.push_str(&format!(":{}", hop.port));
            }
            hops.push(address);
        }
        // Only the outer CLI owns key files. OpenSSH can kill a bridge on disconnect.
        key_files.extend(key);
    }
    if !hops.is_empty() {
        cmd.arg("-J").arg(hops.join(","));
    }

    cmd.arg("-l").arg(&leaf_cred.username);
    if leaf_cred.credential_type == CredentialType::Key {
        if let Some(ref secret) = leaf_cred.secret {
            let f = write_temp_key(conn, secret)?;
            cmd.arg("-i").arg(f.path());
            key_files.push(f);
        }
    }

    if via_proxy {
        let timeout = rssh_core::db::settings::get(conn, "connect_timeout")?
            .and_then(|s| s.parse().ok())
            .unwrap_or(rssh_core::ssh::client::DEFAULT_CONNECT_TIMEOUT);
        configure_proxy(
            cmd,
            &ProxyRoute {
                proxy: entry,
                timeout,
                jumps,
                host: profile.host.clone(),
                port: profile.port,
            },
        )?;
    } else if profile.port != 22 {
        cmd.arg("-p").arg(profile.port.to_string());
    }

    Ok(key_files)
}

// OpenSSH -J cannot apply ProxyCommand to the first jump. Pass one snapshot
// of the validated route through ssh -W. Private keys stay in their temp files.
#[derive(Serialize, Deserialize)]
struct ProxyRoute {
    proxy: SshRoute,
    timeout: u64,
    host: String,
    port: u16,
    jumps: Vec<Jump>,
}

#[derive(Serialize, Deserialize)]
struct Jump {
    host: String,
    port: u16,
    username: String,
    key: Option<std::path::PathBuf>,
}

const ROUTE: &str = "RSSH_PROXY_ROUTE";

fn configure_proxy(cmd: &mut Command, route: &ProxyRoute) -> AppResult<()> {
    // OpenSSH runs the command in a shell. Never interpolate profile data.
    let exe = std::env::current_exe()?;
    #[cfg(any(linux, macos, android, ios, ohos))]
    let program = {
        cmd.env("RSSH_PROXY_BIN", exe);
        r#""$RSSH_PROXY_BIN""#
    };
    #[cfg(windows)]
    let program = format!(r#""{}""#, exe.display().to_string().replace('%', "%%"));
    // Outer processes may be waiting for interactive SSH authentication on a jump.
    if route.jumps.is_empty() {
        cmd.arg("-o")
            .arg(format!("ConnectTimeout={}", route.timeout));
    }
    // Do not let an existing direct ControlMaster bypass the proxy. Check
    // the host key against exactly the endpoint the bridge will dial.
    let snapshot = serde_json::to_string(route)
        .map_err(|e| AppError::other("serde_failed", serde_json::json!({"err": e.to_string()})))?;
    cmd.env(ROUTE, snapshot)
        .arg("-p")
        .arg(route.port.to_string())
        .args([
            "-o",
            "ControlPath=none",
            "-o",
            "CanonicalizeHostname=no",
            "-o",
            "HostName=%h",
        ])
        .arg("-o")
        .arg(format!("ProxyCommand={program} ssh-proxy"));
    Ok(())
}

pub fn run_proxy() -> AppResult<()> {
    let mut route = std::env::var(ROUTE)
        .ok()
        .and_then(|value| serde_json::from_str::<ProxyRoute>(&value).ok())
        .filter(|route| matches!(route.proxy, SshRoute::Socks5 { .. } | SshRoute::Http { .. }))
        .ok_or_else(|| AppError::config("ssh_proxy_invalid", serde_json::json!({})))?;
    if let Some(jump) = route.jumps.pop() {
        let target = format!("[{}]:{}", route.host, route.port);
        route.host = jump.host;
        route.port = jump.port;
        let mut cmd = Command::new("ssh");
        cmd.arg("-l").arg(jump.username);
        if let Some(key) = jump.key {
            cmd.arg("-i").arg(key);
        }
        configure_proxy(&mut cmd, &route)?;
        cmd.arg("-W").arg(target).arg("--").arg(route.host);
        #[cfg(any(linux, macos, android, ios, ohos))]
        {
            use std::os::unix::process::CommandExt;
            return Err(cmd.exec().into());
        }
        #[cfg(windows)]
        std::process::exit(cmd.status()?.code().unwrap_or(1));
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let stream =
            rssh_core::ssh::proxy::connect(&route.proxy, &route.host, route.port, route.timeout)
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
    // Tokio's blocking stdin read cannot be cancelled on remote disconnect.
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
fn write_temp_key(conn: &CliCtx, pem: &str) -> AppResult<tempfile::NamedTempFile> {
    let dir = secure_key_tmpdir(conn)?;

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
fn secure_key_tmpdir(conn: &CliCtx) -> AppResult<std::path::PathBuf> {
    let dir = conn.data_dir.join("tmp");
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
    fn profile_and_forward_open_keep_plain_jumps_and_proxy_only_the_first_hop() {
        let dir = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Db::open(dir.path()).unwrap());
        let store = rssh_core::secret::open_with_keyring(db.clone(), dir.path(), None)
            .unwrap()
            .store;
        let conn = CliCtx {
            db,
            data_dir: dir.path().into(),
            secret_store: store.into(),
        };
        db::settings::set(&conn, "connect_timeout", "13").unwrap();
        let login = Credential {
            id: "login".into(),
            name: "login".into(),
            username: "alice".into(),
            credential_type: CredentialType::Agent,
            secret: None,
            save_to_remote: false,
        };
        db::credential::insert(&conn, &login).unwrap();
        let mut entry: Profile = serde_json::from_value(json!({
            "id":"entry", "name":"entry", "host":"entry.invalid", "port":2200, "credential_id":"login",
            "route":{"kind":"direct"},
        })).unwrap();
        db::profile::insert(&conn, &entry).unwrap();
        let mut target = entry.clone();
        target.id = "target".into();
        target.host = "target.invalid".into();
        target.route = SshRoute::Bastion {
            profile_id: entry.id.clone(),
        };
        let args = |p: &Profile| {
            let mut cmd = Command::new("ssh");
            build_ssh_command(&mut cmd, &conn, p, &login).unwrap();
            cmd.get_args()
                .map(|s| s.to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(args(&entry), ["-l", "alice", "-p", "2200"]);
        assert_eq!(
            args(&target),
            [
                "-J",
                "alice@entry.invalid:2200",
                "-l",
                "alice",
                "-p",
                "2200"
            ]
        );

        entry.route = SshRoute::Socks5 {
            host: "proxy.invalid".into(),
            port: 1080,
        };
        let proxied = args(&entry);
        assert!(proxied
            .iter()
            .any(|a| a.starts_with("ProxyCommand=") && a.ends_with(" ssh-proxy")));
        assert!(proxied.iter().any(|a| a == "ControlPath=none"));
        assert!(proxied.iter().any(|a| a == "ConnectTimeout=13"));

        let key = Credential {
            id: "key".into(),
            name: "key".into(),
            credential_type: CredentialType::Key,
            secret: Some("synthetic-private-key".into()),
            ..login.clone()
        };
        crate::helpers::upsert_cred_with_secrets(&conn, &key).unwrap();
        entry.credential_id = key.id.clone();
        db::profile::update(&conn, &entry).unwrap();
        let mut cmd = Command::new("ssh");
        let files = build_ssh_command(&mut cmd, &conn, &target, &login).unwrap();
        assert!(!cmd
            .get_args()
            .any(|a| a == "-J" || a == "-i" || a.to_string_lossy().contains(".invalid")));
        let (_, route) = cmd
            .get_envs()
            .find(|(name, _)| *name == "RSSH_PROXY_ROUTE")
            .unwrap();
        let route = route.unwrap().to_str().unwrap();
        assert!(!route.contains("synthetic-private-key"));
        let route: serde_json::Value = serde_json::from_str(route).unwrap();
        assert_eq!(route["proxy"], json!(entry.route));
        assert_eq!(route["host"], "target.invalid");
        assert_eq!(route["jumps"][0]["host"], "entry.invalid");
        assert_eq!(route["jumps"][0]["key"], files[0].path().to_str().unwrap());
        let path = files[0].path().to_owned();
        assert!(path.is_file() && path.starts_with(dir.path()));
        drop(files);
        assert!(!path.exists());
    }
}
