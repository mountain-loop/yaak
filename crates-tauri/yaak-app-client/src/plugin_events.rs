use crate::error::Result;
use crate::http_request::{SentHttpRequest, send_http_request_with_context};
use crate::models_ext::BlobManagerExt;
use crate::models_ext::QueryManagerExt;
use crate::render::{render_grpc_request, render_http_request, render_json_value};
use crate::{
    call_frontend, cookie_jar_from_window, environment_from_window, get_window_from_plugin_context,
    workspace_from_window,
};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use chrono::Utc;
use log::error;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Listener, Manager, Runtime, WebviewWindow};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_opener::OpenerExt;
use yaak::plugin_events::{
    GroupedPluginEvent, HostRequest, SharedPluginEventContext, handle_shared_plugin_event,
};
use yaak::response_body::FileResponseBodyStore;
use yaak::send::SendRequestSource;
use yaak_crypto::manager::EncryptionManager;
use yaak_http::cookies::get_cookie_value_from_jar;
use yaak_models::models::{HttpRequest, HttpResponse, Plugin};
use yaak_models::queries::any_request::AnyRequest;
use yaak_models::util::UpdateSource;
use yaak_plugins::error::Error::PluginErr;
use yaak_plugins::events::{
    Color, EmptyPayload, ErrorResponse, GetCookieValueResponse, Icon, InternalEvent,
    InternalEventPayload, ListCookieNamesResponse, ListOpenWorkspacesResponse,
    RenderGrpcRequestResponse, RenderHttpRequestResponse, SendHttpRequestResponse,
    ShowToastRequest, TemplateRenderResponse, WindowInfoResponse, WindowNavigateEvent,
    WorkspaceInfo,
};
use yaak_plugins::plugin_handle::PluginHandle;
use yaak_plugins::template_callback::PluginTemplateCallback;
use yaak_tauri_utils::window::WorkspaceWindowTrait;
use yaak_templates::{RenderErrorBehavior, RenderOptions};
use yaak_window::window::{CreateWindowConfig, create_window};

// A plugin can render a saved request from another workspace. Never mix
// that request's headers with the active window's workspace or variables.
fn render_scope<'a>(
    request_workspace: &'a str,
    window_workspace: &'a str,
    active: Option<yaak_models::models::Environment>,
) -> (&'a str, Option<String>) {
    let workspace = if request_workspace.is_empty() { window_workspace } else { request_workspace };
    (workspace, active.filter(|e| e.workspace_id == workspace).map(|e| e.id))
}

#[test]
fn plugin_render_uses_the_saved_workspace() {
    let active = yaak_models::models::Environment {
        workspace_id: "open".into(),
        id: "active".into(),
        ..Default::default()
    };
    assert_eq!(render_scope("saved", "open", Some(active.clone())), ("saved", None));
    assert_eq!(render_scope("", "open", Some(active)), ("open", Some("active".into())));
}

pub(crate) async fn handle_plugin_event<R: Runtime>(
    app_handle: &AppHandle<R>,
    event: &InternalEvent,
    plugin_handle: &PluginHandle,
) -> Result<Option<InternalEventPayload>> {
    // log::debug!("Got event to app {event:?}");
    let plugin_context = event.context.to_owned();
    let plugin_name = plugin_handle.info().name;
    let fallback_workspace_id = plugin_context.workspace_id.clone().or_else(|| {
        plugin_context
            .label
            .as_ref()
            .and_then(|label| app_handle.get_webview_window(label))
            .and_then(|window| workspace_from_window(&window).map(|workspace| workspace.id))
    });

    match handle_shared_plugin_event(
        app_handle.db_manager().inner(),
        &FileResponseBodyStore::new(app_handle.db_manager().inner()),
        &event.payload,
        SharedPluginEventContext {
            plugin_name: &plugin_name,
            workspace_id: fallback_workspace_id.as_deref(),
        },
    ) {
        GroupedPluginEvent::Handled(payload) => Ok(payload),
        GroupedPluginEvent::ToHandle(host_request) => {
            handle_host_plugin_request(
                app_handle,
                event,
                plugin_handle,
                &plugin_context,
                host_request,
            )
            .await
        }
    }
}

