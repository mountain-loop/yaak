mod common;

use common::http_server::TestHttpServer;
use common::{cli_cmd, query_manager, seed_folder, seed_workspace};
use predicates::str::contains;
use tempfile::TempDir;
use yaak_models::models::{GrpcRequest, HttpRequest, WebsocketRequest};
use yaak_models::util::UpdateSource;
#[cfg(target_os = "linux")]
use {assert_cmd::cargo::cargo_bin, std::fs::OpenOptions, std::process::Command};

#[test]
fn rendered_header_inheritance_on_the_wire() {
    use yaak_models::models::{
        Environment, EnvironmentVariable, Folder, HttpRequestHeader, Workspace,
    };

    let temp = TempDir::new().unwrap();
    let server = TestHttpServer::echo_headers();
    let manager = query_manager(temp.path());
    let source = &UpdateSource::Sync;
    let header = |name: &str, value: &str| HttpRequestHeader {
        name: name.into(),
        value: value.into(),
        ..Default::default()
    };
    let request = manager
        .with_tx(|db| {
            let workspace = db.upsert_workspace(
                &Workspace {
                    headers: vec![
                        header("X-Region", "workspace"),
                        header("X-Mode", "workspace"),
                    ],
                    ..Default::default()
                },
                source,
            )?;
            let base = db.ensure_base_environment(&workspace.id)?;
            db.upsert_environment(
                &Environment {
                    variables: vec![EnvironmentVariable {
                        enabled: true,
                        name: "key".into(),
                        value: "Region".into(),
                        ..Default::default()
                    }],
                    ..base
                },
                source,
            )?;
            let parent = db.upsert_folder(
                &Folder {
                    workspace_id: workspace.id.clone(),
                    headers: vec![header("x-region", "parent"), header("x-mode", "parent")],
                    ..Default::default()
                },
                source,
            )?;
            let folder = db.upsert_folder(
                &Folder {
                    workspace_id: workspace.id.clone(),
                    folder_id: Some(parent.id),
                    headers: vec![
                        header("X-${[ key ]}", "first"),
                        header("X-REGION", "second"),
                    ],
                    ..Default::default()
                },
                source,
            )?;
            db.upsert_http_request(
                &HttpRequest {
                    workspace_id: workspace.id,
                    folder_id: Some(folder.id),
                    url: server.url.clone(),
                    headers: vec![
                        HttpRequestHeader {
                            enabled: false,
                            ..header("x-region", "${[ missing ]}")
                        },
                        HttpRequestHeader {
                            enabled: false,
                            ..header("X-${[ missing ]}", "${[ missing ]}")
                        },
                        header("X-MODE", "local"),
                        header("x-mode", "again"),
                    ],
                    ..Default::default()
                },
                source,
            )
        })
        .unwrap();
    let send = || {
        let result = cli_cmd(temp.path()).args(["send", &request.id]).assert().success();
        String::from_utf8(result.get_output().stdout.clone()).unwrap().to_lowercase()
    };
    let first = send();
    assert!(!first.contains("x-region:"), "{first}");
    assert_eq!(first.matches("x-mode:").count(), 2);
    assert!(first.contains("x-mode: local\r\nx-mode: again"), "{first}");
    let mut stored = manager.connect().get_http_request(&request.id).unwrap();
    assert_eq!(stored.headers, request.headers);
    stored.headers.clear();
    manager.with_tx(|db| db.upsert_http_request(&stored, source)).unwrap();
    let second = send();
    assert_eq!(second.matches("x-region:").count(), 2);
    assert!(second.contains("x-region: first\r\nx-region: second"), "{second}");
    assert!(second.contains("x-mode: parent"), "{second}");
}

