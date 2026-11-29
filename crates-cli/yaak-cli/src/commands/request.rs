use crate::cli::{RequestArgs, RequestCommands, RequestSchemaType};
use crate::context::CliContext;
use crate::utils::confirm::confirm_delete;
use crate::utils::json::{
    apply_merge_patch, is_json_shorthand, merge_workspace_id_arg, parse_optional_json,
    parse_required_json, require_id, validate_create_id,
};
use crate::utils::schema::append_agent_hints;
use crate::utils::workspace::resolve_workspace_id;
use schemars::schema_for;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::Write;
use tokio::sync::mpsc;
use yaak::send::{SendHttpRequestByIdWithPluginsParams, send_http_request_by_id_with_plugins};
use yaak_http::sender::HttpResponseEvent as SenderHttpResponseEvent;
use yaak_models::models::{GrpcRequest, HttpRequest, WebsocketRequest};
use yaak_models::queries::any_request::AnyRequest;
use yaak_models::util::UpdateSource;
use yaak_plugins::events::{FormInput, FormInputBase, JsonPrimitive, PluginContext};

type CommandResult<T = ()> = std::result::Result<T, String>;

pub async fn run(
    ctx: &CliContext,
    args: RequestArgs,
    environment: Option<&str>,
    cookie_jar_id: Option<&str>,
    verbose: bool,
) -> i32 {
    let result = match args.command {
        RequestCommands::List { workspace_id } => list(ctx, workspace_id.as_deref()),
        RequestCommands::Show { request_id } => show(ctx, &request_id),
        RequestCommands::Send { request_id } => {
            return match send_request_by_id(ctx, &request_id, environment, cookie_jar_id, verbose)
                .await
            {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("Error: {error}");
                    1
                }
            };
        }
        RequestCommands::Schema { request_type, pretty } => {
            return match schema(ctx, request_type, pretty).await {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("Error: {error}");
                    1
                }
            };
        }
        RequestCommands::Create { workspace_id, name, method, url, json } => {
            create(ctx, workspace_id, name, method, url, json)
        }
        RequestCommands::Update { json, json_input } => update(ctx, json, json_input),
        RequestCommands::Delete { request_id, yes } => delete(ctx, &request_id, yes),
    };

    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Error: {error}");
            1
        }
    }
}

/// Find a request of any type, with an error that names the ID rather than a table.
pub(crate) fn get_any_request(ctx: &CliContext, request_id: &str) -> CommandResult<AnyRequest> {
    let db = ctx.db();
    if let Ok(request) = db.get_http_request(request_id) {
        return Ok(AnyRequest::HttpRequest(request));
    }
    if let Ok(request) = db.get_grpc_request(request_id) {
        return Ok(AnyRequest::GrpcRequest(request));
    }
    if let Ok(request) = db.get_websocket_request(request_id) {
        return Ok(AnyRequest::WebsocketRequest(request));
    }
    Err(format!("Request {request_id} not found"))
}

fn list(ctx: &CliContext, workspace_id: Option<&str>) -> CommandResult {
    let workspace_id = resolve_workspace_id(ctx, workspace_id, "request list")?;
    let db = ctx.db();
    let http = db
        .list_http_requests(&workspace_id)
        .map_err(|e| format!("Failed to list HTTP requests: {e}"))?;
    let grpc = db
        .list_grpc_requests(&workspace_id)
        .map_err(|e| format!("Failed to list gRPC requests: {e}"))?;
    let websocket = db
        .list_websocket_requests(&workspace_id)
        .map_err(|e| format!("Failed to list WebSocket requests: {e}"))?;

    if http.is_empty() && grpc.is_empty() && websocket.is_empty() {
        println!("No requests found in workspace {}", workspace_id);
        return Ok(());
    }
    // HTTP lines keep their `<id> - <method> <name>` shape; the other types put their type
    // where the method would be, since they have no method of that kind.
    for request in http {
        println!("{} - {} {}", request.id, request.method, request.name);
    }
    for request in grpc {
        println!("{} - gRPC {}", request.id, request.name);
    }
    for request in websocket {
        println!("{} - WebSocket {}", request.id, request.name);
    }
    Ok(())
}

