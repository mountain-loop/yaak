//! WebSocket Tauri command wrappers
//! These wrap the core yaak-ws functionality for Tauri IPC.

use crate::PluginContextExt;
use crate::error::Result;
use crate::models_ext::QueryManagerExt;
use log::{debug, info, warn};
use std::str::FromStr;
use std::sync::Arc;
use tauri::http::HeaderValue;
use tauri::{AppHandle, Manager, Runtime, State, WebviewWindow};
use tokio::sync::{Mutex, mpsc};
use tokio_tungstenite::tungstenite::Message;
use url::Url;
use yaak::send::persist_cookies_after_send;
use yaak_commands::resolve::resolve_websocket_request;
use yaak_crypto::manager::EncryptionManager;
use yaak_http::cookies::CookieStore;
use yaak_http::path_placeholders::apply_path_placeholders;
use yaak_models::models::{
    HttpResponseHeader, WebsocketConnection, WebsocketConnectionState, WebsocketEvent,
    WebsocketEventType,
};
use yaak_models::queries::any_request::AnyRequest;
use yaak_models::util::UpdateSource;
use yaak_plugins::events::{CallHttpAuthenticationRequest, HttpHeader, RenderPurpose};
use yaak_plugins::template_callback::PluginTemplateCallback;
use yaak_templates::strip_json_comments::maybe_strip_json_comments;
use yaak_templates::{RenderErrorBehavior, RenderOptions};
use yaak_tls::find_client_certificate;
use yaak_ws::{WebsocketManager, render_websocket_request};

pub async fn cmd_ws_send<R: Runtime>(
    connection_id: &str,
    environment_id: Option<&str>,
    app_handle: AppHandle<R>,
    window: WebviewWindow<R>,
    ws_manager: State<'_, Mutex<WebsocketManager>>,
) -> Result<WebsocketConnection> {
    let connection = app_handle.db().get_websocket_connection(connection_id)?;

    match send_websocket_message(&connection, environment_id, &app_handle, &window, &ws_manager)
        .await
    {
        Ok(connection) => Ok(connection),
        Err(e) => {
            app_handle.with_tx(|tx| {
                tx.upsert_websocket_event(
                    &WebsocketEvent {
                        connection_id: connection.id.clone(),
                        request_id: connection.request_id.clone(),
                        workspace_id: connection.workspace_id.clone(),
                        is_server: false,
                        message_type: WebsocketEventType::Error,
                        message: e.to_string().into(),
                        ..Default::default()
                    },
                    &UpdateSource::from_window_label(window.label()),
                )
            })?;

            Ok(connection)
        }
    }
}

async fn send_websocket_message<R: Runtime>(
    connection: &WebsocketConnection,
    environment_id: Option<&str>,
    app_handle: &AppHandle<R>,
    window: &WebviewWindow<R>,
    ws_manager: &Mutex<WebsocketManager>,
) -> Result<WebsocketConnection> {
    let unrendered_request = app_handle.db().get_websocket_request(&connection.request_id)?;
    let environment_chain = app_handle.db().resolve_environments(
        &unrendered_request.workspace_id,
        unrendered_request.folder_id.as_deref(),
        environment_id,
    )?;
    // Sending a message on an open socket must not run handshake templates again.
    let request = unrendered_request;
    let plugin_manager = Arc::new(crate::plugins_ext::plugin_manager(app_handle).await?);
    let encryption_manager = Arc::new((*app_handle.state::<EncryptionManager>()).clone());
    let message = yaak_templates::parse_and_render(
        &request.message,
        &yaak_models::render::make_vars_hashmap(environment_chain),
        &PluginTemplateCallback::new(
            plugin_manager,
            encryption_manager,
            &window.plugin_context(),
            RenderPurpose::Send,
        ),
        &RenderOptions::throw(),
    )
    .await?;
    let message = maybe_strip_json_comments(&message);

    let mut ws_manager = ws_manager.lock().await;
    ws_manager.send(&connection.id, Message::Text(message.clone().into())).await?;

    app_handle.with_tx(|tx| {
        tx.upsert_websocket_event(
            &WebsocketEvent {
                connection_id: connection.id.clone(),
                request_id: request.id.clone(),
                workspace_id: connection.workspace_id.clone(),
                is_server: false,
                message_type: WebsocketEventType::Text,
                message: message.into(),
                ..Default::default()
            },
            &UpdateSource::from_window_label(window.label()),
        )
    })?;

    Ok(connection.clone())
}