#[test]
fn query_inheritance_on_the_wire() {
    use yaak_models::models::{
        Environment, EnvironmentVariable, Folder, HttpUrlParameter, Workspace,
    };

    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let server = TestHttpServer::echo_request_line();
    let manager = query_manager(dir);
    let source = &UpdateSource::Sync;
    let param = |name: &str, value: &str| HttpUrlParameter {
        name: name.into(),
        value: value.into(),
        ..Default::default()
    };
    let (request, env) = manager
        .with_tx(|db| {
            let workspace = db.upsert_workspace(
                &Workspace {
                    id: "wk_test".into(),
                    url_parameters: vec![
                        param("client", "${[ client ]}"),
                        param("tag", "base"),
                        param("Tag", ""),
                        param("app name", "ignored"),
                        param("optional", "base"),
                    ],
                    ..Default::default()
                },
                source,
            )?;
            let base = db.ensure_base_environment(&workspace.id)?;
            let mut chosen = String::new();
            for value in ["a &+", "other"] {
                let environment = if value == "other" {
                    Environment {
                        workspace_id: workspace.id.clone(),
                        parent_model: "environment".into(),
                        parent_id: Some(base.id.clone()),
                        name: "other".into(),
                        ..Default::default()
                    }
                } else {
                    base.clone()
                };
                chosen = db
                    .upsert_environment(
                        &Environment {
                            variables: vec![EnvironmentVariable {
                                enabled: true,
                                name: "client".into(),
                                value: value.into(),
                                ..Default::default()
                            }],
                            ..environment
                        },
                        source,
                    )?
                    .id;
            }
            let parent = db.upsert_folder(
                &Folder {
                    workspace_id: workspace.id.clone(),
                    url_parameters: vec![param("tag", "parent"), param("x", "keep")],
                    ..Default::default()
                },
                source,
            )?;
            let folder = db.upsert_folder(
                &Folder {
                    workspace_id: workspace.id.clone(),
                    folder_id: Some(parent.id),
                    url_parameters: vec![param("tag", "1"), param("tag", "2")],
                    ..Default::default()
                },
                source,
            )?;
            let request = db.upsert_http_request(
                &HttpRequest {
                    workspace_id: workspace.id,
                    folder_id: Some(folder.id),
                    url: format!("{}/:id?app%20name=u%2Bv#frag", server.url),
                    url_parameters: vec![
                        param(":id", "a/b"),
                        HttpUrlParameter { enabled: false, ..param("optional", "") },
                        param("tag", "local"),
                        param("tag", "again"),
                    ],
                    ..Default::default()
                },
                source,
            )?;
            Ok::<_, yaak_models::error::Error>((request, chosen))
        })
        .unwrap();

    cli_cmd(dir).args(["send", request.folder_id.as_ref().unwrap()]).assert().success()
        .stdout(contains("GET /test/a%2Fb?app%20name=u%2Bv&client=a%20%26%2B&Tag=&x=keep&tag=local&tag=again HTTP/"));
    let mut stored = manager.connect().get_http_request(&request.id).unwrap();
    assert_eq!(stored.url_parameters, request.url_parameters);
    assert_eq!(stored.url, request.url);
    stored.url_parameters.clear();
    stored.url = server.url.clone();
    manager.with_tx(|db| db.upsert_http_request(&stored, source)).unwrap();
    cli_cmd(dir).args(["send", &request.id, "--environment", &env]).assert().success().stdout(
        contains(
            "GET /test?client=other&Tag=&app%20name=ignored&optional=base&x=keep&tag=1&tag=2 HTTP/",
        ),
    );
    let exported = yaak_models::export::export_data(yaak_models::export::ExportDataParams {
        query_manager: &manager,
        yaak_version: "test",
        workspace_ids: vec!["wk_test"],
        include_private_environments: false,
    })
    .unwrap();
    let export: yaak_models::util::WorkspaceExport = serde_json::from_str(&exported).unwrap();
    assert_eq!(export.resources.workspaces[0].url_parameters[0].value, "${[ client ]}");
    let child =
        export.resources.folders.iter().find(|f| Some(&f.id) == stored.folder_id.as_ref()).unwrap();
    assert_eq!(child.url_parameters, vec![param("tag", "1"), param("tag", "2")]);
    assert!(export.resources.http_requests[0].url_parameters.is_empty());
}