async fn schema(ctx: &CliContext, request_type: RequestSchemaType, pretty: bool) -> CommandResult {
    let mut schema = match request_type {
        RequestSchemaType::Http => serde_json::to_value(schema_for!(HttpRequest))
            .map_err(|e| format!("Failed to serialize HTTP request schema: {e}"))?,
        RequestSchemaType::Grpc => serde_json::to_value(schema_for!(GrpcRequest))
            .map_err(|e| format!("Failed to serialize gRPC request schema: {e}"))?,
        RequestSchemaType::Websocket => serde_json::to_value(schema_for!(WebsocketRequest))
            .map_err(|e| format!("Failed to serialize WebSocket request schema: {e}"))?,
    };

    enrich_schema_guidance(&mut schema, request_type);
    append_agent_hints(&mut schema);

    if let Err(error) = merge_auth_schema_from_plugins(ctx, &mut schema).await {
        eprintln!("Warning: Failed to enrich authentication schema from plugins: {error}");
    }

    let output =
        if pretty { serde_json::to_string_pretty(&schema) } else { serde_json::to_string(&schema) }
            .map_err(|e| format!("Failed to format schema JSON: {e}"))?;
    println!("{output}");
    Ok(())
}

/// `request create` only builds HTTP requests, but `request schema` will happily hand
/// out gRPC and WebSocket schemas. Without this, a gRPC payload deserializes into an
/// HttpRequest with its unknown fields dropped, quietly producing a broken request
/// (the gRPC method name lands in `method`, and `service` disappears).
fn reject_non_http_payload(payload: &Value, context: &str) -> CommandResult {
    if let Some(model) = payload.get("model").and_then(Value::as_str)
        && !model.is_empty()
        && model != "http_request"
    {
        return Err(format!(
            "{context} only supports HTTP requests, but the payload has \"model\": \"{model}\". The CLI cannot create {model} requests yet; use the Yaak app instead."
        ));
    }

    reject_unknown_fields::<HttpRequest>(payload, context, "an HTTP request", "http").map_err(
        |error| {
            format!("{error} If this is a gRPC or WebSocket request, the CLI cannot create it yet.")
        },
    )
}

/// An update is a merge patch onto the stored request, so it must use that request's
/// model and fields. Anything else would be dropped silently on save.
fn reject_mismatched_update(payload: &Value, request: &AnyRequest) -> CommandResult {
    let (model, noun, schema_type) = match request {
        AnyRequest::HttpRequest(_) => ("http_request", "an HTTP request", "http"),
        AnyRequest::GrpcRequest(_) => ("grpc_request", "a gRPC request", "grpc"),
        AnyRequest::WebsocketRequest(_) => {
            ("websocket_request", "a WebSocket request", "websocket")
        }
    };
    let context = "request update";
    if let Some(given) = payload.get("model").and_then(Value::as_str)
        && !given.is_empty()
        && given != model
    {
        return Err(format!(
            "{context} cannot change a request's type: the stored request is {noun} (\"{model}\"), but the payload has \"model\": \"{given}\"."
        ));
    }
    match request {
        AnyRequest::HttpRequest(_) => {
            reject_unknown_fields::<HttpRequest>(payload, context, noun, schema_type)
        }
        AnyRequest::GrpcRequest(_) => {
            reject_unknown_fields::<GrpcRequest>(payload, context, noun, schema_type)
        }
        AnyRequest::WebsocketRequest(_) => {
            reject_unknown_fields::<WebsocketRequest>(payload, context, noun, schema_type)
        }
    }
}

fn reject_unknown_fields<T: schemars::JsonSchema>(
    payload: &Value,
    context: &str,
    noun: &str,
    schema_type: &str,
) -> CommandResult {
    let Some(object) = payload.as_object() else {
        return Ok(());
    };

    let known: std::collections::BTreeSet<String> = serde_json::to_value(schema_for!(T))
        .ok()
        .and_then(|schema| schema.get("properties").and_then(Value::as_object).cloned())
        .map(|properties| properties.keys().cloned().collect())
        .unwrap_or_default();

    if known.is_empty() {
        return Ok(());
    }

    let unknown: Vec<&str> =
        object.keys().filter(|key| !known.contains(*key)).map(String::as_str).collect();

    if !unknown.is_empty() {
        return Err(format!(
            "{context} got fields that are not part of {noun}: {}. Run `yaak request schema {schema_type}` for the valid fields.",
            unknown.join(", ")
        ));
    }

    Ok(())
}