pub async fn cmd_ws_close<R: Runtime>(
    connection_id: &str,
    app_handle: AppHandle<R>,
    window: WebviewWindow<R>,
    ws_manager: State<'_, Mutex<WebsocketManager>>,
) -> Result<WebsocketConnection> {
    let connection = app_handle.with_tx(|tx| {
        let connection = tx.get_websocket_connection(connection_id)?;
        tx.upsert_websocket_connection(
            &WebsocketConnection { state: WebsocketConnectionState::Closing, ..connection },
            &UpdateSource::from_window_label(window.label()),
        )
    })?;

    let mut ws_manager = ws_manager.lock().await;
    if let Err(e) = ws_manager.close(&connection.id).await {
        warn!("Failed to close WebSocket connection: {e:?}");
    };

    Ok(connection)
}

pub async fn cmd_ws_connect<R: Runtime>(
    request_id: &str,
    environment_id: Option<&str>,
    cookie_jar_id: Option<&str>,
    app_handle: AppHandle<R>,
    window: WebviewWindow<R>,
    ws_manager: State<'_, Mutex<WebsocketManager>>,
) -> Result<WebsocketConnection> {
    let unrendered_request = app_handle.db().get_websocket_request(request_id)?;
    let environment_chain = app_handle.db().resolve_environments(
        &unrendered_request.workspace_id,
        unrendered_request.folder_id.as_deref(),
        environment_id,
    )?;
    let resolved_settings =
        app_handle.db().resolve_settings_for_websocket_request(&unrendered_request)?;
    let settings = app_handle.db().get_settings();
    let (resolved_request, auth_context_id) =
        resolve_websocket_request(&window.db(), &unrendered_request)?;
    let plugin_manager = Arc::new(crate::plugins_ext::plugin_manager(&app_handle).await?);
    let encryption_manager = Arc::new((*app_handle.state::<EncryptionManager>()).clone());
    let inherited = window.db().inherited_query_parameters(
        &resolved_request.workspace_id,
        resolved_request.folder_id.as_deref(),
    )?;
    let headers = window
        .db()
        .inherited_headers(&resolved_request.workspace_id, resolved_request.folder_id.as_deref())?;
    let request = render_websocket_request(
        &resolved_request,
        environment_chain,
        headers,
        inherited,
        &PluginTemplateCallback::new(
            plugin_manager.clone(),
            encryption_manager.clone(),
            &window.plugin_context(),
            RenderPurpose::Send,
        ),
        &RenderOptions { error_behavior: RenderErrorBehavior::Throw },
    )
    .await?;

    let connection = app_handle.with_tx(|tx| {
        // Capture the stored request, not the rendered one: what a restore should
        // put back is what the user typed
        let version_id =
            tx.snapshot_request_for_send(&AnyRequest::WebsocketRequest(unrendered_request.clone()));
        tx.upsert_websocket_connection(
            &WebsocketConnection {
                workspace_id: request.workspace_id.clone(),
                request_id: request_id.to_string(),
                version_id,
                ..Default::default()
            },
            &UpdateSource::from_window_label(window.label()),
        )
    })?;

    let (mut url, url_parameters) = apply_path_placeholders(&request.url, &request.url_parameters);
    if !url.starts_with("ws://") && !url.starts_with("wss://") {
        url.insert_str(0, "ws://");
    }

    // Add URL parameters to URL
    let mut url = match Url::parse(&url) {
        Ok(url) => url,
        Err(e) => {
            return Ok(app_handle.with_tx(|tx| {
                tx.upsert_websocket_connection(
                    &WebsocketConnection {
                        error: Some(format!("Failed to parse URL {}", e.to_string())),
                        state: WebsocketConnectionState::Closed,
                        ..connection
                    },
                    &UpdateSource::from_window_label(window.label()),
                )
            })?);
        }
    };

    let mut headers = yaak_ws::request_headers(&request.headers)?;

    match request.authentication_type {
        None => {
            // No authentication found. Not even inherited
        }
        Some(authentication_type) if authentication_type == "none" => {
            // Explicitly no authentication
        }
        Some(authentication_type) => {
            let auth = request.authentication.clone();
            let plugin_req = CallHttpAuthenticationRequest {
                context_id: format!("{:x}", md5::compute(auth_context_id)),
                values: serde_json::from_value(serde_json::to_value(&auth).unwrap()).unwrap(),
                method: "POST".to_string(),
                url: request.url.clone(),
                headers: request
                    .headers
                    .clone()
                    .into_iter()
                    .map(|h| HttpHeader { name: h.name, value: h.value })
                    .collect(),
                body: None,
            };
            let plugin_result = plugin_manager
                .call_http_authentication(
                    &window.plugin_context(),
                    &authentication_type,
                    plugin_req,
                )
                .await?;
            for header in plugin_result.set_headers.unwrap_or_default() {
                match (
                    http::HeaderName::from_str(&header.name),
                    HeaderValue::from_str(&header.value),
                ) {
                    (Ok(name), Ok(value)) => {
                        headers.insert(name, value);
                    }
                    _ => continue,
                };
            }
            if let Some(params) = plugin_result.set_query_parameters {
                let mut query_pairs = url.query_pairs_mut();
                for p in params {
                    query_pairs.append_pair(&p.name, &p.value);
                }
            }
        }
    }

    let cookie_jar = match (
        resolved_settings.send_cookies.value || resolved_settings.store_cookies.value,
        cookie_jar_id,
    ) {
        (true, Some(id)) => Some(app_handle.db().get_cookie_jar(id)?),
        _ => None,
    };
    let cookie_store =
        cookie_jar.as_ref().map(|jar| CookieStore::from_cookies(jar.cookies.clone()));

    // Add cookies to WS HTTP Upgrade
    if let (true, Some(store)) = (resolved_settings.send_cookies.value, cookie_store.as_ref()) {
        // Convert WS URL -> HTTP URL because our cookie store matches based on
        // Path/HttpOnly/Secure attributes even though WS upgrades are HTTP requests
        let http_url = convert_ws_url_to_http(&url);
        if let Some(cookie_header_value) = store.get_cookie_header(&http_url) {
            debug!("Adding jar cookies to WS upgrade");
            insert_cookie_header(&mut headers, &cookie_header_value);
        }
    }

    let (receive_tx, mut receive_rx) = mpsc::channel::<Message>(128);
    let mut ws_manager = ws_manager.lock().await;

    {
        let valid_query_pairs = url_parameters
            .into_iter()
            .filter(|p| p.enabled && !p.name.is_empty())
            .collect::<Vec<_>>();
        // NOTE: Only mutate query pairs if there are any, or it will append an empty `?` to the URL
        if !valid_query_pairs.is_empty() {
            let mut query_pairs = url.query_pairs_mut();
            for p in valid_query_pairs {
                query_pairs.append_pair(p.name.as_str(), p.value.as_str());
            }
        }
    }

    let client_cert = find_client_certificate(url.as_str(), &settings.client_certificates);

    let response = match ws_manager
        .connect(
            &connection.id,
            url.as_str(),
            headers,
            receive_tx,
            resolved_settings.validate_certificates.value,
            client_cert,
            resolved_settings.request_message_size.value,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(app_handle.with_tx(|tx| {
                tx.upsert_websocket_connection(
                    &WebsocketConnection {
                        error: Some(e.to_string()),
                        state: WebsocketConnectionState::Closed,
                        ..connection
                    },
                    &UpdateSource::from_window_label(window.label()),
                )
            })?);
        }
    };

    app_handle.with_tx(|tx| {
        tx.upsert_websocket_event(
            &WebsocketEvent {
                connection_id: connection.id.clone(),
                request_id: request.id.clone(),
                workspace_id: connection.workspace_id.clone(),
                is_server: false,
                message_type: WebsocketEventType::Open,
                ..Default::default()
            },
            &UpdateSource::from_window_label(window.label()),
        )
    })?;

    let response_headers = response
        .headers()
        .into_iter()
        .map(|(name, value)| HttpResponseHeader {
            name: name.to_string(),
            value: value.to_str().unwrap().to_string(),
        })
        .collect::<Vec<HttpResponseHeader>>();

    if let (true, Some(cookie_jar), Some(store)) =
        (resolved_settings.store_cookies.value, cookie_jar.as_ref(), cookie_store.as_ref())
    {
        let set_cookie_headers = response
            .headers()
            .into_iter()
            .filter(|(name, _)| name.as_str().eq_ignore_ascii_case("set-cookie"))
            .filter_map(|(_, value)| value.to_str().ok().map(ToString::to_string))
            .collect::<Vec<_>>();

        if !set_cookie_headers.is_empty() {
            store.store_cookies_from_response(&convert_ws_url_to_http(&url), &set_cookie_headers);
            persist_cookies_after_send(
                app_handle.db_manager().inner(),
                Some(cookie_jar),
                Some(store),
            )
            .map_err(yaak::Error::from)?;
        }
    }

    let connection = app_handle.with_tx(|tx| {
        tx.upsert_websocket_connection(
            &WebsocketConnection {
                state: WebsocketConnectionState::Connected,
                headers: response_headers,
                status: response.status().as_u16() as i32,
                url: request.url.clone(),
                ..connection
            },
            &UpdateSource::from_window_label(window.label()),
        )
    })?;

    {
        let connection_id = connection.id.clone();
        let request_id = request.id.to_string();
        let workspace_id = request.workspace_id.clone();
        let connection = connection.clone();
        let window_label = window.label().to_string();
        let mut has_written_close = false;
        tokio::spawn(async move {
            while let Some(message) = receive_rx.recv().await {
                if let Message::Close(_) = message {
                    has_written_close = true;
                }

                app_handle
                    .with_tx(|tx| {
                        tx.upsert_websocket_event(
                            &WebsocketEvent {
                                connection_id: connection_id.clone(),
                                request_id: request_id.clone(),
                                workspace_id: workspace_id.clone(),
                                is_server: true,
                                message_type: match message {
                                    Message::Text(_) => WebsocketEventType::Text,
                                    Message::Binary(_) => WebsocketEventType::Binary,
                                    Message::Ping(_) => WebsocketEventType::Ping,
                                    Message::Pong(_) => WebsocketEventType::Pong,
                                    Message::Close(_) => WebsocketEventType::Close,
                                    // Raw frame will never happen during a read
                                    Message::Frame(_) => WebsocketEventType::Frame,
                                },
                                message: message.into_data().into(),
                                ..Default::default()
                            },
                            &UpdateSource::from_window_label(&window_label),
                        )
                    })
                    .unwrap();
            }
            info!("Websocket connection closed");
            if !has_written_close {
                app_handle
                    .with_tx(|tx| {
                        tx.upsert_websocket_event(
                            &WebsocketEvent {
                                connection_id: connection_id.clone(),
                                request_id: request_id.clone(),
                                workspace_id: workspace_id.clone(),
                                is_server: true,
                                message_type: WebsocketEventType::Close,
                                ..Default::default()
                            },
                            &UpdateSource::from_window_label(&window_label),
                        )
                    })
                    .unwrap();
            }
            app_handle
                .with_tx(|tx| {
                    tx.upsert_websocket_connection(
                        &WebsocketConnection {
                            workspace_id: request.workspace_id.clone(),
                            request_id: request_id.to_string(),
                            state: WebsocketConnectionState::Closed,
                            ..connection
                        },
                        &UpdateSource::from_window_label(&window_label),
                    )
                })
                .unwrap();
        });
    }

    Ok(connection)
}

