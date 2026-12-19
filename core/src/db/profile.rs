use rusqlite::{params, OptionalExtension};
use serde_json::json;

use super::Db;
use crate::error::{AppError, AppResult};
use crate::models::{
    validate_name, Profile, ProfileInput, SshAlgorithms, SshProxy, TerminalEncoding,
};

fn read_proxy(row: &rusqlite::Row, index: usize) -> rusqlite::Result<Option<SshProxy>> {
    // Only SQL NULL means direct. Corrupt JSON (including "null") must fail closed.
    let Some(raw) = row.get::<_, Option<String>>(index)? else {
        return Ok(None);
    };
    serde_json::from_str(&raw).map(Some).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn row_to_profile(row: &rusqlite::Row) -> rusqlite::Result<Profile> {
    Ok(Profile {
        id: row.get(0)?,
        name: row.get(1)?,
        host: row.get(2)?,
        port: row.get::<_, u32>(3)? as u16,
        credential_id: row.get(4)?,
        bastion_profile_id: row.get(5)?,
        proxy: read_proxy(row, 10)?,
        init_command: row.get(6)?,
        group_id: row.get(7)?,
        algorithms: parse_algorithms(row.get(8)?),
        terminal_encoding: row
            .get::<_, String>(9)?
            .parse::<TerminalEncoding>()
            .map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    9,
                    rusqlite::types::Type::Text,
                    err.into(),
                )
            })?,
    })
}

fn parse_algorithms(raw: Option<String>) -> SshAlgorithms {
    let Some(raw) = raw else {
        return SshAlgorithms::default();
    };
    if raw.trim().is_empty() {
        return SshAlgorithms::default();
    }
    match serde_json::from_str::<Option<SshAlgorithms>>(&raw) {
        Ok(v) => v.unwrap_or_default(),
        Err(e) => {
            log::warn!(
                "failed to parse profile.algorithms JSON ({} bytes), using defaults: {e}",
                raw.len()
            );
            SshAlgorithms::default()
        }
    }
}

fn algorithms_json(p: &Profile) -> AppResult<String> {
    serde_json::to_string(&p.algorithms)
        .map_err(|e| AppError::other("serde_failed", json!({ "err": e.to_string() })))
}

fn proxy_json(p: &Profile) -> AppResult<Option<String>> {
    p.proxy
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| AppError::other("serde_failed", json!({ "err": e.to_string() })))
}

/// Match the entire proxy snapshot, including the credential ID. A stale
/// route must not borrow the approval of a newer local edit.
pub(crate) fn proxy_confirmed(db: &Db, p: &Profile) -> AppResult<bool> {
    Ok(db.lock()?.query_row(
        "SELECT EXISTS(SELECT 1 FROM profiles WHERE id = ?1 AND proxy = ?2 AND proxy_confirmed = 1)",
        params![p.id, proxy_json(p)?],
        |row| row.get(0),
    )?)
}

pub fn list(db: &Db) -> AppResult<Vec<Profile>> {
    let conn = db.lock()?;
    let mut stmt = conn.prepare(
        "SELECT id, name, host, port, credential_id, bastion_profile_id, init_command, group_id, algorithms, terminal_encoding, proxy FROM profiles ORDER BY name ASC",
    )?;
    let rows = stmt.query_map([], |row| row_to_profile(row))?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

pub fn get(db: &Db, id: &str) -> AppResult<Profile> {
    let conn = db.lock()?;
    conn.query_row(
        "SELECT id, name, host, port, credential_id, bastion_profile_id, init_command, group_id, algorithms, terminal_encoding, proxy FROM profiles WHERE id = ?1",
        params![id],
        |row| row_to_profile(row),
    ).map_err(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => {
            AppError::not_found("profile_not_found", serde_json::json!({ "id": id }))
        }
        other => other.into(),
    })
}

/// Profile 写入的 single source of truth。`models.rs::Profile.credential_id`
/// 文档里写的"应用层不变量"在这里 enforce —— UI/CLI 层的校验是 UX 早期提示，
/// 任何路径（包括 Tauri `create_profile`/`update_profile` 命令、外部脚本 invoke、
/// 旧前端、未来新增的写入入口）最终都得过这道关。
fn validate_for_write(p: &Profile) -> AppResult<()> {
    validate_name(&p.name)?;
    if p.credential_id.is_empty() {
        return Err(AppError::config(
            "profile_credential_id_required",
            serde_json::json!({ "id": p.id, "name": p.name }),
        ));
    }
    if let Err(category) = crate::ssh::algorithms::validate_policy(&p.algorithms) {
        return Err(AppError::config(
            "profile_algorithms_invalid",
            serde_json::json!({ "category": category }),
        ));
    }
    crate::ssh::proxy::validate(p)
}