fn enrich_schema_guidance(schema: &mut Value, request_type: RequestSchemaType) {
    if !matches!(request_type, RequestSchemaType::Http) {
        return;
    }

    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };

    if let Some(url_schema) = properties.get_mut("url").and_then(Value::as_object_mut) {
        append_description(
            url_schema,
            "For path segments like `/foo/:id/comments/:commentId`, put concrete values in `urlParameters` using names that keep the leading `:` (for example `:id`, `:commentId`). A name without the `:` is sent as a query string parameter instead, leaving the placeholder in the path.",
        );
    }

    if let Some(body_type_schema) = properties.get_mut("bodyType").and_then(Value::as_object_mut) {
        append_description(
            body_type_schema,
            "Known values: `application/json`, `text/xml`, `application/x-www-form-urlencoded`, `multipart/form-data`, `graphql`, `binary`, `other`, or null for no body. This selects how `body` is encoded; it does NOT add a `Content-Type` header. Add that header yourself, matching the body type (`other` pairs with `text/plain` and `graphql` with `application/json`). Multipart is the exception: its header is generated at send time to carry the boundary.",
        );
    }

    if let Some(body_schema) = properties.get_mut("body").and_then(Value::as_object_mut) {
        append_description(
            body_schema,
            "Shape depends on `bodyType`. Text-ish types (`application/json`, `text/xml`, `other`) use `{\"text\": \"...\"}` where the value is a string, so JSON bodies are a JSON string containing JSON. Form types use `{\"form\": [{\"name\": \"a\", \"value\": \"1\", \"enabled\": true}]}`, and a multipart entry may use `file` (an absolute path) and `contentType` instead of `value`. `binary` uses `{\"filePath\": \"/abs/path\"}`. `graphql` uses `{\"query\": \"...\", \"variables\": \"{}\", \"operationName\": \"\"}` where `variables` is a string of JSON.",
        );
    }
}

fn append_description(schema: &mut Map<String, Value>, extra: &str) {
    match schema.get_mut("description") {
        Some(Value::String(existing)) if !existing.trim().is_empty() => {
            if !existing.ends_with(' ') {
                existing.push(' ');
            }
            existing.push_str(extra);
        }
        _ => {
            schema.insert("description".to_string(), Value::String(extra.to_string()));
        }
    }
}

async fn merge_auth_schema_from_plugins(
    ctx: &CliContext,
    schema: &mut Value,
) -> Result<(), String> {
    let plugin_context = PluginContext::new_empty();
    let plugin_manager = ctx.plugin_manager();
    let summaries = plugin_manager
        .get_http_authentication_summaries(&plugin_context)
        .await
        .map_err(|e| e.to_string())?;

    let mut auth_variants = Vec::new();
    for (_, summary) in summaries {
        let config = match plugin_manager
            .get_http_authentication_config(
                &plugin_context,
                &summary.name,
                HashMap::<String, JsonPrimitive>::new(),
                "yaakcli_request_schema",
            )
            .await
        {
            Ok(config) => config,
            Err(error) => {
                eprintln!(
                    "Warning: Failed to load auth config for strategy '{}': {}",
                    summary.name, error
                );
                continue;
            }
        };

        auth_variants.push(auth_variant_schema(&summary.name, &summary.label, &config.args));
    }

    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return Ok(());
    };

    let Some(auth_schema) = properties.get_mut("authentication") else {
        return Ok(());
    };

    if !auth_variants.is_empty() {
        let mut one_of = vec![auth_schema.clone()];
        one_of.extend(auth_variants);
        *auth_schema = json!({ "oneOf": one_of });
    }

    Ok(())
}

fn auth_variant_schema(auth_name: &str, auth_label: &str, args: &[FormInput]) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for input in args {
        add_input_schema(input, &mut properties, &mut required);
    }

    let mut schema = json!({
        "title": auth_label,
        "description": format!("Authentication values for strategy '{}'", auth_name),
        "type": "object",
        "properties": properties,
        "additionalProperties": true
    });

    if !required.is_empty() {
        schema["required"] = json!(required);
    }

    schema
}