/// Send a single Cookie field, with request rows in order before the jar cookies.
fn insert_cookie_header(headers: &mut http::HeaderMap, jar: &str) {
    let mut merged = Vec::new();
    for value in headers.get_all(http::header::COOKIE) {
        let row = value.as_bytes().trim_ascii();
        if !row.is_empty() {
            merged.extend_from_slice(row);
            merged.extend_from_slice(b"; ");
        }
    }
    merged.extend_from_slice(jar.as_bytes());

    let Ok(mut value) = HeaderValue::from_bytes(&merged) else {
        warn!("Invalid WS cookie header, keeping request cookies");
        return;
    };
    value.set_sensitive(true);
    if headers.try_insert(http::header::COOKIE, value).is_err() {
        warn!("Too many WS headers to add jar cookies");
    }
}

/// Convert WS URL to HTTP URL for cookie filtering
/// WebSocket upgrade requests are HTTP requests initially, so HttpOnly cookies should apply
fn convert_ws_url_to_http(ws_url: &Url) -> Url {
    let mut http_url = ws_url.clone();

    match ws_url.scheme() {
        "ws" => {
            http_url.set_scheme("http").expect("Failed to set http scheme");
        }
        "wss" => {
            http_url.set_scheme("https").expect("Failed to set https scheme");
        }
        _ => {
            // Already HTTP/HTTPS, no conversion needed
        }
    }

    http_url
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderMap;
    use http::header::COOKIE;

    #[test]
    fn insert_cookie_header_sets_jar_cookies() {
        let mut headers = HeaderMap::new();

        insert_cookie_header(&mut headers, "session=abc");

        assert_eq!(headers.get(http::header::COOKIE).unwrap(), "session=abc");
    }

    #[test]
    fn insert_cookie_header_replaces_blank_request_cookie_header() {
        for blanks in [&[""][..], &[" \t "], &["", " \t "]] {
            let mut headers = HeaderMap::new();
            for blank in blanks {
                headers.append(COOKIE, HeaderValue::from_static(blank));
            }

            insert_cookie_header(&mut headers, "session=abc");

            let values = headers.get_all(COOKIE).iter().collect::<Vec<_>>();
            assert_eq!(values, ["session=abc"]);
        }
    }

    #[test]
    fn insert_cookie_header_keeps_request_cookie_header() {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::COOKIE, HeaderValue::from_static("custom=1"));

        insert_cookie_header(&mut headers, "session=abc");

        assert_eq!(headers.get(http::header::COOKIE).unwrap(), "custom=1; session=abc");
    }

    #[test]
    fn insert_cookie_header_preserves_repeats_and_skips_blank_rows() {
        let mut headers = HeaderMap::new();
        for row in ["", " id=1 ", " \t ", "id=2", "id=2"] {
            headers.append(COOKIE, HeaderValue::from_static(row));
        }

        insert_cookie_header(&mut headers, "id=3");

        let values = headers.get_all(COOKIE).iter().collect::<Vec<_>>();
        assert_eq!(values, ["id=1; id=2; id=2; id=3"]);
    }

    #[test]
    fn insert_cookie_header_preserves_opaque_bytes() {
        let mut headers = HeaderMap::new();
        headers.append(COOKIE, HeaderValue::from_bytes(b"opaque=\xff").unwrap());

        insert_cookie_header(&mut headers, "session=abc");

        assert_eq!(headers[COOKIE].as_bytes(), b"opaque=\xff; session=abc");
    }

    #[test]
    fn invalid_jar_keeps_request_cookies() {
        let mut headers = HeaderMap::new();
        headers.append(COOKIE, HeaderValue::from_static("custom=1"));

        insert_cookie_header(&mut headers, "bad=\r\n");

        assert_eq!(headers[COOKIE], "custom=1");
    }

    #[tokio::test]
    async fn upgrade_sends_request_cookies_before_jar_cookies() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("ws://{}", listener.local_addr().unwrap())).unwrap();
        let http_url = convert_ws_url_to_http(&url);
        let store = CookieStore::new();
        store.store_cookies_from_response(&http_url, &["session=abc; HttpOnly".into()]);
        let mut headers = HeaderMap::new();
        headers.append("Cookie", HeaderValue::from_static("user=Greg"));
        headers.append("cOoKiE", HeaderValue::from_static("theme=dark"));
        insert_cookie_header(&mut headers, &store.get_cookie_header(&http_url).unwrap());

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_hdr_async(stream, |request: &Request, response: Response| {
                let values = request.headers().get_all(COOKIE).iter().collect::<Vec<_>>();
                assert_eq!(values, ["user=Greg; theme=dark; session=abc"]);
                Ok(response)
            })
            .await
            .unwrap()
        });
        yaak_ws::ws_connect(url.as_str(), headers, true, None, 0).await.unwrap();
        server.await.unwrap();
    }
}