pub fn insert_tx(conn: &rusqlite::Connection, p: &Profile) -> AppResult<()> {
    upsert_tx(conn, p, true)
}

fn upsert_tx(conn: &rusqlite::Connection, p: &Profile, confirm_proxy: bool) -> AppResult<()> {
    validate_for_write(p)?;
    let algorithms = algorithms_json(p)?;
    conn.execute(
        "INSERT INTO profiles (id, name, host, port, credential_id, bastion_profile_id, init_command, group_id, algorithms, terminal_encoding, proxy, proxy_confirmed) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
         ON CONFLICT(id) DO UPDATE SET \
         name=excluded.name, host=excluded.host, port=excluded.port, \
         credential_id=excluded.credential_id, bastion_profile_id=excluded.bastion_profile_id, \
         init_command=excluded.init_command, group_id=excluded.group_id, algorithms=excluded.algorithms, terminal_encoding=excluded.terminal_encoding, proxy=excluded.proxy, \
         proxy_confirmed=excluded.proxy_confirmed OR (profiles.proxy IS excluded.proxy AND profiles.proxy_confirmed)",
        params![p.id, p.name, p.host, p.port as u32, p.credential_id, p.bastion_profile_id, p.init_command, p.group_id, algorithms, p.terminal_encoding.as_str(), proxy_json(p)?, confirm_proxy],
    )?;
    Ok(())
}

pub fn insert(db: &Db, p: &Profile) -> AppResult<()> {
    let conn = db.lock()?;
    insert_tx(&conn, p)
}

pub(crate) enum Write {
    Create,
    Update,
    Import,
}

/// Only an explicit local save confirms a proxy. An old client omitting
/// the field must preserve both the proxy and its confirmation state.
pub(crate) fn write_input(db: &Db, input: &mut ProfileInput, action: Write) -> AppResult<()> {
    let p = &mut input.profile;
    db.with_transaction(|tx| {
        if input.keep_proxy {
            p.proxy = tx
                .query_row("SELECT proxy FROM profiles WHERE id = ?1", [&p.id], |row| {
                    read_proxy(row, 0)
                })
                .optional()?
                .flatten();
        }
        match action {
            Write::Create => upsert_tx(tx, p, !input.keep_proxy),
            Write::Update => update_tx(tx, p, !input.keep_proxy),
            Write::Import => upsert_tx(tx, p, false),
        }
    })
}

pub fn update(db: &Db, p: &Profile) -> AppResult<()> {
    let conn = db.lock()?;
    update_tx(&conn, p, true)
}

fn update_tx(conn: &rusqlite::Connection, p: &Profile, confirm_proxy: bool) -> AppResult<()> {
    validate_for_write(p)?;
    let algorithms = algorithms_json(p)?;
    conn.execute(
        "UPDATE profiles SET name=?1, host=?2, port=?3, credential_id=?4, bastion_profile_id=?5, init_command=?6, group_id=?7, algorithms=?8, terminal_encoding=?9, \
         proxy=?10, proxy_confirmed=?11 OR (proxy IS ?10 AND proxy_confirmed) WHERE id=?12",
        params![p.name, p.host, p.port as u32, p.credential_id, p.bastion_profile_id, p.init_command, p.group_id, algorithms, p.terminal_encoding.as_str(), proxy_json(p)?, confirm_proxy, p.id],
    )?;
    Ok(())
}

pub fn delete(db: &Db, id: &str) -> AppResult<()> {
    // Deleting an SSH profile must also purge its AI conversations (keyed
    // "ssh:<id>", holding UNREDACTED terminal output). Once the profile is gone
    // the AI panel — which only opens per live target — can't reach them, so
    // they'd linger in the DB forever with no way to clear them. Atomic so a
    // crash can't leave the profile deleted but its transcripts behind.
    let convo_key = crate::db::ai_conversation::ssh_target_key(id);
    db.with_transaction(|tx| {
        tx.execute("DELETE FROM profiles WHERE id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM ai_conversations WHERE target_key = ?1",
            params![convo_key],
        )?;
        Ok(())
    })
}

