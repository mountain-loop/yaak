use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use yaak_models::init_in_memory;
use yaak_models::models::{
    Environment, EnvironmentVariable, Folder, HttpRequest, HttpUrlParameter, Workspace,
};
use yaak_models::query_parameters::InheritedQueryParameters;
use yaak_models::render::render_http_request;
use yaak_models::util::UpdateSource;
use yaak_templates::error::Error as TemplateError;
use yaak_templates::{RenderOptions, TemplateCallback};

fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut future = pin!(future);
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("unexpected Pending in synchronous test future"),
    }
}

struct TestCallback;

impl TemplateCallback for TestCallback {
    async fn run(
        &self,
        fn_name: &str,
        _: HashMap<String, serde_json::Value>,
    ) -> yaak_templates::error::Result<String> {
        match fn_name {
            "forbidden" => panic!("forbidden template function should not be evaluated"),
            "fail" => Err(TemplateError::RenderError("callback failed".into())),
            other => panic!("unexpected template function: {other}"),
        }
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

fn param(name: &str, value: &str) -> HttpUrlParameter {
    HttpUrlParameter { name: name.into(), value: value.into(), ..Default::default() }
}

fn disabled_param(name: &str, value: &str) -> HttpUrlParameter {
    HttpUrlParameter { enabled: false, ..param(name, value) }
}

fn env_with(vars: &[(&str, &str)]) -> Vec<Environment> {
    vec![Environment {
        variables: vars
            .iter()
            .map(|(name, value)| EnvironmentVariable {
                enabled: true,
                name: (*name).into(),
                value: (*value).into(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }]
}

fn seed_chain(
    workspace_params: Vec<HttpUrlParameter>,
    folder_params: Option<Vec<HttpUrlParameter>>,
    local_params: Vec<HttpUrlParameter>,
) -> (InheritedQueryParameters, HttpRequest) {
    let (query_manager, _blob_manager, _rx) = init_in_memory().expect("init in-memory db");
    let source = &UpdateSource::Background;

    let request = query_manager
        .with_tx(|db| {
            let workspace = db.upsert_workspace(
                &Workspace { url_parameters: workspace_params, ..Default::default() },
                source,
            )?;
            let folder_id = match folder_params {
                Some(params) => Some(
                    db.upsert_folder(
                        &Folder {
                            workspace_id: workspace.id.clone(),
                            url_parameters: params,
                            ..Default::default()
                        },
                        source,
                    )?
                    .id,
                ),
                None => None,
            };
            db.upsert_http_request(
                &HttpRequest {
                    workspace_id: workspace.id,
                    folder_id,
                    url: "https://example.com/items".into(),
                    url_parameters: local_params,
                    ..Default::default()
                },
                source,
            )
        })
        .expect("seed request chain");

    let inherited = query_manager
        .connect()
        .inherited_http_query_parameters(&request)
        .expect("load inherited query parameters");

    (inherited, request)
}

fn enabled_pairs(params: &[HttpUrlParameter]) -> Vec<(&str, &str)> {
    params.iter().filter(|p| p.enabled).map(|p| (p.name.as_str(), p.value.as_str())).collect()
}

fn disabled_names(params: &[HttpUrlParameter]) -> Vec<&str> {
    params.iter().filter(|p| !p.enabled).map(|p| p.name.as_str()).collect()
}

#[test]
fn disabled_local_and_inherited_unresolved_names_do_not_block_render() {
    let (inherited, request) = seed_chain(
        vec![
            disabled_param("ws_${[ missing_ws ]}", "${[ forbidden() ]}"),
            param("ws_keep", "from_ws"),
            param("suppressed_by_folder", "${[ forbidden() ]}"),
            param("suppressed_by_local", "${[ forbidden() ]}"),
        ],
        Some(vec![
            disabled_param("folder_${[ missing_folder ]}", "${[ forbidden() ]}"),
            disabled_param("${[ fail() ]}", "${[ forbidden() ]}"),
            disabled_param("suppressed_by_folder", "${[ forbidden() ]}"),
            param("folder_keep", "from_folder"),
        ]),
        vec![
            disabled_param("local_${[ missing_local ]}", "${[ forbidden() ]}"),
            disabled_param("${[ fail() ]}", "${[ forbidden() ]}"),
            disabled_param("${[ local_suppress_key ]}", "${[ forbidden() ]}"),
            param("local_keep", "from_local"),
        ],
    );

    let rendered = block_on(render_http_request(
        &request,
        env_with(&[("local_suppress_key", "suppressed_by_local")]),
        Default::default(),
        inherited,
        &TestCallback,
        &RenderOptions::throw(),
    ))
    .expect("disabled rows with unresolved names must not block render");

    assert_eq!(
        enabled_pairs(&rendered.url_parameters),
        vec![
            ("ws_keep", "from_ws"),
            ("folder_keep", "from_folder"),
            ("local_keep", "from_local"),
        ]
    );
    assert_eq!(disabled_names(&rendered.url_parameters), vec!["suppressed_by_local"]);
}

#[test]
fn disabled_unresolved_name_in_single_layer_preserves_valid_parameters() {
    let cases = [
        (
            "local disabled row with shared parameters",
            vec![param("ws", "1")],
            Some(vec![param("folder", "2")]),
            vec![
                disabled_param("bad_${[ missing ]}", "${[ forbidden() ]}"),
                param("local", "3"),
            ],
        ),
        (
            "folder disabled row with shared parameters",
            vec![param("ws", "1")],
            Some(vec![
                disabled_param("bad_${[ missing ]}", "${[ forbidden() ]}"),
                param("folder", "2"),
            ]),
            vec![param("local", "3")],
        ),
        (
            "workspace disabled row with shared parameters",
            vec![
                disabled_param("bad_${[ missing ]}", "${[ forbidden() ]}"),
                param("ws", "1"),
            ],
            Some(vec![param("folder", "2")]),
            vec![param("local", "3")],
        ),
    ];

    for (label, workspace_params, folder_params, local_params) in cases {
        let (inherited, request) = seed_chain(workspace_params, folder_params, local_params);
        let rendered = block_on(render_http_request(
            &request,
            vec![],
            Default::default(),
            inherited,
            &TestCallback,
            &RenderOptions::throw(),
        ))
        .expect(label);

        assert_eq!(
            enabled_pairs(&rendered.url_parameters),
            vec![("ws", "1"), ("folder", "2"), ("local", "3")],
            "{label}"
        );
        assert!(disabled_names(&rendered.url_parameters).is_empty(), "{label}");
    }
}

#[test]
fn enabled_rows_still_fail_on_name_or_value_render_errors() {
    let cases = [
        (
            "enabled local missing var in name",
            vec![param("ws_ok", "1")],
            None,
            vec![param("local_${[ missing ]}", "v")],
            TemplateError::VariableNotFound("missing".into()),
        ),
        (
            "enabled local failing callback in name",
            vec![param("ws_ok", "1")],
            None,
            vec![param("${[ fail() ]}", "v")],
            TemplateError::RenderError("callback failed".into()),
        ),
        (
            "enabled local missing var in value",
            vec![param("ws_ok", "1")],
            None,
            vec![param("local_ok", "${[ missing ]}")],
            TemplateError::VariableNotFound("missing".into()),
        ),
        (
            "enabled folder missing var in name",
            vec![param("ws_ok", "1")],
            Some(vec![param("folder_${[ missing ]}", "v")]),
            vec![param("local_ok", "2")],
            TemplateError::VariableNotFound("missing".into()),
        ),
        (
            "enabled workspace missing var in name",
            vec![param("ws_${[ missing ]}", "v")],
            None,
            vec![param("local_ok", "2")],
            TemplateError::VariableNotFound("missing".into()),
        ),
        (
            "enabled workspace missing var in value",
            vec![param("ws_ok", "${[ missing ]}")],
            None,
            vec![param("local_ok", "2")],
            TemplateError::VariableNotFound("missing".into()),
        ),
    ];

    for (label, workspace_params, folder_params, local_params, expected_err) in cases {
        let (inherited, request) = seed_chain(workspace_params, folder_params, local_params);
        let err = block_on(render_http_request(
            &request,
            vec![],
            Default::default(),
            inherited,
            &TestCallback,
            &RenderOptions::throw(),
        ))
        .expect_err(label);
        assert_eq!(err, expected_err, "{label}");
    }
}

#[test]
fn disabled_overrides_keep_precedence_duplicates_and_order() {
    let (inherited, request) = seed_chain(
        vec![
            param("shared", "ws1"),
            param("shared", "ws2"),
            param("override_me", "ws_val"),
            param("drop_me", "${[ forbidden() ]}"),
            param("keep_ws", "ws"),
        ],
        Some(vec![
            param("override_me", "folder1"),
            param("override_me", "folder2"),
            disabled_param("override_me", "${[ forbidden() ]}"),
            disabled_param("folder_bad_${[ missing ]}", "${[ forbidden() ]}"),
            param("keep_folder", "folder"),
        ]),
        vec![
            disabled_param("${[ key ]}", "${[ forbidden() ]}"),
            disabled_param("local_bad_${[ missing ]}", "${[ forbidden() ]}"),
            disabled_param("local_dup", "${[ forbidden() ]}"),
            param("local_dup", "l1"),
            param("local_dup", "l2"),
        ],
    );

    let rendered = block_on(render_http_request(
        &request,
        env_with(&[("key", "drop_me")]),
        Default::default(),
        inherited,
        &TestCallback,
        &RenderOptions::throw(),
    ))
    .expect("render with disabled overrides and duplicates");

    assert_eq!(
        enabled_pairs(&rendered.url_parameters),
        vec![
            ("shared", "ws1"),
            ("shared", "ws2"),
            ("keep_ws", "ws"),
            ("override_me", "folder1"),
            ("override_me", "folder2"),
            ("keep_folder", "folder"),
            ("local_dup", "l1"),
            ("local_dup", "l2"),
        ]
    );
    assert_eq!(disabled_names(&rendered.url_parameters), vec!["drop_me", "local_dup"]);
}

#[test]
fn disabled_outermost_layer_name_template_is_not_evaluated() {
    let (inherited, request) = seed_chain(
        vec![
            disabled_param("${[ forbidden() ]}", "${[ forbidden() ]}"),
            param("ws_ok", "1"),
        ],
        None,
        vec![param("local_ok", "2")],
    );

    let rendered = block_on(render_http_request(
        &request,
        vec![],
        Default::default(),
        inherited,
        &TestCallback,
        &RenderOptions::throw(),
    ))
    .expect("outermost disabled row should be skipped without evaluating its name");

    assert_eq!(enabled_pairs(&rendered.url_parameters), vec![("ws_ok", "1"), ("local_ok", "2")]);
}

#[test]
fn plugin_rerender_keeps_disabled_local_override_suppression() {
    let (inherited, request) = seed_chain(
        vec![param("secret", "${[ forbidden() ]}"), param("ws_ok", "1")],
        None,
        vec![
            disabled_param("${[ key ]}", "${[ forbidden() ]}"),
            disabled_param("bad_${[ missing ]}", "${[ forbidden() ]}"),
            param("local_ok", "2"),
        ],
    );

    let first = block_on(render_http_request(
        &request,
        env_with(&[("key", "secret")]),
        Default::default(),
        inherited.clone(),
        &TestCallback,
        &RenderOptions::throw(),
    ))
    .expect("first render");

    assert_eq!(enabled_pairs(&first.url_parameters), vec![("ws_ok", "1"), ("local_ok", "2")]);
    assert_eq!(disabled_names(&first.url_parameters), vec!["secret"]);

    let second = block_on(render_http_request(
        &first,
        vec![],
        Default::default(),
        inherited,
        &TestCallback,
        &RenderOptions::throw(),
    ))
    .expect("second render after plugin pass");

    assert_eq!(enabled_pairs(&second.url_parameters), vec![("ws_ok", "1"), ("local_ok", "2")]);
    assert_eq!(disabled_names(&second.url_parameters), vec!["secret"]);
}