async fn handle_host_plugin_request<R: Runtime>(
    app_handle: &AppHandle<R>,
    event: &InternalEvent,
    plugin_handle: &PluginHandle,
    plugin_context: &yaak_plugins::events::PluginContext,
    host_request: HostRequest<'_>,
) -> Result<Option<InternalEventPayload>> {
    match host_request {
        HostRequest::ErrorResponse(resp) => {
            error!("Plugin error: {}: {:?}", resp.error, resp);
            let toast_event = plugin_handle.build_event_to_send(
                plugin_context,
                &InternalEventPayload::ShowToastRequest(ShowToastRequest {
                    message: format!(
                        "Plugin error from {}: {}",
                        plugin_handle.info().name,
                        resp.error
                    ),
                    color: Some(Color::Danger),
                    timeout: Some(30000),
                    ..Default::default()
                }),
                None,
            );
            Box::pin(handle_plugin_event(app_handle, &toast_event, plugin_handle)).await
        }
        HostRequest::ReloadResponse(req) => {
            let plugins = app_handle.db().list_plugins()?;
            for plugin in plugins {
                if plugin.directory != plugin_handle.dir {
                    continue;
                }

                let new_plugin = Plugin { updated_at: Utc::now().naive_utc(), ..plugin };
                app_handle.with_tx(|tx| tx.upsert_plugin(&new_plugin, &UpdateSource::Plugin))?;
            }

            if !req.silent {
                let info = plugin_handle.info();
                let toast_event = plugin_handle.build_event_to_send(
                    plugin_context,
                    &InternalEventPayload::ShowToastRequest(ShowToastRequest {
                        message: format!("Reloaded plugin {}@{}", info.name, info.version),
                        icon: Some(Icon::Info),
                        timeout: Some(5000),
                        ..Default::default()
                    }),
                    None,
                );
                Box::pin(handle_plugin_event(app_handle, &toast_event, plugin_handle)).await
            } else {
                Ok(None)
            }
        }
        HostRequest::CopyText(req) => {
            app_handle.clipboard().write_text(req.text.as_str())?;
            Ok(Some(InternalEventPayload::CopyTextResponse(EmptyPayload {})))
        }
        HostRequest::ShowToast(req) => {
            match &plugin_context.label {
                Some(label) => app_handle.emit_to(label, "show_toast", req)?,
                None => app_handle.emit("show_toast", req)?,
            };
            Ok(Some(InternalEventPayload::ShowToastResponse(EmptyPayload {})))
        }
        HostRequest::PromptText(_) => {
            let window = get_window_from_plugin_context(app_handle, plugin_context)?;
            Ok(call_frontend(&window, event).await)
        }
        HostRequest::PromptForm(_) => {
            let window = get_window_from_plugin_context(app_handle, plugin_context)?;
            if event.reply_id.is_some() {
                window.emit_to(window.label(), "plugin_event", event.clone())?;
                Ok(None)
            } else {
                window.emit_to(window.label(), "plugin_event", event.clone()).unwrap();

                let event_id = event.id.clone();
                let plugin_handle = plugin_handle.clone();
                let plugin_context = plugin_context.clone();
                let window = window.clone();

                tauri::async_runtime::spawn(async move {
                    let (tx, mut rx) = tokio::sync::mpsc::channel::<InternalEvent>(128);

                    let listener_id = window.listen(event_id, move |ev: tauri::Event| {
                        let resp: InternalEvent = serde_json::from_str(ev.payload()).unwrap();
                        let _ = tx.try_send(resp);
                    });

                    while let Some(resp) = rx.recv().await {
                        let is_done = matches!(
                            &resp.payload,
                            InternalEventPayload::PromptFormResponse(r) if r.done.unwrap_or(false)
                        );

                        let event_to_send = plugin_handle.build_event_to_send(
                            &plugin_context,
                            &resp.payload,
                            Some(resp.reply_id.unwrap_or_default()),
                        );
                        if let Err(e) = plugin_handle.send(&event_to_send).await {
                            log::warn!("Failed to forward form response to plugin: {:?}", e);
                        }

                        if is_done {
                            break;
                        }
                    }

                    window.unlisten(listener_id);
                });

                Ok(None)
            }
        }
        HostRequest::RenderGrpcRequest(req) => {
            let window = get_window_from_plugin_context(app_handle, plugin_context)?;

            let workspace =
                workspace_from_window(&window).expect("Failed to get workspace_id from window URL");
            let (workspace_id, environment_id) = render_scope(
                &req.grpc_request.workspace_id,
                &workspace.id,
                environment_from_window(&window),
            );
            let environment_chain = window.db().resolve_environments(
                workspace_id,
                req.grpc_request.folder_id.as_deref(),
                environment_id.as_deref(),
            )?;
            let plugin_manager = Arc::new(crate::plugins_ext::plugin_manager(app_handle).await?);
            let encryption_manager = Arc::new((*app_handle.state::<EncryptionManager>()).clone());
            let cb = PluginTemplateCallback::new(
                plugin_manager,
                encryption_manager,
                plugin_context,
                req.purpose.clone(),
            );
            let opt = RenderOptions { error_behavior: RenderErrorBehavior::Throw };
            let headers = if req.grpc_request.id.is_empty() {
                Default::default()
            } else {
                window
                    .db()
                    .inherited_headers(workspace_id, req.grpc_request.folder_id.as_deref())?
            };
            let grpc_request =
                render_grpc_request(&req.grpc_request, environment_chain, headers, &cb, &opt)
                    .await?;
            Ok(Some(InternalEventPayload::RenderGrpcRequestResponse(RenderGrpcRequestResponse {
                grpc_request,
            })))
        }
        HostRequest::RenderHttpRequest(req) => {
            let window = get_window_from_plugin_context(app_handle, plugin_context)?;

            let workspace =
                workspace_from_window(&window).expect("Failed to get workspace_id from window URL");
            let (workspace_id, environment_id) = render_scope(
                &req.http_request.workspace_id,
                &workspace.id,
                environment_from_window(&window),
            );
            let environment_chain = window.db().resolve_environments(
                workspace_id,
                req.http_request.folder_id.as_deref(),
                environment_id.as_deref(),
            )?;
            let plugin_manager = Arc::new(crate::plugins_ext::plugin_manager(app_handle).await?);
            let encryption_manager = Arc::new((*app_handle.state::<EncryptionManager>()).clone());
            let cb = PluginTemplateCallback::new(
                plugin_manager,
                encryption_manager,
                plugin_context,
                req.purpose.clone(),
            );
            let opt = &RenderOptions { error_behavior: RenderErrorBehavior::Throw };
            let inherited = window.db().inherited_http_query_parameters(&req.http_request)?;
            let headers = if req.http_request.id.is_empty() {
                Default::default()
            } else {
                window
                    .db()
                    .inherited_headers(workspace_id, req.http_request.folder_id.as_deref())?
            };
            let http_request = render_http_request(
                &req.http_request,
                environment_chain,
                headers,
                inherited,
                &cb,
                opt,
            )
            .await?;
            Ok(Some(InternalEventPayload::RenderHttpRequestResponse(RenderHttpRequestResponse {
                http_request,
            })))
        }
        HostRequest::TemplateRender(req) => {
            let window = get_window_from_plugin_context(app_handle, plugin_context)?;

            let workspace =
                workspace_from_window(&window).expect("Failed to get workspace_id from window URL");
            let environment_id = environment_from_window(&window).map(|e| e.id);
            let folder_id = if let Some(id) = window.request_id() {
                match window.db().get_any_request(&id) {
                    Ok(AnyRequest::HttpRequest(r)) => r.folder_id,
                    Ok(AnyRequest::GrpcRequest(r)) => r.folder_id,
                    Ok(AnyRequest::WebsocketRequest(r)) => r.folder_id,
                    Err(_) => None,
                }
            } else {
                None
            };
            let environment_chain = window.db().resolve_environments(
                &workspace.id,
                folder_id.as_deref(),
                environment_id.as_deref(),
            )?;
            let plugin_manager = Arc::new(crate::plugins_ext::plugin_manager(app_handle).await?);
            let encryption_manager = Arc::new((*app_handle.state::<EncryptionManager>()).clone());
            let cb = PluginTemplateCallback::new(
                plugin_manager,
                encryption_manager,
                plugin_context,
                req.purpose.clone(),
            );
            let opt = RenderOptions { error_behavior: RenderErrorBehavior::Throw };
            let data = render_json_value(req.data.clone(), environment_chain, &cb, &opt).await?;
            Ok(Some(InternalEventPayload::TemplateRenderResponse(TemplateRenderResponse { data })))
        }
        HostRequest::SendHttpRequest(req) => {
            let window = get_window_from_plugin_context(app_handle, plugin_context)?;
            let sent = send_http_request_in_window(
                &window,
                req.http_request.clone(),
                req.environment_id.as_deref(),
                req.headers_rendered.clone(),
                plugin_context,
            )
            .await?;

            // An ad-hoc request saves nothing, so the engine hands the body
            // back and this reply is the only place the plugin can get it.
            let body = sent.body.returned_bytes().map(|b| BASE64_STANDARD.encode(b));

            Ok(Some(InternalEventPayload::SendHttpRequestResponse(SendHttpRequestResponse {
                http_response: sent.response,
                body,
            })))
        }
        HostRequest::OpenWindow(req) => {
            let (navigation_tx, mut navigation_rx) = tokio::sync::mpsc::channel(128);
            let (close_tx, mut close_rx) = tokio::sync::mpsc::channel(128);
            let use_native_titlebar = app_handle.db().get_settings().use_native_titlebar;
            let win_config = CreateWindowConfig {
                url: &req.url,
                label: &req.label,
                title: &req.title.clone().unwrap_or_default(),
                navigation_tx: Some(navigation_tx),
                close_tx: Some(close_tx),
                inner_size: req.size.clone().map(|s| (s.width, s.height)),
                data_dir_key: req.data_dir_key.clone(),
                use_native_titlebar,
                ..Default::default()
            };
            if let Err(e) = create_window(app_handle, win_config) {
                let error_event = plugin_handle.build_event_to_send(
                    plugin_context,
                    &InternalEventPayload::ErrorResponse(ErrorResponse {
                        error: format!("Failed to create window: {:?}", e),
                    }),
                    None,
                );
                return Box::pin(handle_plugin_event(app_handle, &error_event, plugin_handle))
                    .await;
            }

            {
                let event_id = event.id.clone();
                let plugin_handle = plugin_handle.clone();
                let plugin_context = plugin_context.clone();
                tauri::async_runtime::spawn(async move {
                    while let Some(url) = navigation_rx.recv().await {
                        let url = url.to_string();
                        let event_to_send = plugin_handle.build_event_to_send(
                            &plugin_context,
                            &InternalEventPayload::WindowNavigateEvent(WindowNavigateEvent { url }),
                            Some(event_id.clone()),
                        );
                        plugin_handle.send(&event_to_send).await.unwrap();
                    }
                });
            }

            {
                let event_id = event.id.clone();
                let plugin_handle = plugin_handle.clone();
                let plugin_context = plugin_context.clone();
                tauri::async_runtime::spawn(async move {
                    while close_rx.recv().await.is_some() {
                        let event_to_send = plugin_handle.build_event_to_send(
                            &plugin_context,
                            &InternalEventPayload::WindowCloseEvent,
                            Some(event_id.clone()),
                        );
                        plugin_handle.send(&event_to_send).await.unwrap();
                    }
                });
            }

            Ok(None)
        }
        HostRequest::CloseWindow(req) => {
            if let Some(window) = app_handle.webview_windows().get(&req.label) {
                window.close()?;
            }
            Ok(None)
        }
        HostRequest::OpenExternalUrl(req) => {
            app_handle.opener().open_url(&req.url, None::<&str>)?;
            Ok(Some(InternalEventPayload::OpenExternalUrlResponse(EmptyPayload {})))
        }
        HostRequest::ListOpenWorkspaces(_) => {
            let mut workspaces = Vec::new();
            for (_, window) in app_handle.webview_windows() {
                if let Some(workspace) = workspace_from_window(&window) {
                    workspaces.push(WorkspaceInfo {
                        id: workspace.id.clone(),
                        name: workspace.name.clone(),
                        label: window.label().to_string(),
                    });
                }
            }
            Ok(Some(InternalEventPayload::ListOpenWorkspacesResponse(ListOpenWorkspacesResponse {
                workspaces,
            })))
        }
        HostRequest::ListCookieNames(_) => {
            let window = get_window_from_plugin_context(app_handle, plugin_context)?;
            let names = match cookie_jar_from_window(&window) {
                None => Vec::new(),
                Some(j) => j.cookies.into_iter().map(|c| c.name).collect(),
            };
            Ok(Some(InternalEventPayload::ListCookieNamesResponse(ListCookieNamesResponse {
                names,
            })))
        }
        HostRequest::GetCookieValue(req) => {
            let window = get_window_from_plugin_context(app_handle, plugin_context)?;
            let value = match cookie_jar_from_window(&window) {
                None => None,
                Some(j) => get_cookie_value_from_jar(j.cookies, &req.name, req.domain.as_deref()),
            };
            Ok(Some(InternalEventPayload::GetCookieValueResponse(GetCookieValueResponse { value })))
        }
        HostRequest::WindowInfo(req) => {
            let w = app_handle
                .get_webview_window(&req.label)
                .ok_or(PluginErr(format!("Failed to find window for {}", req.label)))?;

            let environment_id = environment_from_window(&w).map(|m| m.id);
            let workspace_id = workspace_from_window(&w).map(|m| m.id);
            let request_id =
                match app_handle.db().get_any_request(&w.request_id().unwrap_or_default()) {
                    Ok(AnyRequest::HttpRequest(r)) => Some(r.id),
                    Ok(AnyRequest::WebsocketRequest(r)) => Some(r.id),
                    Ok(AnyRequest::GrpcRequest(r)) => Some(r.id),
                    Err(_) => None,
                };

            Ok(Some(InternalEventPayload::WindowInfoResponse(WindowInfoResponse {
                label: w.label().to_string(),
                request_id,
                workspace_id,
                environment_id,
            })))
        }
        HostRequest::OtherRequest(req) => {
            Ok(Some(InternalEventPayload::ErrorResponse(ErrorResponse {
                error: format!(
                    "Unsupported plugin request in app host handler: {}",
                    req.type_name()
                ),
            })))
        }
    }
}

