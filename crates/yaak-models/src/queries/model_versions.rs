use crate::client_db::{ClientDb, WriteDb};
use crate::error::{Error, Result};
use crate::models::{
    GrpcRequest, HttpRequest, ModelVersion, ModelVersionIden, ModelVersionReason, UpsertModelInfo,
    WebsocketRequest,
};
use crate::queries::any_request::AnyRequest;
use crate::util::UpdateSource;
use crate::versions::{
    apply_version_document, document_hash, is_legacy_version, matches_version, version_document,
};
use log::warn;
use sea_query::{Expr, ExprTrait, Query, SqliteQueryBuilder};
use sea_query_rusqlite::RusqliteBinder;

/// Unreferenced versions older than this are dropped.
const RETENTION_DAYS: i64 = 30;

/// How many unreferenced versions a request keeps, newest first.
const RETENTION_COUNT: i64 = 50;

impl<'a> ClientDb<'a> {
    pub fn get_model_version(&self, id: &str) -> Result<ModelVersion> {
        self.find_one(ModelVersionIden::Id, id)
    }

    /// The request's return point: what it held before an older request's content
    /// was loaded over it, which "Back to current request" puts back.
    ///
    /// A flag on that version rather than a row of its own, so it is deleted with
    /// the request or its workspace and moves with the request, like any version.
    pub fn get_return_point(&self, request_id: &str) -> Option<ModelVersion> {
        let mut stmt = self
            .conn()
            .prepare("SELECT * FROM model_versions WHERE model_id = ?1 AND return_point = 1")
            .ok()?;
        stmt.query_row(rusqlite::params![request_id], ModelVersion::from_row).ok()
    }

    /// Every version of one model, newest first.
    pub fn list_model_versions(&self, model_id: &str) -> Result<Vec<ModelVersion>> {
        self.find_many(ModelVersionIden::ModelId, model_id, None)
    }

    /// Whether a request's content has moved on from a given version.
    pub fn request_matches_version(&self, version: &ModelVersion) -> Result<bool> {
        let live = self.get_any_request(&version.model_id)?;
        matches_version(&version.content_hash, &live.to_value()?)
    }

    fn find_version_by_hash(&self, model_id: &str, content_hash: &str) -> Option<ModelVersion> {
        let (sql, params) = Query::select()
            .from(ModelVersionIden::Table)
            .column(sea_query::Asterisk)
            .cond_where(
                Expr::col(ModelVersionIden::ModelId)
                    .eq(model_id)
                    .and(Expr::col(ModelVersionIden::ContentHash).eq(content_hash)),
            )
            .build_rusqlite(SqliteQueryBuilder);
        let mut stmt = self.conn().prepare(sql.as_str()).ok()?;
        stmt.query_row(&*params.as_params(), ModelVersion::from_row).ok()
    }
}

impl<'a> WriteDb<'a> {
    /// Capture a request's current content, or return the version that already
    /// holds it.
    ///
    /// The single entry point for creating versions. Callers do not check
    /// whether anything changed first — that is what content addressing is for,
    /// and it is why a send, a window blur and an idle timer can all call this
    /// on the same unedited request and leave one row behind.
    pub fn snapshot_request(
        &self,
        request: &AnyRequest,
        reason: ModelVersionReason,
    ) -> Result<ModelVersion> {
        let document = version_document(&request.to_value()?)?;
        let content_hash = document_hash(&document)?;

        if let Some(existing) = self.find_version_by_hash(request.id(), &content_hash) {
            return Ok(existing);
        }

        let version = self.upsert_untracked(&ModelVersion {
            workspace_id: request.workspace_id().to_string(),
            model_type: request.model_type().to_string(),
            model_id: request.id().to_string(),
            content_hash: content_hash.clone(),
            document,
            reason,
            ..Default::default()
        });

        let version = match version {
            Ok(version) => version,
            // Two sends of the same request can both miss the lookup above and
            // race to insert. The unique index settles it, and the loser wants
            // exactly what the winner wrote.
            Err(err) => match self.find_version_by_hash(request.id(), &content_hash) {
                Some(existing) => return Ok(existing),
                None => return Err(err),
            },
        };

        self.prune_model_versions(request.id())?;

        Ok(version)
    }

    pub fn snapshot_request_by_id(
        &self,
        request_id: &str,
        reason: ModelVersionReason,
    ) -> Result<ModelVersion> {
        self.snapshot_request(&self.get_any_request(request_id)?, reason)
    }

