use super::Db;
use crate::error::{AppError, AppResult};

const LIMIT: usize = 1000;

// The picker inserts text into a live terminal. Reject control sequences and
// line breaks on both write and read, including rows edited outside RSSH.
fn valid(command: &str) -> bool {
    !command.trim().is_empty()
        && !command.contains(['\u{2028}', '\u{2029}'])
        && !command.chars().any(char::is_control)
}

pub(crate) fn record(db: &Db, command: &str) -> AppResult<()> {
    if !valid(command) {
        return Ok(());
    }
    db.with_transaction(|tx| {
        let inserted = tx.execute(
            "INSERT INTO recent_commands (command) VALUES (?1)
             ON CONFLICT(command) DO NOTHING",
            [command],
        )?;
        if inserted > 0 {
            tx.execute(
                "DELETE FROM recent_commands WHERE id IN (
                    SELECT id FROM recent_commands ORDER BY id
                    LIMIT max(0, (SELECT count(*) FROM recent_commands) - ?1)
                )",
                [LIMIT],
            )?;
        }
        Ok(())
    })
}

pub(crate) fn list(db: &Db) -> AppResult<Vec<String>> {
    let conn = db.lock()?;
    let mut stmt = conn.prepare("SELECT command FROM recent_commands ORDER BY id DESC LIMIT ?1")?;
    let rows = stmt.query_map([LIMIT], |row| row.get::<_, String>(0))?;
    rows.map(|row| {
        let command = row?;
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

    #[test]
    fn recent_commands_preserve_plaintext_and_ignore_only_exact_duplicates() {
        let db = Db::open_in_memory().unwrap();
        for command in [
            "echo  你好",
            "echo 你好",
            "Echo 你好",
            "echo 你好 ",
            "echo  你好",
        ] {
            record(&db, command).unwrap();
        }
        let saved: String = db
            .lock()
            .unwrap()
            .query_row(
                "SELECT command FROM recent_commands ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved, "echo  你好");
        assert_eq!(
            list(&db).unwrap(),
            ["echo 你好 ", "Echo 你好", "echo 你好", "echo  你好"]
        );
    }

    #[test]
    fn recent_commands_reject_unsafe_text_even_if_inserted_outside_the_app() {
        let db = Db::open_in_memory().unwrap();
        db.lock()
            .unwrap()
            .execute(
                "INSERT INTO recent_commands (command) VALUES (?1)",
                ["echo test\rexit"],
            )
            .unwrap();
        assert_eq!(list(&db).unwrap_err().code(), "recent_commands_invalid");
    }

    #[test]
    fn recent_commands_share_the_limit_and_unique_index_across_connections() {
        let dir = tempfile::tempdir().unwrap();
        let a = Db::open(dir.path()).unwrap();
        let b = Db::open(dir.path()).unwrap();
        let commands: Vec<_> = (0..LIMIT).map(|i| format!("echo {i}")).collect();
        for command in &commands {
            record(&a, command).unwrap();
        }
        std::thread::scope(|scope| {
            scope.spawn(|| {
                record(&a, "pwd").unwrap();
                record(&a, "echo  A").unwrap();
            });
            scope.spawn(|| {
                record(&b, "pwd").unwrap();
                record(&b, "echo A").unwrap();
            });
        });
        drop((a, b));
        let db = Db::open(dir.path()).unwrap();
        let saved = list(&db).unwrap();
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
        assert!(!dir.path().join("master.key").exists());
    }

    #[test]
    fn recent_commands_stay_out_of_backups_and_sync() {
        use crate::sync::config::{build_payload, read_sync_prefs, ExportMode};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(dir.path()).unwrap());
        let store = crate::secret::DbStore::new(db.clone());
        record(&db, "echo private-marker").unwrap();
        for mode in [
            ExportMode::LocalBackup,
            ExportMode::RemotePush(read_sync_prefs(&db).unwrap()),
        ] {
            let payload = build_payload(&db, &store, dir.path(), &mode).unwrap();
            assert!(!payload.to_string().contains("private-marker"));
        }
    }
}
