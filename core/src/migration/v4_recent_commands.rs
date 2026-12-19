//! Move the previous encrypted array once. Retain it if
//! validation or the transaction fails so the next startup can retry.
use crate::db::{recent_command, Db};
use crate::error::{AppError, AppResult};
use crate::secret::SecretStore;

const KEY: &str = "terminal:recent_commands";

pub fn run(db: &Db, store: &dyn SecretStore) -> AppResult<()> {
    let Some(data) = store.get(KEY)? else {
        return Ok(());
    };
    // A JSON error can include the offending plaintext.
    let invalid = || AppError::other("recent_commands_invalid", serde_json::json!({}));
    let rows: Vec<String> = serde_json::from_str(&data).map_err(|_| invalid())?;
    if rows.len() > recent_command::LIMIT || rows.iter().any(|row| !recent_command::valid(row)) {
        return Err(invalid());
    }
    recent_command::import_legacy(db, store, &rows)?;
    store.delete(KEY)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::open_with_keyring;
    use crate::sync::config::{build_payload, read_sync_prefs, ExportMode};
    use std::sync::Arc;

    #[test]
    fn recent_commands_keep_order_and_stay_out_of_backups_and_sync() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(dir.path()).unwrap());
        let store = open_with_keyring(db.clone(), dir.path(), None)
            .unwrap()
            .store;
        let store = store.as_ref();
        store.set(KEY, r#"["echo private-marker","pwd"]"#).unwrap();
        run(&db, store).unwrap();
        run(&db, store).unwrap();
        assert!(!store.exists(KEY).unwrap());
        assert_eq!(
            recent_command::list(&db, store).unwrap(),
            ["echo private-marker", "pwd"]
        );
        for mode in [
            ExportMode::LocalBackup,
            ExportMode::RemotePush(read_sync_prefs(&db).unwrap()),
        ] {
            let payload = build_payload(&db, store, dir.path(), &mode).unwrap();
            assert!(!payload.to_string().contains("private-marker"));
        }
    }

    #[test]
    fn recent_commands_retry_never_displaces_newer_commands() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(dir.path()).unwrap());
        let store = open_with_keyring(db.clone(), dir.path(), None)
            .unwrap()
            .store;
        let store = store.as_ref();
        let old: Vec<_> = (0..1000).map(|i| format!("old {i}")).collect();
        let data = serde_json::to_string(&old).unwrap();
        recent_command::record(&db, store, "new").unwrap();
        // A second process may already have read the same legacy payload.
        for _ in 0..2 {
            store.set(KEY, &data).unwrap();
            run(&db, store).unwrap();
            let saved = recent_command::list(&db, store).unwrap();
            assert_eq!(saved[0], "new");
            assert_eq!(saved[1..], old[..999]);
        }
    }

    #[test]
    fn invalid_recent_commands_are_neither_echoed_nor_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open_in_memory().unwrap());
        let store = open_with_keyring(db.clone(), dir.path(), None)
            .unwrap()
            .store;
        let invalid = r#""private-marker""#;
        store.set(KEY, invalid).unwrap();
        let error = run(&db, store.as_ref()).unwrap_err();
        assert_eq!(error.code(), "recent_commands_invalid");
        assert!(!error.to_string().contains("private-marker"));
        assert_eq!(store.get(KEY).unwrap().as_deref(), Some(invalid));
    }
}