fn add_input_schema(
    input: &FormInput,
    properties: &mut Map<String, Value>,
    required: &mut Vec<String>,
) {
    match input {
        FormInput::Text(v) => add_base_schema(
            &v.base,
            json!({
                "type": "string",
                "writeOnly": v.password.unwrap_or(false),
            }),
            properties,
            required,
        ),
        FormInput::Editor(v) => add_base_schema(
            &v.base,
            json!({
                "type": "string",
                "x-editorLanguage": v.language.clone(),
            }),
            properties,
            required,
        ),
        FormInput::Select(v) => {
            let options: Vec<Value> =
                v.options.iter().map(|o| Value::String(o.value.clone())).collect();
            add_base_schema(
                &v.base,
                json!({
                    "type": "string",
                    "enum": options,
                }),
                properties,
                required,
            );
        }
        FormInput::Checkbox(v) => {
            add_base_schema(&v.base, json!({ "type": "boolean" }), properties, required);
        }
        FormInput::File(v) => {
            if v.multiple.unwrap_or(false) {
                add_base_schema(
                    &v.base,
                    json!({
                        "type": "array",
                        "items": { "type": "string" },
                    }),
                    properties,
                    required,
                );
            } else {
                add_base_schema(&v.base, json!({ "type": "string" }), properties, required);
            }
        }
        FormInput::HttpRequest(v) => {
            add_base_schema(&v.base, json!({ "type": "string" }), properties, required);
        }
        FormInput::KeyValue(v) => {
            add_base_schema(
                &v.base,
                json!({
                    "type": "object",
                    "additionalProperties": true,
                }),
                properties,
                required,
            );
        }
        FormInput::Accordion(v) => {
            if let Some(children) = &v.inputs {
                for child in children {
                    add_input_schema(child, properties, required);
                }
            }
        }
        FormInput::HStack(v) => {
            if let Some(children) = &v.inputs {
                for child in children {
                    add_input_schema(child, properties, required);
                }
            }
        }
        FormInput::Banner(v) => {
            if let Some(children) = &v.inputs {
                for child in children {
                    add_input_schema(child, properties, required);
                }
            }
        }
        FormInput::Markdown(_) => {}
    }
}

fn add_base_schema(
    base: &FormInputBase,
    mut schema: Value,
    properties: &mut Map<String, Value>,
    required: &mut Vec<String>,
) {
    if base.hidden.unwrap_or(false) || base.name.trim().is_empty() {
        return;
    }

    if let Some(description) = &base.description {
        schema["description"] = Value::String(description.clone());
    }
    if let Some(label) = &base.label {
        schema["title"] = Value::String(label.clone());
    }
    if let Some(default_value) = &base.default_value {
        schema["default"] = Value::String(default_value.clone());
    }

    let name = base.name.clone();
    properties.insert(name.clone(), schema);
    if !base.optional.unwrap_or(false) {
        required.push(name);
    }
}

fn create(
    ctx: &CliContext,
    workspace_id: Option<String>,
    name: Option<String>,
    method: Option<String>,
    url: Option<String>,
    json: Option<String>,
) -> CommandResult {
    let json_shorthand =
        workspace_id.as_deref().filter(|v| is_json_shorthand(v)).map(str::to_owned);
    let workspace_id_arg = workspace_id.filter(|v| !is_json_shorthand(v));

    let payload = parse_optional_json(json, json_shorthand, "request create")?;

    if let Some(payload) = payload {
        if name.is_some() || method.is_some() || url.is_some() {
            return Err("request create cannot combine simple flags with JSON payload".to_string());
        }

        validate_create_id(&payload, "request")?;
        reject_non_http_payload(&payload, "request create")?;
        let mut request: HttpRequest = serde_json::from_value(payload)
            .map_err(|e| format!("Failed to parse request create JSON: {e}"))?;
        let fallback_workspace_id = if workspace_id_arg.is_none() && request.workspace_id.is_empty()
        {
            Some(resolve_workspace_id(ctx, None, "request create")?)
        } else {
            None
        };
        merge_workspace_id_arg(
            workspace_id_arg.as_deref().or(fallback_workspace_id.as_deref()),
            &mut request.workspace_id,
            "request create",
        )?;

        let created = ctx
            .query_manager()
            .with_tx(|tx| tx.upsert_http_request(&request, &UpdateSource::Sync))
            .map_err(|e| format!("Failed to create request: {e}"))?;

        println!("Created request: {}", created.id);
        return Ok(());
    }

    let workspace_id = resolve_workspace_id(ctx, workspace_id_arg.as_deref(), "request create")?;
    let name = name.unwrap_or_default();
    let url = url.unwrap_or_default();
    let mut request = HttpRequest { workspace_id, name, url, ..Default::default() };
    // Only override the method when one was given; `HttpRequest::default()` is the
    // single place the fallback ("GET") is defined.
    if let Some(method) = method {
        request.method = method.to_uppercase();
    }

    let created = ctx
        .query_manager()
        .with_tx(|tx| tx.upsert_http_request(&request, &UpdateSource::Sync))
        .map_err(|e| format!("Failed to create request: {e}"))?;

    println!("Created request: {}", created.id);
    Ok(())
}

