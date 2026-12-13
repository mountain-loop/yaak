mod common;

use common::http_server::TestHttpServer;
use common::{
    cli_cmd, parse_created_id, query_manager, seed_grpc_request, seed_request,
    seed_websocket_request, seed_workspace,
};
use predicates::str::contains;
use tempfile::TempDir;
use yaak_models::models::{HttpRequest, HttpResponseState};
use yaak_models::util::UpdateSource;

#[test]
fn request_update_advances_timestamp_and_reaches_app_reader() {
    let dir = TempDir::new().unwrap();
    seed_workspace(dir.path(), "wk_test");
    let reader = query_manager(dir.path());
    let before = HttpRequest {
        id: "rq_cli".into(),
        workspace_id: "wk_test".into(),
        name: "Original".into(),
        created_at: "2020-01-01T00:00:00".parse().unwrap(),
        updated_at: "2020-02-01T00:00:00".parse().unwrap(),
        ..Default::default()
    };
    reader.with_tx(|tx| tx.upsert_http_request(&before, &UpdateSource::Import)).unwrap();
    assert_eq!(
        reader.connect().get_http_request(&before.id).unwrap().updated_at,
        before.updated_at
    );

    cli_cmd(dir.path())
        .args(["request", "update", r#"{"id":"rq_cli","name":"Renamed"}"#])
        .assert()
        .success();
    common::assert_request_edit(&reader, &before, "cli");
}

#[test]
fn show_and_delete_yes_round_trip() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");

    let create_assert = cli_cmd(data_dir)
        .args([
            "request",
            "create",
            "wk_test",
            "--name",
            "Smoke Test",
            "--url",
            "https://example.com",
        ])
        .assert()
        .success();

    let request_id = parse_created_id(&create_assert.get_output().stdout, "request create");

    cli_cmd(data_dir)
        .args(["request", "show", &request_id])
        .assert()
        .success()
        .stdout(contains(format!("\"id\": \"{request_id}\"")))
        .stdout(contains("\"workspaceId\": \"wk_test\""));

    cli_cmd(data_dir)
        .args(["request", "delete", &request_id, "--yes"])
        .assert()
        .success()
        .stdout(contains(format!("Deleted request: {request_id}")));

    assert!(query_manager(data_dir).connect().get_http_request(&request_id).is_err());
}

#[test]
fn delete_without_yes_fails_in_non_interactive_mode() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");
    seed_request(data_dir, "wk_test", "rq_seed_delete_noninteractive");

    cli_cmd(data_dir)
        .args(["request", "delete", "rq_seed_delete_noninteractive"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("Refusing to delete in non-interactive mode without --yes"));

    assert!(
        query_manager(data_dir).connect().get_http_request("rq_seed_delete_noninteractive").is_ok()
    );
}

#[test]
fn json_create_and_update_merge_patch_round_trip() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");

    let create_assert = cli_cmd(data_dir)
        .args([
            "request",
            "create",
            r#"{"workspaceId":"wk_test","name":"Json Request","url":"https://example.com"}"#,
        ])
        .assert()
        .success();
    let request_id = parse_created_id(&create_assert.get_output().stdout, "request create");

    cli_cmd(data_dir)
        .args([
            "request",
            "update",
            &format!(r#"{{"id":"{}","name":"Renamed Request"}}"#, request_id),
        ])
        .assert()
        .success()
        .stdout(contains(format!("Updated request: {request_id}")));

    cli_cmd(data_dir)
        .args(["request", "show", &request_id])
        .assert()
        .success()
        .stdout(contains("\"name\": \"Renamed Request\""))
        .stdout(contains("\"url\": \"https://example.com\""));
}

#[test]
fn update_requires_id_in_json_payload() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();

    cli_cmd(data_dir)
        .args(["request", "update", r#"{"name":"No ID"}"#])
        .assert()
        .failure()
        .stderr(contains("request update requires a non-empty \"id\" field"));
}

#[test]
fn create_allows_workspace_only_with_empty_defaults() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");

    let create_assert = cli_cmd(data_dir).args(["request", "create", "wk_test"]).assert().success();
    let request_id = parse_created_id(&create_assert.get_output().stdout, "request create");

    let request = query_manager(data_dir)
        .connect()
        .get_http_request(&request_id)
        .expect("Failed to load created request");
    assert_eq!(request.workspace_id, "wk_test");
    assert_eq!(request.method, "GET");
    assert_eq!(request.name, "");
    assert_eq!(request.url, "");
}

#[test]
fn create_merges_positional_workspace_id_into_json_payload() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");

    let create_assert = cli_cmd(data_dir)
        .args([
            "request",
            "create",
            "wk_test",
            "--json",
            r#"{"name":"Merged Request","url":"https://example.com"}"#,
        ])
        .assert()
        .success();
    let request_id = parse_created_id(&create_assert.get_output().stdout, "request create");

    cli_cmd(data_dir)
        .args(["request", "show", &request_id])
        .assert()
        .success()
        .stdout(contains("\"workspaceId\": \"wk_test\""))
        .stdout(contains("\"name\": \"Merged Request\""));
}

