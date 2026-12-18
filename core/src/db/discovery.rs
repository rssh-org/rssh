use std::collections::HashMap;

use rusqlite::{params, OptionalExtension, Statement, TransactionBehavior};
use serde_json::json;

use super::Db;
use crate::error::{AppError, AppResult};
use crate::models::AwsSsmSshOptions;

pub(crate) const SOURCES_SETTING_KEY: &str = "dynamic_discovery_sources";

fn parse_ssh(raw: &str) -> AppResult<AwsSsmSshOptions> {
    let ssh: AwsSsmSshOptions = serde_json::from_str(raw).map_err(|e| {
        AppError::config(
            "dynamic_discovery_settings_invalid",
            json!({ "err": e.to_string() }),
        )
    })?;
    ssh.validate()?;
    Ok(ssh)
}

pub(crate) fn aws_preferences(
    db: &Db,
    source_id: &str,
) -> AppResult<HashMap<String, AwsSsmSshOptions>> {
    let conn = db.lock()?;
    let mut stmt = conn.prepare(
        "SELECT instance_key, connection_json FROM dynamic_connection_preferences
         WHERE source_id = ?1",
    )?;
    let mut rows = stmt.query([source_id])?;
    let mut preferences = HashMap::new();
    while let Some(row) = rows.next()? {
        preferences.insert(row.get(0)?, parse_ssh(&row.get::<_, String>(1)?)?);
    }
    Ok(preferences)
}

const SELECT_AWS_PREFERENCE: &str = "SELECT connection_json FROM dynamic_connection_preferences
    WHERE source_id = ?1 AND instance_key = ?2";

fn read_aws_preference(
    stmt: &mut Statement<'_>,
    source_id: &str,
    key: &str,
) -> AppResult<Option<AwsSsmSshOptions>> {
    let raw: Option<String> = stmt.query_row([source_id, key], |r| r.get(0)).optional()?;
    raw.as_deref().map(parse_ssh).transpose()
}

pub(crate) fn aws_preferences_for_keys(
    db: &Db,
    keys: &[(String, String)],
) -> AppResult<Vec<Option<AwsSsmSshOptions>>> {
    db.with_transaction(|tx| {
        let mut stmt = tx.prepare(SELECT_AWS_PREFERENCE)?;
        keys.iter()
            .map(|(source_id, key)| read_aws_preference(&mut stmt, source_id, key))
            .collect()
    })
}