fn update(ctx: &CliContext, json: Option<String>, json_input: Option<String>) -> CommandResult {
    let patch = parse_required_json(json, json_input, "request update")?;
    let id = require_id(&patch, "request update")?;

    let existing =
        get_any_request(ctx, &id).map_err(|e| format!("Failed to get request for update: {e}"))?;
    reject_mismatched_update(&patch, &existing)?;

    let context = "request update";
    let source = &UpdateSource::Sync;
    let saved_id = match existing {
        AnyRequest::HttpRequest(existing) => {
            let updated = apply_merge_patch(&existing, &patch, &id, context)?;
            ctx.query_manager().with_tx(|tx| tx.upsert_http_request(&updated, source)).map(|r| r.id)
        }
        AnyRequest::GrpcRequest(existing) => {
            let updated = apply_merge_patch(&existing, &patch, &id, context)?;
            ctx.query_manager().with_tx(|tx| tx.upsert_grpc_request(&updated, source)).map(|r| r.id)
        }
        AnyRequest::WebsocketRequest(existing) => {
            let updated = apply_merge_patch(&existing, &patch, &id, context)?;
            ctx.query_manager()
                .with_tx(|tx| tx.upsert_websocket_request(&updated, source))
                .map(|r| r.id)
        }
    }
    .map_err(|e| format!("Failed to update request: {e}"))?;

    println!("Updated request: {saved_id}");
    Ok(())
}

fn show(ctx: &CliContext, request_id: &str) -> CommandResult {
    let request = get_any_request(ctx, request_id)?;
    let output = match &request {
        AnyRequest::HttpRequest(r) => serde_json::to_string_pretty(r),
        AnyRequest::GrpcRequest(r) => serde_json::to_string_pretty(r),
        AnyRequest::WebsocketRequest(r) => serde_json::to_string_pretty(r),
    }
    .map_err(|e| format!("Failed to serialize request: {e}"))?;
    println!("{output}");
    Ok(())
}

fn delete(ctx: &CliContext, request_id: &str, yes: bool) -> CommandResult {
    // Resolved before asking, so an unknown ID fails without a prompt
    let request = get_any_request(ctx, request_id)?;
    if !yes && !confirm_delete("request", request_id) {
        println!("Aborted");
        return Ok(());
    }

    let source = &UpdateSource::Sync;
    let deleted_id = ctx
        .query_manager()
        .with_tx(|tx| match &request {
            AnyRequest::HttpRequest(r) => tx.delete_http_request_by_id(&r.id, source).map(|r| r.id),
            AnyRequest::GrpcRequest(r) => tx.delete_grpc_request_by_id(&r.id, source).map(|r| r.id),
            AnyRequest::WebsocketRequest(r) => {
                tx.delete_websocket_request_by_id(&r.id, source).map(|r| r.id)
            }
        })
        .map_err(|e| format!("Failed to delete request: {e}"))?;
    println!("Deleted request: {deleted_id}");
    Ok(())
}

/// Send a request by ID and print response in the same format as legacy `send`.
pub async fn send_request_by_id(
    ctx: &CliContext,
    request_id: &str,
    environment: Option<&str>,
    cookie_jar_id: Option<&str>,
    verbose: bool,
) -> Result<(), String> {
    let request =
        get_any_request(ctx, request_id).map_err(|e| format!("Failed to get request: {e}"))?;
    match request {
        AnyRequest::HttpRequest(http_request) => {
            send_http_request_by_id(
                ctx,
                &http_request.id,
                &http_request.workspace_id,
                environment,
                cookie_jar_id,
                verbose,
            )
            .await
        }
        AnyRequest::GrpcRequest(_) => {
            Err("gRPC request send is not implemented yet in yaak-cli".to_string())
        }
        AnyRequest::WebsocketRequest(_) => {
            Err("WebSocket request send is not implemented yet in yaak-cli".to_string())
        }
    }
}

