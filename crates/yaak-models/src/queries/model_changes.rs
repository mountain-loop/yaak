use crate::client_db::{ClientDb, WriteDb};
use crate::error::Result;
use crate::util::{ModelPayload, UpdateSource};
use rusqlite::params;
use rusqlite::types::Type;

#[derive(Debug, Clone)]
pub struct PersistedModelChange {
    pub id: i64,
    pub created_at: String,
    pub payload: ModelPayload,
}

impl PersistedModelChange {
    fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        let mut payload: ModelPayload = serde_json::from_str(&row.get::<_, String>(2)?)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(2, Type::Text, Box::new(e)))?;
        // CLI and MCP writes carry a background fallback for older pollers.
        if matches!(payload.update_source, UpdateSource::Background)
            && let Ok(source @ (UpdateSource::Cli | UpdateSource::Mcp)) =
                serde_json::from_str(&row.get::<_, String>(3)?)
        {
            payload.update_source = source;
        }
        Ok(Self { id: row.get(0)?, created_at: row.get(1)?, payload })
    }
}

impl<'a> ClientDb<'a> {
    pub fn list_model_changes_after(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<PersistedModelChange>> {
        let mut stmt = self.conn().prepare(
            r#"
                SELECT id, created_at, payload, update_source
                FROM model_changes
                WHERE id > ?1
                ORDER BY id ASC
                LIMIT ?2
            "#,
        )?;

        let items =
            stmt.query_map(params![after_id, limit as i64], PersistedModelChange::from_row)?;

        Ok(items.collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?)
    }

    pub fn list_model_changes_since(
        &self,
        since_created_at: &str,
        since_id: i64,
        limit: usize,
    ) -> Result<Vec<PersistedModelChange>> {
        let mut stmt = self.conn().prepare(
            r#"
                SELECT id, created_at, payload, update_source
                FROM model_changes
                WHERE created_at > ?1
                   OR (created_at = ?1 AND id > ?2)
                ORDER BY created_at ASC, id ASC
                LIMIT ?3
            "#,
        )?;

        let items = stmt.query_map(
            params![since_created_at, since_id, limit as i64],
            PersistedModelChange::from_row,
        )?;

        Ok(items.collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?)
    }
}

impl<'a> WriteDb<'a> {
    pub fn prune_model_changes_older_than_days(&self, days: i64) -> Result<usize> {
        let offset = format!("-{days} days");
        Ok(self.conn().resolve().execute(
            r#"
                DELETE FROM model_changes
                WHERE created_at < STRFTIME('%Y-%m-%d %H:%M:%f', 'NOW', ?1)
            "#,
            params![offset],
        )?)
    }