pub(crate) fn save_aws_preferences(
    db: &Db,
    source_id: &str,
    instances: &[(String, Option<&Option<AwsSsmSshOptions>>)],
    ssh: Option<&AwsSsmSshOptions>,
) -> AppResult<()> {
    let mut conn = db.lock()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    {
        let mut current = tx.prepare(SELECT_AWS_PREFERENCE)?;
        for (key, expected) in instances {
            // Only an editor has a prior value. Some(&None) means it opened on Shell.
            let Some(expected) = expected else { continue };
            if read_aws_preference(&mut current, source_id, key)?.as_ref() != expected.as_ref() {
                return Err(AppError::config(
                    "dynamic_discovery_sources_changed",
                    json!({}),
                ));
            }
        }
    }
    if let Some(ssh) = ssh {
        ssh.validate()?;
        if !tx
            .prepare("SELECT 1 FROM credentials WHERE id = ?1")?
            .exists([&ssh.credential_id])?
        {
            return Err(AppError::not_found(
                "credential_not_found",
                json!({ "id": ssh.credential_id }),
            ));
        }
        let value = serde_json::to_string(ssh)
            .map_err(|e| AppError::other("serde_failed", json!({ "err": e.to_string() })))?;
        let mut save = tx.prepare(
            "INSERT INTO dynamic_connection_preferences (source_id, instance_key, connection_json)
             VALUES (?1, ?2, ?3) ON CONFLICT(source_id, instance_key)
             DO UPDATE SET connection_json = excluded.connection_json",
        )?;
        for (key, _) in instances {
            save.execute(params![source_id, key, value])?;
        }
    } else {
        let mut remove = tx.prepare(
            "DELETE FROM dynamic_connection_preferences WHERE source_id = ?1 AND instance_key = ?2",
        )?;
        for (key, _) in instances {
            remove.execute([source_id, key])?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn save_sources(db: &Db, raw: &str, removed: &[&str]) -> AppResult<()> {
    db.with_transaction(|tx| {
        tx.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
            [SOURCES_SETTING_KEY, raw],
        )?;
        for source in removed {
            tx.execute("DELETE FROM dynamic_connection_preferences WHERE source_id = ?1", [source])?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials(db: &Db) {
        db.lock().unwrap().execute_batch(
            "INSERT INTO credentials (id,name,username) VALUES ('ops','Ops','ops'),('admin','Admin','admin');"
        ).unwrap();
    }

    fn ssh(credential: &str) -> AwsSsmSshOptions {
        AwsSsmSshOptions {
            credential_id: credential.into(),
            document_name: AwsSsmSshOptions::STANDARD_DOCUMENT.into(),
            port_number: Some(22),
        }
    }

    #[test]
    fn shell_removes_only_the_selected_instance_in_one_source() {
        let db = Db::open_in_memory().unwrap();
        credentials(&db);
        let ops = ssh("ops");
        let admin = ssh("admin");
        let one = [("one".into(), None)];
        save_aws_preferences(&db, "a", &one, Some(&ops)).unwrap();
        save_aws_preferences(&db, "a", &[("two".into(), None)], Some(&admin)).unwrap();
        save_aws_preferences(&db, "b", &one, Some(&admin)).unwrap();
        save_aws_preferences(&db, "a", &[("one".into(), Some(&Some(ops)))], None).unwrap();
        assert_eq!(
            aws_preferences(&db, "a").unwrap(),
            HashMap::from([("two".into(), admin.clone())])
        );
        assert_eq!(aws_preferences(&db, "b").unwrap()["one"], admin);
    }

    #[test]
    fn failed_batch_insert_rolls_back_an_earlier_overwrite() {
        let db = Db::open_in_memory().unwrap();
        credentials(&db);
        let ops = Some(ssh("ops"));
        save_aws_preferences(&db, "a", &[("one".into(), None)], ops.as_ref()).unwrap();
        let instances = [("one".into(), Some(&ops)), ("two".into(), Some(&None))];
        db.lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_second BEFORE INSERT ON dynamic_connection_preferences
             WHEN NEW.instance_key = 'two' BEGIN SELECT RAISE(ABORT, 'test insert failure'); END;",
            )
            .unwrap();
        assert!(save_aws_preferences(&db, "a", &instances, Some(&ssh("admin"))).is_err());
        assert_eq!(
            aws_preferences(&db, "a").unwrap(),
            HashMap::from([("one".into(), ops.unwrap())])
        );
    }

    #[test]
    fn stale_saves_reject_concurrent_inserts_edits_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let first = Db::open(dir.path()).unwrap();
        let second = Db::open(dir.path()).unwrap();
        credentials(&first);
        let ops = ssh("ops");
        let admin = ssh("admin");
        let save = |db, expected: Option<&AwsSsmSshOptions>, next| {
            save_aws_preferences(db, "a", &[("one".into(), Some(&expected.cloned()))], next)
        };
        let stale = "dynamic_discovery_sources_changed";
        save(&first, None, Some(&ops)).unwrap();
        assert_eq!(save(&second, None, Some(&admin)).unwrap_err().code(), stale);
        save(&first, Some(&ops), Some(&admin)).unwrap();
        assert_eq!(save(&second, Some(&ops), None).unwrap_err().code(), stale);
        save(&first, Some(&admin), None).unwrap();
        assert_eq!(
            save(&second, Some(&admin), Some(&ops)).unwrap_err().code(),
            stale
        );
        assert!(aws_preferences(&first, "a").unwrap().is_empty());
    }

    #[test]
    fn source_removal_and_preference_cleanup_commit_together() {
        let db = Db::open_in_memory().unwrap();
        credentials(&db);
        let before = r#"[{"id":"a"},{"id":"b"}]"#;
        let after = r#"[{"id":"b"}]"#;
        let sources = || {
            crate::db::settings::get(&db, SOURCES_SETTING_KEY)
                .unwrap()
                .unwrap()
        };
        save_sources(&db, before, &[]).unwrap();
        for source in ["a", "b"] {
            save_aws_preferences(&db, source, &[("one".into(), None)], Some(&ssh("ops"))).unwrap();
        }
        db.lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_cleanup BEFORE DELETE ON dynamic_connection_preferences
                 BEGIN SELECT RAISE(ABORT, 'test cleanup failure'); END;",
            )
            .unwrap();
        assert!(save_sources(&db, after, &["a"]).is_err());
        assert_eq!(sources(), before);
        assert_eq!(aws_preferences(&db, "a").unwrap().len(), 1);

        db.lock()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_cleanup")
            .unwrap();
        save_sources(&db, after, &["a"]).unwrap();
        assert_eq!(sources(), after);
        assert!(aws_preferences(&db, "a").unwrap().is_empty());
        assert_eq!(aws_preferences(&db, "b").unwrap().len(), 1);
    }

    #[test]
    fn invalid_preferences_fail_on_write_and_read() {
        let db = Db::open_in_memory().unwrap();
        let invalid = ssh("");
        assert!(save_aws_preferences(&db, "a", &[("one".into(), None)], Some(&invalid)).is_err());
        db.lock()
            .unwrap()
            .execute(
                "INSERT INTO dynamic_connection_preferences VALUES ('a', 'one', ?1)",
                [serde_json::to_string(&invalid).unwrap()],
            )
            .unwrap();
        assert_eq!(
            aws_preferences(&db, "a").unwrap_err().code(),
            "aws_ssh_options_invalid"
        );
        let keys = [("a".into(), "one".into())];
        assert_eq!(
            aws_preferences_for_keys(&db, &keys).unwrap_err().code(),
            "aws_ssh_options_invalid"
        );
    }
}
