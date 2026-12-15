use crate::client_db::ClientDb;
use crate::models::{HttpRequest, HttpUrlParameter};
use std::collections::{HashMap, HashSet};
use yaak_templates::{RenderOptions, TemplateCallback, parse_and_render};

/// Keep ancestor layers separate until the URL and parameter names have rendered.
#[derive(Clone, Default)]
pub struct InheritedQueryParameters(Vec<Vec<HttpUrlParameter>>);

impl ClientDb<'_> {
    pub fn inherited_http_query_parameters(
        &self,
        request: &HttpRequest,
    ) -> crate::error::Result<InheritedQueryParameters> {
        // Plugin-generated requests (e.g. an OAuth token exchange) have no
        // saved request ID. Never forward workspace query values to them.
        if request.id.is_empty() {
            return Ok(InheritedQueryParameters::default());
        }
        self.inherited_query_parameters(&request.workspace_id, request.folder_id.as_deref())
    }

    pub fn inherited_query_parameters(
        &self,
        workspace_id: &str,
        folder_id: Option<&str>,
    ) -> crate::error::Result<InheritedQueryParameters> {
        let mut layers = Vec::new();
        let mut next = folder_id.map(str::to_owned);
        while let Some(id) = next {
            let folder = self.get_folder(&id)?;
            layers.push(folder.url_parameters);
            next = folder.folder_id;
        }
        layers.push(self.get_workspace(workspace_id)?.url_parameters);
        layers.retain(|layer| !layer.is_empty());
        Ok(InheritedQueryParameters(layers))
    }
}

impl InheritedQueryParameters {
    /// Walk from the closest layer outwards. Claim names only between layers so
    /// disabled rows shadow parents but never suppress siblings. Render values
    /// only for winning rows, since a template may prompt or run a plugin.
    pub async fn render<T: TemplateCallback>(
        self,
        url: &str,
        local: &[HttpUrlParameter],
        vars: &HashMap<String, String>,
        callback: &T,
        options: &RenderOptions,
    ) -> yaak_templates::error::Result<Vec<HttpUrlParameter>> {
        let mut claimed = HashSet::new();
        let mut result = Vec::new();
        for p in local {
            if !p.enabled && self.0.is_empty() {
                continue;
            }
            // Disabled rows can shadow a parent only if their name resolves.
            let name = match parse_and_render(&p.name, vars, callback, options).await {
                Ok(name) => name,
                Err(_) if !p.enabled => continue,
                Err(err) => return Err(err),
            };
            claimed.insert(name.clone());
            if p.enabled {
                let value = parse_and_render(&p.value, vars, callback, options).await?;
                result.push(HttpUrlParameter { name, value, ..p.clone() });
            } else {
                // Preserve suppression when a plugin renders before sending. Never
                // evaluate or expose the disabled value.
                result.push(HttpUrlParameter { name, enabled: false, ..Default::default() });
            }
        }
        if self.0.is_empty() {
            return Ok(result);
        }

        // A shared query row must not fill an unassigned path placeholder.
        let mut placeholders = HashSet::new();
        for segment in url.split('/').skip(1) {
            if let Some(rest) = segment.strip_prefix(':') {
                let end = rest.find([':', '?', '#']).unwrap_or(rest.len());
                placeholders.insert(&segment[..=end]);
            }
        }

        // Compare decoded names without rewriting the user's query or fragment.
        if let Some((_, query)) = url.split('#').next().unwrap_or_default().split_once('?') {
            for pair in query.split('&') {
                let key = pair.split_once('=').map_or(pair, |(key, _)| key).replace('+', " ");
                claimed.insert(urlencoding::decode(&key).unwrap_or_default().into_owned());
            }
        }

        let mut inherited = Vec::new();
        let mut layers = self.0.into_iter().peekable();
        while let Some(layer) = layers.next() {
            let mut names = Vec::new();
            let mut rows = Vec::new();
            for p in layer {
                if !p.enabled && layers.peek().is_none() {
                    continue;
                }
                // Disabled rows can shadow a parent only if their name resolves.
                let name = match parse_and_render(&p.name, vars, callback, options).await {
                    Ok(name) => name,
                    Err(_) if !p.enabled => continue,
                    Err(err) => return Err(err),
                };
                if placeholders.remove(name.as_str()) {
                    // Substitution consumes the local path row. Carry its claim
                    // forward in case a plugin sends the rendered request.
                    if !result.iter().any(|p| !p.enabled && p.name == name) {
                        result.push(HttpUrlParameter {
                            name: name.clone(),
                            enabled: false,
                            ..Default::default()
                        });
                    }
                    claimed.insert(name);
                    continue;
                }
                if name.is_empty() || claimed.contains(&name) {
                    continue;
                }
                names.push(name.clone());
                if p.enabled {
                    let value = parse_and_render(&p.value, vars, callback, options).await?;
                    rows.push(HttpUrlParameter { name, value, ..p });
                }
            }
            claimed.extend(names);
            inherited.push(rows);
        }
        Ok(inherited.into_iter().rev().flatten().chain(result).collect())
    }
}
