//! `rssh <profile|credential|forward> edit <name>` —— 交互式修改。

use rssh_core::error::{AppError, AppResult};
use rssh_core::models::CredentialType;

use crate::commands::add::{prompt_forward_rule, prompt_proxy, prompt_terminal_encoding};
use crate::ctx::CliCtx;
use crate::helpers::{
    confirm, die, load_cred_secrets, prompt_default, read_multiline, read_password,
    update_cred_with_secrets,
};

pub fn cmd_edit_profile(conn: &CliCtx, name: &str) -> AppResult<()> {
    let profiles = rssh_core::db::profile::list(conn)?;
    let p = profiles
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
        .unwrap_or_else(|| die(format!("Profile '{name}' not found")));

    let mut updated = p.clone();
    updated.name = prompt_default("Name", &p.name);
    updated.host = prompt_default("Host", &p.host);
    updated.port = prompt_default("Port", &p.port.to_string())
        .parse()
        .unwrap_or(p.port);

    let creds = rssh_core::db::credential::list(conn)?;
    // credential_id 必填：creds 为空时直接 fail closed。
    // 之前 `if !creds.is_empty() { ... }` 跳过 cred 选择 → p.credential_id 原样写回 DB，
    // 如果原值指向已删 cred 这次 update 就把脏数据再 commit 一次。edit 不该背"维持
    // broken 不变量"的责任 —— 让用户先去 `rssh credential add`，整个系统才能回归一致。
    if creds.is_empty() {
        return Err(AppError::config(
            "cli_no_credentials",
            serde_json::json!({
                "hint": "Profile must reference a credential, but no credentials exist. Run 'rssh credential add' first."
            }),
        ));
    }
    let cur = creds
        .iter()
        .position(|c| c.id == p.credential_id)
        .map(|i| (i + 1).to_string())
        // 当前 cred_id 指向已删 cred（legacy 脏数据）→ 留空，逼用户重选；
        // 用 checked_sub(1) 而非 wrapping_sub(1)，n=0 直接 None，不绕成 usize::MAX。
        .unwrap_or_default();
    println!("Credentials:");
    for (i, c) in creds.iter().enumerate() {
        println!("  {} - {} ({})", i + 1, c.name, c.username);
    }
    let choice = prompt_default("Credential #", &cur);
    updated.credential_id = choice
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| creds.get(i))
        .map(|c| c.id.clone())
        .ok_or_else(|| {
            AppError::config(
                "cli_credential_required",
                serde_json::json!({
                    "hint": "Profile must reference a credential. Pick a valid number from the list."
                }),
            )
        })?;

    updated.init_command = {
        let cur = p.init_command.as_deref().unwrap_or("");
        let v = prompt_default("Init command", cur);
        if v.is_empty() {
            None
        } else {
            Some(v)
        }
    };
    updated.terminal_encoding = prompt_terminal_encoding(p.terminal_encoding)?;

    let groups = rssh_core::db::group::list(conn)?;
    if !groups.is_empty() {
        let cur = p
            .group_id
            .as_deref()
            .and_then(|id| groups.iter().position(|g| g.id == id))
            .map(|i| (i + 1).to_string())
            .unwrap_or("0".into());
        println!("Group:");
        println!("  0 - none");
        for (i, g) in groups.iter().enumerate() {
            println!("  {} - {}", i + 1, g.name);
        }
        let choice = prompt_default("Group #", &cur);
        updated.group_id = choice
            .parse::<usize>()
            .ok()
            .and_then(|n| groups.get(n.wrapping_sub(1)))
            .map(|g| g.id.clone());
    }

    if p.bastion_profile_id.is_none()
        || confirm("Remove bastion and configure outbound proxy?", false)
    {
        updated.bastion_profile_id = None;
        updated.proxy = prompt_proxy(p.proxy.as_ref(), &creds, &updated.credential_id)?;
    }
    rssh_core::db::profile::update(conn, &updated)?;
    println!("Profile '{}' updated.", updated.name);
    Ok(())
}

pub fn cmd_edit_credential(conn: &CliCtx, name: &str) -> AppResult<()> {
    let creds = rssh_core::db::credential::list(conn)?;
    let c = creds
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(name))
        .unwrap_or_else(|| die(format!("Credential '{name}' not found")));

    // 把 SecretStore 里的 secret 灌进当前值，便于后面"保留"判定
    let mut updated = load_cred_secrets(conn, c.clone())?;
    updated.name = prompt_default("Name", &c.name);
    updated.username = prompt_default("Username", &c.username);

    println!("Auth type (current: {}):", c.credential_type.as_str());
    println!("  1 - password  2 - key  3 - agent  4 - none  Enter - keep");
    let choice = prompt_default("Type #", "");
    match choice.as_str() {
        "1" => {
            updated.credential_type = CredentialType::Password;
            updated.secret = Some(read_password("Password: "));
        }
        "2" => {
            updated.credential_type = CredentialType::Key;
            println!("Paste private key (end with empty line):");
            updated.secret = Some(read_multiline());
        }
        "3" => {
            updated.credential_type = CredentialType::Agent;
            updated.secret = None;
        }
        "4" => {
            updated.credential_type = CredentialType::None;
            updated.secret = None;
        }
        _ => {
            // Keep current type/secret; passphrase 已由 OpenSSH 在使用时索取
        }
    }

    updated.save_to_remote = confirm("Sync secret to GitHub?", c.save_to_remote);

    update_cred_with_secrets(conn, &updated)?;
    println!("Credential '{}' updated.", updated.name);
    Ok(())
}

pub fn cmd_edit_forward(conn: &CliCtx, name: &str) -> AppResult<()> {
    let forwards = rssh_core::db::forward::list(conn)?;
    let f = forwards
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case(name))
        .unwrap_or_else(|| die(format!("Forward '{name}' not found")));

    let mut updated = f.clone();
    updated.name = prompt_default("Name", &f.name);
    updated.rules.clear();
    for (index, rule) in f.rules.iter().enumerate() {
        println!("Rule {}:", index + 1);
        if confirm("Keep this rule?", true) {
            updated.rules.push(prompt_forward_rule(Some(rule)));
        }
    }
    while updated.rules.is_empty() || confirm("Add another forwarding rule?", false) {
        if updated.rules.is_empty() {
            println!("A forward requires at least one rule.");
        }
        updated.rules.push(prompt_forward_rule(None));
    }

    rssh_core::db::forward::update(conn, &updated)?;
    println!("Forward '{}' updated.", updated.name);
    Ok(())
}
