//! `rssh <profile|credential|forward> list` —— entity listing.

use rssh_core::error::AppResult;
use rssh_core::models::{ForwardType, Profile};

use crate::ctx::CliCtx;
use crate::helpers::hex_to_rgb;

pub fn cmd_list_profiles(conn: &CliCtx, query: Option<&str>) -> AppResult<()> {
    let list = rssh_core::db::profile::list(conn)?;
    let filtered: Vec<&Profile> = match query {
        Some(q) => {
            let q = q.to_lowercase();
            list.iter()
                .filter(|p| {
                    p.name.to_lowercase().contains(&q) || p.host.to_lowercase().contains(&q)
                })
                .collect()
        }
        None => list.iter().collect(),
    };
    if filtered.is_empty() {
        println!("No profiles.");
        return Ok(());
    }
    let creds = rssh_core::db::credential::list(conn)?;
    let groups = rssh_core::db::group::list(conn)?;
    for p in &filtered {
        let user = creds
            .iter()
            .find(|c| c.id == p.credential_id)
            .map(|c| c.username.as_str())
            .unwrap_or("?");
        let mut label = format!("{} ({}@{}:{})", p.name, user, p.host, p.port);
        if let Some(proxy) = &p.proxy {
            label.push_str(&format!(
                " via {} {}:{}",
                proxy.kind.as_str(),
                proxy.host,
                proxy.port
            ));
        }
        if let Some(g) = p
            .group_id
            .as_deref()
            .and_then(|gid| groups.iter().find(|g| g.id == gid))
        {
            let (r, gv, b) = hex_to_rgb(&g.color);
            println!("\x1b[38;2;{};{};{}m{}\x1b[0m", r, gv, b, label);
        } else {
            println!("{}", label);
        }
    }
    Ok(())
}

pub fn cmd_list_credentials(conn: &CliCtx) -> AppResult<()> {
    let list = rssh_core::db::credential::list(conn)?;
    if list.is_empty() {
        println!("No credentials.");
        return Ok(());
    }
    println!("{:<20} {:<15} {:<10}", "NAME", "USER", "TYPE");
    println!("{}", "-".repeat(48));
    for c in &list {
        println!(
            "{:<20} {:<15} {:<10}",
            c.name,
            c.username,
            c.credential_type.as_str()
        );
    }
    Ok(())
}

pub fn cmd_list_forwards(conn: &CliCtx) -> AppResult<()> {
    let list = rssh_core::db::forward::list(conn)?;
    if list.is_empty() {
        println!("No forwards.");
        return Ok(());
    }
    let profiles = rssh_core::db::profile::list(conn)?;
    for f in &list {
        let pname = profiles
            .iter()
            .find(|p| p.id == f.profile_id)
            .map(|p| p.name.as_str())
            .unwrap_or("?");
        let arrow = f
            .rules
            .iter()
            .map(|rule| match rule.forward_type {
                ForwardType::Local => format!(
                    "-L {} → {}:{}",
                    rule.local_port, rule.remote_host, rule.remote_port
                ),
                ForwardType::Remote => format!(
                    "-R {} → {}:{}",
                    rule.remote_port, rule.remote_host, rule.local_port
                ),
                ForwardType::Dynamic => format!("-D {}", rule.local_port),
            })
            .collect::<Vec<_>>()
            .join(", ");
        println!("{} ({}) via {}", f.name, arrow, pname);
    }
    Ok(())
}