#[test]
fn top_level_send_folder_sends_http_requests_and_prints_summary() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");
    seed_folder(data_dir, "wk_test", "fl_test");

    let server = TestHttpServer::spawn_ok("folder bulk send");
    let request = HttpRequest {
        id: "rq_folder_send".to_string(),
        workspace_id: "wk_test".to_string(),
        folder_id: Some("fl_test".to_string()),
        name: "Folder Send".to_string(),
        method: "GET".to_string(),
        url: server.url.clone(),
        ..Default::default()
    };
    query_manager(data_dir)
        .with_tx(|tx| tx.upsert_http_request(&request, &UpdateSource::Sync))
        .expect("Failed to seed folder request");

    cli_cmd(data_dir)
        .args(["send", "fl_test"])
        .assert()
        .success()
        .stdout(contains("folder bulk send"))
        .stdout(contains("Send summary: 1 succeeded, 0 failed"));
}

/// The app keeps a way back after Load. It outlives the app closing, and a send of the
/// request from the CLI while the app is closed ends it, so the app finds no stale Back.
#[test]
fn a_cli_send_with_the_app_closed_ends_the_way_back() {
    use yaak_models::models::ModelVersionReason;

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");
    let server = TestHttpServer::spawn_ok("sent from the cli");
    let draft_url = format!("{}?draft=1", server.url);

    // The app: send, edit to an unsent draft, load the sent request over it, then close
    {
        let app = query_manager(data_dir);
        let source = &UpdateSource::Sync;
        app.with_tx(|db| {
            let request = db.upsert_http_request(
                &HttpRequest {
                    id: "rq_back".to_string(),
                    workspace_id: "wk_test".to_string(),
                    url: server.url.clone(),
                    ..Default::default()
                },
                source,
            )?;
            let sent = db.snapshot_request_by_id(&request.id, ModelVersionReason::Send)?;
            db.upsert_http_request(&HttpRequest { url: draft_url.clone(), ..request }, source)?;
            db.load_request_version(&sent.id, source)
        })
        .expect("Failed to load an older request");
    }

    // Reopened, the draft is still the way back
    let reopened = query_manager(data_dir).connect().get_return_point("rq_back");
    let saved_url = reopened.expect("the way back must outlive a restart").document["url"].clone();
    assert_eq!(saved_url, draft_url.as_str());

    cli_cmd(data_dir)
        .args(["send", "rq_back"])
        .assert()
        .success()
        .stdout(contains("sent from the cli"));

    assert!(
        query_manager(data_dir).connect().get_return_point("rq_back").is_none(),
        "a CLI send settles which content is current",
    );
}

#[test]
fn top_level_send_unknown_id_fails_with_clear_error() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();

    cli_cmd(data_dir)
        .args(["send", "does_not_exist"])
        .assert()
        .failure()
        .code(1)
        .stderr(contains("Could not resolve ID 'does_not_exist' as request, folder, or workspace"));
}

/// QA sweep bug 5: `yaak send <folder>` with a gRPC and a WebSocket request in the folder
/// reported them as failures and exited 1, though every HTTP request succeeded.
#[test]
fn folder_send_skips_grpc_and_websocket_requests() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");
    seed_folder(data_dir, "wk_test", "fl_test");

    let server = TestHttpServer::spawn_ok("mixed folder");
    query_manager(data_dir)
        .with_tx(|tx| {
            let source = &UpdateSource::Sync;
            tx.upsert_http_request(
                &HttpRequest {
                    id: "rq_mixed".to_string(),
                    workspace_id: "wk_test".to_string(),
                    folder_id: Some("fl_test".to_string()),
                    name: "HTTP One".to_string(),
                    url: server.url.clone(),
                    ..Default::default()
                },
                source,
            )?;
            tx.upsert_grpc_request(
                &GrpcRequest {
                    id: "gr_mixed".to_string(),
                    workspace_id: "wk_test".to_string(),
                    folder_id: Some("fl_test".to_string()),
                    name: "Greeter".to_string(),
                    ..Default::default()
                },
                source,
            )?;
            tx.upsert_websocket_request(
                &WebsocketRequest {
                    id: "wr_mixed".to_string(),
                    workspace_id: "wk_test".to_string(),
                    folder_id: Some("fl_test".to_string()),
                    name: "Socket".to_string(),
                    ..Default::default()
                },
                source,
            )
        })
        .expect("Failed to seed folder requests");

    cli_cmd(data_dir)
        .args(["send", "fl_test"])
        .assert()
        .success()
        .stdout(contains("mixed folder"))
        .stdout(contains("Send summary: 1 succeeded, 0 failed, 2 skipped"))
        .stdout(contains("gr_mixed - gRPC Greeter"))
        .stdout(contains("wr_mixed - WebSocket Socket"));
}