pub fn clear_all_tx(conn: &rusqlite::Connection) -> AppResult<()> {
    conn.execute("DELETE FROM profiles", [])?;
    Ok(())
}

pub fn clear_all(db: &Db) -> AppResult<()> {
    let conn = db.lock()?;
    clear_all_tx(&conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(id: &str, name: &str) -> Profile {
        Profile {
            id: id.into(),
            name: name.into(),
            host: "h.example".into(),
            port: 22,
            credential_id: "c1".into(),
            bastion_profile_id: None,
            proxy: None,
            init_command: None,
            terminal_encoding: Default::default(),
            group_id: None,
            algorithms: SshAlgorithms::default(),
        }
    }

    #[test]
    fn insert_then_get_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        let p = mk("p1", "alpha");
        insert(&db, &p).unwrap();
        let got = get(&db, "p1").unwrap();
        assert_eq!(got.name, "alpha");
        assert_eq!(got.host, "h.example");
        assert_eq!(got.port, 22);
        assert_eq!(got.algorithms, SshAlgorithms::default());
    }

    #[test]
    fn proxy_persists_on_insert_update_and_upsert() {
        let db = Db::open_in_memory().unwrap();
        let mut p = mk("p1", "alpha");
        p.proxy = Some(SshProxy {
            kind: crate::models::SshProxyKind::Socks5,
            host: "127.0.0.1".into(),
            port: 10808,
            credential_id: Some("proxy-cred".into()),
        });
        insert(&db, &p).unwrap();
        assert_eq!(get(&db, "p1").unwrap().proxy, p.proxy);

        p.proxy.as_mut().unwrap().kind = crate::models::SshProxyKind::Http;
        update(&db, &p).unwrap();
        assert_eq!(list(&db).unwrap()[0].proxy, p.proxy);

        p.bastion_profile_id = Some("jump".into());
        assert!(insert(&db, &p).is_err());
        assert!(update(&db, &p).is_err());
        p.proxy = None;
        insert(&db, &p).unwrap();
        assert!(get(&db, "p1").unwrap().proxy.is_none());
    }

    #[test]
    fn corrupt_proxy_does_not_fall_back_to_direct() {
        let db = Db::open_in_memory().unwrap();
        insert(&db, &mk("p1", "alpha")).unwrap();
        for raw in [
            "",
            "null",
            "{}",
            r#"{"kind":"invalid","host":"proxy","port":1080}"#,
        ] {
            db.lock()
                .unwrap()
                .execute("UPDATE profiles SET proxy = ?1", [raw])
                .unwrap();
            assert!(get(&db, "p1").is_err());
            assert!(list(&db).is_err());
        }
    }

    #[test]
    fn terminal_encoding_persists_on_insert_update_and_upsert() {
        let db = Db::open_in_memory().unwrap();
        let mut profile = mk("p1", "alpha");
        profile.terminal_encoding = TerminalEncoding::Gbk;
        insert(&db, &profile).unwrap();
        assert_eq!(
            get(&db, "p1").unwrap().terminal_encoding,
            TerminalEncoding::Gbk
        );

        profile.terminal_encoding = TerminalEncoding::Utf8;
        update(&db, &profile).unwrap();
        assert_eq!(
            get(&db, "p1").unwrap().terminal_encoding,
            TerminalEncoding::Utf8
        );

        profile.terminal_encoding = TerminalEncoding::Gbk;
        insert(&db, &profile).unwrap();
        assert_eq!(
            list(&db).unwrap()[0].terminal_encoding,
            TerminalEncoding::Gbk
        );
    }

    #[test]
    fn get_missing_returns_not_found() {
        let db = Db::open_in_memory().unwrap();
        let err = get(&db, "ghost").unwrap_err();
        assert_eq!(err.code(), "profile_not_found");
    }

    #[test]
    fn upsert_overwrites_fields() {
        // 同 id 第二次 insert = UPDATE。host 字段必须被新值覆盖，
        // 否则前端"编辑 profile"功能会留下脏数据。
        let db = Db::open_in_memory().unwrap();
        insert(&db, &mk("p1", "alpha")).unwrap();
        let mut updated = mk("p1", "alpha");
        updated.host = "new.example".into();
        updated.port = 2222;
        insert(&db, &updated).unwrap();
        let got = get(&db, "p1").unwrap();
        assert_eq!(got.host, "new.example");
        assert_eq!(got.port, 2222);
    }

    #[test]
    fn algorithms_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        let mut p = mk("p1", "alpha");
        p.algorithms.kex.push("diffie-hellman-group1-sha1".into());
        p.algorithms.cipher = vec!["aes128-ctr".into()];
        insert(&db, &p).unwrap();
        let got = get(&db, "p1").unwrap();
        assert!(got
            .algorithms
            .kex
            .contains(&"diffie-hellman-group1-sha1".into()));
        assert_eq!(got.algorithms.cipher, vec!["aes128-ctr"]);
    }

    #[test]
    fn list_sorted_by_name_asc() {
        let db = Db::open_in_memory().unwrap();
        insert(&db, &mk("p3", "charlie")).unwrap();
        insert(&db, &mk("p1", "alpha")).unwrap();
        insert(&db, &mk("p2", "bravo")).unwrap();
        let names: Vec<String> = list(&db).unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(names, vec!["alpha", "bravo", "charlie"]);
    }

    #[test]
    fn delete_removes_row() {
        let db = Db::open_in_memory().unwrap();
        insert(&db, &mk("p1", "alpha")).unwrap();
        delete(&db, "p1").unwrap();
        assert_eq!(get(&db, "p1").unwrap_err().code(), "profile_not_found");
    }

    /// #2: an SSH profile's AI conversations (target_key "ssh:<id>", holding
    /// UNREDACTED terminal output) must die with the profile — otherwise they
    /// linger unreachable in the DB, since the AI panel only opens per live
    /// target. Scoped: other profiles' and non-ssh conversations stay untouched.
    #[test]
    fn delete_purges_profile_ai_conversations() {
        use crate::db::ai_conversation;
        let db = Db::open_in_memory().unwrap();
        insert(&db, &mk("p1", "web")).unwrap();
        insert(&db, &mk("p2", "db")).unwrap();
        ai_conversation::create(&db, "c1", &ai_conversation::ssh_target_key("p1")).unwrap();
        ai_conversation::create(&db, "c2", &ai_conversation::ssh_target_key("p2")).unwrap();
        ai_conversation::create(&db, "c3", "local").unwrap();

        delete(&db, "p1").unwrap();

        assert!(ai_conversation::get(&db, "c1").unwrap().is_none());
        assert!(ai_conversation::get(&db, "c2").unwrap().is_some());
        assert!(ai_conversation::get(&db, "c3").unwrap().is_some());
    }

    #[test]
    fn insert_rejects_name_with_control_char() {
        // validate_name 拦截 C0 控制符 — OSC 7337 注入防线
        let db = Db::open_in_memory().unwrap();
        let mut bad = mk("p1", "evil\x1b]52");
        bad.name = "evil\x1b]52".into();
        assert_eq!(
            insert(&db, &bad).unwrap_err().code(),
            "name_has_control_char"
        );
    }

    /// 应用层不变量：Profile.credential_id 永远非空。
    /// db layer 是 single source of truth —— UI/CLI 表层校验之外，任何路径
    /// （Tauri create_profile、外部脚本、未来新写入入口）走到这里都必须被拦下。
    #[test]
    fn insert_rejects_empty_credential_id() {
        let db = Db::open_in_memory().unwrap();
        let mut bad = mk("p1", "alpha");
        bad.credential_id = String::new();
        assert_eq!(
            insert(&db, &bad).unwrap_err().code(),
            "profile_credential_id_required"
        );
    }

    #[test]
    fn update_rejects_empty_credential_id() {
        let db = Db::open_in_memory().unwrap();
        insert(&db, &mk("p1", "alpha")).unwrap();
        let mut bad = mk("p1", "alpha");
        bad.credential_id = String::new();
        assert_eq!(
            update(&db, &bad).unwrap_err().code(),
            "profile_credential_id_required"
        );
    }

    #[test]
    fn update_rejects_name_with_control_char() {
        let db = Db::open_in_memory().unwrap();
        insert(&db, &mk("p1", "good")).unwrap();
        let mut bad = mk("p1", "good");
        bad.name = "bad\x07name".into();
        assert_eq!(
            update(&db, &bad).unwrap_err().code(),
            "name_has_control_char"
        );
    }

    #[test]
    fn insert_rejects_marker_only_kex_policy() {
        let db = Db::open_in_memory().unwrap();
        let mut bad = mk("p1", "alpha");
        bad.algorithms.kex = vec!["ext-info-c".into(), "kex-strict-c-v00@openssh.com".into()];

        assert_eq!(
            insert(&db, &bad).unwrap_err().code(),
            "profile_algorithms_invalid"
        );
    }
}