#[test]
fn create_rejects_conflicting_workspace_ids_between_arg_and_json() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");
    seed_workspace(data_dir, "wk_other");

    cli_cmd(data_dir)
        .args([
            "request",
            "create",
            "wk_test",
            "--json",
            r#"{"workspaceId":"wk_other","name":"Mismatch"}"#,
        ])
        .assert()
        .failure()
        .stderr(contains(
            "request create got conflicting workspace_id values between positional arg and JSON payload",
        ));
}

#[test]
fn request_send_persists_response_body_and_events() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");

    let server = TestHttpServer::spawn_ok("hello from integration test");

    let create_assert = cli_cmd(data_dir)
        .args([
            "request",
            "create",
            "wk_test",
            "--name",
            "Send Test",
            "--url",
            &server.url,
        ])
        .assert()
        .success();
    let request_id = parse_created_id(&create_assert.get_output().stdout, "request create");

    cli_cmd(data_dir)
        .args(["request", "send", &request_id])
        .assert()
        .success()
        .stdout(contains("hello from integration test"));

    let qm = query_manager(data_dir);
    let db = qm.connect();
    let responses =
        db.list_http_responses_for_request(&request_id, None).expect("Failed to load responses");
    assert_eq!(responses.len(), 1, "expected exactly one persisted response");

    let response = &responses[0];
    assert_eq!(response.status, 200);
    assert!(matches!(response.state, HttpResponseState::Closed));
    assert!(response.error.is_none());

    let body_path =
        response.body_path.as_ref().expect("expected persisted response body path").to_string();
    let body = std::fs::read_to_string(&body_path).expect("Failed to read response body file");
    assert_eq!(body, "hello from integration test");

    let events =
        db.list_http_response_events(&response.id).expect("Failed to load response events");
    assert!(!events.is_empty(), "expected at least one persisted response event");
}

#[test]
fn request_schema_http_outputs_json_schema() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();

    cli_cmd(data_dir)
        .args(["request", "schema", "http"])
        .assert()
        .success()
        .stdout(contains("\"type\":\"object\""))
        .stdout(contains("\"x-yaak-agent-hints\""))
        .stdout(contains("\"templateVariableSyntax\":\"${[ my_var ]}\""))
        .stdout(contains(
            "\"templateFunctionSyntax\":\"${[ namespace.my_func(a='aaa',b='bbb') ]}\"",
        ))
        .stdout(contains("\"authentication\":"))
        .stdout(contains("/foo/:id/comments/:commentId"))
        .stdout(contains("put concrete values in `urlParameters`"));
}

#[test]
fn request_schema_http_pretty_prints_with_flag() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();

    cli_cmd(data_dir)
        .args(["request", "schema", "http", "--pretty"])
        .assert()
        .success()
        .stdout(contains("\"type\": \"object\""))
        .stdout(contains("\"authentication\""));
}

#[test]
fn request_send_grpc_returns_explicit_nyi_error() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");
    seed_grpc_request(data_dir, "wk_test", "gr_seed_nyi");

    cli_cmd(data_dir)
        .args(["request", "send", "gr_seed_nyi"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("gRPC request send is not implemented yet in yaak-cli"));
}