    pub fn prune_model_changes_older_than_hours(&self, hours: i64) -> Result<usize> {
        let offset = format!("-{hours} hours");
        Ok(self.conn().resolve().execute(
            r#"
                DELETE FROM model_changes
                WHERE created_at < STRFTIME('%Y-%m-%d %H:%M:%f', 'NOW', ?1)
            "#,
            params![offset],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init_in_memory;
    use crate::models::{HttpRequest, Workspace};
    use crate::util::ModelChangeEvent;
    use serde_json::json;

    /// Startup bootstraps rows of its own; these tests count only their own.
    fn clear_changes(query_manager: &crate::query_manager::QueryManager) {
        query_manager
            .with_tx(|db| {
                db.conn().resolve().execute("DELETE FROM model_changes", [])?;
                Ok::<_, crate::error::Error>(())
            })
            .expect("Failed to clear model changes");
    }

    #[test]
    fn external_sources_survive_live_and_persisted_events_with_legacy_payloads() {
        let (qm, _, rx) = init_in_memory().unwrap();
        let workspace = qm
            .with_tx(|db| db.upsert_workspace(&Workspace::default(), &UpdateSource::Background))
            .unwrap();
        for (source, tag) in [(UpdateSource::Cli, "cli"), (UpdateSource::Mcp, "mcp")] {
            clear_changes(&qm);
            rx.try_iter().for_each(drop);
            let request = HttpRequest { workspace_id: workspace.id.clone(), ..Default::default() };
            qm.with_tx(|db| {
                let created = db.upsert_http_request(&request, &source)?;
                db.delete_http_request(&created, &source)
            })
            .unwrap();

            let expected = json!({ "type": tag });
            assert_eq!(serde_json::to_value(UpdateSource::from(source.to_db())).unwrap(), expected);
            let db = qm.connect();
            let changes = db.list_model_changes_after(0, 10).unwrap();
            assert_eq!(changes.len(), 2);
            for change in changes {
                let live = rx.try_recv().unwrap();
                assert_eq!(serde_json::to_value(&live.update_source).unwrap(), expected);
                assert_eq!(
                    serde_json::to_value(&change.payload).unwrap(),
                    serde_json::to_value(live).unwrap()
                );
                let raw: String = db
                    .conn()
                    .resolve()
                    .query_row(
                        "SELECT payload FROM model_changes WHERE id = ?1",
                        [change.id],
                        |row| row.get(0),
                    )
                    .unwrap();
                let legacy: ModelPayload = serde_json::from_str(&raw).unwrap();
                assert!(matches!(legacy.update_source, UpdateSource::Background));
            }
        }
    }

    #[test]
    fn sync_and_import_preserve_updated_at_on_existing_requests() {
        let (qm, _, _) = init_in_memory().unwrap();
        qm.with_tx(|db| {
            let workspace =
                db.upsert_workspace(&Workspace::default(), &UpdateSource::Background)?;
            let mut request = db.upsert_http_request(
                &HttpRequest { workspace_id: workspace.id, ..Default::default() },
                &UpdateSource::Background,
            )?;
            for (source, timestamp) in [
                (UpdateSource::Sync, "2020-01-01T00:00:00"),
                (UpdateSource::Import, "2020-02-01T00:00:00"),
            ] {
                request.name = timestamp.into();
                request.updated_at = timestamp.parse().unwrap();
                let saved = db.upsert_http_request(&request, &source)?;
                assert_eq!(saved.updated_at, request.updated_at);
            }
            Ok::<_, crate::error::Error>(())
        })
        .unwrap();
    }

    #[test]
    fn records_model_changes_for_upsert_and_delete() {
        let (query_manager, blob_manager, _rx) = init_in_memory().expect("Failed to init DB");
        clear_changes(&query_manager);

        let workspace = query_manager
            .with_tx(|db| {
                db.upsert_workspace(
                    &Workspace {
                        name: "Changes Test".to_string(),
                        setting_follow_redirects: true,
                        setting_validate_certificates: true,
                        ..Default::default()
                    },
                    &UpdateSource::Sync,
                )
            })
            .expect("Failed to upsert workspace");

        let db = query_manager.connect();
        let created_changes = db.list_model_changes_after(0, 10).expect("Failed to list changes");
        assert_eq!(created_changes.len(), 1);
        assert_eq!(created_changes[0].payload.model.id(), workspace.id);
        assert_eq!(created_changes[0].payload.model.model(), "workspace");
        assert!(matches!(
            created_changes[0].payload.change,
            ModelChangeEvent::Upsert { created: true }
        ));
        assert!(matches!(created_changes[0].payload.update_source, UpdateSource::Sync));

        drop(db);
        query_manager
            .with_tx(|db| {
                db.delete_workspace_by_id(&workspace.id, &UpdateSource::Sync, &blob_manager)
            })
            .expect("Failed to delete workspace");

        let db = query_manager.connect();
        let all_changes = db.list_model_changes_after(0, 10).expect("Failed to list changes");
        assert_eq!(all_changes.len(), 2);
        assert!(matches!(all_changes[1].payload.change, ModelChangeEvent::Delete));
        assert!(all_changes[1].id > all_changes[0].id);

        let changes_after_first = db
            .list_model_changes_after(all_changes[0].id, 10)
            .expect("Failed to list changes after cursor");
        assert_eq!(changes_after_first.len(), 1);
        assert!(matches!(changes_after_first[0].payload.change, ModelChangeEvent::Delete));
    }

    #[test]
    fn prunes_old_model_changes() {
        let (query_manager, _blob_manager, _rx) = init_in_memory().expect("Failed to init DB");
        clear_changes(&query_manager);

        query_manager
            .with_tx(|db| {
                db.upsert_workspace(
                    &Workspace {
                        name: "Prune Test".to_string(),
                        setting_follow_redirects: true,
                        setting_validate_certificates: true,
                        ..Default::default()
                    },
                    &UpdateSource::Sync,
                )
            })
            .expect("Failed to upsert workspace");

        let db = query_manager.connect();
        let changes = db.list_model_changes_after(0, 10).expect("Failed to list changes");
        assert_eq!(changes.len(), 1);

        db.conn()
            .resolve()
            .execute(
                "UPDATE model_changes SET created_at = '2000-01-01 00:00:00.000' WHERE id = ?1",
                params![changes[0].id],
            )
            .expect("Failed to age model change row");

        drop(db);
        let pruned = query_manager
            .with_tx(|db| db.prune_model_changes_older_than_days(30))
            .expect("Failed to prune model changes");
        assert_eq!(pruned, 1);
        assert!(
            query_manager
                .connect()
                .list_model_changes_after(0, 10)
                .expect("Failed to list changes")
                .is_empty()
        );
    }

    #[test]
    fn list_model_changes_since_uses_timestamp_with_id_tiebreaker() {
        let (query_manager, blob_manager, _rx) = init_in_memory().expect("Failed to init DB");
        clear_changes(&query_manager);

        query_manager
            .with_tx(|db| {
                let workspace = db.upsert_workspace(
                    &Workspace {
                        name: "Cursor Test".to_string(),
                        setting_follow_redirects: true,
                        setting_validate_certificates: true,
                        ..Default::default()
                    },
                    &UpdateSource::Sync,
                )?;
                db.delete_workspace_by_id(&workspace.id, &UpdateSource::Sync, &blob_manager)
            })
            .expect("Failed to seed changes");

        let db = query_manager.connect();
        let all = db.list_model_changes_after(0, 10).expect("Failed to list changes");
        assert_eq!(all.len(), 2);

        let fixed_ts = "2026-02-16 00:00:00.000";
        db.conn()
            .resolve()
            .execute("UPDATE model_changes SET created_at = ?1", params![fixed_ts])
            .expect("Failed to normalize timestamps");

        let after_first =
            db.list_model_changes_since(fixed_ts, all[0].id, 10).expect("Failed to query cursor");
        assert_eq!(after_first.len(), 1);
        assert_eq!(after_first[0].id, all[1].id);
    }

    #[test]
    fn prunes_old_model_changes_by_hours() {
        let (query_manager, _blob_manager, _rx) = init_in_memory().expect("Failed to init DB");
        clear_changes(&query_manager);

        query_manager
            .with_tx(|db| {
                db.upsert_workspace(
                    &Workspace {
                        name: "Prune Hour Test".to_string(),
                        setting_follow_redirects: true,
                        setting_validate_certificates: true,
                        ..Default::default()
                    },
                    &UpdateSource::Sync,
                )
            })
            .expect("Failed to upsert workspace");

        let db = query_manager.connect();
        let changes = db.list_model_changes_after(0, 10).expect("Failed to list changes");
        assert_eq!(changes.len(), 1);

        db.conn()
            .resolve()
            .execute(
                "UPDATE model_changes SET created_at = STRFTIME('%Y-%m-%d %H:%M:%f', 'NOW', '-2 hours') WHERE id = ?1",
                params![changes[0].id],
            )
            .expect("Failed to age model change row");

        drop(db);
        let pruned = query_manager
            .with_tx(|db| db.prune_model_changes_older_than_hours(1))
            .expect("Failed to prune model changes");
        assert_eq!(pruned, 1);
    }

    #[test]
    fn list_model_changes_deserializes_http_response_event_payload() {
        let (query_manager, _blob_manager, _rx) = init_in_memory().expect("Failed to init DB");
        clear_changes(&query_manager);
        let db = query_manager.connect();

        let payload = json!({
            "model": {
                "model": "http_response_event",
                "id": "re_test",
                "createdAt": "2026-02-16T21:01:34.809162",
                "updatedAt": "2026-02-16T21:01:34.809163",
                "workspaceId": "wk_test",
                "responseId": "rs_test",
                "event": {
                    "type": "info",
                    "message": "hello"
                }
            },
            "updateSource": { "type": "sync" },
            "change": { "type": "upsert", "created": false }
        });

        db.conn()
            .resolve()
            .execute(
                r#"
                INSERT INTO model_changes (model, model_id, change, update_source, payload)
                VALUES (?1, ?2, ?3, ?4, ?5)
                "#,
                params![
                    "http_response_event",
                    "re_test",
                    r#"{"type":"upsert","created":false}"#,
                    r#"{"type":"sync"}"#,
                    payload.to_string(),
                ],
            )
            .expect("Failed to insert model change row");

        let changes = db.list_model_changes_after(0, 10).expect("Failed to list changes");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].payload.model.model(), "http_response_event");
        assert_eq!(changes[0].payload.model.id(), "re_test");
    }
}
