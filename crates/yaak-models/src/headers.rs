use crate::client_db::ClientDb;
use crate::models::HttpRequestHeader;
use crate::queries::workspaces::default_headers;
use std::collections::{HashMap, HashSet};
use yaak_templates::{RenderOptions, TemplateCallback, parse_and_render};

#[derive(Clone)]
pub enum InheritedHeaders {
    Layers(Vec<Vec<HttpRequestHeader>>),
    /// Plugin render followed by send. Only new or edited rows need rendering.
    Rendered(Vec<bool>),
}

impl Default for InheritedHeaders {
    fn default() -> Self {
        Self::Layers(Vec::new())
    }
}

impl ClientDb<'_> {
    pub fn inherited_headers(
        &self,
        workspace_id: &str,
        folder_id: Option<&str>,
    ) -> crate::error::Result<InheritedHeaders> {
        let mut layers = Vec::new();
        let mut next = folder_id.map(str::to_owned);
        while let Some(id) = next {
            let folder = self.get_folder(&id)?;
            layers.push(folder.headers);
            next = folder.folder_id;
        }
        layers.push(self.get_workspace(workspace_id)?.headers);
        layers.push(default_headers());
        layers.retain(|layer| !layer.is_empty());
        Ok(InheritedHeaders::Layers(layers))
    }
}

impl InheritedHeaders {
    /// Claim names between layers, never between siblings. Resolve each name once
    /// and delay value templates until we know they will actually be used.
    pub async fn render<T: TemplateCallback>(
        self,
        local: &[HttpRequestHeader],
        vars: &HashMap<String, String>,
        callback: &T,
        options: &RenderOptions,
    ) -> yaak_templates::error::Result<Vec<HttpRequestHeader>> {
        let (inherited, rendered) = match self {
            Self::Layers(layers) => (layers, vec![]),
            Self::Rendered(rows) => (vec![], rows),
        };
        let mut claimed = HashSet::new();
        let mut result = Vec::new();
        let mut layers = std::iter::once(local.to_vec()).chain(inherited).peekable();
        while let Some(layer) = layers.next() {
            let mut names = Vec::new();
            let mut rows = Vec::new();
            for (index, mut header) in layer.into_iter().enumerate() {
                if !header.enabled && layers.peek().is_none() {
                    continue;
                }
                if rendered.get(index) == Some(&true) {
                    rows.push(header);
                    continue;
                }
                // Disabled rows can shadow a parent only if their name resolves.
                header.name = match parse_and_render(&header.name, vars, callback, options).await {
                    Ok(name) => name,
                    Err(_) if !header.enabled => continue,
                    Err(err) => return Err(err),
                };
                let key = header.name.to_ascii_lowercase();
                if key.is_empty() || claimed.contains(&key) {
                    continue;
                }
                names.push(key);
                if header.enabled {
                    header.value = parse_and_render(&header.value, vars, callback, options).await?;
                    rows.push(header);
                }
            }
            claimed.extend(names);
            result.push(rows);
        }
        Ok(result.into_iter().rev().flatten().collect())
    }
}
