//! Keep completed transports out of the live registry without ever accepting an
//! old session ID again. The history belongs to this host, not the profile DB.

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};

use rusqlite::{params, types::Value, Connection, OptionalExtension};

use crate::error::{AppError, AppResult};
use crate::state::{SessionKind, SessionOwner, SessionPhase, SessionRecord};

const BATCH: usize = 256;

#[derive(Default)]
pub struct SessionRegistry {
    records: HashMap<String, SessionRecord>,
    history: Option<Connection>,
    next_sweep: usize,
}

impl Deref for SessionRegistry {
    type Target = HashMap<String, SessionRecord>;

    fn deref(&self) -> &Self::Target {
        &self.records
    }
}

impl DerefMut for SessionRegistry {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.records
    }
}

// Distinguish a window named like a UUID from a headless owner.
fn owner_key(owner: &SessionOwner) -> Value {
    match owner {
        SessionOwner::Window(label) => Value::Text(label.clone()),
        SessionOwner::Headless(id) => Value::Blob(id.as_bytes().to_vec()),
    }
}

impl SessionRegistry {
    pub(super) fn before_reserve(&mut self) {
        if self.len() < self.next_sweep.max(BATCH) {
            return;
        }
        // Limit time under the shared lifecycle lock after a burst of closes.
        self.next_sweep = match self.archive_closed() {
            Ok(BATCH) => BATCH,
            Ok(_) => self.len() + BATCH,
            Err(error) => {
                // An unavailable temp directory must not forget IDs or stop cleanup.
                log::warn!("Could not compact closed sessions: {error}");
                self.len() + BATCH
            }
        };
    }

    fn archive_closed(&mut self) -> AppResult<usize> {
        // A repeated SSH close must still be able to retry closing its children.
        let parents: HashSet<_> = self
            .records
            .values()
            .filter_map(|r| {
                let parent = r.parent.as_deref()?;
                (r.phase() != SessionPhase::Closed).then_some(parent)
            })
            .collect();
        let closed: Vec<_> = self
            .records
            .iter()
            .filter(|(id, r)| r.phase() == SessionPhase::Closed && !parents.contains(id.as_str()))
            .take(BATCH)
            .map(|(id, _)| id.clone())
            .collect();
        if closed.is_empty() {
            return Ok(0);
        }
        // SQLite's empty filename opens a private, automatically deleted
        // temporary database. Bound its page cache even for a long-lived tray app.
        let db = if let Some(db) = &mut self.history {
            db
        } else {
            let db = Connection::open("")?;
            db.execute_batch(
                "PRAGMA cache_size = -128;
                CREATE TABLE closed(id TEXT PRIMARY KEY, kind INTEGER, owner) WITHOUT ROWID;",
            )?;
            self.history.insert(db)
        };
        let tx = db.transaction()?;
        {
            let mut insert = tx.prepare("INSERT INTO closed VALUES (?1, ?2, ?3)")?;
            for id in &closed {
                let record = &self.records[id];
                insert.execute(params![id, record.kind as u8, owner_key(&record.owner)])?;
            }
        }
        tx.commit()?;
        // Remove exactly the snapshot committed above. Asynchronous cleanup
        // could have finished for other entries while the transaction ran.
        for id in &closed {
            self.records.remove(id);
        }
        self.records.shrink_to(BATCH);
        Ok(closed.len())
    }

    pub(crate) fn has_id(&self, id: &str) -> AppResult<bool> {
        Ok(self.records.contains_key(id) || self.retired(id)?.is_some())
    }

    pub(crate) fn owned(
        &self,
        id: &str,
        owner: &SessionOwner,
    ) -> AppResult<Option<&SessionRecord>> {
        let record = self.records.get(id);
        if let Some(record) = record {
            if &record.owner != owner {
                return Err(AppError::config(
                    "session_owner_mismatch",
                    serde_json::json!({"id": id}),
                ));
            }
        } else {
            self.check_retired(id, owner, None)?;
        }
        Ok(record)
    }

    fn retired(&self, id: &str) -> AppResult<Option<(u8, Value)>> {
        let Some(history) = &self.history else {
            return Ok(None);
        };
        let mut query = history.prepare_cached("SELECT kind, owner FROM closed WHERE id = ?1")?;
        Ok(query
            .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?)
    }

    pub(super) fn check_retired(
        &self,
        id: &str,
        owner: &SessionOwner,
        kind: Option<SessionKind>,
    ) -> AppResult<()> {
        if let Some((old_kind, old_owner)) = self.retired(id)? {
            if kind.is_some_and(|k| k as u8 != old_kind) {
                return Err(AppError::config(
                    "session_kind_mismatch",
                    serde_json::json!({"id":id}),
                ));
            }
            if owner_key(owner) != old_owner {
                return Err(AppError::config(
                    "session_owner_mismatch",
                    serde_json::json!({"id":id}),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ResourceState;

    #[test]
    fn compaction_limits_each_transaction_and_retries_without_forgetting_ids() {
        let mut registry = SessionRegistry::default();
        for i in 0..3 * BATCH {
            registry.insert(
                uuid::Uuid::from_u128(i as u128).to_string(),
                SessionRecord {
                    nonce: uuid::Uuid::new_v4(),
                    kind: SessionKind::Ssh,
                    owner: SessionOwner::Window("main".into()),
                    state: ResourceState::Closed,
                    parent: None,
                },
            );
        }
        registry.before_reserve();
        assert_eq!(registry.len(), 2 * BATCH);
        let id = registry.keys().next().unwrap().clone();
        registry
            .history
            .as_ref()
            .unwrap()
            .execute_batch("PRAGMA query_only=ON")
            .unwrap();
        assert!(registry.archive_closed().is_err());
        assert_eq!(registry.len(), 2 * BATCH);
        assert!(registry.contains_key(&id));
        registry
            .history
            .as_ref()
            .unwrap()
            .execute_batch("PRAGMA query_only=OFF")
            .unwrap();
        registry.before_reserve();
        registry.before_reserve();
        assert!(registry.is_empty());
        assert!(registry.retired(&id).unwrap().is_some());
    }
}
