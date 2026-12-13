#![allow(dead_code)]

pub mod http_server;

use assert_cmd::Command;
use assert_cmd::cargo::cargo_bin_cmd;
use std::path::Path;
use yaak_models::models::{
    AnyModel, Folder, GrpcRequest, HttpRequest, WebsocketRequest, Workspace,
};
use yaak_models::query_manager::QueryManager;
use yaak_models::util::{ModelChangeEvent, UpdateSource};

pub fn cli_cmd(data_dir: &Path) -> Command {
    let mut cmd = cargo_bin_cmd!("yaak");
    cmd.arg("--data-dir").arg(data_dir);
    cmd
}

pub fn parse_created_id(stdout: &[u8], label: &str) -> String {
    String::from_utf8_lossy(stdout)
        .trim()
        .split_once(": ")
        .map(|(_, id)| id.to_string())
        .unwrap_or_else(|| panic!("Expected id in '{label}' output"))
}

pub fn query_manager(data_dir: &Path) -> QueryManager {
    let db_path = data_dir.join("db.sqlite");
    let blob_path = data_dir.join("blobs.sqlite");
    let (query_manager, _blob_manager, _rx) =
        yaak_models::init_standalone(&db_path, &blob_path).expect("Failed to initialize DB");
    query_manager
}

pub fn seed_workspace(data_dir: &Path, workspace_id: &str) {
    let workspace = Workspace {
        id: workspace_id.to_string(),
        name: "Seed Workspace".to_string(),
        description: "Seeded for integration tests".to_string(),
        ..Default::default()
    };

    query_manager(data_dir)
        .with_tx(|tx| tx.upsert_workspace(&workspace, &UpdateSource::Sync))
        .expect("Failed to seed workspace");
}

pub fn seed_request(data_dir: &Path, workspace_id: &str, request_id: &str) {
    let request = HttpRequest {
        id: request_id.to_string(),
        workspace_id: workspace_id.to_string(),
        name: "Seeded Request".to_string(),
        method: "GET".to_string(),
        url: "https://example.com".to_string(),
        ..Default::default()
    };

    query_manager(data_dir)
        .with_tx(|tx| tx.upsert_http_request(&request, &UpdateSource::Sync))
        .expect("Failed to seed request");
}

/// Keep the reader open across the child process write, just like the desktop app.
pub fn assert_request_edit(reader: &QueryManager, before: &HttpRequest, source: &str) {
    let db = reader.connect();
    let after = db.get_http_request(&before.id).unwrap();
    assert_eq!(after.name, "Renamed");
    assert_eq!(after.created_at, before.created_at);
    assert!(after.updated_at > before.updated_at);

    let changes = db.list_model_changes_since("", 0, 200).unwrap();
    let edits: Vec<_> = changes
        .iter()
        .filter(|c| {
            c.payload.model.id() == before.id
                && matches!(c.payload.change, ModelChangeEvent::Upsert { created: false })
        })
        .collect();
    assert_eq!(edits.len(), 1);
    let payload = &edits[0].payload;
    assert_eq!(serde_json::to_value(payload).unwrap()["updateSource"]["type"], source);
    let AnyModel::HttpRequest(request) = &payload.model else {
        panic!("expected HTTP request")
    };
    assert_eq!(request.name, after.name);
    assert_eq!(request.updated_at, after.updated_at);
}

/// What the app does before closing: a request sent at `sent_url`, edited to an unsent
/// draft at `draft_url`, then the sent version loaded back over it. Leaves the draft as
/// the request's return point.
pub fn load_over_a_draft(
    data_dir: &Path,
    workspace_id: &str,
    request_id: &str,
    sent_url: &str,
    draft_url: &str,
) {
    use yaak_models::models::ModelVersionReason;

    let source = &UpdateSource::Sync;
    query_manager(data_dir)
        .with_tx(|db| {
            let request = db.upsert_http_request(
                &HttpRequest {
                    id: request_id.to_string(),
                    workspace_id: workspace_id.to_string(),
                    url: sent_url.to_string(),
                    ..Default::default()
                },
                source,
            )?;
            let sent = db.snapshot_request_by_id(&request.id, ModelVersionReason::Send)?;
            db.upsert_http_request(&HttpRequest { url: draft_url.to_string(), ..request }, source)?;
            db.load_request_version(&sent.id, source)
        })
        .expect("Failed to load an older request");
    assert!(query_manager(data_dir).connect().get_return_point(request_id).is_some());
}

pub fn seed_folder(data_dir: &Path, workspace_id: &str, folder_id: &str) {
    let folder = Folder {
        id: folder_id.to_string(),
        workspace_id: workspace_id.to_string(),
        name: "Seed Folder".to_string(),
        ..Default::default()
    };

    query_manager(data_dir)
        .with_tx(|tx| tx.upsert_folder(&folder, &UpdateSource::Sync))
        .expect("Failed to seed folder");
}

pub fn seed_grpc_request(data_dir: &Path, workspace_id: &str, request_id: &str) {
    let request = GrpcRequest {
        id: request_id.to_string(),
        workspace_id: workspace_id.to_string(),
        name: "Seeded gRPC Request".to_string(),
        url: "https://example.com".to_string(),
        ..Default::default()
    };

    query_manager(data_dir)
        .with_tx(|tx| tx.upsert_grpc_request(&request, &UpdateSource::Sync))
        .expect("Failed to seed gRPC request");
}

pub fn seed_websocket_request(data_dir: &Path, workspace_id: &str, request_id: &str) {
    let request = WebsocketRequest {
        id: request_id.to_string(),
        workspace_id: workspace_id.to_string(),
        name: "Seeded WebSocket Request".to_string(),
        url: "wss://example.com/socket".to_string(),
        ..Default::default()
    };

    query_manager(data_dir)
        .with_tx(|tx| tx.upsert_websocket_request(&request, &UpdateSource::Sync))
        .expect("Failed to seed WebSocket request");
}