    /// What a send calls when all it has is the request's id: capture the
    /// stored row, and don't make a fuss.
    ///
    /// For sends whose request may not be the stored one: a plugin can send a
    /// request it has already rendered, and a version of that would hold
    /// literal values, secrets included, where the user wrote templates. The
    /// stored row is what a restore should put back. A request with no id or
    /// no stored row is ephemeral and has nothing to version.
    pub fn snapshot_stored_request_for_send(&self, request_id: &str) -> Option<String> {
        if request_id.is_empty() {
            return None;
        }
        match self.get_any_request(request_id) {
            Ok(stored) => self.snapshot_request_for_send(&stored),
            Err(Error::ModelNotFound(_)) => None,
            Err(err) => {
                warn!("Failed to load request to snapshot before send: {err}");
                None
            }
        }
    }

    /// What a send calls with the stored request it loaded: capture it, and
    /// don't make a fuss.
    ///
    /// The caller must pass the request as stored, never a resolved or rendered
    /// copy; with only an id, use [`Self::snapshot_stored_request_for_send`].
    /// A send is not worth failing over history that couldn't be written, and
    /// a request with no id is ephemeral and has nothing to version. Either way
    /// the response just has no version to offer.
    pub fn snapshot_request_for_send(&self, request: &AnyRequest) -> Option<String> {
        if request.id().is_empty() {
            return None;
        }
        // A send settles which content is current, whatever sent it (the app, the
        // CLI with the app closed, a plugin), so the way back ends here
        if let Err(err) = self.clear_return_point(request.id()) {
            warn!("Failed to clear the return point before send: {err}");
        }
        match self.snapshot_request(request, ModelVersionReason::Send) {
            Ok(version) => Some(version.id),
            Err(err) => {
                warn!("Failed to snapshot request before send: {err}");
                None
            }
        }
    }

    /// Write a version's content back over the live request.
    ///
    /// Anything the live request has picked up since its last version is
    /// captured first, so a restore is never the thing that loses an edit. The
    /// content being written already has a version — the one being restored —
    /// so this leaves no new row behind.
    ///
    /// Returns the restored request and that rescue version: what the request
    /// held just before, which the frontend keeps as a point to return to.
    pub fn restore_request_version(
        &self,
        version_id: &str,
        source: &UpdateSource,
    ) -> Result<(AnyRequest, ModelVersion)> {
        let version = self.get_model_version(version_id)?;
        let live = self.get_any_request(&version.model_id)?;
        let rescue = self.snapshot_request(&live, ModelVersionReason::Restore)?;

        let restored = self.request_with_version_content(&live, &version)?;
        let restored = match restored {
            AnyRequest::HttpRequest(r) => {
                AnyRequest::HttpRequest(self.upsert_http_request(&r, source)?)
            }
            AnyRequest::GrpcRequest(r) => {
                AnyRequest::GrpcRequest(self.upsert_grpc_request(&r, source)?)
            }
            AnyRequest::WebsocketRequest(r) => {
                AnyRequest::WebsocketRequest(self.upsert_websocket_request(&r, source)?)
            }
        };
        Ok((restored, rescue))
    }

    /// "Load this request": restore a version in place, keeping a way back.
    ///
    /// What the request held a moment before (unsent edits included) becomes its
    /// return point, unless it already has one: loading again from another
    /// response keeps the way back to where all this started.
    pub fn load_request_version(
        &self,
        version_id: &str,
        source: &UpdateSource,
    ) -> Result<(AnyRequest, ModelVersion)> {
        let version = self.get_model_version(version_id)?;
        let had_return_point = self.get_return_point(&version.model_id).is_some();
        let (restored, rescue) = self.restore_request_version(version_id, source)?;
        // Nothing to go back to when the request already held this content
        if !had_return_point && rescue.id != version.id {
            self.set_return_point(&rescue)?;
        }
        Ok((restored, rescue))
    }

    /// "Back to current request": put the return point back and let it go.
    /// Returns the restored request, or nothing when there was no way back.
    pub fn back_to_return_point(
        &self,
        request_id: &str,
        source: &UpdateSource,
    ) -> Result<Option<AnyRequest>> {
        let Some(return_point) = self.get_return_point(request_id) else {
            return Ok(None);
        };
        let (restored, _) = self.restore_request_version(&return_point.id, source)?;
        // Restoring it already reached its content, which clears it; say so anyway
        self.clear_return_point(request_id)?;
        Ok(Some(restored))
    }

    fn set_return_point(&self, version: &ModelVersion) -> Result<()> {
        self.clear_return_point(&version.model_id)?;
        self.conn().execute(
            "UPDATE model_versions SET return_point = 1 WHERE id = ?1",
            rusqlite::params![version.id],
        )?;
        Ok(())
    }