/// Send on behalf of a plugin or MCP client, from `window`'s workspace and
/// with its selected environment unless `environment_id` overrides it.
pub(crate) async fn send_http_request_in_window<R: Runtime>(
    window: &WebviewWindow<R>,
    mut http_request: HttpRequest,
    environment_id: Option<&str>,
    headers_rendered: Option<Vec<bool>>,
    plugin_context: &yaak_plugins::events::PluginContext,
) -> Result<SentHttpRequest> {
    let workspace =
        workspace_from_window(window).expect("Failed to get workspace_id from window URL");
    let cookie_jar = cookie_jar_from_window(window);

    if http_request.workspace_id.is_empty() {
        http_request.workspace_id = workspace.id.clone();
    }

    let environment = if let Some(environment_id) = environment_id {
        if http_request.workspace_id != workspace.id {
            return Err(crate::error::Error::GenericError(
                "HTTP request does not belong to the selected workspace".to_string(),
            ));
        }
        Some(
            window
                .db()
                .get_environment_for_workspace(&http_request.workspace_id, environment_id)?,
        )
    } else {
        environment_from_window(window)
    };

    let http_response = if http_request.id.is_empty() {
        HttpResponse::default()
    } else {
        let blobs = window.blob_manager();
        window.with_tx(|tx| {
            tx.upsert_http_response(
                &HttpResponse {
                    request_id: http_request.id.clone(),
                    workspace_id: http_request.workspace_id.clone(),
                    ..Default::default()
                },
                &UpdateSource::from_window_label(window.label()),
                &blobs,
            )
        })?
    };

    send_http_request_with_context(
        window,
        &http_request,
        // A plugin may have rendered it, so it is versioned from the stored row
        SendRequestSource::Supplied,
        &http_response,
        environment,
        cookie_jar,
        &tokio::sync::watch::channel(false).1,
        plugin_context,
        !http_request.id.is_empty(),
        headers_rendered,
    )
    .await
}
