use super::Db;
use crate::error::{AppError, AppResult};
use crate::secret::SecretStore;
use rusqlite::{params, TransactionBehavior};

pub(crate) const LIMIT: usize = 1000;

pub(crate) fn valid(command: &str) -> bool {
    !command.trim().is_empty()
        && !command.contains(['\u{2028}', '\u{2029}'])
        && !command.chars().any(char::is_control)
}

pub(crate) fn record(db: &Db, store: &dyn SecretStore, command: &str) -> AppResult<()> {
    insert(
        db,
        store,
        [command],
        "INSERT INTO recent_commands (fingerprint, ciphertext) VALUES (?1, ?2)",
    )
}

// Legacy rows arrive newest first. Place them before the oldest existing id
// so a retry after new submissions can only evict older history.
pub(crate) fn import_legacy(db: &Db, store: &dyn SecretStore, rows: &[String]) -> AppResult<()> {
    insert(
        db,
        store,
        rows.iter().map(String::as_str),
        "INSERT INTO recent_commands (id, fingerprint, ciphertext)
         VALUES ((SELECT coalesce(min(id), 1) - 1 FROM recent_commands), ?1, ?2)",
    )
}

// Resolve the master key before locking SQLite. Its first use can itself
// require a write transaction on this connection.
fn insert<'a>(
    db: &Db,
    store: &dyn SecretStore,
    commands: impl IntoIterator<Item = &'a str>,
    sql: &str,
) -> AppResult<()> {
    let cipher = store.command_cipher()?;
    let mut conn = db.lock()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut inserted = 0;
    for command in commands {
        let fingerprint = cipher.fingerprint(command);
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM recent_commands WHERE fingerprint = ?1)",
            [fingerprint.as_slice()],
            |row| row.get(0),
        )?;
        if exists {
            continue;
        }
        let ciphertext = cipher.encrypt(&fingerprint, command)?;
        inserted += tx.execute(sql, params![fingerprint.as_slice(), ciphertext])?;
    }
    if inserted > 0 {
        tx.execute(
            "DELETE FROM recent_commands WHERE id IN (
                SELECT id FROM recent_commands ORDER BY id
                LIMIT max(0, (SELECT count(*) FROM recent_commands) - ?1)
            )",
            [LIMIT],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn list(db: &Db, store: &dyn SecretStore) -> AppResult<Vec<String>> {
    let rows = {
        let conn = db.lock()?;
        let mut stmt = conn.prepare(
            "SELECT fingerprint, ciphertext FROM recent_commands ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([LIMIT], |row| {
            Ok((row.get::<_, [u8; 32]>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let cipher = store.command_cipher()?;
    rows.into_iter()
        .map(|(fingerprint, ciphertext)| {
            let command = cipher.decrypt(&fingerprint, &ciphertext)?;
            if !valid(&command) {
                return Err(AppError::other(
                    "recent_commands_invalid",
                    serde_json::json!({}),
                ));
            }
            Ok(command)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::open_with_keyring;
    use std::sync::Arc;

    #[test]
    fn recent_commands_do_not_read_or_rewrite_existing_ciphertext_on_insert() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(dir.path()).unwrap());
        let store = open_with_keyring(db.clone(), dir.path(), None)
            .unwrap()
            .store;
        let store = store.as_ref();
        record(&db, store, "echo secret").unwrap();
        record(&db, store, "pwd").unwrap();
        let snapshot = || {
            db.lock()
                .unwrap()
                .query_row(
                    "SELECT ciphertext FROM recent_commands WHERE id = 1",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .unwrap()
        };
        let first = snapshot();
        assert!(first.starts_with("enc:v1:"));
        assert!(!first.contains("echo secret"));
        record(&db, store, "echo secret").unwrap();
        assert_eq!(snapshot(), first);
        assert_eq!(list(&db, store).unwrap(), ["pwd", "echo secret"]);

        // A swapped ciphertext cannot be opened under another row's fingerprint.
        db.lock()
            .unwrap()
            .execute(
                "UPDATE recent_commands SET ciphertext = ?1 WHERE id = 2",
                [&first],
            )
            .unwrap();
        record(&db, store, "ls").unwrap();
        assert_eq!(snapshot(), first);
        assert_eq!(
            list(&db, store).unwrap_err().code(),
            "secret_decrypt_failed_or_wrong_key"
        );
    }

    #[test]
    fn recent_commands_share_the_limit_and_unique_index_across_connections() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            let db = Arc::new(Db::open(dir.path()).unwrap());
            let store = open_with_keyring(db.clone(), dir.path(), None)
                .unwrap()
                .store;
            (db, store)
        };
        let (a, sa) = open();
        let (b, sb) = open();
        assert!(list(&a, sa.as_ref()).unwrap().is_empty());
        assert!(!dir.path().join("master.key").exists());
        let commands: Vec<_> = (0..LIMIT).map(|i| format!("echo {i}")).collect();
        for command in &commands {
            record(&a, sa.as_ref(), command).unwrap();
        }
        std::thread::scope(|scope| {
            scope.spawn(|| {
                record(&a, sa.as_ref(), "pwd").unwrap();
                record(&a, sa.as_ref(), "echo  A").unwrap();
            });
            scope.spawn(|| {
                record(&b, sb.as_ref(), "pwd").unwrap();
                record(&b, sb.as_ref(), "echo A").unwrap();
            });
        });
        let (db, store) = open();
        let saved = list(&db, store.as_ref()).unwrap();
        assert_eq!(saved.len(), LIMIT);
        assert_eq!(
            saved[3..],
            commands[3..].iter().rev().cloned().collect::<Vec<_>>()
        );
        assert_eq!(saved.iter().filter(|s| *s == "pwd").count(), 1);
        let count: usize = db
            .lock()
            .unwrap()
            .query_row("SELECT count(*) FROM recent_commands", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, LIMIT);
    }

    #[test]
    fn recent_commands_roll_back_the_entire_import_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(dir.path()).unwrap());
        let store = open_with_keyring(db.clone(), dir.path(), None)
            .unwrap()
            .store;
        let data = r#"["new","old"]"#;
        store.set("terminal:recent_commands", data).unwrap();
        db.lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_second BEFORE INSERT ON recent_commands
             WHEN EXISTS (SELECT 1 FROM recent_commands)
             BEGIN SELECT RAISE(ABORT, 'test insert failure'); END;",
            )
            .unwrap();
        let migrate = || crate::migration::run_migrations(&db, None, store.as_ref());
        assert!(migrate().is_err());
        assert!(list(&db, store.as_ref()).unwrap().is_empty());
        assert_eq!(
            store.get("terminal:recent_commands").unwrap().as_deref(),
            Some(data)
        );
        db.lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_second")
            .unwrap();
        migrate().unwrap();
        assert_eq!(list(&db, store.as_ref()).unwrap(), ["new", "old"]);
        assert!(!store.exists("terminal:recent_commands").unwrap());
    }
}