    pub fn clear_return_point(&self, request_id: &str) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE model_versions SET return_point = 0 WHERE model_id = ?1 AND return_point = 1",
            rusqlite::params![request_id],
        )?)
    }

    /// Let the return point go once the request holds its content again, however it
    /// got there: Back, an undo, or typing it back by hand. Called on every request
    /// write, so a later edit can't revive a way back the user already took. Costs
    /// one indexed lookup when there is no return point, which is almost always.
    pub(crate) fn settle_return_point<T: serde::Serialize>(
        &self,
        request_id: &str,
        request: &T,
    ) -> Result<()> {
        let Some(return_point) = self.get_return_point(request_id) else {
            return Ok(());
        };
        if matches_version(&return_point.content_hash, request)? {
            self.clear_return_point(request_id)?;
        }
        Ok(())
    }

    /// Make a new request beside the original with a version's content.
    ///
    /// The version's content over the live request's placement (folder, sort
    /// position, workspace), then the same duplicate every request gets: a new
    /// id, just below the original, with a name that doesn't clash with its
    /// siblings. The original is not touched.
    pub fn duplicate_request_version(
        &self,
        version_id: &str,
        source: &UpdateSource,
    ) -> Result<AnyRequest> {
        let version = self.get_model_version(version_id)?;
        let live = self.get_any_request(&version.model_id)?;
        Ok(match self.request_with_version_content(&live, &version)? {
            AnyRequest::HttpRequest(r) => {
                AnyRequest::HttpRequest(self.duplicate_http_request(&r, source)?)
            }
            AnyRequest::GrpcRequest(r) => {
                AnyRequest::GrpcRequest(self.duplicate_grpc_request(&r, source)?)
            }
            AnyRequest::WebsocketRequest(r) => {
                AnyRequest::WebsocketRequest(self.duplicate_websocket_request(&r, source)?)
            }
        })
    }

    /// The live request with a version's content laid over it, not yet written.
    fn request_with_version_content(
        &self,
        live: &AnyRequest,
        version: &ModelVersion,
    ) -> Result<AnyRequest> {
        let merged = apply_version_document(
            &live.to_value()?,
            &version.document,
            is_legacy_version(&version.content_hash),
        );
        Ok(match live {
            AnyRequest::HttpRequest(_) => {
                AnyRequest::HttpRequest(serde_json::from_value::<HttpRequest>(merged)?)
            }
            AnyRequest::GrpcRequest(_) => {
                AnyRequest::GrpcRequest(serde_json::from_value::<GrpcRequest>(merged)?)
            }
            AnyRequest::WebsocketRequest(_) => {
                AnyRequest::WebsocketRequest(serde_json::from_value::<WebsocketRequest>(merged)?)
            }
        })
    }

    pub fn delete_model_versions_for_model(&self, model_id: &str) -> Result<usize> {
        self.delete_many_untracked::<ModelVersion>(ModelVersionIden::ModelId, model_id)
    }

    /// Keep a request's versions in the workspace the request is in.
    ///
    /// A workspace delete removes its versions by workspace, so a request moved
    /// to another workspace must take its history with it, or deleting the old
    /// workspace would delete versions that responses in the new one point at.
    /// Called on every request write; when nothing moved it changes no rows.
    pub(crate) fn move_model_versions_to_workspace(
        &self,
        model_id: &str,
        workspace_id: &str,
    ) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE model_versions SET workspace_id = ?2 WHERE model_id = ?1 AND workspace_id != ?2",
            rusqlite::params![model_id, workspace_id],
        )?)
    }

    /// Drop the versions a request no longer needs.
    ///
    /// A version referenced by a response outlives retention entirely — the
    /// point of the feature is that an old response can still show what sent
    /// it — and so does the request's return point, the content "Back to
    /// current request" puts back. Everything else is history the user has not
    /// asked to keep, and survives only while it is both recent and among the
    /// newest few.
    pub fn prune_model_versions(&self, model_id: &str) -> Result<usize> {
        let cutoff = format!("-{RETENTION_DAYS} days");
        let sql = r#"
            DELETE FROM model_versions
            WHERE model_id = ?1
              AND return_point = 0
              AND id NOT IN (
                  SELECT version_id FROM http_responses WHERE request_id = ?1 AND version_id IS NOT NULL
                  UNION
                  SELECT version_id FROM grpc_connections WHERE request_id = ?1 AND version_id IS NOT NULL
                  UNION
                  SELECT version_id FROM websocket_connections WHERE request_id = ?1 AND version_id IS NOT NULL
              )
              AND (
                  created_at < datetime('now', ?2)
                  OR id NOT IN (
                      SELECT id FROM model_versions WHERE model_id = ?1
                      ORDER BY created_at DESC, rowid DESC LIMIT ?3
                  )
              )
        "#;
        Ok(self.conn().execute(sql, rusqlite::params![model_id, cutoff, RETENTION_COUNT])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob_manager::BlobManager;
    use crate::init_in_memory;
    use crate::models::{HttpRequest, HttpResponse, Workspace};

    fn source() -> UpdateSource {
        UpdateSource::Background
    }

    /// Run a test inside one write transaction on a fresh database. Reads
    /// inside it see the transaction's own writes.
    fn with_db(test: impl FnOnce(&WriteDb, &BlobManager)) {
        let (query_manager, blobs, _rx) = init_in_memory().expect("Failed to init DB");
        query_manager
            .with_tx(|db| {
                test(db, &blobs);
                Ok::<_, crate::error::Error>(())
            })
            .expect("Failed to run test transaction");
    }

    fn seed(db: &WriteDb) -> (Workspace, HttpRequest) {
        let workspace = db
            .upsert_workspace(
                &Workspace { name: "Versions".to_string(), ..Default::default() },
                &source(),
            )
            .expect("Failed to upsert workspace");
        let request = db
            .upsert_http_request(
                &HttpRequest {
                    workspace_id: workspace.id.clone(),
                    name: "Original".to_string(),
                    url: "https://example.com/one".to_string(),
                    ..Default::default()
                },
                &source(),
            )
            .expect("Failed to upsert request");
        (workspace, request)
    }

    fn snapshot(db: &WriteDb, request_id: &str, reason: ModelVersionReason) -> ModelVersion {
        db.snapshot_request_by_id(request_id, reason).expect("Failed to snapshot")
    }

    #[test]
    fn snapshotting_unchanged_content_reuses_the_same_version() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);

            let first = snapshot(db, &request.id, ModelVersionReason::Send);
            let second = snapshot(db, &request.id, ModelVersionReason::Idle);
            let third = snapshot(db, &request.id, ModelVersionReason::Switch);

            assert_eq!(first.id, second.id);
            assert_eq!(first.id, third.id);
            // The first capture's reason is the one that sticks; a version is its content
            assert_eq!(second.reason, ModelVersionReason::Send);
            assert_eq!(db.list_model_versions(&request.id).unwrap().len(), 1);
        });
    }

    #[test]
    fn bookkeeping_writes_do_not_mint_a_version() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);

            let first = snapshot(db, &request.id, ModelVersionReason::Send);

            let folder = db
                .upsert_folder(
                    &crate::models::Folder {
                        workspace_id: request.workspace_id.clone(),
                        ..Default::default()
                    },
                    &source(),
                )
                .unwrap();
            db.upsert_http_request(
                &HttpRequest {
                    folder_id: Some(folder.id),
                    sort_priority: 42.0,
                    ..db.get_http_request(&request.id).unwrap()
                },
                &source(),
            )
            .unwrap();

            assert_eq!(snapshot(db, &request.id, ModelVersionReason::Idle).id, first.id);
            assert_eq!(db.list_model_versions(&request.id).unwrap().len(), 1);
        });
    }

    /// A request authenticated by a plugin whose form has an input named `id`.
    fn with_auth_id(db: &WriteDb, request: &HttpRequest, client_id: &str) -> HttpRequest {
        db.upsert_http_request(
            &HttpRequest {
                authentication_type: Some("custom-plugin".to_string()),
                authentication: [
                    ("id".to_string(), serde_json::json!(client_id)),
                    ("secret".to_string(), serde_json::json!("dummy-secret")),
                ]
                .into(),
                ..db.get_http_request(&request.id).unwrap()
            },
            &source(),
        )
        .unwrap()
    }

    fn auth_id(db: &WriteDb, request_id: &str) -> Option<serde_json::Value> {
        db.get_http_request(request_id).unwrap().authentication.get("id").cloned()
    }

    /// An `id` in the authentication map is a credential, not a row id: changing it
    /// is an edit, and a version keeps it and puts it back.
    #[test]
    fn an_auth_input_named_id_is_versioned_and_restored() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);
            with_auth_id(db, &request, "client-a");
            let a = snapshot(db, &request.id, ModelVersionReason::Send);
            assert_eq!(a.document["authentication"]["id"], "client-a");

            with_auth_id(db, &request, "client-b");
            assert!(!db.request_matches_version(&a).unwrap(), "a new client id is a change");
            let b = snapshot(db, &request.id, ModelVersionReason::Send);
            assert_ne!(a.id, b.id);

            db.load_request_version(&a.id, &source()).unwrap();
            assert_eq!(auth_id(db, &request.id), Some(serde_json::json!("client-a")));
            db.back_to_return_point(&request.id, &source()).unwrap();
            assert_eq!(auth_id(db, &request.id), Some(serde_json::json!("client-b")));
        });
    }

    /// Versions saved before `v2:` had every `id` stripped and keep their `v1:` hash.
    /// They must still match an unchanged request (so old responses don't all say
    /// their request changed), keep their response links, and not delete a credential
    /// they never recorded when loaded.
    #[test]
    fn versions_saved_before_v2_still_match_and_restore_without_losing_ids() {
        with_db(|db, blobs| {
            let (workspace, request) = seed(db);
            let request = with_auth_id(db, &request, "client-a");

            // A version as the old code saved it
            let old_document = crate::versions::document_like_version("v1:", &request).unwrap();
            assert!(old_document["authentication"].get("id").is_none());
            let legacy = db
                .upsert_untracked(&ModelVersion {
                    workspace_id: request.workspace_id.clone(),
                    model_type: "http_request".to_string(),
                    model_id: request.id.clone(),
                    content_hash: crate::content::content_hash(&old_document).unwrap(),
                    document: old_document,
                    reason: ModelVersionReason::Send,
                    ..Default::default()
                })
                .unwrap();
            assert!(legacy.content_hash.starts_with("v1:"));
            db.upsert_http_response(
                &HttpResponse {
                    request_id: request.id.clone(),
                    workspace_id: workspace.id.clone(),
                    version_id: Some(legacy.id.clone()),
                    ..Default::default()
                },
                &source(),
                blobs,
            )
            .unwrap();

            // Unchanged request: still the same as its old version
            assert!(db.request_matches_version(&legacy).unwrap());

            // The next send saves the new format once; the old version and its link stay
            let fresh = snapshot(db, &request.id, ModelVersionReason::Send);
            assert!(fresh.content_hash.starts_with("v2:"));
            assert_eq!(db.get_model_version(&legacy.id).unwrap().id, legacy.id);

            // Loading the old version after an edit puts its content back without
            // deleting the auth id it never recorded
            set_url(db, &request, "https://example.com/edited");
            with_auth_id(db, &request, "client-b");
            db.load_request_version(&legacy.id, &source()).unwrap();
            assert_eq!(live_url(db, &request.id), "https://example.com/one");
            assert_eq!(auth_id(db, &request.id), Some(serde_json::json!("client-b")));
        });
    }

    /// The pair editor writes a generated `id` into every header row the first
    /// time it touches a request, and that write reaches the database like any
    /// other. Without nested id stripping, merely opening a request would mint
    /// a version whose diff is nothing but ids.
    #[test]
    fn row_ids_written_by_the_editor_do_not_mint_a_version() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);

            let header = |id: Option<&str>| crate::models::HttpRequestHeader {
                name: "Accept".to_string(),
                value: "application/json".to_string(),
                id: id.map(str::to_string),
                ..Default::default()
            };

            let request = db
                .upsert_http_request(
                    &HttpRequest { headers: vec![header(None)], ..request },
                    &source(),
                )
                .unwrap();
            let first = snapshot(db, &request.id, ModelVersionReason::Send);

            // Opening the request in the editor fills the row id in
            db.upsert_http_request(
                &HttpRequest { headers: vec![header(Some("row_generated"))], ..request.clone() },
                &source(),
            )
            .unwrap();

            assert_eq!(snapshot(db, &request.id, ModelVersionReason::Idle).id, first.id);
            assert_eq!(db.list_model_versions(&request.id).unwrap().len(), 1);

            // A real edit to the same row still counts
            db.upsert_http_request(
                &HttpRequest {
                    headers: vec![crate::models::HttpRequestHeader {
                        value: "text/plain".to_string(),
                        ..header(Some("row_generated"))
                    }],
                    ..request.clone()
                },
                &source(),
            )
            .unwrap();
            assert_ne!(snapshot(db, &request.id, ModelVersionReason::Idle).id, first.id);
        });
    }

    #[test]
    fn editing_content_mints_a_version() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);

            snapshot(db, &request.id, ModelVersionReason::Send);
            db.upsert_http_request(
                &HttpRequest { url: "https://example.com/two".to_string(), ..request.clone() },
                &source(),
            )
            .unwrap();
            snapshot(db, &request.id, ModelVersionReason::Idle);

            assert_eq!(db.list_model_versions(&request.id).unwrap().len(), 2);
        });
    }

    #[test]
    fn restoring_writes_the_old_content_back_without_a_new_version() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);

            let original = snapshot(db, &request.id, ModelVersionReason::Send);
            db.upsert_http_request(
                &HttpRequest {
                    url: "https://example.com/two".to_string(),
                    name: "Edited".to_string(),
                    ..request.clone()
                },
                &source(),
            )
            .unwrap();
            let edited = snapshot(db, &request.id, ModelVersionReason::Idle);

            db.restore_request_version(&original.id, &source()).expect("Failed to restore");

            let live = db.get_http_request(&request.id).unwrap();
            assert_eq!(live.url, "https://example.com/one");
            assert_eq!(live.name, "Original");
            assert_eq!(live.id, request.id);

            // The restored content already had a version, and the edit it replaced
            // still has its own, so nothing new appears
            let versions = db.list_model_versions(&request.id).unwrap();
            assert_eq!(versions.len(), 2);
            assert!(versions.iter().any(|v| v.id == original.id));
            assert!(versions.iter().any(|v| v.id == edited.id));
        });
    }

    /// The case restore exists to be safe for: an edit that was never captured.
    #[test]
    fn restoring_captures_uncaptured_edits_first() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);

            let original = snapshot(db, &request.id, ModelVersionReason::Send);
            db.upsert_http_request(
                &HttpRequest { url: "https://example.com/unsaved".to_string(), ..request.clone() },
                &source(),
            )
            .unwrap();

            let (_restored, rescue) =
                db.restore_request_version(&original.id, &source()).expect("Failed to restore");

            let versions = db.list_model_versions(&request.id).unwrap();
            assert_eq!(versions.len(), 2);
            let rescued = versions.iter().find(|v| v.id != original.id).unwrap();
            assert_eq!(rescued.reason, ModelVersionReason::Restore);
            assert_eq!(rescued.document.get("url").unwrap(), "https://example.com/unsaved");
            // What restore hands back is that rescue, the point to return to
            assert_eq!(rescue.id, rescued.id);

            // Restoring the rescue puts the unsaved edit back
            db.restore_request_version(&rescue.id, &source()).expect("Failed to restore back");
            assert_eq!(
                db.get_http_request(&request.id).unwrap().url,
                "https://example.com/unsaved"
            );
        });
    }

    #[test]
    fn duplicating_a_version_makes_a_new_request_beside_the_original() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);
            let folder = db
                .upsert_folder(
                    &crate::models::Folder {
                        workspace_id: request.workspace_id.clone(),
                        ..Default::default()
                    },
                    &source(),
                )
                .unwrap();
            let request = db
                .upsert_http_request(
                    &HttpRequest { folder_id: Some(folder.id.clone()), ..request },
                    &source(),
                )
                .unwrap();
            let original = snapshot(db, &request.id, ModelVersionReason::Send);
            let live = db
                .upsert_http_request(
                    &HttpRequest {
                        url: "https://example.com/two".to_string(),
                        name: "Edited".to_string(),
                        ..request.clone()
                    },
                    &source(),
                )
                .unwrap();

            let copy = match db.duplicate_request_version(&original.id, &source()).unwrap() {
                AnyRequest::HttpRequest(r) => r,
                _ => panic!("an HTTP request's version duplicates as one"),
            };

            assert_ne!(copy.id, request.id);
            assert_eq!(copy.url, "https://example.com/one");
            // Named and placed the way any duplicate is: beside the original, with
            // the version's name, which no sibling (the original is now "Edited") holds
            assert_eq!(copy.name, "Original");
            assert_eq!(copy.folder_id, Some(folder.id));
            assert_eq!(copy.sort_priority, live.sort_priority + 0.001);
            // The original is untouched
            assert_eq!(db.get_http_request(&request.id).unwrap().url, "https://example.com/two");
        });
    }

    #[test]
    fn request_matches_version_tracks_the_live_content() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);

            let version = snapshot(db, &request.id, ModelVersionReason::Send);
            assert!(db.request_matches_version(&version).unwrap());

            db.upsert_http_request(
                &HttpRequest { url: "https://example.com/two".to_string(), ..request.clone() },
                &source(),
            )
            .unwrap();
            assert!(!db.request_matches_version(&version).unwrap());
        });
    }

    /// Write `count` distinct versions by walking the request's URL forward.
    fn make_versions(db: &WriteDb, request: &HttpRequest, count: usize) -> Vec<ModelVersion> {
        (0..count)
            .map(|i| {
                db.upsert_http_request(
                    &HttpRequest { url: format!("https://example.com/{i}"), ..request.clone() },
                    &source(),
                )
                .unwrap();
                snapshot(db, &request.id, ModelVersionReason::Idle)
            })
            .collect()
    }

    #[test]
    fn unreferenced_versions_are_pruned_to_the_newest_fifty() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);

            let versions = make_versions(db, &request, RETENTION_COUNT as usize + 10);

            let kept = db.list_model_versions(&request.id).unwrap();
            assert_eq!(kept.len(), RETENTION_COUNT as usize);
            // The oldest went first
            assert!(!kept.iter().any(|v| v.id == versions[0].id));
            assert!(kept.iter().any(|v| v.id == versions.last().unwrap().id));
        });
    }

    #[test]
    fn a_referenced_version_survives_retention() {
        with_db(|db, blobs| {
            let (workspace, request) = seed(db);

            let pinned = snapshot(db, &request.id, ModelVersionReason::Send);
            db.upsert_http_response(
                &HttpResponse {
                    request_id: request.id.clone(),
                    workspace_id: workspace.id.clone(),
                    version_id: Some(pinned.id.clone()),
                    ..Default::default()
                },
                &source(),
                blobs,
            )
            .unwrap();

            make_versions(db, &request, RETENTION_COUNT as usize + 10);

            let kept = db.list_model_versions(&request.id).unwrap();
            assert!(
                kept.iter().any(|v| v.id == pinned.id),
                "a version a response points at must outlive retention",
            );
        });
    }

    /// A return point is the only copy of edits made before loading an older
    /// request, and no response points at it, so pruning has to know about it.
    /// The request's live URL.
    fn live_url(db: &WriteDb, request_id: &str) -> String {
        db.get_http_request(request_id).unwrap().url
    }

    fn set_url(db: &WriteDb, request: &HttpRequest, url: &str) {
        db.upsert_http_request(
            &HttpRequest { url: url.to_string(), ..db.get_http_request(&request.id).unwrap() },
            &source(),
        )
        .unwrap();
    }

    fn return_point_url(db: &WriteDb, request_id: &str) -> Option<String> {
        db.get_return_point(request_id)
            .map(|v| v.document.get("url").unwrap().as_str().unwrap().to_string())
    }

    /// A request sent as /one, then edited to an unsent draft, with /one loaded back
    /// over it. Returns the request and the version of /one.
    fn load_over_a_draft(db: &WriteDb) -> (Workspace, HttpRequest, ModelVersion) {
        let (workspace, request) = seed(db);
        let sent = snapshot(db, &request.id, ModelVersionReason::Send);
        set_url(db, &request, "https://example.com/draft");
        db.load_request_version(&sent.id, &source()).expect("Failed to load");
        (workspace, request, sent)
    }

    #[test]
    fn load_keeps_the_unsent_draft_as_the_return_point_and_back_restores_it() {
        with_db(|db, _blobs| {
            let (_workspace, request, _sent) = load_over_a_draft(db);
            assert_eq!(live_url(db, &request.id), "https://example.com/one");
            assert_eq!(
                return_point_url(db, &request.id).as_deref(),
                Some("https://example.com/draft")
            );

            let back = db.back_to_return_point(&request.id, &source()).unwrap();
            assert!(back.is_some());
            assert_eq!(live_url(db, &request.id), "https://example.com/draft");
            assert!(db.get_return_point(&request.id).is_none(), "Back uses the way back up");
            assert!(db.back_to_return_point(&request.id, &source()).unwrap().is_none());
        });
    }

    #[test]
    fn loading_again_keeps_the_original_draft() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);
            let one = snapshot(db, &request.id, ModelVersionReason::Send);
            set_url(db, &request, "https://example.com/two");
            let two = snapshot(db, &request.id, ModelVersionReason::Send);
            set_url(db, &request, "https://example.com/draft");

            db.load_request_version(&one.id, &source()).unwrap();
            db.load_request_version(&two.id, &source()).unwrap();
            assert_eq!(live_url(db, &request.id), "https://example.com/two");
            assert_eq!(
                return_point_url(db, &request.id).as_deref(),
                Some("https://example.com/draft")
            );

            db.back_to_return_point(&request.id, &source()).unwrap();
            assert_eq!(live_url(db, &request.id), "https://example.com/draft");
        });
    }

    /// Typing the saved content back by hand is as good as Back: the way back is used
    /// up, and a later edit must not revive it.
    #[test]
    fn reaching_the_saved_content_clears_it_and_a_later_edit_does_not_bring_it_back() {
        with_db(|db, _blobs| {
            let (_workspace, request, _sent) = load_over_a_draft(db);
            set_url(db, &request, "https://example.com/draft");
            assert!(db.get_return_point(&request.id).is_none());

            set_url(db, &request, "https://example.com/later");
            assert!(db.get_return_point(&request.id).is_none());
            assert!(db.back_to_return_point(&request.id, &source()).unwrap().is_none());
            assert_eq!(live_url(db, &request.id), "https://example.com/later");
        });
    }

    #[test]
    fn an_edit_that_does_not_reach_the_saved_content_keeps_it() {
        with_db(|db, _blobs| {
            let (_workspace, request, _sent) = load_over_a_draft(db);
            set_url(db, &request, "https://example.com/elsewhere");
            assert_eq!(
                return_point_url(db, &request.id).as_deref(),
                Some("https://example.com/draft")
            );
        });
    }

    #[test]
    fn a_send_clears_it_and_a_later_edit_does_not_bring_it_back() {
        with_db(|db, _blobs| {
            let (_workspace, request, _sent) = load_over_a_draft(db);
            let live = db.get_any_request(&request.id).unwrap();
            assert!(db.snapshot_request_for_send(&live).is_some());
            assert!(db.get_return_point(&request.id).is_none());

            set_url(db, &request, "https://example.com/later");
            assert!(db.get_return_point(&request.id).is_none());
        });
    }

    #[test]
    fn deleting_the_request_clears_it() {
        with_db(|db, _blobs| {
            let (_workspace, request, _sent) = load_over_a_draft(db);
            db.delete_http_request_by_id(&request.id, &source()).unwrap();
            assert!(db.get_return_point(&request.id).is_none());
            assert!(db.list_model_versions(&request.id).unwrap().is_empty());
        });
    }

    #[test]
    fn deleting_the_workspace_clears_it() {
        with_db(|db, blobs| {
            let (workspace, request, _sent) = load_over_a_draft(db);
            db.delete_workspace(&workspace, &source(), blobs).unwrap();
            assert!(db.get_return_point(&request.id).is_none());
        });
    }

    /// A return point is the only copy of the draft it holds, and no response points
    /// at it, so pruning has to know about it.
    #[test]
    fn a_return_point_survives_retention_until_it_is_cleared() {
        with_db(|db, _blobs| {
            let (_workspace, request, _sent) = load_over_a_draft(db);
            let return_point = db.get_return_point(&request.id).unwrap();
            db.conn()
                .execute(
                    "UPDATE model_versions SET created_at = datetime('now', '-31 days') WHERE id = ?1",
                    rusqlite::params![return_point.id],
                )
                .unwrap();

            // Past both the count and the age limit
            make_versions(db, &request, RETENTION_COUNT as usize + 10);
            assert_eq!(
                db.get_return_point(&request.id).map(|v| v.id),
                Some(return_point.id.clone()),
                "an active return point must outlive retention",
            );

            // Cleared, it is history like any other
            db.clear_return_point(&request.id).unwrap();
            make_versions(db, &request, 1);
            assert!(
                !db.list_model_versions(&request.id)
                    .unwrap()
                    .iter()
                    .any(|v| v.id == return_point.id)
            );
        });
    }

    #[test]
    fn unreferenced_versions_expire_after_thirty_days() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);

            let old = snapshot(db, &request.id, ModelVersionReason::Send);
            db.conn()
                .execute(
                    "UPDATE model_versions SET created_at = datetime('now', '-31 days') WHERE id = ?1",
                    rusqlite::params![old.id],
                )
                .unwrap();

            // Any later capture prunes
            db.upsert_http_request(
                &HttpRequest { url: "https://example.com/two".to_string(), ..request.clone() },
                &source(),
            )
            .unwrap();
            let fresh = snapshot(db, &request.id, ModelVersionReason::Idle);

            let kept = db.list_model_versions(&request.id).unwrap();
            assert_eq!(kept.len(), 1);
            assert_eq!(kept[0].id, fresh.id);
        });
    }

    #[test]
    fn deleting_a_request_deletes_its_versions() {
        with_db(|db, _blobs| {
            let (_workspace, request) = seed(db);

            make_versions(db, &request, 3);
            assert!(!db.list_model_versions(&request.id).unwrap().is_empty());

            db.delete_http_request_by_id(&request.id, &source()).unwrap();
            assert!(db.list_model_versions(&request.id).unwrap().is_empty());
        });
    }

    #[test]
    fn deleting_a_workspace_deletes_its_requests_versions() {
        with_db(|db, blobs| {
            let (workspace, request) = seed(db);
            make_versions(db, &request, 2);

            db.delete_workspace(&workspace, &source(), blobs).unwrap();
            assert!(db.list_model_versions(&request.id).unwrap().is_empty());
        });
    }

    /// A moved request takes its history along: deleting the workspace it
    /// left must not delete versions its responses in the new one point at.
    #[test]
    fn a_moved_request_keeps_its_versions_when_its_old_workspace_is_deleted() {
        with_db(|db, blobs| {
            let (old_workspace, request) = seed(db);
            let version = snapshot(db, &request.id, ModelVersionReason::Send);

            let new_workspace = db
                .upsert_workspace(
                    &Workspace { name: "Elsewhere".to_string(), ..Default::default() },
                    &source(),
                )
                .unwrap();
            let moved = db
                .upsert_http_request(
                    &HttpRequest { workspace_id: new_workspace.id.clone(), ..request.clone() },
                    &source(),
                )
                .unwrap();

            // Moving changes no content, so a send from the new workspace
            // reuses the version, and a response there points at it
            let sent = snapshot(db, &moved.id, ModelVersionReason::Send);
            assert_eq!(sent.id, version.id);
            db.upsert_http_response(
                &HttpResponse {
                    request_id: moved.id.clone(),
                    workspace_id: new_workspace.id.clone(),
                    version_id: Some(version.id.clone()),
                    ..Default::default()
                },
                &source(),
                blobs,
            )
            .unwrap();

            db.delete_workspace(&old_workspace, &source(), blobs).unwrap();

            let survived = db.get_model_version(&version.id).expect("the version must survive");
            assert_eq!(survived.workspace_id, new_workspace.id);
            assert!(db.request_matches_version(&survived).unwrap());
        });
    }
}