#[test]
fn request_send_websocket_returns_explicit_nyi_error() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");
    seed_websocket_request(data_dir, "wk_test", "wr_seed_nyi");

    cli_cmd(data_dir)
        .args(["request", "send", "wr_seed_nyi"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("WebSocket request send is not implemented yet in yaak-cli"));
}

/// QA sweep bug 1: `request list`, `show`, `update` and `delete` were HTTP-only, so gRPC and
/// WebSocket requests were missing from the list and failed everywhere else.
#[test]
fn request_commands_handle_grpc_and_websocket_requests() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");
    seed_request(data_dir, "wk_test", "rq_types");
    seed_grpc_request(data_dir, "wk_test", "gr_types");
    seed_websocket_request(data_dir, "wk_test", "wr_types");

    cli_cmd(data_dir)
        .args(["request", "list", "wk_test"])
        .assert()
        .success()
        .stdout(contains("rq_types - GET Seeded Request"))
        .stdout(contains("gr_types - gRPC Seeded gRPC Request"))
        .stdout(contains("wr_types - WebSocket Seeded WebSocket Request"));

    cli_cmd(data_dir)
        .args(["request", "show", "gr_types"])
        .assert()
        .success()
        .stdout(contains("\"model\": \"grpc_request\""));
    cli_cmd(data_dir)
        .args(["request", "show", "wr_types"])
        .assert()
        .success()
        .stdout(contains("\"model\": \"websocket_request\""));

    cli_cmd(data_dir)
        .args([
            "request",
            "update",
            r#"{"id":"wr_types","name":"Renamed Socket"}"#,
        ])
        .assert()
        .success()
        .stdout(contains("Updated request: wr_types"));
    cli_cmd(data_dir)
        .args([
            "request",
            "update",
            r#"{"id":"gr_types","service":"pkg.Greeter"}"#,
        ])
        .assert()
        .success();
    cli_cmd(data_dir)
        .args([
            "request",
            "update",
            r#"{"id":"gr_types","method":"GET","bodyType":"other"}"#,
        ])
        .assert()
        .failure()
        .stderr(contains("not part of a gRPC request: bodyType"));
    {
        let query_manager = query_manager(data_dir);
        let db = query_manager.connect();
        assert_eq!(db.get_websocket_request("wr_types").unwrap().name, "Renamed Socket");
        assert_eq!(
            db.get_grpc_request("gr_types").unwrap().service.as_deref(),
            Some("pkg.Greeter")
        );
    }

    cli_cmd(data_dir).args(["request", "delete", "gr_types", "--yes"]).assert().success();
    cli_cmd(data_dir).args(["request", "delete", "wr_types", "--yes"]).assert().success();
    cli_cmd(data_dir)
        .args(["request", "show", "wr_types"])
        .assert()
        .failure()
        .stderr(contains("Request wr_types not found"));
    let query_manager = query_manager(data_dir);
    assert!(query_manager.connect().get_grpc_request("gr_types").is_err());
    assert!(query_manager.connect().get_websocket_request("wr_types").is_err());
}

/// A CLI edit (#882's `Cli` source) that puts the saved draft back ends the way back, with
/// the app closed, and a later CLI edit doesn't bring it back.
#[test]
fn a_cli_edit_reaching_the_saved_draft_ends_the_way_back() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");
    common::load_over_a_draft(
        data_dir,
        "wk_test",
        "rq_back",
        "https://example.com/sent",
        "https://example.com/draft",
    );

    cli_cmd(data_dir)
        .args([
            "request",
            "update",
            r#"{"id":"rq_back","url":"https://example.com/draft"}"#,
        ])
        .assert()
        .success();
    assert!(query_manager(data_dir).connect().get_return_point("rq_back").is_none());

    cli_cmd(data_dir)
        .args([
            "request",
            "update",
            r#"{"id":"rq_back","url":"https://example.com/later"}"#,
        ])
        .assert()
        .success();
    assert!(query_manager(data_dir).connect().get_return_point("rq_back").is_none());
}
