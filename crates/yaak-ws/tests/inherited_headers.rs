use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use yaak_models::headers::InheritedHeaders;
use yaak_models::models::{
    Environment, EnvironmentVariable, GrpcRequest, HttpRequest, HttpRequestHeader, WebsocketRequest,
};
use yaak_models::render::{render_grpc_request, render_http_request};
use yaak_templates::{RenderOptions, TemplateCallback};
use yaak_ws::{render_websocket_request, request_headers, ws_connect};

#[derive(Default)]
struct Calls(AtomicUsize);

impl TemplateCallback for Calls {
    async fn run(
        &self,
        name: &str,
        _: HashMap<String, serde_json::Value>,
    ) -> yaak_templates::error::Result<String> {
        assert_eq!(name, "dynamic");
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok("X-Local".into())
    }

    fn transform_arg(
        &self,
        _: &str,
        _: &str,
        value: &str,
    ) -> yaak_templates::error::Result<String> {
        Ok(value.into())
    }
}

fn header(name: &str, value: &str) -> HttpRequestHeader {
    HttpRequestHeader { name: name.into(), value: value.into(), ..Default::default() }
}

#[tokio::test]
async fn all_protocols_resolve_once_and_only_render_winning_values() {
    let calls = Calls::default();
    let opt = RenderOptions::throw();
    let layers = InheritedHeaders::Layers(vec![
        vec![
            header("X-${[ key ]}", "first"),
            header("x-team", "second"),
            header("X-LOCAL", "${[ forbidden() ]}"),
        ],
        vec![
            header("X-Team", "${[ forbidden() ]}"),
            header("X-Other", "kept"),
        ],
        vec![header("Accept", "${[ forbidden() ]}")],
    ]);
    let local = vec![
        header("${[ dynamic() ]}", "one"),
        HttpRequestHeader { enabled: false, ..header("x-local", "${[ forbidden() ]}") },
        header("x-local", "two"),
        HttpRequestHeader { enabled: false, ..header("ACCEPT", "${[ forbidden() ]}") },
    ];
    let env = |key: &str| {
        vec![Environment {
            variables: vec![EnvironmentVariable {
                enabled: true,
                name: "key".into(),
                value: key.into(),
                ..Default::default()
            }],
            ..Default::default()
        }]
    };
    let http = HttpRequest { headers: local.clone(), ..Default::default() };
    let ws = WebsocketRequest { headers: local.clone(), ..Default::default() };
    let grpc = GrpcRequest { metadata: local.clone(), ..Default::default() };
    for key in ["Team", "Local"] {
        let rendered =
            render_http_request(&http, env(key), layers.clone(), Default::default(), &calls, &opt)
                .await
                .unwrap();
        let socket = render_websocket_request(
            &ws,
            env(key),
            layers.clone(),
            Default::default(),
            &calls,
            &opt,
        )
        .await
        .unwrap();
        let rpc = render_grpc_request(&grpc, env(key), layers.clone(), &calls, &opt).await.unwrap();
        let mut expected = vec![header("X-Other", "kept")];
        if key == "Team" {
            expected.push(header("X-Team", "first"));
        }
        expected.extend([
            header("x-team", "second"),
            header("X-Local", "one"),
            header("x-local", "two"),
        ]);
        assert_eq!(rendered.headers, expected);
        assert_eq!(socket.headers, expected);
        assert_eq!(rpc.metadata, expected);
    }
    assert_eq!(calls.0.load(Ordering::SeqCst), 6);
    assert_eq!(http.headers, local);
}

#[tokio::test]
async fn disabled_names_are_best_effort_but_enabled_rows_still_fail() {
    let calls = Calls::default();
    let opt = RenderOptions::throw();
    let disabled =
        |name| HttpRequestHeader { enabled: false, ..header(name, "${[ forbidden() ]}") };
    let layers = InheritedHeaders::Layers(vec![
        vec![disabled("X-${[ absent ]}"), header("X-Keep", "ok")],
        vec![header("Accept", "${[ forbidden() ]}")],
    ]);
    let env = vec![Environment {
        variables: vec![EnvironmentVariable {
            name: "key".into(),
            value: "aCCept".into(),
            enabled: true,
            ..Default::default()
        }],
        ..Default::default()
    }];
    for (row, should_fail) in [
        (disabled("X-${[ missing ]}"), false),
        (header("X-${[ missing ]}", "enabled"), true),
        (header("X-Enabled", "${[ missing ]}"), true),
    ] {
        let rows = vec![row, disabled("${[ key ]}")];
        let http = HttpRequest { headers: rows.clone(), ..Default::default() };
        let ws = WebsocketRequest { headers: rows.clone(), ..Default::default() };
        let grpc = GrpcRequest { metadata: rows, ..Default::default() };
        let http = render_http_request(
            &http,
            env.clone(),
            layers.clone(),
            Default::default(),
            &calls,
            &opt,
        )
        .await;
        let ws = render_websocket_request(
            &ws,
            env.clone(),
            layers.clone(),
            Default::default(),
            &calls,
            &opt,
        )
        .await;
        let grpc = render_grpc_request(&grpc, env.clone(), layers.clone(), &calls, &opt).await;
        assert_eq!([http.is_err(), ws.is_err(), grpc.is_err()], [should_fail; 3]);
        if !should_fail {
            let expected = [header("X-Keep", "ok")];
            assert_eq!(http.unwrap().headers, expected);
            assert_eq!(ws.unwrap().headers, expected);
            assert_eq!(grpc.unwrap().metadata, expected);
        }
    }
}

#[tokio::test]
async fn plugin_edits_only_render_new_rows() {
    let calls = Calls::default();
    let local = [
        header("X-Once", "${[ forbidden() ]}"),
        header("X-Added", "${[ dynamic() ]}"),
    ];
    let result = InheritedHeaders::Rendered(vec![true, false])
        .render(&local, &HashMap::new(), &calls, &RenderOptions::throw())
        .await
        .unwrap();
    assert_eq!(result, [local[0].clone(), header("X-Added", "X-Local")]);
    assert_eq!(calls.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn handshake_preserves_repeated_headers() {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_hdr_async(stream, |request: &Request, response: Response| {
            let values = request.headers().get_all("x-test").iter().collect::<Vec<_>>();
            assert_eq!(values, ["one", "two"]);
            Ok(response)
        })
        .await
        .unwrap()
    });
    let headers = request_headers(&[header("x-test", "one"), header("X-Test", "two")]).unwrap();
    ws_connect(&url, headers, true, None, 0).await.unwrap();
    server.await.unwrap();
}