#[cfg(target_os = "linux")]
#[test]
fn send_request_fails_when_response_body_cannot_be_written() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");

    let server = TestHttpServer::spawn_ok("unwritable body");
    let request = HttpRequest {
        id: "rq_full_stdout".to_string(),
        workspace_id: "wk_test".to_string(),
        url: server.url.clone(),
        ..Default::default()
    };
    query_manager(data_dir)
        .with_tx(|tx| tx.upsert_http_request(&request, &UpdateSource::Sync))
        .expect("Failed to seed request");

    // Every write to /dev/full fails with ENOSPC
    let full = OpenOptions::new().write(true).open("/dev/full").expect("Failed to open /dev/full");
    let output = Command::new(cargo_bin!("yaak"))
        .arg("--data-dir")
        .arg(data_dir)
        .args(["send", "rq_full_stdout"])
        .stdout(full)
        .output()
        .expect("Failed to run yaak");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains("Failed to write response body"), "stderr: {stderr}");
}

/// What the Auth tab shows after Load or Back is what the next send carries:
/// the credentials restored into the stored request, applied by the real Basic
/// auth plugin and seen on the wire.
#[test]
fn the_next_send_after_load_or_back_carries_the_restored_credentials() {
    use base64::Engine;
    use yaak_models::models::ModelVersionReason;

    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let data_dir = temp_dir.path();
    seed_workspace(data_dir, "wk_test");
    let server = TestHttpServer::echo_headers();
    let source = &UpdateSource::Sync;
    let basic = |user: &str, pass: &str| {
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        format!("Basic {encoded}")
    };
    let set_credentials = |user: &str, pass: &str| {
        query_manager(data_dir)
            .with_tx(|db| {
                db.upsert_http_request(
                    &HttpRequest {
                        id: "rq_auth".to_string(),
                        workspace_id: "wk_test".to_string(),
                        url: server.url.clone(),
                        authentication_type: Some("basic".to_string()),
                        authentication: [
                            ("username".to_string(), serde_json::json!(user)),
                            ("password".to_string(), serde_json::json!(pass)),
                        ]
                        .into(),
                        ..Default::default()
                    },
                    source,
                )
            })
            .expect("Failed to set credentials");
    };
    let send_carries = |expected: String| {
        cli_cmd(data_dir).args(["send", "rq_auth"]).assert().success().stdout(contains(expected));
    };

    set_credentials("dummy-user-old", "dummy-pass-old");
    send_carries(basic("dummy-user-old", "dummy-pass-old"));
    // Content-addressed, so this is the version the send above recorded
    let old = query_manager(data_dir)
        .with_tx(|db| db.snapshot_request_by_id("rq_auth", ModelVersionReason::Send))
        .expect("Failed to find the sent version");

    set_credentials("dummy-user-new", "dummy-pass-new");
    send_carries(basic("dummy-user-new", "dummy-pass-new"));

    query_manager(data_dir)
        .with_tx(|db| db.load_request_version(&old.id, source))
        .expect("Failed to load the older request");
    query_manager(data_dir)
        .with_tx(|db| db.back_to_return_point("rq_auth", source))
        .expect("Failed to go back")
        .expect("Load leaves a way back");
    send_carries(basic("dummy-user-new", "dummy-pass-new"));

    query_manager(data_dir)
        .with_tx(|db| db.load_request_version(&old.id, source))
        .expect("Failed to load the older request");
    send_carries(basic("dummy-user-old", "dummy-pass-old"));
}
