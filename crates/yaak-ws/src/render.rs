use crate::error::Result;
use log::info;
use serde_json::Value;
use std::collections::BTreeMap;
use yaak_models::headers::InheritedHeaders;
use yaak_models::models::{Environment, WebsocketRequest};
use yaak_models::query_parameters::InheritedQueryParameters;
use yaak_models::render::make_vars_hashmap;
use yaak_templates::{RenderOptions, TemplateCallback, parse_and_render, render_json_value_raw};

pub async fn render_websocket_request<T: TemplateCallback>(
    r: &WebsocketRequest,
    environment_chain: Vec<Environment>,
    inherited_headers: InheritedHeaders,
    inherited: InheritedQueryParameters,
    cb: &T,
    opt: &RenderOptions,
) -> Result<WebsocketRequest> {
    let vars = &make_vars_hashmap(environment_chain);

    let url = parse_and_render(r.url.as_str(), vars, cb, opt).await?;
    let url_parameters = inherited.render(&url, &r.url_parameters, vars, cb, opt).await?;

    let headers = inherited_headers.render(&r.headers, vars, cb, opt).await?;

    let authentication = {
        let mut disabled = false;
        let mut auth = BTreeMap::new();
        match r.authentication.get("disabled") {
            Some(Value::Bool(true)) => {
                disabled = true;
            }
            Some(Value::String(tmpl)) => {
                disabled = parse_and_render(tmpl.as_str(), vars, cb, &opt)
                    .await
                    .unwrap_or_default()
                    .is_empty();
                info!(
                    "Rendering authentication.disabled as a template: {disabled} from \"{tmpl}\""
                );
            }
            _ => {}
        }
        if disabled {
            auth.insert("disabled".to_string(), Value::Bool(true));
        } else {
            for (k, v) in r.authentication.clone() {
                if k == "disabled" {
                    auth.insert(k, Value::Bool(false));
                } else {
                    auth.insert(k, render_json_value_raw(v, vars, cb, &opt).await?);
                }
            }
        }
        auth
    };

    Ok(WebsocketRequest { url, url_parameters, headers, authentication, ..r.to_owned() })
}
