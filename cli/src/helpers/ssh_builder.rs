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
    let proxied = chain.first().unwrap_or(profile).proxy.is_some();
    let mut key_files = Vec::new();
    let mut hops = Vec::with_capacity(chain.len());
    for (i, hop) in chain.iter().enumerate() {
        let mut cred = rssh_core::db::credential::get(conn, &hop.credential_id)?;
        if cred.credential_type == CredentialType::Key {
            cred = load_cred_secrets(conn, cred)?;
        }
        let key = cred
            .secret
            .as_deref()
            .map(|pem| write_temp_key(conn, pem))
            .transpose()?;
        if proxied {
            // OpenSSH can kill its ProxyCommand with SIGHUP. Only the outer
            // CLI owns the key files. Overwrite even keyless hops so they
            // cannot inherit another command's identity from the environment.
            let name = key.as_ref().and_then(|f| f.path().file_name()?.to_str());
            cmd.env(
                format!("RSSH_PROXY_HOP_{i}"),
                json!([hop.id, hop.credential_id, name]).to_string(),
            );
        } else {
            if let Some(file) = &key {
                cmd.arg("-o")
                    .arg(format!("IdentityFile={}", file.path().display()));
            }
            let mut address = format!("{}@{}", cred.username, hop.host);
            if hop.port != 22 {
                address.push_str(&format!(":{}", hop.port));
            }
            hops.push(address);
        }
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
    if proxied {
        configure_proxy(cmd, conn, profile, chain.len())?;
    } else if profile.port != 22 {
        cmd.arg("-p").arg(profile.port.to_string());
    }
    Ok(key_files)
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
    conn: &CliCtx,
    profile: &Profile,
    hops: usize,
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
    // An outer ssh waits for the inner hop's interactive authentication.
    if hops == 0 {
        cmd.arg("-o")
            .arg(format!("ConnectTimeout={}", connect_timeout(conn)?));
    }
    // Match the host-key lookup to the exact endpoint the helper dials,
    // even if ~/.ssh/config contains a HostName or Port override.
    cmd.arg("-p")
        .arg(profile.port.to_string())
        .env(PROXY_PROFILE, &profile.id)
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
        let slot = format!("RSSH_PROXY_HOP_{}", hops - 1);
        let value = std::env::var(&slot).map_err(|_| invalid())?;
        let (id, credential_id, name): (String, String, Option<String>) =
            serde_json::from_str(&value).map_err(|_| invalid())?;
        if hop.id != id || hop.credential_id != credential_id {
            return Err(invalid());
        }
        let cred = rssh_core::db::credential::get(conn, &credential_id)?;
        let mut cmd = Command::new("ssh");
        cmd.env_remove(slot).arg("-l").arg(cred.username);
        if let Some(name) = name {
            if cred.credential_type != CredentialType::Key
                || !name.starts_with("rssh-key-")
                || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            {
                return Err(invalid());
            }
            cmd.arg("-i").arg(conn.data_dir.join("tmp").join(name));
        }
        configure_proxy(&mut cmd, conn, &hop, hops - 1)?;
        cmd.arg("-W")
            .arg(authority(&target))
            .arg("--")
            .arg(hop.host);
        #[cfg(any(linux, macos, android, ios, ohos))]
        {
            use std::os::unix::process::CommandExt;
            return Err(cmd.exec().into());
        }
        #[cfg(windows)]
        std::process::exit(cmd.status()?.code().unwrap_or(1));
    }

    let proxy = target.proxy.as_ref().ok_or_else(invalid)?;
    let credential = if proxy.credential_id.is_some() {
        proxy::load_credential(conn, conn.secret_store().as_ref(), &target)?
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
        db::credential::insert(&conn, &cred).unwrap();
        let mut leaf = profile.clone();
        leaf.id = "target".into();
        leaf.bastion_profile_id = Some(profile.id.clone());
        assert!(build_ssh_command(&mut Command::new("ssh"), &conn, &leaf, &cred).is_err());
        leaf.proxy = None;
        let via_bastion = args(&leaf);
        assert!(via_bastion
            .iter()
            .any(|a| a.starts_with("ProxyCommand=") && a.ends_with(" ssh-proxy 1")));
        assert!(!via_bastion.iter().any(|a| a == "-J"));
        assert!(!via_bastion.iter().any(|a| a.starts_with("ConnectTimeout=")));

        profile.proxy = None;
        db::profile::update(&conn, &profile).unwrap();
        assert_eq!(
            args(&leaf),
            [
                "-J",
                "alice@target.invalid:2200",
                "-l",
                "alice",
                "-p",
                "2200"
            ]
        );
    }

    #[test]
    fn proxied_jump_keys_belong_to_the_outer_command() {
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
        let mut jump: Profile = serde_json::from_value(json!({
            "id": "entry", "name": "entry", "host": "first.example", "port": 22,
            "credential_id": "key", "proxy": {"kind": "http", "host": "proxy", "port": 8080},
        }))
        .unwrap();
        let key = Credential {
            id: "key".into(),
            name: "key".into(),
            username: "alice".into(),
            credential_type: CredentialType::Key,
            secret: Some("synthetic-private-key".into()),
            save_to_remote: false,
        };
        let agent = Credential {
            id: "agent".into(),
            name: "agent".into(),
            credential_type: CredentialType::Agent,
            secret: None,
            ..key.clone()
        };
        crate::helpers::upsert_cred_with_secrets(&conn, &key).unwrap();
        db::credential::insert(&conn, &agent).unwrap();
        db::profile::insert(&conn, &jump).unwrap();
        jump.proxy = None;
        jump.bastion_profile_id = Some(jump.id.clone());
        jump.id = "second".into();
        jump.name = "second".into();
        jump.credential_id = agent.id.clone();
        db::profile::insert(&conn, &jump).unwrap();
        let mut target = jump.clone();
        target.id = "target".into();
        target.bastion_profile_id = Some(jump.id);
        let mut cmd = Command::new("ssh");
        cmd.env("RSSH_PROXY_HOP_1", "unrelated-file");
        let keys = build_ssh_command(&mut cmd, &conn, &target, &agent).unwrap();
        assert_eq!(keys.len(), 1);
        let path = keys[0].path().to_owned();
        assert!(path.starts_with(dir.path()));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "synthetic-private-key\n"
        );
        assert!(!cmd.get_args().any(|a| a == "-i"));
        let slot = |key: &str| {
            let (_, value) = cmd.get_envs().find(|(k, _)| *k == key).unwrap();
            serde_json::from_str::<serde_json::Value>(value.unwrap().to_str().unwrap()).unwrap()
        };
        assert_eq!(
            slot("RSSH_PROXY_HOP_0"),
            json!(["entry", "key", path.file_name().unwrap().to_str().unwrap()])
        );
        assert_eq!(slot("RSSH_PROXY_HOP_1"), json!(["second", "agent", null]));
        drop(keys);
        assert!(!path.exists());
    }
}