async fn send_http_request_by_id(
    ctx: &CliContext,
    request_id: &str,
    workspace_id: &str,
    environment: Option<&str>,
    cookie_jar_id: Option<&str>,
    verbose: bool,
) -> Result<(), String> {
    let cookie_jar_id = resolve_cookie_jar_id(ctx, workspace_id, cookie_jar_id)?;

    let plugin_context =
        PluginContext::new(Some("cli".to_string()), Some(workspace_id.to_string()));

    let (event_tx, mut event_rx) = mpsc::channel::<SenderHttpResponseEvent>(100);
    let (body_chunk_tx, mut body_chunk_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let event_handle = tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            if verbose && !matches!(event, SenderHttpResponseEvent::ChunkReceived { .. }) {
                println!("{}", event);
            }
        }
    });
    // Verbose mode has a second writer on stdout (the event task above), and the two
    // race: the body could land in the middle of the headers, or run onto the same
    // line as the status. So buffer the body while verbose and write it once the
    // events are done. Without -v nothing else writes, so stream it straight through.
    let body_handle = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        let mut buffered = Vec::new();
        let mut stdout = std::io::stdout();
        while let Some(chunk) = body_chunk_rx.blocking_recv() {
            if verbose {
                buffered.extend_from_slice(&chunk);
                continue;
            }
            write_response_body(&mut stdout, &chunk)?;
        }
        Ok(buffered)
    });
    let response_dir = ctx.data_dir().join("responses");

    let result = send_http_request_by_id_with_plugins(SendHttpRequestByIdWithPluginsParams {
        query_manager: ctx.query_manager(),
        blob_manager: ctx.blob_manager(),
        request_id,
        environment_id: environment,
        update_source: UpdateSource::Sync,
        cookie_jar_id,
        response_dir: &response_dir,
        emit_events_to: Some(event_tx),
        emit_response_body_chunks_to: Some(body_chunk_tx),
        plugin_manager: ctx.plugin_manager(),
        encryption_manager: ctx.encryption_manager.clone(),
        plugin_context: &plugin_context,
        cancelled_rx: None,
        connection_manager: ctx.connection_manager(),
    })
    .await;

    // Await the events first so every `*`, `>`, and `<` line is out before the body.
    let _ = event_handle.await;
    let written = body_handle.await.map_err(std::io::Error::other).flatten().and_then(|buffered| {
        let mut stdout = std::io::stdout();
        write_response_body(&mut stdout, &buffered)
    });

    // A failed send is reported ahead of a failed write.
    result.map_err(|e| e.to_string())?;
    written.map_err(|e| format!("Failed to write response body: {e}"))
}

fn write_response_body(writer: &mut impl Write, body: &[u8]) -> std::io::Result<()> {
    writer.write_all(body)?;
    writer.flush()
}

pub(crate) fn resolve_cookie_jar_id(
    ctx: &CliContext,
    workspace_id: &str,
    explicit_cookie_jar_id: Option<&str>,
) -> Result<Option<String>, String> {
    if let Some(cookie_jar_id) = explicit_cookie_jar_id {
        return Ok(Some(cookie_jar_id.to_string()));
    }

    let default_cookie_jar = ctx
        .db()
        .list_cookie_jars(workspace_id)
        .map_err(|e| format!("Failed to list cookie jars: {e}"))?
        .into_iter()
        .min_by_key(|jar| jar.created_at)
        .map(|jar| jar.id);
    Ok(default_cookie_jar)
}

#[cfg(test)]
mod tests {
    use super::write_response_body;
    use std::io::{self, Write};

    struct FailingWriter {
        fail_on_write: bool,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail_on_write {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }

    #[test]
    fn write_response_body_propagates_write_error() {
        let mut writer = FailingWriter { fail_on_write: true };
        let error = write_response_body(&mut writer, b"response").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn write_response_body_propagates_flush_error() {
        let mut writer = FailingWriter { fail_on_write: false };
        let error = write_response_body(&mut writer, b"response").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
