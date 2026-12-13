use crate::Result;
use crate::import_templates::remap_request_references;
use chrono::Utc;
use log::info;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use yaak_models::client_db::{ClientDb, WriteDb};
use yaak_models::models::{
    AnyModel, DEFAULT_REQUEST_MESSAGE_SIZE, Environment, Folder, GrpcRequest, HttpRequest,
    ImportSource, ImportSourceResource, UpsertModelInfo, WebsocketRequest, Workspace,
};
use yaak_models::query_manager::QueryManager;
use yaak_models::util::{
    BatchUpsertResult, ImportConflictResolution, ImportDestination, ImportOrigin, ImportPlan,
    ImportPlanAction, ImportPlanItem, ImportPlanReason, ImportPlanSource, ImportPlanWarning,
    ImportResourceType, UpdateSource,
};
use yaak_plugins::events::{ImportRequest, ImportResources, ImportResponse, PluginContext};
use yaak_plugins::manager::PluginManager;

pub struct PlanImportDataParams<'a> {
    pub query_manager: &'a QueryManager,
    pub plugin_manager: &'a PluginManager,
    pub plugin_context: &'a PluginContext,
    pub destination: ImportDestination,
    pub input: &'a ImportRequest,
    pub origin: Option<ImportOrigin>,
}

/// Parse importer output and turn it into a commit-ready plan without mutating the database.
pub async fn plan_import_data(params: PlanImportDataParams<'_>) -> Result<ImportPlan> {
    let import_result =
        params.plugin_manager.import_input(params.plugin_context, params.input).await?;

    plan_import_resources(
        params.query_manager,
        import_result.importer,
        params.destination,
        import_result.resources,
        import_result.source_keys,
        params.origin,
    )
}

/// Plan each input independently so importer keys and linked-source matching remain scoped to
/// that input, then combine the results for one preview and one atomic commit.
pub fn plan_import_batch_resources(
    query_manager: &QueryManager,
    destination: ImportDestination,
    inputs: Vec<(ImportResponse, ImportOrigin)>,
) -> Result<ImportPlan> {
    let mut plans = Vec::new();
    for (response, origin) in inputs {
        let has_workspace = !response.resources.workspaces.is_empty();
        let plan = plan_import_resources(
            query_manager,
            response.importer,
            destination.clone(),
            response.resources,
            response.source_keys,
            Some(origin),
        )?;
        plans.push((plan, has_workspace));
    }
    if plans.len() == 1 {
        return Ok(plans.remove(0).0);
    }
    if plans.is_empty() {
        return Err(yaak_models::error::Error::GenericError(
            "Choose at least one import source".into(),
        )
        .into());
    }

    // Standalone environments/requests accompany the first actual collection, regardless of
    // picker order. If every input is standalone, they share the first generated workspace.
    let primary = plans.iter().position(|(_, has_workspace)| *has_workspace).unwrap_or(0);
    let shared_workspace = plans[primary].0.resources.workspaces.first().cloned();
    let mut taken_names =
        query_manager.connect().list_workspaces()?.into_iter().map(|w| w.name).collect::<Vec<_>>();
    let mut seen_items = BTreeSet::new();
    let mut seen_linked_sources = BTreeSet::new();
    let mut importers = Vec::new();
    let mut combined = ImportPlan {
        importer: String::new(),
        destination,
        resources: BatchUpsertResult::default(),
        warnings: Vec::new(),
        source_keys: BTreeMap::new(),
        items: Vec::new(),
        origin: None,
        sources: Vec::new(),
    };
    for (index, (mut plan, has_workspace)) in plans.into_iter().enumerate() {
        if let Some(workspace) = &shared_workspace
            && !has_workspace
            && index != primary
        {
            for old in plan.resources.workspaces.drain(..) {
                plan.source_keys.remove(&old.id);
            }
            for v in &mut plan.resources.environments {
                v.workspace_id = workspace.id.clone();
                if v.parent_model == "workspace" {
                    v.parent_model = "environment".into();
                    v.name = format!("{} (Imported)", v.name);
                }
            }
            for v in &mut plan.resources.folders {
                v.workspace_id = workspace.id.clone();
            }
            for v in &mut plan.resources.http_requests {
                v.workspace_id = workspace.id.clone();
            }
            for v in &mut plan.resources.grpc_requests {
                v.workspace_id = workspace.id.clone();
            }
            for v in &mut plan.resources.websocket_requests {
                v.workspace_id = workspace.id.clone();
            }
            plan.items = create_only_items(&plan);
        }
        for workspace in &mut plan.resources.workspaces {
            workspace.name = unique_name(&workspace.name, &taken_names);
            taken_names.push(workspace.name.clone());
        }
        for item in &plan.items {
            if !seen_items.insert(item.model_id.clone()) {
                return Err(yaak_models::error::Error::GenericError(
                    format!("More than one import source changes {}. Import these sources separately to resolve the overlap.", item.name)
                ).into());
            }
        }
        if !importers.contains(&plan.importer) {
            importers.push(plan.importer.clone());
        }
        let workspace_id = match &plan.destination {
            ImportDestination::ExistingWorkspace { workspace_id, .. } => workspace_id.clone(),
            ImportDestination::NewWorkspace => plan
                .resources
                .workspaces
                .first()
                .or(shared_workspace.as_ref())
                .expect("planned workspace")
                .id
                .clone(),
        };
        if let Some(origin) = plan.origin {
            let linked_source_id = match &plan.destination {
                ImportDestination::NewWorkspace => None,
                ImportDestination::ExistingWorkspace { .. } => match resolve_linked_source(
                    &query_manager.connect(),
                    &workspace_id,
                    &plan.importer,
                    &origin,
                    &plan.source_keys.values().cloned().collect(),
                )? {
                    LinkedSource::Linked(source) => Some(source.id),
                    LinkedSource::Ambiguous(_) | LinkedSource::Unlinked => None,
                },
            };
            if let Some(id) = &linked_source_id
                && !seen_linked_sources.insert(id.clone())
            {
                return Err(yaak_models::error::Error::GenericError(
                    "More than one input matches the same linked import. Keep only one version of that source.".into()
                ).into());
            }
            combined.sources.push(ImportPlanSource {
                importer: plan.importer,
                origin,
                workspace_id,
                source_keys: plan.source_keys.clone(),
                linked_source_id,
            });
        }
        combined.resources.workspaces.extend(plan.resources.workspaces);
        combined.resources.environments.extend(plan.resources.environments);
        combined.resources.folders.extend(plan.resources.folders);
        combined.resources.http_requests.extend(plan.resources.http_requests);
        combined.resources.grpc_requests.extend(plan.resources.grpc_requests);
        combined.resources.websocket_requests.extend(plan.resources.websocket_requests);
        combined.items.extend(plan.items);
        combined.source_keys.extend(plan.source_keys);
        for warning in plan.warnings {
            if !combined.warnings.contains(&warning) {
                combined.warnings.push(warning);
            }
        }
    }
    combined.importer = importers.join(", ");
    validate_plan(&combined)?;
    Ok(combined)
}

/// Whether the importer's IDs are real Yaak IDs rather than placeholders. Older plugin runtimes
/// report the package name instead of the importer's display name.
fn is_yaak_importer(importer: &str) -> bool {
    importer == "Yaak" || importer == "@yaak/importer-yaak"
}

/// Decides which IDs an import keeps.
///
/// Other importers' IDs are placeholders, so their models always get fresh ones. A Yaak export
/// carries real IDs: an ID the target workspace already has updates that model in place, an ID
/// nobody has is kept, and only an ID that belongs to another workspace is replaced.
struct ImportIds<'a> {
    query_manager: &'a QueryManager,
    keep: bool,
    target_workspace_id: Option<String>,
    /// Kept IDs of models the target workspace already has, with their current content
    matched: BTreeMap<String, Value>,
    used: BTreeSet<String>,
    /// How many models were given new IDs because another workspace has theirs, by workspace
    taken_elsewhere: BTreeMap<String, usize>,
    /// The folder an import goes into and its ancestors. A folder from the document keeping one
    /// of these IDs would end up inside itself.
    reserved: BTreeSet<String>,
}

impl<'a> ImportIds<'a> {
    fn new(
        query_manager: &'a QueryManager,
        importer: &str,
        destination: &ImportDestination,
    ) -> Self {
        let (target_workspace_id, target_folder_id) = match destination {
            ImportDestination::ExistingWorkspace { workspace_id, folder_id } => {
                (Some(workspace_id.clone()), folder_id.clone())
            }
            ImportDestination::NewWorkspace => (None, None),
        };
        let mut reserved = BTreeSet::new();
        let mut next = target_folder_id;
        while let Some(id) = next {
            if !reserved.insert(id.clone()) {
                break;
            }
            next = query_manager.connect().get_folder(&id).ok().and_then(|f| f.folder_id);
        }
        Self {
            query_manager,
            keep: is_yaak_importer(importer),
            target_workspace_id,
            matched: BTreeMap::new(),
            used: BTreeSet::new(),
            taken_elsewhere: BTreeMap::new(),
            reserved,
        }
    }

    fn assign(
        &mut self,
        source_id: &str,
        resource: ImportResourceType,
        generate: fn() -> String,
    ) -> Result<String> {
        let fresh = generate();
        if !self.keep
            || !has_id_prefix_of(source_id, &fresh)
            || self.used.contains(source_id)
            || self.reserved.contains(source_id)
        {
            return Ok(fresh);
        }

        let db = self.query_manager.connect();
        let existing = match resource {
            ImportResourceType::Workspace => {
                db.get_workspace(source_id).ok().map(|w| (w.id, Value::Null))
            }
            _ => existing_model_json(&db, resource, source_id)?.map(|current| {
                let workspace_id =
                    current.get("workspaceId").and_then(Value::as_str).unwrap_or_default();
                (workspace_id.to_string(), current)
            }),
        };

        match existing {
            None => {}
            Some((workspace_id, current))
                if self.target_workspace_id.as_deref() == Some(workspace_id.as_str()) =>
            {
                self.matched.insert(source_id.to_string(), current);
            }
            Some((workspace_id, _)) => {
                *self.taken_elsewhere.entry(workspace_id).or_default() += 1;
                return Ok(fresh);
            }
        }
        self.used.insert(source_id.to_string());
        Ok(source_id.to_string())
    }

    fn is_matched(&self, id: &str) -> bool {
        self.matched.contains_key(id)
    }

    fn matched_parent_model(&self, id: &str) -> Option<&str> {
        self.matched.get(id).and_then(|m| m.get("parentModel")).and_then(Value::as_str)
    }

    fn warning(&self) -> Result<Option<ImportPlanWarning>> {
        if self.taken_elsewhere.is_empty() {
            return Ok(None);
        }
        let db = self.query_manager.connect();
        let mut names = BTreeSet::new();
        for workspace_id in self.taken_elsewhere.keys() {
            names.insert(
                db.get_workspace(workspace_id).map(|w| w.name).unwrap_or(workspace_id.clone()),
            );
        }
        let count = self.taken_elsewhere.values().sum::<usize>();
        let (noun, verb) = if count == 1 { ("resource", "exists") } else { ("resources", "exist") };
        let names = names.iter().map(String::as_str).collect::<BTreeSet<_>>();
        Ok(Some(ImportPlanWarning::warning(
            "New IDs assigned",
            format!(
                "{count} {noun} already {verb} in {}, so the imported copies get new IDs",
                display_list(&names)
            ),
        )))
    }
}

/// Whether `id` looks like an ID of the same model as `generated`: the same prefix, then
/// something an ID can be made of.
fn has_id_prefix_of(id: &str, generated: &str) -> bool {
    let Some((prefix, _)) = generated.split_once('_') else {
        return false;
    };
    id.strip_prefix(prefix).and_then(|rest| rest.strip_prefix('_')).is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    })
}

/// A kept folder ID can name a folder the destination already has, so the document's parents
/// and the destination's can form a loop between them, such as a folder the document puts
/// under a folder the destination keeps inside it. Each planned folder found in a loop moves to
/// the top level, which cannot be part of one. Returns whether any did.
fn break_folder_cycles(
    folders: &mut [Folder],
    existing_parents: &BTreeMap<String, Option<String>>,
) -> bool {
    let mut parents = existing_parents.clone();
    for folder in folders.iter() {
        parents.insert(folder.id.clone(), folder.folder_id.clone());
    }
    let mut moved = false;
    for folder in folders.iter_mut() {
        if folder_cycle_from(&parents, &folder.id) {
            folder.folder_id = None;
            parents.insert(folder.id.clone(), None);
            moved = true;
        }
    }
    moved
}

/// Whether following parents up from `start` comes back to it.
fn folder_cycle_from(parents: &BTreeMap<String, Option<String>>, start: &str) -> bool {
    let mut seen = BTreeSet::new();
    let mut next = parents.get(start).cloned().flatten();
    while let Some(id) = next {
        if id == start {
            return true;
        }
        if !seen.insert(id.clone()) {
            return false;
        }
        next = parents.get(&id).cloned().flatten();
    }
    false
}

/// Models a Yaak export shares by ID with the destination are updates of those models, so they
/// are planned as updates (or as unchanged) rather than as new resources.
fn classify_matched_ids(plan: &mut ImportPlan, matched: &BTreeMap<String, Value>) -> Result<()> {
    if matched.is_empty() {
        return Ok(());
    }
    let resources = &plan.resources;
    let mut planned: BTreeMap<String, Value> = BTreeMap::new();
    for v in &resources.environments {
        planned.insert(v.id.clone(), serde_json::to_value(v)?);
    }
    for v in &resources.folders {
        planned.insert(v.id.clone(), serde_json::to_value(v)?);
    }
    for v in &resources.http_requests {
        planned.insert(v.id.clone(), serde_json::to_value(v)?);
    }
    for v in &resources.grpc_requests {
        planned.insert(v.id.clone(), serde_json::to_value(v)?);
    }
    for v in &resources.websocket_requests {
        planned.insert(v.id.clone(), serde_json::to_value(v)?);
    }

    for item in &mut plan.items {
        if item.action != ImportPlanAction::Create {
            continue;
        }
        let (Some(current), Some(incoming)) =
            (matched.get(&item.model_id), planned.get(&item.model_id))
        else {
            continue;
        };
        // Only Yaak exports have IDs to match, and their order is the user's
        let incoming = comparable_for(incoming.clone(), true);
        let current = comparable_for(current.clone(), true);
        if incoming == current {
            item.action = ImportPlanAction::Unchanged;
            item.selected = false;
        } else {
            item.action = ImportPlanAction::Update;
            item.changed_fields = changed_fields(&incoming, &current);
        }
    }

    // A linked source may still map one of its old keys to a model the document now names by
    // ID, and offer it as removed from the source. The document does have it, and the commit
    // keeps one item per model, so that offer would cancel the update.
    plan.items.retain(|i| {
        !(i.action == ImportPlanAction::Delete
            && matched.contains_key(&i.model_id)
            && planned.contains_key(&i.model_id))
    });
    Ok(())
}

/// Remap parsed importer resources into their selected destination.
///
/// Models from other importers get fresh IDs, which keeps an import from accidentally updating an
/// existing model. A Yaak export keeps its IDs where it can (see [`ImportIds`]). Either way the
/// plan is safe to inspect before it is committed.
pub fn plan_import_resources(
    query_manager: &QueryManager,
    importer: String,
    destination: ImportDestination,
    resources: ImportResources,
    source_keys: Option<BTreeMap<String, String>>,
    origin: Option<ImportOrigin>,
) -> Result<ImportPlan> {
    let mut warnings = Vec::new();
    validate_destination(query_manager, &destination)?;

    let plugin_keys = source_keys.unwrap_or_default();
    // Source keys and merge decisions describe the document as the importer produced it, not as
    // this destination reshapes it, so keep the original around.
    let original = resources.clone();
    let mut ids = ImportIds::new(query_manager, &importer, &destination);

    // A request may name a folder the destination already has, rather than one in the document.
    let existing_folder_parents = match &destination {
        ImportDestination::ExistingWorkspace { workspace_id, .. } => query_manager
            .connect()
            .list_folders(workspace_id)?
            .into_iter()
            .map(|f| (f.id, f.folder_id))
            .collect::<BTreeMap<_, _>>(),
        ImportDestination::NewWorkspace => BTreeMap::new(),
    };

    let source_folder_ids = resources.folders.iter().map(|v| v.id.clone()).collect::<BTreeSet<_>>();
    let mut folder_ids = BTreeMap::new();
    for folder in &resources.folders {
        let id = ids.assign(&folder.id, ImportResourceType::Folder, Folder::generate_id)?;
        folder_ids.insert(folder.id.clone(), id);
    }

    let mut workspace_ids = BTreeMap::new();
    let mut workspaces = Vec::new();
    let (default_workspace_id, target_folder_id) = match &destination {
        ImportDestination::NewWorkspace => {
            for source in &resources.workspaces {
                let mut workspace = source.clone();
                workspace.id =
                    ids.assign(&source.id, ImportResourceType::Workspace, Workspace::generate_id)?;
                workspace_ids.insert(source.id.clone(), workspace.id.clone());
                workspaces.push(workspace);
            }

            if workspaces.is_empty() {
                let workspace = Workspace {
                    id: Workspace::generate_id(),
                    model: "workspace".to_string(),
                    name: format!("{} Import", display_importer_name(&importer)),
                    setting_follow_redirects: true,
                    setting_request_message_size: DEFAULT_REQUEST_MESSAGE_SIZE,
                    setting_validate_certificates: true,
                    setting_send_cookies: true,
                    setting_store_cookies: true,
                    ..Default::default()
                };
                workspaces.push(workspace);
            }

            // Two workspaces of the same name are indistinguishable in the sidebar, and importing
            // a document a second time is the usual way to end up with a pair.
            let mut taken = query_manager
                .connect()
                .list_workspaces()?
                .into_iter()
                .map(|w| w.name)
                .collect::<Vec<_>>();
            for workspace in &mut workspaces {
                let unique = unique_name(&workspace.name, &taken);
                workspace.name = unique.clone();
                taken.push(unique);
            }

            (workspaces[0].id.clone(), None)
        }
        ImportDestination::ExistingWorkspace { workspace_id, folder_id } => {
            for source in &resources.workspaces {
                workspace_ids.insert(source.id.clone(), workspace_id.clone());
            }
            if !resources.workspaces.is_empty() {
                let destination_workspace = query_manager.connect().get_workspace(workspace_id)?;
                let skipped_fields = resources
                    .workspaces
                    .iter()
                    .flat_map(|source| {
                        workspace_fields_not_imported(source, &destination_workspace)
                    })
                    .collect::<BTreeSet<_>>();
                if !skipped_fields.is_empty() {
                    let source = if resources.workspaces.len() == 1 {
                        resources.workspaces[0].name.clone()
                    } else {
                        format!("{} imported workspaces", resources.workspaces.len())
                    };
                    warnings.push(ImportPlanWarning::info(
                        "Workspace settings skipped",
                        format!("{source} · {}", display_list(&skipped_fields)),
                    ));
                }
            }
            (workspace_id.clone(), folder_id.clone())
        }
    };

    let resolve_workspace_id = |source_id: &str| {
        workspace_ids.get(source_id).cloned().unwrap_or_else(|| default_workspace_id.clone())
    };

    let resolve_folder_id = |source_id: Option<String>| match source_id {
        Some(source_id) if source_folder_ids.contains(&source_id) => {
            folder_ids.get(&source_id).cloned()
        }
        Some(source_id) if existing_folder_parents.contains_key(&source_id) => Some(source_id),
        _ => target_folder_id.clone(),
    };

    let mut folders: Vec<Folder> = resources
        .folders
        .into_iter()
        .map(|mut folder| {
            folder.id = folder_ids.get(&folder.id).cloned().unwrap_or_else(Folder::generate_id);
            folder.workspace_id = resolve_workspace_id(&folder.workspace_id);
            folder.folder_id = resolve_folder_id(folder.folder_id);
            folder
        })
        .collect();
    if break_folder_cycles(&mut folders, &existing_folder_parents) {
        warnings.push(ImportPlanWarning::warning(
            "Folder moved to the top level",
            "Its new place would have put it inside itself",
        ));
    }

    let mut request_ids = BTreeMap::new();
    let mut http_requests = Vec::new();
    for mut request in resources.http_requests {
        let new_id =
            ids.assign(&request.id, ImportResourceType::HttpRequest, HttpRequest::generate_id)?;
        request_ids.insert(request.id.clone(), new_id.clone());
        request.id = new_id;
        request.workspace_id = resolve_workspace_id(&request.workspace_id);
        request.folder_id = resolve_folder_id(request.folder_id);
        http_requests.push(request);
    }

    let mut grpc_requests = Vec::new();
    for mut request in resources.grpc_requests {
        request.id =
            ids.assign(&request.id, ImportResourceType::GrpcRequest, GrpcRequest::generate_id)?;
        request.workspace_id = resolve_workspace_id(&request.workspace_id);
        request.folder_id = resolve_folder_id(request.folder_id);
        grpc_requests.push(request);
    }

    let mut websocket_requests = Vec::new();
    for mut request in resources.websocket_requests {
        request.id = ids.assign(
            &request.id,
            ImportResourceType::WebsocketRequest,
            WebsocketRequest::generate_id,
        )?;
        request.workspace_id = resolve_workspace_id(&request.workspace_id);
        request.folder_id = resolve_folder_id(request.folder_id);
        websocket_requests.push(request);
    }

    let importing_into_existing =
        matches!(destination, ImportDestination::ExistingWorkspace { .. });
    let mut separated_base_environments = Vec::new();
    let mut converted_duplicate_base_environment = false;
    let mut converted_duplicate_folder_environment = false;
    let mut base_environment_workspaces = BTreeSet::new();
    let mut folder_environment_ids = BTreeSet::new();
    let mut environments = Vec::new();
    for mut environment in resources.environments {
        environment.id =
            ids.assign(&environment.id, ImportResourceType::Environment, Environment::generate_id)?;
        environment.workspace_id = resolve_workspace_id(&environment.workspace_id);

        match (environment.parent_model.as_str(), environment.parent_id.clone()) {
            // The destination's own base environment, exported and brought back
            ("workspace", _)
                if importing_into_existing
                    && ids.matched_parent_model(&environment.id) == Some("workspace") =>
            {
                environment.parent_id = None;
            }
            ("workspace", _) if importing_into_existing => {
                environment.parent_model = "environment".to_string();
                environment.parent_id = None;
                let source_name = environment.name.clone();
                environment.name = format!("{} (Imported)", environment.name);
                separated_base_environments.push((
                    source_name,
                    environment.name.clone(),
                    environment.variables.len(),
                ));
            }
            ("workspace", _) => {
                environment.parent_id = None;
                if !base_environment_workspaces.insert(environment.workspace_id.clone()) {
                    environment.parent_model = "environment".to_string();
                    environment.name = format!("{} (Imported)", environment.name);
                    converted_duplicate_base_environment = true;
                }
            }
            ("folder", Some(parent_id)) if source_folder_ids.contains(&parent_id) => {
                environment.parent_id = folder_ids.get(&parent_id).cloned();
                // A folder the destination already has may already have its own environment,
                // which the model layer would delete to make room for this one.
                let replaces_existing = match &environment.parent_id {
                    Some(parent_id) if ids.is_matched(parent_id) => query_manager
                        .connect()
                        .get_environment_by_folder_id(parent_id)?
                        .is_some_and(|e| e.id != environment.id),
                    _ => false,
                };
                if let Some(parent_id) = &environment.parent_id
                    && (replaces_existing || !folder_environment_ids.insert(parent_id.clone()))
                {
                    environment.parent_model = "environment".to_string();
                    environment.parent_id = None;
                    converted_duplicate_folder_environment = true;
                }
            }
            ("folder", _) => {
                // Never attach an imported folder environment to an existing folder: the model
                // layer permits only one and would otherwise delete the destination's value.
                environment.parent_model = "environment".to_string();
                environment.parent_id = None;
            }
            ("environment", _) => {
                environment.parent_id = None;
            }
            _ => {
                environment.parent_model = "environment".to_string();
                environment.parent_id = None;
            }
        }

        // Updating in place must not turn an existing environment into another kind, such as
        // the destination's base environment into a sub-environment, so that one is a copy.
        if ids.is_matched(&environment.id)
            && ids.matched_parent_model(&environment.id) != Some(environment.parent_model.as_str())
        {
            ids.matched.remove(&environment.id);
            environment.id = Environment::generate_id();
        }
        environments.push(environment);
    }

    for (source_name, imported_name, variable_count) in separated_base_environments {
        let variables = if variable_count == 1 { "variable" } else { "variables" };
        warnings.push(ImportPlanWarning::info(
            "Base environment kept separate",
            format!("{source_name} → {imported_name} · {variable_count} {variables}"),
        ));
    }
    if converted_duplicate_base_environment {
        warnings.push(ImportPlanWarning::info(
            "Base environments separated",
            "Only the first remains the base environment",
        ));
    }
    if converted_duplicate_folder_environment {
        warnings.push(ImportPlanWarning::info(
            "Folder environments separated",
            "Only the first remains attached to each folder",
        ));
    }
    if let Some(warning) = ids.warning()? {
        warnings.push(warning);
    }

    let mut resources = BatchUpsertResult {
        workspaces,
        environments,
        folders,
        http_requests,
        grpc_requests,
        websocket_requests,
    };
    remap_request_references(&mut resources, &request_ids)?;

    let mut plan = ImportPlan {
        importer,
        destination,
        source_keys: assign_source_keys(&resources, &original, &plugin_keys),
        resources,
        warnings,
        items: Vec::new(),
        origin,
        sources: Vec::new(),
    };
    merge_with_linked_source(query_manager, &mut plan, &original)?;
    classify_matched_ids(&mut plan, &ids.matched)?;
    warn_if_imported_elsewhere(&query_manager.connect(), &mut plan)?;
    Ok(plan)
}

/// Warn only when this importer has already read the exact same origin elsewhere. Similar
/// resource names are not evidence of a previous import; overlap matching belongs to merging
/// into an explicitly selected workspace.
fn warn_if_imported_elsewhere(db: &ClientDb, plan: &mut ImportPlan) -> Result<()> {
    let Some(origin) = &plan.origin else {
        return Ok(());
    };
    let destination_id = match &plan.destination {
        ImportDestination::ExistingWorkspace { workspace_id, .. } => Some(workspace_id.as_str()),
        ImportDestination::NewWorkspace => None,
    };
    let mut names = BTreeSet::new();
    for workspace in db.list_workspaces()? {
        if Some(workspace.id.as_str()) == destination_id {
            continue;
        }
        for source in db.list_import_sources(&workspace.id)? {
            if source.importer == plan.importer && source.origin == origin.origin {
                names.insert(workspace.name.clone());
                break;
            }
        }
    }

    if names.is_empty() {
        return Ok(());
    }
    let names = names.iter().map(String::as_str).collect::<BTreeSet<_>>();
    plan.warnings.push(ImportPlanWarning::warning(
        format!("Already imported into {}", display_list(&names)),
        "Importing here makes a second copy",
    ));
    Ok(())
}

/// Commit a previously prepared plan in one transaction, applying only its selected items.
pub fn commit_import_plan(
    query_manager: &QueryManager,
    plan: ImportPlan,
) -> Result<BatchUpsertResult> {
    validate_plan(&plan)?;

    info!("Committing staged import from {}", plan.importer);
    query_manager.with_tx(|tx| {
        validate_destination_db(tx, &plan.destination)?;
        commit_plan_in_tx(tx, plan)
    })
}

fn commit_plan_in_tx(db: &WriteDb, plan: ImportPlan) -> Result<BatchUpsertResult> {
    let items: BTreeMap<String, ImportPlanItem> =
        plan.items.iter().map(|item| (item.model_id.clone(), item.clone())).collect();

    // A resource without an item (workspaces, plans from older callers) always applies.
    // A selected keep-local item is an explicit request to revert the local edits.
    let applies = |id: &str| match items.get(id) {
        None => true,
        Some(item) => match item.action {
            ImportPlanAction::Create
            | ImportPlanAction::Update
            | ImportPlanAction::KeepLocal
            | ImportPlanAction::Ignored => item.selected,
            ImportPlanAction::Conflict => {
                item.resolution == Some(ImportConflictResolution::TakeSource)
            }
            ImportPlanAction::Delete | ImportPlanAction::Unchanged => false,
        },
    };

    // A folder that will not exist takes its planned descendants with it: nothing can be
    // created inside it.
    let is_new_folder = |id: &str| {
        items.get(id).is_some_and(|i| {
            matches!(i.action, ImportPlanAction::Create | ImportPlanAction::Ignored)
        })
    };
    let mut missing_folders: BTreeSet<String> = plan
        .resources
        .folders
        .iter()
        .filter(|f| is_new_folder(&f.id) && !applies(&f.id))
        .map(|f| f.id.clone())
        .collect();
    loop {
        let before = missing_folders.len();
        for folder in &plan.resources.folders {
            if let Some(parent_id) = &folder.folder_id
                && missing_folders.contains(parent_id)
            {
                missing_folders.insert(folder.id.clone());
            }
        }
        if missing_folders.len() == before {
            break;
        }
    }

    let folder_available = |folder_id: &Option<String>| match folder_id {
        Some(id) => !missing_folders.contains(id),
        None => true,
    };

    let resources = &plan.resources;

    // The planner kept the moves it planned from forming a loop, but the preview can apply some
    // and not others: moving A under B while leaving B where it was, under A.
    let applied_folders = resources
        .folders
        .iter()
        .filter(|v| applies(&v.id) && !missing_folders.contains(&v.id))
        .collect::<Vec<_>>();
    if !applied_folders.is_empty() {
        let mut parents = BTreeMap::new();
        let workspace_ids =
            applied_folders.iter().map(|f| f.workspace_id.as_str()).collect::<BTreeSet<_>>();
        for workspace_id in workspace_ids {
            for folder in db.list_folders(workspace_id)? {
                parents.insert(folder.id, folder.folder_id);
            }
        }
        for folder in &applied_folders {
            parents.insert(folder.id.clone(), folder.folder_id.clone());
        }
        if let Some(folder) = applied_folders.iter().find(|f| folder_cycle_from(&parents, &f.id)) {
            return Err(yaak_models::error::Error::GenericError(format!(
                "This selection would put the folder {} inside itself. Import the moves of the folders around it together, or leave them all out.",
                folder.name
            ))
            .into());
        }
    }

    let upserted = db.batch_upsert(
        resources.workspaces.clone(),
        resources
            .environments
            .iter()
            .filter(|v| applies(&v.id))
            .filter(|v| v.parent_model != "folder" || folder_available(&v.parent_id))
            .cloned()
            .collect(),
        resources
            .folders
            .iter()
            .filter(|v| applies(&v.id) && !missing_folders.contains(&v.id))
            .cloned()
            .collect(),
        resources
            .http_requests
            .iter()
            .filter(|v| applies(&v.id) && folder_available(&v.folder_id))
            .cloned()
            .collect(),
        resources
            .grpc_requests
            .iter()
            .filter(|v| applies(&v.id) && folder_available(&v.folder_id))
            .cloned()
            .collect(),
        resources
            .websocket_requests
            .iter()
            .filter(|v| applies(&v.id) && folder_available(&v.folder_id))
            .cloned()
            .collect(),
        &UpdateSource::Import,
    )?;

    let selected_deletes = plan
        .items
        .iter()
        .filter(|i| i.action == ImportPlanAction::Delete && i.selected)
        .collect::<Vec<_>>();
    // Folders last so their cascade only has to cover what was not deleted explicitly.
    for item in selected_deletes.iter().filter(|i| i.model != ImportResourceType::Folder) {
        delete_existing_model(db, item.model, &item.model_id)?;
    }
    for item in selected_deletes.iter().filter(|i| i.model == ImportResourceType::Folder) {
        delete_existing_model(db, item.model, &item.model_id)?;
    }

    record_import_source(db, &plan, &items, &upserted)?;

    Ok(upserted)
}

/// A folder deletion may have already cascaded over the model, so absent models are skipped.
fn delete_existing_model(db: &WriteDb, resource: ImportResourceType, id: &str) -> Result<()> {
    use ImportResourceType::*;
    let source = &UpdateSource::Import;
    match resource {
        Environment => {
            if db.get_environment(id).is_ok() {
                db.delete_environment_by_id(id, source)?;
            }
        }
        Folder => {
            if db.get_folder(id).is_ok() {
                db.delete_folder_by_id(id, source)?;
            }
        }
        HttpRequest => {
            if db.get_http_request(id).is_ok() {
                db.delete_http_request_by_id(id, source)?;
            }
        }
        GrpcRequest => {
            if db.get_grpc_request(id).is_ok() {
                db.delete_grpc_request_by_id(id, source)?;
            }
        }
        WebsocketRequest => {
            if db.get_websocket_request(id).is_ok() {
                db.delete_websocket_request_by_id(id, source)?;
            }
        }
        // The destination workspace is never a plan item, so there is nothing to delete
        Workspace => {}
    }
    Ok(())
}

/// Link the committed workspace to the import's source and record, per source key, whether the
/// user wants that resource and which version of it they last decided on.
///
/// Hashes advance for everything the user decided on this round — applied items and keep-mine
/// conflicts alike — while deselected updates and deletions keep their old hash so they are
/// offered again next time. A resource the user turned down is remembered as a row without a
/// model, so it is neither re-offered nor resurrected.
fn record_import_source(
    db: &WriteDb,
    plan: &ImportPlan,
    items: &BTreeMap<String, ImportPlanItem>,
    upserted: &BatchUpsertResult,
) -> Result<()> {
    if !plan.sources.is_empty() {
        for source in &plan.sources {
            record_import_plan_source(db, plan, source, items, upserted)?;
        }
        return Ok(());
    }
    let Some(origin) = &plan.origin else {
        return Ok(());
    };
    let workspace_id = match &plan.destination {
        ImportDestination::ExistingWorkspace { workspace_id, .. } => workspace_id.clone(),
        ImportDestination::NewWorkspace => match upserted.workspaces.first() {
            Some(workspace) => workspace.id.clone(),
            None => return Ok(()),
        },
    };
    record_import_plan_source(
        db,
        plan,
        &ImportPlanSource {
            importer: plan.importer.clone(),
            origin: origin.clone(),
            workspace_id,
            source_keys: plan.source_keys.clone(),
            linked_source_id: None,
        },
        items,
        upserted,
    )
}

fn record_import_plan_source(
    db: &WriteDb,
    plan: &ImportPlan,
    source: &ImportPlanSource,
    items: &BTreeMap<String, ImportPlanItem>,
    upserted: &BatchUpsertResult,
) -> Result<()> {
    let incoming_keys: BTreeSet<String> = source.source_keys.values().cloned().collect();
    let source_id = if plan.sources.is_empty() {
        match resolve_linked_source(
            db,
            &source.workspace_id,
            &source.importer,
            &source.origin,
            &incoming_keys,
        )? {
            LinkedSource::Linked(source) => Some(source.id),
            LinkedSource::Ambiguous(_) | LinkedSource::Unlinked => None,
        }
    } else {
        source.linked_source_id.clone()
    };
    let import_source = db.upsert_import_source(
        &ImportSource {
            id: source_id.unwrap_or_default(),
            workspace_id: source.workspace_id.clone(),
            importer: source.importer.clone(),
            origin: source.origin.origin.clone(),
            origin_label: source.origin.label.clone(),
            last_imported_at: Utc::now().naive_utc(),
            ..Default::default()
        },
        &UpdateSource::Import,
    )?;

    let keep_order = is_yaak_importer(&source.importer);
    let mut committed: BTreeMap<&str, String> = BTreeMap::new();
    for v in &upserted.environments {
        committed.insert(&v.id, content_hash(serde_json::to_value(v)?, keep_order));
    }
    for v in &upserted.folders {
        committed.insert(&v.id, content_hash(serde_json::to_value(v)?, keep_order));
    }
    for v in &upserted.http_requests {
        committed.insert(&v.id, content_hash(serde_json::to_value(v)?, keep_order));
    }
    for v in &upserted.grpc_requests {
        committed.insert(&v.id, content_hash(serde_json::to_value(v)?, keep_order));
    }
    for v in &upserted.websocket_requests {
        committed.insert(&v.id, content_hash(serde_json::to_value(v)?, keep_order));
    }

    let write_row = |model_id: &str,
                     resource: ImportResourceType,
                     incoming: &dyn Fn() -> Result<Value>|
     -> Result<()> {
        let Some(source_key) = source.source_keys.get(model_id) else {
            return Ok(());
        };
        let item = items.get(model_id);
        let next_row = match committed.get(model_id) {
            Some(hash) => Some((Some(model_id.to_string()), Some(hash.clone()))),
            None => match item.map(|i| i.action) {
                Some(
                    ImportPlanAction::Unchanged
                    | ImportPlanAction::KeepLocal
                    | ImportPlanAction::Conflict,
                ) => {
                    Some((Some(model_id.to_string()), Some(content_hash(incoming()?, keep_order))))
                }
                // Turned down, so remember it as not wanted rather than offering it again
                Some(ImportPlanAction::Create | ImportPlanAction::Ignored) => Some((None, None)),
                Some(ImportPlanAction::Delete) if item.is_some_and(|i| i.selected) => {
                    Some((None, None))
                }
                // A deselected update or deletion stays offered next import
                Some(ImportPlanAction::Update | ImportPlanAction::Delete) | None => None,
            },
        };
        let Some((model_id, content_hash)) = next_row else {
            return Ok(());
        };
        db.upsert_import_source_resource(&ImportSourceResource {
            import_source_id: import_source.id.clone(),
            source_key: source_key.clone(),
            model_type: resource.as_str().to_string(),
            model_id,
            content_hash,
            ..Default::default()
        })?;
        Ok(())
    };

    for v in &plan.resources.environments {
        write_row(&v.id, ImportResourceType::Environment, &|| Ok(serde_json::to_value(v)?))?;
    }
    for v in &plan.resources.folders {
        write_row(&v.id, ImportResourceType::Folder, &|| Ok(serde_json::to_value(v)?))?;
    }
    for v in &plan.resources.http_requests {
        write_row(&v.id, ImportResourceType::HttpRequest, &|| Ok(serde_json::to_value(v)?))?;
    }
    for v in &plan.resources.grpc_requests {
        write_row(&v.id, ImportResourceType::GrpcRequest, &|| Ok(serde_json::to_value(v)?))?;
    }
    for v in &plan.resources.websocket_requests {
        write_row(&v.id, ImportResourceType::WebsocketRequest, &|| Ok(serde_json::to_value(v)?))?;
    }

    for row in db.list_import_source_resources(&import_source.id)? {
        if incoming_keys.contains(&row.source_key) {
            continue;
        }
        let keep = match (ImportResourceType::from_str(&row.model_type), &row.model_id) {
            // A source that drops a resource for a release must not erase the answer to
            // "do you want this?", or the answer would be asked again when it returns.
            (_, None) => true,
            // Otherwise keep only rows backing a deletion the user deselected; it is offered again
            (Some(resource), Some(model_id)) => {
                items
                    .get(model_id)
                    .is_some_and(|i| i.action == ImportPlanAction::Delete && !i.selected)
                    && existing_model_json(db, resource, model_id)?.is_some()
            }
            _ => false,
        };
        if !keep {
            db.delete_import_source_resource(&import_source.id, &row.source_key)?;
        }
    }

    Ok(())
}

/// How an import's contents relate to what the destination workspace already has linked.
enum LinkedSource {
    Linked(ImportSource),
    /// Several linked sources contain these resources, so merging would have to guess
    Ambiguous(Vec<ImportSource>),
    Unlinked,
}

/// A re-import is recognized by the source keys it carries rather than by where it was read from,
/// so a file that moved or was renamed still merges into what it created.
fn resolve_linked_source(
    db: &ClientDb,
    workspace_id: &str,
    importer: &str,
    origin: &ImportOrigin,
    incoming_keys: &BTreeSet<String>,
) -> Result<LinkedSource> {
    let sources = db.list_import_sources(workspace_id)?;
    let same_origin =
        |source: &ImportSource| source.importer == importer && source.origin == origin.origin;

    let mut overlapping = Vec::new();
    for source in &sources {
        // A document keeps its keys between imports, so the same document shows up as most of
        // both key sets. A stray key in common — two API specs naming an operation the same way
        // — is a coincidence, and merging on it would rewrite somebody else's resources.
        if source.importer != importer {
            continue;
        }
        let rows = db.list_import_source_resources(&source.id)?;
        let shared = rows.iter().filter(|row| incoming_keys.contains(&row.source_key)).count();
        if shared * 2 > rows.len() && shared * 2 > incoming_keys.len() {
            overlapping.push(source.clone());
        }
    }

    Ok(match overlapping.len() {
        0 => match sources.into_iter().find(same_origin) {
            Some(source) => LinkedSource::Linked(source),
            None => LinkedSource::Unlinked,
        },
        1 => LinkedSource::Linked(overlapping.remove(0)),
        _ => match overlapping.iter().find(|s| same_origin(s)) {
            Some(source) => LinkedSource::Linked(source.clone()),
            None => LinkedSource::Ambiguous(overlapping),
        },
    })
}

fn ambiguous_source_warning(sources: &[ImportSource]) -> ImportPlanWarning {
    let labels = sources.iter().map(|s| s.origin_label.as_str()).collect::<BTreeSet<_>>();
    ImportPlanWarning::warning(
        "Imported as new",
        format!("{} already contain these resources", display_list(&labels)),
    )
}

/// Rewrite a plan against the destination's linked import source, if it has one: resources whose
/// source key still has a model adopt that model's ID, and every resource gets a plan item
/// describing the decision to preview. Keys the user has turned down come back as offers to
/// import them after all, rather than as new resources.
fn merge_with_linked_source(
    query_manager: &QueryManager,
    plan: &mut ImportPlan,
    original: &ImportResources,
) -> Result<()> {
    let db = query_manager.connect();
    let keep_order = is_yaak_importer(&plan.importer);

    let incoming_keys: BTreeSet<String> = plan.source_keys.values().cloned().collect();
    let linked = match (&plan.origin, &plan.destination) {
        (Some(origin), ImportDestination::ExistingWorkspace { workspace_id, .. }) => {
            resolve_linked_source(&db, workspace_id, &plan.importer, origin, &incoming_keys)?
        }
        (None, _) | (Some(_), ImportDestination::NewWorkspace) => LinkedSource::Unlinked,
    };

    let source = match linked {
        LinkedSource::Linked(source) => source,
        LinkedSource::Ambiguous(sources) => {
            plan.warnings.push(ambiguous_source_warning(&sources));
            plan.items = create_only_items(plan);
            return Ok(());
        }
        LinkedSource::Unlinked => {
            plan.items = create_only_items(plan);
            return Ok(());
        }
    };

    let workspace_id = source.workspace_id.clone();
    let rows: BTreeMap<String, ImportSourceResource> = db
        .list_import_source_resources(&source.id)?
        .into_iter()
        .map(|row| (row.source_key.clone(), row))
        .collect();

    // Resources whose key maps to a model that still exists adopt that model's ID.
    let mut remap: BTreeMap<String, String> = BTreeMap::new();
    let mut current_models: BTreeMap<String, Value> = BTreeMap::new();
    {
        let mut consider = |planned_id: &str, resource: ImportResourceType| -> Result<()> {
            let Some(key) = plan.source_keys.get(planned_id) else {
                return Ok(());
            };
            let Some(row) = rows.get(key) else {
                return Ok(());
            };
            if ImportResourceType::from_str(&row.model_type) != Some(resource) {
                return Ok(());
            }
            let Some(model_id) = row.model_id.as_deref() else {
                return Ok(());
            };
            let Some(current) = existing_model_json(&db, resource, model_id)? else {
                return Ok(());
            };
            if current.get("workspaceId").and_then(|v| v.as_str()) != Some(workspace_id.as_str()) {
                return Ok(());
            }
            remap.insert(planned_id.to_string(), model_id.to_string());
            current_models.insert(model_id.to_string(), current);
            Ok(())
        };
        for v in &plan.resources.folders {
            consider(&v.id, ImportResourceType::Folder)?;
        }
        for v in &plan.resources.environments {
            consider(&v.id, ImportResourceType::Environment)?;
        }
        for v in &plan.resources.http_requests {
            consider(&v.id, ImportResourceType::HttpRequest)?;
        }
        for v in &plan.resources.grpc_requests {
            consider(&v.id, ImportResourceType::GrpcRequest)?;
        }
        for v in &plan.resources.websocket_requests {
            consider(&v.id, ImportResourceType::WebsocketRequest)?;
        }
    }

    let request_remap = plan
        .resources
        .http_requests
        .iter()
        .filter_map(|v| remap.get(&v.id).map(|id| (v.id.clone(), id.clone())))
        .collect();
    remap_request_references(&mut plan.resources, &request_remap)?;
    let remap_ref = |id: Option<String>| id.map(|v| remap.get(&v).cloned().unwrap_or(v));
    for v in &mut plan.resources.folders {
        if let Some(existing_id) = remap.get(&v.id) {
            v.id = existing_id.clone();
        }
        v.folder_id = remap_ref(v.folder_id.take());
    }
    for v in &mut plan.resources.environments {
        if let Some(existing_id) = remap.get(&v.id) {
            v.id = existing_id.clone();
        }
        if v.parent_model == "folder" {
            v.parent_id = remap_ref(v.parent_id.take());
        }
    }
    for v in &mut plan.resources.http_requests {
        if let Some(existing_id) = remap.get(&v.id) {
            v.id = existing_id.clone();
        }
        v.folder_id = remap_ref(v.folder_id.take());
    }
    for v in &mut plan.resources.grpc_requests {
        if let Some(existing_id) = remap.get(&v.id) {
            v.id = existing_id.clone();
        }
        v.folder_id = remap_ref(v.folder_id.take());
    }
    for v in &mut plan.resources.websocket_requests {
        if let Some(existing_id) = remap.get(&v.id) {
            v.id = existing_id.clone();
        }
        v.folder_id = remap_ref(v.folder_id.take());
    }
    plan.source_keys = plan
        .source_keys
        .iter()
        .map(|(id, key)| (remap.get(id).cloned().unwrap_or_else(|| id.clone()), key.clone()))
        .collect();

    // A mapped environment that is currently the destination's base environment stays the base
    // environment: it came from this source, so the imported-copy separation does not apply.
    let mut restored_base_names = BTreeSet::new();
    for (i, v) in plan.resources.environments.iter_mut().enumerate() {
        let is_current_base =
            current_models.get(&v.id).and_then(|m| m.get("parentModel")).and_then(|p| p.as_str())
                == Some("workspace");
        if !is_current_base {
            continue;
        }
        if let Some(source) = original.environments.get(i) {
            v.name = source.name.clone();
        }
        v.parent_model = "workspace".to_string();
        v.parent_id = None;
        restored_base_names.insert(v.name.clone());
    }
    if !restored_base_names.is_empty() {
        plan.warnings.retain(|w| {
            !(w.title == "Base environment kept separate"
                && restored_base_names.iter().any(|n| w.detail.starts_with(&format!("{n} →"))))
        });
    }

    // A key whose row still points at a model in this workspace is one the user wants; a key
    // whose row has lost its model is one they turned down.
    let status = |planned_id: &str, resource: ImportResourceType| -> KeyStatus {
        let Some(row) = plan.source_keys.get(planned_id).and_then(|key| rows.get(key)) else {
            return KeyStatus::New;
        };
        if ImportResourceType::from_str(&row.model_type) != Some(resource) {
            return KeyStatus::New;
        }
        if row.model_id.as_deref() == Some(planned_id) && current_models.contains_key(planned_id) {
            KeyStatus::Wanted(row)
        } else {
            KeyStatus::NotWanted
        }
    };

    let ignored_folders = plan
        .resources
        .folders
        .iter()
        .filter(|v| matches!(status(&v.id, ImportResourceType::Folder), KeyStatus::NotWanted))
        .map(|v| v.id.as_str())
        .collect::<BTreeSet<_>>();
    let folder_parents = plan
        .resources
        .folders
        .iter()
        .map(|v| (v.id.as_str(), v.folder_id.as_deref()))
        .collect::<BTreeMap<_, _>>();
    let inside_an_ignored_folder = |parent_id: Option<&str>| {
        let mut seen = BTreeSet::new();
        let mut next = parent_id;
        while let Some(id) = next {
            if !seen.insert(id) {
                break;
            }
            if ignored_folders.contains(id) {
                return true;
            }
            next = folder_parents.get(id).copied().flatten();
        }
        false
    };

    let mut items = Vec::new();
    {
        let mut classify = |any: AnyModel,
                            resource: ImportResourceType,
                            parent_id: Option<String>|
         -> Result<()> {
            let planned_id = any.id().to_string();
            let item = |action, selected, resolution, reason| ImportPlanItem {
                action,
                model: resource,
                model_id: planned_id.clone(),
                name: any.resolved_name(),
                parent_id: parent_id.clone(),
                selected,
                resolution,
                reason,
                changed_fields: Vec::new(),
            };

            // Nothing can be created inside a folder that isn't imported, so it starts unchecked
            // and comes along only if the folder does.
            let reachable = !inside_an_ignored_folder(parent_id.as_deref());
            let row = match status(&planned_id, resource) {
                KeyStatus::New => {
                    items.push(item(ImportPlanAction::Create, reachable, None, None));
                    return Ok(());
                }
                KeyStatus::NotWanted => {
                    items.push(item(ImportPlanAction::Ignored, false, None, None));
                    return Ok(());
                }
                KeyStatus::Wanted(row) => row,
            };

            let incoming = comparable_for(serde_json::to_value(&any)?, keep_order);
            let current = comparable_for(
                current_models.get(&planned_id).cloned().unwrap_or_default(),
                keep_order,
            );
            let (source_changed, local_changed) = match recorded_hash(row, &incoming) {
                Some(hash) => {
                    (hash_comparable(&incoming) != hash, hash_comparable(&current) != hash)
                }
                // Without a recorded version, all that can be told is whether the two sides differ
                None => {
                    let differs = incoming != current;
                    (differs, differs)
                }
            };

            let (action, selected, resolution) = match (source_changed, local_changed) {
                (false, false) => (ImportPlanAction::Unchanged, false, None),
                (true, false) => (ImportPlanAction::Update, true, None),
                (false, true) => (ImportPlanAction::KeepLocal, false, None),
                (true, true) => {
                    (ImportPlanAction::Conflict, true, Some(ImportConflictResolution::KeepMine))
                }
            };
            // A resource the source moved into a folder that isn't imported keeps its place
            // until that folder is: nothing can be written into a folder that will not exist.
            let reason = (!reachable).then_some(ImportPlanReason::MovedIntoIgnoredFolder);
            let mut planned = item(action, selected && reachable, resolution, reason);
            planned.changed_fields = changed_fields(&incoming, &current);
            items.push(planned);
            Ok(())
        };

        for v in &plan.resources.folders {
            classify(AnyModel::Folder(v.clone()), ImportResourceType::Folder, v.folder_id.clone())?;
        }
        for v in &plan.resources.http_requests {
            classify(
                AnyModel::HttpRequest(v.clone()),
                ImportResourceType::HttpRequest,
                v.folder_id.clone(),
            )?;
        }
        for v in &plan.resources.grpc_requests {
            classify(
                AnyModel::GrpcRequest(v.clone()),
                ImportResourceType::GrpcRequest,
                v.folder_id.clone(),
            )?;
        }
        for v in &plan.resources.websocket_requests {
            classify(
                AnyModel::WebsocketRequest(v.clone()),
                ImportResourceType::WebsocketRequest,
                v.folder_id.clone(),
            )?;
        }
        for v in &plan.resources.environments {
            classify(
                AnyModel::Environment(v.clone()),
                ImportResourceType::Environment,
                v.parent_id.clone(),
            )?;
        }
    }

    // Mapped models the source no longer has become deletion offers, deselected by default.
    for (key, row) in &rows {
        if incoming_keys.contains(key) {
            continue;
        }
        let Some(resource) = ImportResourceType::from_str(&row.model_type) else {
            continue;
        };
        let Some(model_id) = row.model_id.as_deref() else {
            continue;
        };
        let Some(current) = existing_model_json(&db, resource, model_id)? else {
            continue;
        };
        if current.get("workspaceId").and_then(|v| v.as_str()) != Some(workspace_id.as_str()) {
            continue;
        }
        let name = serde_json::from_value::<AnyModel>(current.clone())
            .map(|m| m.resolved_name())
            .unwrap_or_else(|_| "Unknown".to_string());
        let parent_id = current
            .get("folderId")
            .or_else(|| current.get("parentId"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        items.push(ImportPlanItem {
            action: ImportPlanAction::Delete,
            model: resource,
            model_id: model_id.to_string(),
            name,
            parent_id,
            selected: false,
            resolution: None,
            reason: None,
            changed_fields: Vec::new(),
        });
    }

    plan.items = items;
    Ok(())
}

fn create_only_items(plan: &ImportPlan) -> Vec<ImportPlanItem> {
    let mut items = Vec::new();
    let mut push = |any: AnyModel, resource: ImportResourceType, parent_id: Option<String>| {
        items.push(ImportPlanItem {
            action: ImportPlanAction::Create,
            model: resource,
            model_id: any.id().to_string(),
            name: any.resolved_name(),
            parent_id,
            selected: true,
            resolution: None,
            reason: None,
            changed_fields: Vec::new(),
        });
    };
    for v in &plan.resources.folders {
        push(AnyModel::Folder(v.clone()), ImportResourceType::Folder, v.folder_id.clone());
    }
    for v in &plan.resources.http_requests {
        push(
            AnyModel::HttpRequest(v.clone()),
            ImportResourceType::HttpRequest,
            v.folder_id.clone(),
        );
    }
    for v in &plan.resources.grpc_requests {
        push(
            AnyModel::GrpcRequest(v.clone()),
            ImportResourceType::GrpcRequest,
            v.folder_id.clone(),
        );
    }
    for v in &plan.resources.websocket_requests {
        push(
            AnyModel::WebsocketRequest(v.clone()),
            ImportResourceType::WebsocketRequest,
            v.folder_id.clone(),
        );
    }
    for v in &plan.resources.environments {
        push(
            AnyModel::Environment(v.clone()),
            ImportResourceType::Environment,
            v.parent_id.clone(),
        );
    }
    items
}

/// What a source key means for the resource the plan wants to put behind it.
enum KeyStatus<'a> {
    /// The source has never been imported under this key
    New,
    Wanted(&'a ImportSourceResource),
    /// Imported under this key before, and since turned down or deleted
    NotWanted,
}

/// Strip identity and bookkeeping fields so equality means "same content in the same place".
/// The deprecated environment `base` flag mirrors `parentModel`, which is compared already.
/// Importers number `sortPriority` from source order, so comparing it would turn one insertion
/// into an update of everything after it.
fn comparable(value: Value) -> Value {
    let mut value = strip_ids(value);
    if let Some(object) = value.as_object_mut() {
        // Keep existing folder hashes stable when a pre-migration import had no query rows.
        if object.get("model").and_then(Value::as_str) == Some("folder")
            && object.get("urlParameters").and_then(Value::as_array).is_some_and(Vec::is_empty)
        {
            object.remove("urlParameters");
        }
        // Folder environment names are derived by upsert_environment, not source content.
        if object.get("model").and_then(Value::as_str) == Some("environment")
            && object.get("parentModel").and_then(Value::as_str) == Some("folder")
        {
            object.remove("name");
        }
        for field in [
            "model",
            "workspaceId",
            "createdAt",
            "updatedAt",
            "base",
            "sortPriority",
        ] {
            object.remove(field);
        }
    }
    value
}

/// A header, parameter, or variable carries an `id` that identifies its row to the editor rather
/// than anything about its content, and the editor fills those in the first time it touches a
/// resource. Dropping every `id` keeps that from reading as a local edit.
fn strip_ids(value: Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .into_iter()
                .filter(|(key, _)| key != "id")
                .map(|(key, value)| (key, strip_ids(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(strip_ids).collect()),
        other => other,
    }
}

/// [`comparable`], keeping `sortPriority` when `keep_order` is set. A Yaak export's sort
/// priorities are the sidebar order the user chose rather than numbering an importer made up,
/// so for Yaak imports a change of order is a change.
fn comparable_for(value: Value, keep_order: bool) -> Value {
    let priority = if keep_order { value.get("sortPriority").cloned() } else { None };
    let mut value = comparable(value);
    if let (Some(object), Some(priority)) = (value.as_object_mut(), priority) {
        object.insert("sortPriority".to_string(), priority);
    }
    value
}

fn content_hash_version(value: &Value) -> &'static str {
    // Ordered comparisons are Yaak imports, whose older hashes left the order out; like the
    // folder environments before them, those fall back to comparing the two sides until the
    // next import records a hash in the new form.
    if value.get("sortPriority").is_some() {
        "v3:"
    } else if value.get("parentModel").and_then(Value::as_str) == Some("folder") {
        // Only folder environments changed comparison semantics. Older hashes for these fall
        // back to comparing the two sides until the next import records one without the
        // derived name.
        "v2:"
    } else {
        "v1:"
    }
}

/// Identifies a resource's content well enough to tell "changed since the last import" from
/// "unchanged", without keeping a copy of every imported resource around.
fn content_hash(value: Value, keep_order: bool) -> String {
    hash_comparable(&comparable_for(value, keep_order))
}

fn hash_comparable(value: &Value) -> String {
    let canonical = serde_json::to_string(&sorted_keys(value.clone())).unwrap_or_default();
    format!("{}{}", content_hash_version(value), hex::encode(Sha256::digest(canonical.as_bytes())))
}

/// The fields two comparable forms disagree on, so a preview row can explain itself.
fn changed_fields(incoming: &Value, current: &Value) -> Vec<String> {
    let (Some(incoming), Some(current)) = (incoming.as_object(), current.as_object()) else {
        return Vec::new();
    };
    incoming
        .keys()
        .chain(current.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|key| incoming.get(*key) != current.get(*key))
        .cloned()
        .collect()
}

/// A hash written by a version this build doesn't understand says nothing about the resource.
fn recorded_hash<'a>(row: &'a ImportSourceResource, incoming: &Value) -> Option<&'a str> {
    let hash = row.content_hash.as_deref()?;
    hash.starts_with(content_hash_version(incoming)).then_some(hash)
}

fn sorted_keys(value: Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut entries = object.into_iter().collect::<Vec<_>>();
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
            Value::Object(entries.into_iter().map(|(k, v)| (k, sorted_keys(v))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted_keys).collect()),
        other => other,
    }
}

fn existing_model_json(
    db: &ClientDb,
    resource: ImportResourceType,
    id: &str,
) -> Result<Option<Value>> {
    use ImportResourceType::*;
    let value = match resource {
        Environment => db.get_environment(id).ok().map(|m| serde_json::to_value(&m)),
        Folder => db.get_folder(id).ok().map(|m| serde_json::to_value(&m)),
        HttpRequest => db.get_http_request(id).ok().map(|m| serde_json::to_value(&m)),
        GrpcRequest => db.get_grpc_request(id).ok().map(|m| serde_json::to_value(&m)),
        WebsocketRequest => db.get_websocket_request(id).ok().map(|m| serde_json::to_value(&m)),
        Workspace => None,
    };
    Ok(value.transpose()?)
}

fn validate_destination(
    query_manager: &QueryManager,
    destination: &ImportDestination,
) -> Result<()> {
    let db = query_manager.connect();
    validate_destination_db(&db, destination)
}

fn validate_destination_db(db: &ClientDb<'_>, destination: &ImportDestination) -> Result<()> {
    let ImportDestination::ExistingWorkspace { workspace_id, folder_id } = destination else {
        return Ok(());
    };

    db.get_workspace(workspace_id)?;
    if let Some(folder_id) = folder_id {
        let folder = db.get_folder(folder_id)?;
        if folder.workspace_id != *workspace_id {
            return Err(yaak_models::error::Error::GenericError(format!(
                "Folder {folder_id} does not belong to workspace {workspace_id}"
            ))
            .into());
        }
    }
    Ok(())
}

fn validate_plan(plan: &ImportPlan) -> Result<()> {
    let invalid = |message: String| -> Result<()> {
        Err(yaak_models::error::Error::GenericError(message).into())
    };

    match &plan.destination {
        ImportDestination::ExistingWorkspace { workspace_id, .. } => {
            if !plan.resources.workspaces.is_empty() {
                return invalid(
                    "An existing-workspace import plan must not contain workspace updates"
                        .to_string(),
                );
            }

            let all_workspace_ids = plan
                .resources
                .environments
                .iter()
                .map(|v| &v.workspace_id)
                .chain(plan.resources.folders.iter().map(|v| &v.workspace_id))
                .chain(plan.resources.http_requests.iter().map(|v| &v.workspace_id))
                .chain(plan.resources.grpc_requests.iter().map(|v| &v.workspace_id))
                .chain(plan.resources.websocket_requests.iter().map(|v| &v.workspace_id));
            if all_workspace_ids.into_iter().any(|id| id != workspace_id) {
                return invalid(
                    "An existing-workspace import plan contains resources for another workspace"
                        .to_string(),
                );
            }

            // A merging plan may update the base environment it created earlier, which its plan
            // item records; anything else must not replace the destination's base environment.
            let updates_own_base = |id: &str| {
                plan.items.iter().any(|i| {
                    i.model_id == id
                        && !matches!(i.action, ImportPlanAction::Create | ImportPlanAction::Ignored)
                })
            };
            if plan
                .resources
                .environments
                .iter()
                .any(|v| v.parent_model == "workspace" && !updates_own_base(&v.id))
            {
                return invalid(
                    "An existing-workspace import plan must not replace the base environment"
                        .to_string(),
                );
            }
        }
        ImportDestination::NewWorkspace => {
            let workspace_ids =
                plan.resources.workspaces.iter().map(|v| v.id.as_str()).collect::<BTreeSet<_>>();
            if workspace_ids.is_empty() {
                return invalid("A new-workspace import plan has no workspace".to_string());
            }
            let all_workspace_ids = plan
                .resources
                .environments
                .iter()
                .map(|v| v.workspace_id.as_str())
                .chain(plan.resources.folders.iter().map(|v| v.workspace_id.as_str()))
                .chain(plan.resources.http_requests.iter().map(|v| v.workspace_id.as_str()))
                .chain(plan.resources.grpc_requests.iter().map(|v| v.workspace_id.as_str()))
                .chain(plan.resources.websocket_requests.iter().map(|v| v.workspace_id.as_str()));
            if all_workspace_ids.into_iter().any(|id| !workspace_ids.contains(id)) {
                return invalid(
                    "A new-workspace import plan contains resources outside its workspaces"
                        .to_string(),
                );
            }

            let mut base_environment_workspaces = BTreeSet::new();
            if plan.resources.environments.iter().any(|v| {
                v.parent_model == "workspace"
                    && !base_environment_workspaces.insert(v.workspace_id.as_str())
            }) {
                return invalid(
                    "A new-workspace import plan contains multiple base environments for one workspace"
                        .to_string(),
                );
            }
        }
    }

    let planned_folder_ids =
        plan.resources.folders.iter().map(|v| v.id.as_str()).collect::<BTreeSet<_>>();
    if plan.resources.environments.iter().any(|v| {
        v.parent_model == "folder"
            && v.parent_id.as_deref().is_none_or(|id| !planned_folder_ids.contains(id))
    }) {
        return invalid(
            "An import plan must not replace an existing folder environment".to_string(),
        );
    }

    Ok(())
}

/// Number a name up from 2 until it is nobody else's. An empty name is left alone, since the
/// display falls back to something else for it.
fn unique_name(name: &str, taken: &[String]) -> String {
    if name.is_empty() || !taken.iter().any(|t| t == name) {
        return name.to_string();
    }
    // A suffix this function generated continues the sequence instead of nesting. A name that
    // merely ends in a number, like "Release (2024)", has no taken base and keeps its name.
    let (name, mut n) = match name.rsplit_once(" (") {
        Some((base, rest)) => match rest.strip_suffix(')').and_then(|n| n.parse::<u32>().ok()) {
            Some(n) if taken.iter().any(|t| t == base) => (base, n + 1),
            _ => (name, 2),
        },
        None => (name, 2),
    };
    loop {
        let candidate = format!("{name} ({n})");
        if !taken.iter().any(|t| *t == candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn display_importer_name(importer: &str) -> &str {
    importer.strip_prefix("@yaak/importer-").unwrap_or(importer)
}

fn workspace_fields_not_imported(source: &Workspace, destination: &Workspace) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if source.name != destination.name {
        fields.push("workspace name");
    }
    if source.description != destination.description {
        fields.push("description");
    }
    if source.authentication != destination.authentication
        || source.authentication_type != destination.authentication_type
    {
        fields.push("authentication");
    }
    if source.headers != destination.headers {
        fields.push("default headers");
    }
    if source.url_parameters != destination.url_parameters {
        fields.push("default query parameters");
    }
    if source.encryption_key_challenge != destination.encryption_key_challenge {
        fields.push("encryption configuration");
    }
    if source.setting_validate_certificates != destination.setting_validate_certificates {
        fields.push("certificate validation");
    }
    if source.setting_follow_redirects != destination.setting_follow_redirects {
        fields.push("redirect behavior");
    }
    if source.setting_request_timeout != destination.setting_request_timeout {
        fields.push("request timeout");
    }
    if source.setting_request_message_size != destination.setting_request_message_size {
        fields.push("request message size");
    }
    if source.setting_dns_overrides != destination.setting_dns_overrides {
        fields.push("DNS overrides");
    }
    if source.setting_send_cookies != destination.setting_send_cookies
        || source.setting_store_cookies != destination.setting_store_cookies
    {
        fields.push("cookie behavior");
    }
    fields
}

fn display_list(items: &BTreeSet<&str>) -> String {
    let items = items.iter().copied().collect::<Vec<_>>();
    match items.as_slice() {
        [] => String::new(),
        [item] => (*item).to_string(),
        [first, second] => format!("{first} and {second}"),
        _ => format!("{}, and {}", items[..items.len() - 1].join(", "), items[items.len() - 1]),
    }
}

/// Keys are derived from the document as the importer produced it — names, routes, and folder
/// ancestry before any destination re-rooting or renaming — so the same document maps onto the
/// same keys no matter which workspace it is imported into. Collections are positional: planned
/// entry `i` came from original entry `i`.
fn assign_source_keys(
    resources: &BatchUpsertResult,
    original: &ImportResources,
    plugin_keys: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let folder_tree = original
        .folders
        .iter()
        .map(|v| (v.id.clone(), (v.name.clone(), v.folder_id.clone())))
        .collect::<BTreeMap<_, _>>();

    let plugin_key = |source_id: Option<&String>| source_id.and_then(|id| plugin_keys.get(id));

    // (model ID, importer key, key by name, key by name and content)
    let mut candidates: Vec<(&str, Option<&String>, String, String)> = Vec::new();

    for (i, v) in resources.workspaces.iter().enumerate() {
        let source = original.workspaces.get(i);
        let name = source.map(|s| s.name.as_str()).unwrap_or(v.name.as_str());
        let key = fallback_key("workspace", &[], name);
        candidates.push((&v.id, plugin_key(source.map(|s| &s.id)), key.clone(), key));
    }
    for (i, v) in resources.environments.iter().enumerate() {
        let source = original.environments.get(i);
        let name = source.map(|s| s.name.as_str()).unwrap_or(v.name.as_str());
        let parent_id = source
            .and_then(|s| if s.parent_model == "folder" { s.parent_id.as_deref() } else { None });
        let ancestry = ancestry_path(&folder_tree, parent_id);
        let key = fallback_key("environment", &ancestry, name);
        candidates.push((&v.id, plugin_key(source.map(|s| &s.id)), key.clone(), key));
    }
    for (i, v) in resources.folders.iter().enumerate() {
        let source = original.folders.get(i);
        let name = source.map(|s| s.name.as_str()).unwrap_or(v.name.as_str());
        let ancestry = ancestry_path(&folder_tree, source.and_then(|s| s.folder_id.as_deref()));
        let key = fallback_key("folder", &ancestry, name);
        candidates.push((&v.id, plugin_key(source.map(|s| &s.id)), key.clone(), key));
    }
    for (i, v) in resources.http_requests.iter().enumerate() {
        let source = original.http_requests.get(i);
        let s = source.unwrap_or(v);
        let ancestry = ancestry_path(&folder_tree, s.folder_id.as_deref());
        let method = if s.method.is_empty() { "GET" } else { s.method.as_str() };
        let route = format!("{method} {}", s.url);
        let (by_name, by_content) = derived_pair("http_request", &ancestry, &s.name, &route);
        candidates.push((&v.id, plugin_key(source.map(|s| &s.id)), by_name, by_content));
    }
    for (i, v) in resources.grpc_requests.iter().enumerate() {
        let source = original.grpc_requests.get(i);
        let s = source.unwrap_or(v);
        let ancestry = ancestry_path(&folder_tree, s.folder_id.as_deref());
        let service = s.service.clone().unwrap_or_default();
        let method = s.method.clone().unwrap_or_default();
        let route = format!("{} {service}/{method}", s.url);
        let (by_name, by_content) = derived_pair("grpc_request", &ancestry, &s.name, &route);
        candidates.push((&v.id, plugin_key(source.map(|s| &s.id)), by_name, by_content));
    }
    for (i, v) in resources.websocket_requests.iter().enumerate() {
        let source = original.websocket_requests.get(i);
        let s = source.unwrap_or(v);
        let ancestry = ancestry_path(&folder_tree, s.folder_id.as_deref());
        let (by_name, by_content) = derived_pair("websocket_request", &ancestry, &s.name, &s.url);
        candidates.push((&v.id, plugin_key(source.map(|s| &s.id)), by_name, by_content));
    }

    // A name shared by several resources identifies none of them, so every member of the group
    // falls back to its own content. Counting the whole document first keeps that decision
    // independent of the order the resources happen to be listed in.
    let mut shared_names: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, plugin_key, by_name, _) in &candidates {
        if plugin_key.is_none() {
            *shared_names.entry(by_name.as_str()).or_default() += 1;
        }
    }

    let mut keys = BTreeMap::new();
    let mut used = BTreeSet::new();
    for (model_id, plugin_key, by_name, by_content) in &candidates {
        let key = match plugin_key {
            Some(plugin_key) => (*plugin_key).clone(),
            None if shared_names.get(by_name.as_str()).is_some_and(|n| *n > 1) => {
                by_content.clone()
            }
            None => by_name.clone(),
        };

        // A key identifies one model, so a repeat has to be broken apart rather than overwrite.
        // Reaching here means the resources are indistinguishable by name and content alike.
        let mut unique = key.clone();
        let mut attempt = 1;
        while !used.insert(unique.clone()) {
            attempt += 1;
            unique = format!("{key}~{attempt}");
        }

        keys.insert((*model_id).to_string(), unique);
    }

    keys
}

const IDENTITY_SEP: char = '\u{1f}';

/// A resource's key by name, plus the one to use when another resource already took it.
fn derived_pair(model: &str, ancestry: &[String], name: &str, route: &str) -> (String, String) {
    let by_name = if name.is_empty() { route } else { name };
    let by_content = format!("{by_name}{IDENTITY_SEP}{route}");
    (fallback_key(model, ancestry, by_name), fallback_key(model, ancestry, &by_content))
}

/// Stops at the first folder outside the plan, which is the existing folder an import targets.
fn ancestry_path(
    folders: &BTreeMap<String, (String, Option<String>)>,
    folder_id: Option<&str>,
) -> Vec<String> {
    let mut path = Vec::new();
    let mut seen = BTreeSet::new();
    let mut next = folder_id.map(str::to_string);
    while let Some(id) = next {
        if !seen.insert(id.clone()) {
            break;
        }
        let Some((name, parent_id)) = folders.get(&id) else {
            break;
        };
        path.push(name.clone());
        next = parent_id.clone();
    }
    path.reverse();
    path
}

/// Known limitation: this changes when the source document renames or moves the resource, so a
/// re-import sees a rename as a delete plus an add.
fn fallback_key(model: &str, ancestry: &[String], identity: &str) -> String {
    const RECORD: char = '\u{1e}';
    let ancestry = ancestry.join(RECORD.to_string().as_str());
    format!(
        "fb:{:x}",
        md5::compute(format!("{model}{IDENTITY_SEP}{ancestry}{IDENTITY_SEP}{identity}"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use yaak_models::models::{EnvironmentVariable, HttpRequestHeader};

    #[test]
    fn empty_folder_parameters_keep_pre_migration_import_hashes() {
        let old = json!({"model": "folder", "name": "Catalog"});
        let empty = json!({"model": "folder", "name": "Catalog", "urlParameters": []});
        let new = json!({"model": "folder", "name": "Catalog", "urlParameters": [{"name": "tag"}]});
        assert_eq!(content_hash(old.clone(), false), content_hash(empty, false));
        assert_ne!(content_hash(old, false), content_hash(new, false));
    }

    fn destination_workspace() -> Workspace {
        Workspace {
            id: "wk_destination".to_string(),
            model: "workspace".to_string(),
            name: "Destination".to_string(),
            authentication: BTreeMap::from([("token".to_string(), json!("keep-me"))]),
            authentication_type: Some("bearer".to_string()),
            headers: vec![HttpRequestHeader {
                enabled: true,
                name: "X-Destination".to_string(),
                value: "preserved".to_string(),
                id: None,
            }],
            setting_validate_certificates: false,
            setting_follow_redirects: false,
            setting_request_timeout: 1234,
            url_parameters: vec![yaak_models::models::HttpUrlParameter {
                name: "client".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn imported_resources() -> ImportResources {
        ImportResources {
            workspaces: vec![Workspace {
                id: "wk_source".to_string(),
                model: "workspace".to_string(),
                name: "Imported".to_string(),
                authentication_type: Some("basic".to_string()),
                setting_validate_certificates: true,
                ..Default::default()
            }],
            environments: vec![Environment {
                id: "ev_source_base".to_string(),
                model: "environment".to_string(),
                workspace_id: "wk_source".to_string(),
                name: "Global Variables".to_string(),
                parent_model: "workspace".to_string(),
                variables: vec![EnvironmentVariable {
                    enabled: true,
                    name: "imported".to_string(),
                    value: "yes".to_string(),
                    id: None,
                }],
                ..Default::default()
            }],
            folders: vec![Folder {
                id: "fl_source".to_string(),
                model: "folder".to_string(),
                workspace_id: "wk_source".to_string(),
                name: "Imported Folder".to_string(),
                ..Default::default()
            }],
            http_requests: vec![
                HttpRequest {
                    id: "rq_root".to_string(),
                    model: "http_request".to_string(),
                    workspace_id: "wk_source".to_string(),
                    name: "Root Request".to_string(),
                    method: "GET".to_string(),
                    url: "https://example.com/root".to_string(),
                    ..Default::default()
                },
                HttpRequest {
                    id: "rq_nested".to_string(),
                    model: "http_request".to_string(),
                    workspace_id: "wk_source".to_string(),
                    folder_id: Some("fl_source".to_string()),
                    name: "Nested Request".to_string(),
                    method: "GET".to_string(),
                    url: "https://example.com/nested".to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    fn batch_input(
        importer: &str,
        path: &str,
        resources: ImportResources,
    ) -> (ImportResponse, ImportOrigin) {
        (
            ImportResponse { importer: importer.into(), resources, source_keys: None },
            ImportOrigin { origin: path.into(), label: path.into() },
        )
    }

    fn standalone_environment(name: &str) -> ImportResources {
        ImportResources {
            environments: vec![Environment {
                id: "ev_export".into(),
                model: "environment".into(),
                workspace_id: "CURRENT_WORKSPACE".into(),
                name: name.into(),
                parent_model: "environment".into(),
                variables: vec![EnvironmentVariable {
                    enabled: true,
                    name: "host".into(),
                    value: "example.com".into(),
                    id: None,
                }],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn collection_and_environments() -> Vec<(ImportResponse, ImportOrigin)> {
        vec![
            batch_input("Postman Environment", "/local.json", standalone_environment("Local")),
            batch_input("Postman", "/collection.json", imported_resources()),
            batch_input(
                "Postman Environment",
                "/production.json",
                standalone_environment("Production"),
            ),
        ]
    }

    #[test]
    fn batch_collection_and_environments_share_one_workspace_in_either_order() {
        for reverse in [false, true] {
            let (manager, _blobs, _rx) = yaak_models::init_in_memory().unwrap();
            let mut inputs = collection_and_environments();
            if reverse {
                inputs.reverse();
            }
            let plan =
                plan_import_batch_resources(&manager, ImportDestination::NewWorkspace, inputs)
                    .unwrap();
            assert!(manager.connect().list_workspaces().unwrap().is_empty());
            assert_eq!(plan.resources.workspaces.len(), 1);
            let workspace_id = plan.resources.workspaces[0].id.clone();
            assert_eq!(plan.resources.workspaces[0].name, "Imported");
            assert_eq!(plan.resources.environments.len(), 3);
            assert!(plan.resources.environments.iter().all(|e| e.workspace_id == workspace_id));
            assert_eq!(plan.sources.len(), 3);
            // The plan crosses IPC and is returned with the user's item selections.
            let plan = serde_json::from_value(serde_json::to_value(plan).unwrap()).unwrap();
            let committed = commit_import_plan(&manager, plan).unwrap();
            assert_eq!(committed.workspaces.len(), 1);
            assert_eq!(committed.environments.len(), 3);
            assert_eq!(manager.connect().list_import_sources(&workspace_id).unwrap().len(), 3);
        }
    }

    #[test]
    fn batch_reimport_preserves_ids_and_scopes_deletions_to_each_source() {
        let (manager, _blobs, _rx) = yaak_models::init_in_memory().unwrap();
        let first = plan_import_batch_resources(
            &manager,
            ImportDestination::NewWorkspace,
            collection_and_environments(),
        )
        .unwrap();
        let workspace_id = first.resources.workspaces[0].id.clone();
        let ids =
            first.resources.environments.iter().map(|v| v.id.clone()).collect::<BTreeSet<_>>();
        commit_import_plan(&manager, first).unwrap();
        let destination = ImportDestination::ExistingWorkspace {
            workspace_id: workspace_id.clone(),
            folder_id: None,
        };
        let unchanged = plan_import_batch_resources(
            &manager,
            destination.clone(),
            collection_and_environments(),
        )
        .unwrap();
        assert!(unchanged.items.iter().all(|i| i.action == ImportPlanAction::Unchanged));
        assert_eq!(
            unchanged.resources.environments.iter().map(|v| v.id.clone()).collect::<BTreeSet<_>>(),
            ids
        );
        commit_import_plan(&manager, unchanged).unwrap();
        let mut inputs = collection_and_environments();
        inputs[1].0.resources.http_requests.remove(0);
        let changed = plan_import_batch_resources(&manager, destination.clone(), inputs).unwrap();
        let deletes = changed
            .items
            .iter()
            .filter(|i| i.action == ImportPlanAction::Delete)
            .collect::<Vec<_>>();
        assert_eq!(deletes.len(), 1);
        assert_eq!(deletes[0].name, "Root Request");
        commit_import_plan(&manager, changed).unwrap();
        assert_eq!(
            manager
                .connect()
                .list_environments(&workspace_id)
                .unwrap()
                .iter()
                .map(|v| v.id.clone())
                .collect::<BTreeSet<_>>(),
            ids
        );
        assert_eq!(manager.connect().list_import_sources(&workspace_id).unwrap().len(), 3);
        // A companion file can still be reimported on its own after the batch.
        let single = plan_import_batch_resources(
            &manager,
            destination,
            vec![collection_and_environments().remove(0)],
        )
        .unwrap();
        assert_eq!(single.items.len(), 1);
        assert_eq!(single.items[0].action, ImportPlanAction::Unchanged);
    }

    #[test]
    fn batch_same_named_environments_keep_distinct_source_links() {
        let (manager, _blobs, _rx) = yaak_models::init_in_memory().unwrap();
        let inputs = || {
            vec![
                batch_input("Postman Environment", "/one.json", standalone_environment("Local")),
                batch_input("Postman Environment", "/two.json", standalone_environment("Local")),
            ]
        };
        let first =
            plan_import_batch_resources(&manager, ImportDestination::NewWorkspace, inputs())
                .unwrap();
        assert_eq!(first.resources.workspaces.len(), 1);
        let workspace_id = first.resources.workspaces[0].id.clone();
        commit_import_plan(&manager, first).unwrap();
        assert_eq!(manager.connect().list_import_sources(&workspace_id).unwrap().len(), 2);
        let next = plan_import_batch_resources(
            &manager,
            ImportDestination::ExistingWorkspace { workspace_id, folder_id: None },
            inputs(),
        )
        .unwrap();
        assert_eq!(next.items.len(), 2);
        assert!(next.items.iter().all(|i| i.action == ImportPlanAction::Unchanged));
    }

    #[test]
    fn batch_separate_collections_keep_their_workspaces_and_unique_names() {
        let (manager, _blobs, _rx) = yaak_models::init_in_memory().unwrap();
        let plan = plan_import_batch_resources(
            &manager,
            ImportDestination::NewWorkspace,
            vec![
                batch_input("Bruno", "/one", imported_resources()),
                batch_input("Bruno", "/two", imported_resources()),
            ],
        )
        .unwrap();
        assert_eq!(
            plan.resources.workspaces.iter().map(|w| w.name.as_str()).collect::<Vec<_>>(),
            vec!["Imported", "Imported (2)"]
        );
        let committed = commit_import_plan(&manager, plan).unwrap();
        for workspace in committed.workspaces {
            assert_eq!(manager.connect().list_http_requests(&workspace.id).unwrap().len(), 2);
            assert_eq!(manager.connect().list_import_sources(&workspace.id).unwrap().len(), 1);
        }
    }

    #[test]
    fn unique_name_continues_an_existing_suffix() {
        let taken = vec!["Imported".to_string(), "Imported (2)".to_string()];
        assert_eq!(unique_name("Imported", &taken), "Imported (3)");
        assert_eq!(unique_name("Imported (2)", &taken), "Imported (3)");
        assert_eq!(unique_name("Other (2)", &taken), "Other (2)");
        let taken = vec!["Release (2024)".to_string()];
        assert_eq!(unique_name("Release (2024)", &taken), "Release (2024) (2)");
    }

    #[test]
    fn batch_rejects_two_versions_of_the_same_linked_collection() {
        let (manager, _blobs, _rx) = yaak_models::init_in_memory().unwrap();
        let input = || batch_input("Postman", "/collection.json", imported_resources());
        let first =
            plan_import_batch_resources(&manager, ImportDestination::NewWorkspace, vec![input()])
                .unwrap();
        let workspace_id = first.resources.workspaces[0].id.clone();
        commit_import_plan(&manager, first).unwrap();
        let result = plan_import_batch_resources(
            &manager,
            ImportDestination::ExistingWorkspace { workspace_id, folder_id: None },
            vec![input(), input()],
        );
        assert!(result.unwrap_err().to_string().contains("More than one import source"));
    }

    #[test]
    fn batch_commit_rolls_back_all_sources_if_linking_a_later_source_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("models.sqlite");
        let (manager, _blobs, _rx) =
            yaak_models::init_standalone(&db_path, &dir.path().join("blobs.sqlite")).unwrap();
        let plan = plan_import_batch_resources(
            &manager,
            ImportDestination::NewWorkspace,
            collection_and_environments(),
        )
        .unwrap();
        let workspace_id = plan.resources.workspaces[0].id.clone();
        let connection = rusqlite::Connection::open(&db_path).unwrap();
        connection.execute_batch("CREATE TRIGGER fail_source BEFORE INSERT ON import_sources WHEN NEW.origin = '/production.json' BEGIN SELECT RAISE(FAIL, 'forced failure'); END;").unwrap();
        drop(connection);
        assert!(commit_import_plan(&manager, plan).is_err());
        assert!(manager.connect().list_workspaces().unwrap().is_empty());
        assert!(manager.connect().list_import_sources(&workspace_id).unwrap().is_empty());
    }

    #[test]
    fn existing_workspace_plan_does_not_mutate_and_preserves_workspace_settings() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let mut destination = destination_workspace();
        let selected_folder = Folder {
            id: "fl_selected".to_string(),
            model: "folder".to_string(),
            workspace_id: destination.id.clone(),
            name: "Selected Folder".to_string(),
            ..Default::default()
        };
        query_manager
            .with_tx(|db| {
                destination = db.upsert_workspace(&destination, &UpdateSource::Import)?;
                db.upsert_folder(&selected_folder, &UpdateSource::Import)?;
                db.upsert_environment(
                    &Environment {
                        id: "ev_destination_base".to_string(),
                        model: "environment".to_string(),
                        workspace_id: destination.id.clone(),
                        name: "Destination Variables".to_string(),
                        parent_model: "workspace".to_string(),
                        variables: vec![EnvironmentVariable {
                            enabled: true,
                            name: "destination".to_string(),
                            value: "keep".to_string(),
                            id: None,
                        }],
                        ..Default::default()
                    },
                    &UpdateSource::Import,
                )
            })
            .expect("seed destination");
        let workspace_count = query_manager.connect().list_workspaces().expect("list").len();

        let plan = plan_import_resources(
            &query_manager,
            "OpenAPI".to_string(),
            ImportDestination::ExistingWorkspace {
                workspace_id: destination.id.clone(),
                folder_id: Some(selected_folder.id.clone()),
            },
            imported_resources(),
            None,
            None,
        )
        .expect("plan import");

        // Planning performed only reads.
        {
            let db = query_manager.connect();
            assert_eq!(db.list_workspaces().expect("list workspaces").len(), workspace_count);
            assert_eq!(db.list_folders(&destination.id).expect("list folders").len(), 1);
            assert!(db.list_http_requests(&destination.id).expect("list requests").is_empty());
            assert_eq!(db.list_environments(&destination.id).expect("list environments").len(), 1);
            assert_eq!(db.get_workspace(&destination.id).expect("get destination"), destination);
        }

        assert!(plan.resources.workspaces.is_empty());
        assert_eq!(plan.resources.folders[0].workspace_id, destination.id);
        assert_eq!(
            plan.resources.folders[0].folder_id.as_deref(),
            Some(selected_folder.id.as_str())
        );
        let root_request = plan
            .resources
            .http_requests
            .iter()
            .find(|v| v.name == "Root Request")
            .expect("root request");
        assert_eq!(root_request.folder_id.as_deref(), Some(selected_folder.id.as_str()));
        let nested_request = plan
            .resources
            .http_requests
            .iter()
            .find(|v| v.name == "Nested Request")
            .expect("nested request");
        assert_eq!(nested_request.folder_id, Some(plan.resources.folders[0].id.clone()));
        assert_eq!(plan.resources.environments[0].parent_model, "environment");
        assert!(plan.resources.environments[0].name.ends_with("(Imported)"));
        assert_eq!(plan.warnings.len(), 2);
        assert!(plan.warnings.iter().any(|warning| {
            warning.title == "Workspace settings skipped"
                && warning.detail.starts_with("Imported ·")
                && warning.detail.contains("authentication")
                && warning.detail.contains("default headers")
                && warning.detail.contains("default query parameters")
        }));
        assert!(plan.warnings.iter().any(|warning| {
            warning.title == "Base environment kept separate"
                && warning.detail == "Global Variables → Global Variables (Imported) · 1 variable"
        }));

        let committed = commit_import_plan(&query_manager, plan).expect("commit import");
        assert!(committed.workspaces.is_empty());
        assert_eq!(committed.http_requests.len(), 2);
        assert_eq!(
            query_manager
                .connect()
                .get_workspace(&destination.id)
                .expect("get destination after commit"),
            destination
        );
    }

    #[test]
    fn a_second_import_into_a_new_workspace_is_numbered() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let first = plan_import_resources(
            &query_manager,
            "OpenAPI".to_string(),
            ImportDestination::NewWorkspace,
            imported_resources(),
            None,
            None,
        )
        .expect("plan first import");
        assert_eq!(first.resources.workspaces[0].name, "Imported");
        commit_import_plan(&query_manager, first).expect("commit first import");

        let second = plan_import_resources(
            &query_manager,
            "OpenAPI".to_string(),
            ImportDestination::NewWorkspace,
            imported_resources(),
            None,
            None,
        )
        .expect("plan second import");
        assert_eq!(second.resources.workspaces[0].name, "Imported (2)");
        commit_import_plan(&query_manager, second).expect("commit second import");

        let third = plan_import_resources(
            &query_manager,
            "OpenAPI".to_string(),
            ImportDestination::NewWorkspace,
            imported_resources(),
            None,
            None,
        )
        .expect("plan third import");
        assert_eq!(third.resources.workspaces[0].name, "Imported (3)");

        let names = query_manager
            .connect()
            .list_workspaces()
            .expect("list workspaces")
            .into_iter()
            .map(|w| w.name)
            .filter(|name| name.starts_with("Imported"))
            .collect::<BTreeSet<_>>();
        assert_eq!(names, BTreeSet::from(["Imported".to_string(), "Imported (2)".to_string()]));
    }

    #[test]
    fn importing_a_document_that_already_has_a_workspace_warns() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();

        let elsewhere = plan_import_resources(
            &query_manager,
            "OpenAPI".to_string(),
            ImportDestination::NewWorkspace,
            imported_resources(),
            Some(importer_keys()),
            Some(linked_origin()),
        )
        .expect("plan a second copy");
        let warning = elsewhere
            .warnings
            .iter()
            .find(|w| w.title == "Already imported into Imported")
            .expect("copying a document that already landed somewhere is called out");
        assert_eq!(warning.detail, "Importing here makes a second copy");

        // Merging back into the workspace it created is the whole point, so it says nothing.
        let merging = replan(&query_manager, &workspace_id, imported_resources());
        assert!(
            merging.warnings.iter().all(|w| !w.title.starts_with("Already imported")),
            "{:?}",
            merging.warnings
        );
    }

    #[test]
    fn duplicate_import_warning_requires_the_same_importer_and_origin() {
        for origin in [
            "/tmp/api.yaml",
            "/tmp/bruno-collection",
            "https://example.com/api.yaml",
        ] {
            let (query_manager, _blob_manager, _rx) =
                yaak_models::init_in_memory().expect("initialize database");
            let original =
                ImportOrigin { origin: origin.to_string(), label: "Original".to_string() };
            let first = plan_import_resources(
                &query_manager,
                "Bruno".to_string(),
                ImportDestination::NewWorkspace,
                imported_resources(),
                Some(importer_keys()),
                Some(original.clone()),
            )
            .expect("plan first import");
            commit_import_plan(&query_manager, first).expect("commit first import");

            // Every case has the same resource keys, but only an exact origin/importer match
            // proves this source was imported before. Display labels do not establish identity.
            for (importer, incoming_origin, should_warn) in [
                (
                    "Bruno",
                    Some(ImportOrigin { label: "Different label".to_string(), ..original.clone() }),
                    true,
                ),
                (
                    "Bruno",
                    Some(ImportOrigin { origin: format!("{origin}-other"), ..original.clone() }),
                    false,
                ),
                ("OpenAPI", Some(original.clone()), false),
                ("Bruno", None, false),
            ] {
                let plan = plan_import_resources(
                    &query_manager,
                    importer.to_string(),
                    ImportDestination::NewWorkspace,
                    imported_resources(),
                    Some(importer_keys()),
                    incoming_origin.clone(),
                )
                .expect("plan another workspace");
                assert_eq!(
                    plan.warnings.iter().any(|w| w.title.starts_with("Already imported")),
                    should_warn,
                    "importer {importer}, origin {incoming_origin:?}",
                );
                assert!(
                    plan.items.iter().all(|i| i.action == ImportPlanAction::Create),
                    "a new workspace never merges into an older import"
                );
            }
        }
    }

    #[test]
    fn environment_collisions_are_explicit_and_do_not_overwrite() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let mut resources = imported_resources();
        resources.environments.extend([
            Environment {
                id: "ev_second_base".to_string(),
                model: "environment".to_string(),
                workspace_id: "wk_source".to_string(),
                name: "Second Base".to_string(),
                parent_model: "workspace".to_string(),
                ..Default::default()
            },
            Environment {
                id: "ev_folder_one".to_string(),
                model: "environment".to_string(),
                workspace_id: "wk_source".to_string(),
                name: "Folder One".to_string(),
                parent_model: "folder".to_string(),
                parent_id: Some("fl_source".to_string()),
                ..Default::default()
            },
            Environment {
                id: "ev_folder_two".to_string(),
                model: "environment".to_string(),
                workspace_id: "wk_source".to_string(),
                name: "Folder Two".to_string(),
                parent_model: "folder".to_string(),
                parent_id: Some("fl_source".to_string()),
                ..Default::default()
            },
        ]);

        let plan = plan_import_resources(
            &query_manager,
            "Yaak".to_string(),
            ImportDestination::NewWorkspace,
            resources,
            None,
            None,
        )
        .expect("plan import");

        assert_eq!(
            plan.resources.environments.iter().filter(|v| v.parent_model == "workspace").count(),
            1
        );
        assert_eq!(
            plan.resources.environments.iter().filter(|v| v.parent_model == "folder").count(),
            1
        );
        assert_eq!(plan.warnings.len(), 2);
    }

    #[test]
    fn importer_id_conventions_all_flow_through_the_same_planner() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let destination = destination_workspace();
        query_manager
            .with_tx(|tx| tx.upsert_workspace(&destination, &UpdateSource::Import))
            .expect("create destination");
        let resources = ImportResources {
            workspaces: vec![
                Workspace {
                    id: "GENERATE_ID::WORKSPACE_0".to_string(),
                    model: "workspace".to_string(),
                    name: "Generated ID Importer".to_string(),
                    ..Default::default()
                },
                Workspace {
                    id: "wk_exported".to_string(),
                    model: "workspace".to_string(),
                    name: "Stable ID Importer".to_string(),
                    ..Default::default()
                },
            ],
            http_requests: [
                "GENERATE_ID::WORKSPACE_0",
                "wk_exported",
                "CURRENT_WORKSPACE",
            ]
            .into_iter()
            .enumerate()
            .map(|(index, workspace_id)| HttpRequest {
                id: format!("GENERATE_ID::HTTP_REQUEST_{index}"),
                model: "http_request".to_string(),
                workspace_id: workspace_id.to_string(),
                name: format!("Request {index}"),
                method: "GET".to_string(),
                ..Default::default()
            })
            .collect(),
            ..Default::default()
        };

        let plan = plan_import_resources(
            &query_manager,
            "Compatibility".to_string(),
            ImportDestination::ExistingWorkspace {
                workspace_id: destination.id.clone(),
                folder_id: None,
            },
            resources,
            None,
            None,
        )
        .expect("plan import");

        assert!(plan.resources.workspaces.is_empty());
        assert!(plan.resources.http_requests.iter().all(|v| v.workspace_id == destination.id));
        assert_eq!(
            plan.resources
                .http_requests
                .iter()
                .map(|v| v.id.as_str())
                .collect::<BTreeSet<_>>()
                .len(),
            3
        );
    }

    #[test]
    fn commit_rolls_back_every_resource_when_a_late_write_fails() {
        let dir = tempfile::tempdir().expect("create temp directory");
        let db_path = dir.path().join("models.sqlite");
        let blob_path = dir.path().join("blobs.sqlite");
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_standalone(&db_path, &blob_path).expect("initialize database");
        let plan = plan_import_resources(
            &query_manager,
            "OpenAPI".to_string(),
            ImportDestination::NewWorkspace,
            imported_resources(),
            None,
            Some(linked_origin()),
        )
        .expect("plan import");
        let workspace_id = plan.resources.workspaces[0].id.clone();
        let environment_id = plan.resources.environments[0].id.clone();

        let connection = rusqlite::Connection::open(&db_path).expect("open test database");
        connection
            .execute_batch(&format!(
                "CREATE TRIGGER fail_import_environment BEFORE INSERT ON environments \
                 WHEN NEW.id = '{environment_id}' BEGIN SELECT RAISE(FAIL, 'forced failure'); END;"
            ))
            .expect("install failure trigger");
        drop(connection);

        assert!(commit_import_plan(&query_manager, plan).is_err());
        let db = query_manager.connect();
        assert!(db.get_workspace(&workspace_id).is_err(), "workspace insert must roll back");
        assert!(db.get_environment(&environment_id).is_err(), "environment must not exist");
        assert!(
            db.list_import_sources(&workspace_id).expect("list import sources").is_empty(),
            "import source must roll back"
        );
    }

    fn request_key<'a>(plan: &'a ImportPlan, name: &str) -> &'a str {
        let request = plan
            .resources
            .http_requests
            .iter()
            .find(|v| v.name == name)
            .unwrap_or_else(|| panic!("no planned request named {name}"));
        plan.source_keys.get(&request.id).expect("request has a source key")
    }

    fn plan_with_keys(
        resources: ImportResources,
        source_keys: Option<BTreeMap<String, String>>,
    ) -> ImportPlan {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        plan_import_resources(
            &query_manager,
            "Yaak".to_string(),
            ImportDestination::NewWorkspace,
            resources,
            source_keys,
            None,
        )
        .expect("plan import")
    }

    #[test]
    fn every_planned_model_gets_a_source_key() {
        let plan = plan_with_keys(imported_resources(), None);

        let planned_ids = plan
            .resources
            .workspaces
            .iter()
            .map(|v| v.id.clone())
            .chain(plan.resources.environments.iter().map(|v| v.id.clone()))
            .chain(plan.resources.folders.iter().map(|v| v.id.clone()))
            .chain(plan.resources.http_requests.iter().map(|v| v.id.clone()))
            .collect::<BTreeSet<_>>();

        assert_eq!(plan.source_keys.keys().cloned().collect::<BTreeSet<_>>(), planned_ids);
        assert!(
            plan.source_keys.values().all(|key| key.starts_with("fb:")),
            "an importer that supplied no keys should leave every key derived: {:?}",
            plan.source_keys,
        );
    }

    #[test]
    fn importer_keys_win_over_derived_ones() {
        let source_keys = BTreeMap::from([("rq_nested".to_string(), "op:listPets".to_string())]);
        let plan = plan_with_keys(imported_resources(), Some(source_keys));

        assert_eq!(request_key(&plan, "Nested Request"), "op:listPets");
        assert!(request_key(&plan, "Root Request").starts_with("fb:"));
    }

    #[test]
    fn derived_keys_survive_a_re_parse_that_mints_new_ids() {
        let first = plan_with_keys(imported_resources(), None);

        let mut edited = imported_resources();
        for (i, request) in edited.http_requests.iter_mut().enumerate() {
            request.id = format!("reparsed_{i}");
            request.url = format!("{}?added=1", request.url);
        }
        edited.folders[0].id = "reparsed_folder".to_string();
        edited.http_requests[1].folder_id = Some("reparsed_folder".to_string());
        let second = plan_with_keys(edited, None);

        assert_eq!(request_key(&first, "Root Request"), request_key(&second, "Root Request"));
        assert_eq!(request_key(&first, "Nested Request"), request_key(&second, "Nested Request"));
    }

    #[test]
    fn derived_keys_distinguish_same_named_requests_by_folder() {
        let mut resources = imported_resources();
        resources.http_requests[1].name = resources.http_requests[0].name.clone();
        let plan = plan_with_keys(resources, None);

        let keys = plan.source_keys.values().collect::<BTreeSet<_>>();
        assert_eq!(keys.len(), plan.source_keys.len(), "keys collided: {:?}", plan.source_keys);
    }

    #[test]
    fn duplicate_keys_are_broken_apart_so_none_are_lost() {
        let mut resources = imported_resources();
        resources.http_requests[1].folder_id = None;
        resources.http_requests[1].name = resources.http_requests[0].name.clone();
        resources.http_requests[1].url = resources.http_requests[0].url.clone();
        let plan = plan_with_keys(resources, None);

        assert_eq!(plan.source_keys.len(), 5);
        let keys = plan.source_keys.values().collect::<BTreeSet<_>>();
        assert_eq!(keys.len(), 5, "keys collided: {:?}", plan.source_keys);
        assert!(
            plan.source_keys.values().any(|key| key.ends_with("~2")),
            "the repeat should be suffixed: {:?}",
            plan.source_keys,
        );
    }

    #[test]
    fn same_named_siblings_keep_their_keys_when_the_document_reorders() {
        let build = |swap: bool| {
            let mut resources = imported_resources();
            resources.http_requests[0].name = "Get".to_string();
            resources.http_requests[1].name = "Get".to_string();
            resources.http_requests[0].folder_id = Some("fl_source".to_string());
            resources.http_requests[0].url = "https://example.com/a".to_string();
            resources.http_requests[1].url = "https://example.com/b".to_string();
            if swap {
                resources.http_requests.swap(0, 1);
            }
            let plan = plan_with_keys(resources, None);
            plan.resources
                .http_requests
                .iter()
                .map(|r| (r.url.clone(), plan.source_keys[&r.id].clone()))
                .collect::<BTreeMap<_, _>>()
        };

        // Listing the pair the other way round must not hand each other's key over, or a later
        // re-import would credit one request's edits to the other.
        assert_eq!(build(false), build(true));
    }

    #[test]
    fn derived_keys_are_prefixed_so_importer_keys_stay_distinguishable() {
        let source_keys = BTreeMap::from([("rq_root".to_string(), "op:root".to_string())]);
        let plan = plan_with_keys(imported_resources(), Some(source_keys));

        assert!(!request_key(&plan, "Root Request").starts_with("fb:"));
        assert!(request_key(&plan, "Nested Request").starts_with("fb:"));
    }

    fn linked_origin() -> ImportOrigin {
        ImportOrigin { origin: "/tmp/api.yaml".to_string(), label: "api.yaml".to_string() }
    }

    fn importer_keys() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("ev_source_base".to_string(), "env:base".to_string()),
            ("fl_source".to_string(), "folder:src".to_string()),
            ("rq_root".to_string(), "op:root".to_string()),
            ("rq_nested".to_string(), "op:nested".to_string()),
            ("rq_extra".to_string(), "op:extra".to_string()),
            ("fl_extra".to_string(), "folder:extra".to_string()),
        ])
    }

    #[tokio::test]
    async fn insomnia_plugin_output_produces_sendable_graphql_and_linked_requests() {
        // The JS fixture suite asserts this exact payload against the real importer.
        let imported: yaak_plugins::events::ImportResponse = serde_json::from_str(include_str!(
            "../../../plugins/importer-insomnia/tests/fixtures/chained.output.json"
        ))
        .expect("parse plugin output");
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let plan = plan_import_resources(
            &query_manager,
            "Insomnia".into(),
            ImportDestination::NewWorkspace,
            imported.resources,
            imported.source_keys,
            None,
        )
        .expect("plan Insomnia import");
        let committed = commit_import_plan(&query_manager, plan).expect("commit Insomnia import");
        let query = &committed.http_requests[0];
        let login = &committed.http_requests[1];
        assert!(query.authentication["token"].as_str().unwrap().contains(&login.id));
        assert!(!query.authentication["token"].as_str().unwrap().contains("GENERATE_ID"));
        let sendable =
            yaak_http::types::SendableHttpRequest::from_http_request(query, Default::default())
                .await
                .unwrap();
        let Some(yaak_http::types::SendableBody::Bytes(body)) = sendable.body else {
            panic!("expected GraphQL JSON body");
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({
                "query": "query Get($id: ID!) { node(id: $id) { id } }",
                "variables": { "id": "123" },
                "operationName": "Get",
            })
        );
        assert!(
            sendable.headers.iter().any(|(name, value)| name.eq_ignore_ascii_case("content-type")
                && value == "application/json")
        );
    }

    #[test]
    fn request_references_follow_import_and_reimport_ids_without_touching_literals() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let mut resources = imported_resources();
        let template =
            "${[ response.body.path(request='rq_root', path='$.token', result='first') ]}";
        resources.http_requests[1].authentication =
            BTreeMap::from([("token".into(), json!(template))]);
        resources.http_requests[1].body =
            BTreeMap::from([("text".into(), json!("rq_root is literal text"))]);
        resources.environments[0].variables[0].value = template.into();
        resources.folders[0].authentication = BTreeMap::from([("token".into(), json!(template))]);
        resources.workspaces[0].authentication =
            BTreeMap::from([("token".into(), json!(template))]);

        let first = first_import_with(&query_manager, resources.clone());
        let workspace_id = &first.workspaces[0].id;
        let first_id = &first.http_requests[0].id;
        let expected = format!(
            "${{[ response.body.path(request='{first_id}', path='$.token', result='first') ]}}"
        );
        assert_eq!(first.http_requests[1].authentication["token"], json!(expected));
        assert_eq!(first.environments[0].variables[0].value, expected);
        assert_eq!(first.folders[0].authentication["token"], json!(expected));
        assert_eq!(first.workspaces[0].authentication["token"], json!(expected));
        assert_eq!(first.http_requests[1].body["text"], json!("rq_root is literal text"));

        // Reimport allocates temporary IDs, then reuses the previously linked IDs. Neither
        // phase may leave a reference behind, or spuriously flag a source/local conflict.
        let plan = replan(&query_manager, workspace_id, resources.clone());
        assert_eq!(&plan.resources.http_requests[0].id, first_id);
        assert_eq!(plan.resources.http_requests[1].authentication["token"], json!(expected));
        assert!(plan.items.iter().all(|item| item.action == ImportPlanAction::Unchanged));
        commit_import_plan(&query_manager, plan).expect("commit reimport");
        assert_eq!(query_manager.connect().list_http_requests(workspace_id).unwrap().len(), 2);

        // A separate import must point at its own new request, not at the first workspace.
        let second = first_import_with(&query_manager, resources);
        let second_id = &second.http_requests[0].id;
        assert_ne!(first_id, second_id);
        assert!(
            second.http_requests[1].authentication["token"].as_str().unwrap().contains(second_id)
        );
        assert!(
            !second.http_requests[1].authentication["token"].as_str().unwrap().contains(first_id)
        );
    }

    fn first_import(query_manager: &QueryManager) -> BatchUpsertResult {
        first_import_with(query_manager, imported_resources())
    }

    fn first_import_with(
        query_manager: &QueryManager,
        resources: ImportResources,
    ) -> BatchUpsertResult {
        let plan = plan_import_resources(
            query_manager,
            "OpenAPI".to_string(),
            ImportDestination::NewWorkspace,
            resources,
            Some(importer_keys()),
            Some(linked_origin()),
        )
        .expect("plan first import");
        commit_import_plan(query_manager, plan).expect("commit first import")
    }

    fn replan(
        query_manager: &QueryManager,
        workspace_id: &str,
        resources: ImportResources,
    ) -> ImportPlan {
        replan_from(query_manager, workspace_id, resources, linked_origin())
    }

    fn replan_from(
        query_manager: &QueryManager,
        workspace_id: &str,
        resources: ImportResources,
        origin: ImportOrigin,
    ) -> ImportPlan {
        plan_import_resources(
            query_manager,
            "OpenAPI".to_string(),
            ImportDestination::ExistingWorkspace {
                workspace_id: workspace_id.to_string(),
                folder_id: None,
            },
            resources,
            Some(importer_keys()),
            Some(origin),
        )
        .expect("plan re-import")
    }

    fn extra_request() -> HttpRequest {
        HttpRequest {
            id: "rq_extra".to_string(),
            model: "http_request".to_string(),
            workspace_id: "wk_source".to_string(),
            name: "Extra Request".to_string(),
            method: "GET".to_string(),
            url: "https://example.com/extra".to_string(),
            ..Default::default()
        }
    }

    fn select(plan: &mut ImportPlan, name: &str, selected: bool) {
        let item = plan
            .items
            .iter_mut()
            .find(|i| i.name == name)
            .unwrap_or_else(|| panic!("no plan item named {name}"));
        item.selected = selected;
    }

    fn source_rows(query_manager: &QueryManager, workspace_id: &str) -> Vec<ImportSourceResource> {
        let db = query_manager.connect();
        let sources = db.list_import_sources(workspace_id).expect("list import sources");
        assert_eq!(sources.len(), 1, "expected one linked source: {sources:?}");
        db.list_import_source_resources(&sources[0].id).expect("list resource rows")
    }

    fn item_by_name<'a>(plan: &'a ImportPlan, name: &str) -> &'a ImportPlanItem {
        plan.items
            .iter()
            .find(|i| i.name == name)
            .unwrap_or_else(|| panic!("no plan item named {name}: {:?}", plan.items))
    }

    #[test]
    fn commit_records_the_linked_source_and_hashes() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();

        let source = {
            let db = query_manager.connect();
            let source = db
                .find_import_source(&workspace_id, "OpenAPI", "/tmp/api.yaml")
                .expect("query import source")
                .expect("import source recorded");
            assert_eq!(source.origin_label, "api.yaml");

            let rows = db.list_import_source_resources(&source.id).expect("list resource rows");
            assert_eq!(rows.len(), 4, "one row per non-workspace resource: {rows:?}");
            for row in &rows {
                let model_id = row.model_id.as_deref().expect("row is wanted");
                let resource = ImportResourceType::from_str(&row.model_type)
                    .expect("row has a known resource type");
                let current = existing_model_json(&db, resource, model_id)
                    .expect("query current model")
                    .expect("row target exists");
                assert_eq!(
                    row.content_hash.as_deref(),
                    Some(content_hash(current, false).as_str())
                );
            }
            source
        };

        // Re-importing the identical document is a no-op offer: everything unchanged,
        // ancestry re-rooting does not count as a change, and the base environment it
        // created stays the base environment.
        let plan = replan(&query_manager, &workspace_id, imported_resources());
        assert!(
            plan.items.iter().all(|i| i.action == ImportPlanAction::Unchanged),
            "expected all unchanged: {:?}",
            plan.items
        );
        let base = plan
            .resources
            .environments
            .iter()
            .find(|e| e.name == "Global Variables")
            .expect("base environment keeps its original name");
        assert_eq!(base.parent_model, "workspace");
        commit_import_plan(&query_manager, plan).expect("commit re-import");

        let db = query_manager.connect();
        assert_eq!(db.list_http_requests(&workspace_id).expect("list requests").len(), 2);
        assert_eq!(db.list_folders(&workspace_id).expect("list folders").len(), 1);
        assert_eq!(db.list_environments(&workspace_id).expect("list environments").len(), 1);
        let rows = db.list_import_source_resources(&source.id).expect("list resource rows");
        assert_eq!(rows.len(), 4, "re-commit replaces rows instead of accumulating");
    }

    #[test]
    fn re_import_merges_source_and_local_changes() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();
        let root_id = committed
            .http_requests
            .iter()
            .find(|r| r.name == "Root Request")
            .expect("root request")
            .id
            .clone();

        query_manager
            .with_tx(|db| {
                let nested = db
                    .list_http_requests(&workspace_id)?
                    .into_iter()
                    .find(|r| r.name == "Nested Request")
                    .expect("nested request");
                db.upsert_http_request(
                    &HttpRequest {
                        url: "https://example.com/nested-local".to_string(),
                        ..nested.clone()
                    },
                    &UpdateSource::Background,
                )
            })
            .expect("edit nested request locally");

        let mut resources = imported_resources();
        resources.http_requests[0].url = "https://example.com/root-v2".to_string();
        resources.http_requests.push(HttpRequest {
            id: "rq_extra".to_string(),
            model: "http_request".to_string(),
            workspace_id: "wk_source".to_string(),
            name: "Extra Request".to_string(),
            method: "GET".to_string(),
            url: "https://example.com/extra".to_string(),
            ..Default::default()
        });

        let plan = replan(&query_manager, &workspace_id, resources);
        let root = item_by_name(&plan, "Root Request");
        assert_eq!(root.action, ImportPlanAction::Update);
        assert!(root.selected);
        assert_eq!(root.model_id, root_id, "update targets the mapped model");
        let nested = item_by_name(&plan, "Nested Request");
        assert_eq!(nested.action, ImportPlanAction::KeepLocal);
        assert!(!nested.selected);
        assert_eq!(nested.changed_fields, vec!["url".to_string()], "the preview names the edit");
        let extra = item_by_name(&plan, "Extra Request");
        assert_eq!(extra.action, ImportPlanAction::Create);
        assert!(extra.selected);
        assert_eq!(item_by_name(&plan, "Imported Folder").action, ImportPlanAction::Unchanged);

        commit_import_plan(&query_manager, plan).expect("commit merge");

        let db = query_manager.connect();
        let requests = db.list_http_requests(&workspace_id).expect("list requests");
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests.iter().find(|r| r.name == "Root Request").expect("root").url,
            "https://example.com/root-v2"
        );
        assert_eq!(
            requests.iter().find(|r| r.name == "Nested Request").expect("nested").url,
            "https://example.com/nested-local"
        );
    }

    #[test]
    fn rename_in_source_updates_the_same_model() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();
        let root_id = committed
            .http_requests
            .iter()
            .find(|r| r.name == "Root Request")
            .expect("root request")
            .id
            .clone();

        let mut resources = imported_resources();
        resources.http_requests[0].name = "Root Request Renamed".to_string();
        let plan = replan(&query_manager, &workspace_id, resources);
        let renamed = item_by_name(&plan, "Root Request Renamed");
        assert_eq!(renamed.action, ImportPlanAction::Update);
        assert_eq!(renamed.model_id, root_id);

        commit_import_plan(&query_manager, plan).expect("commit rename");
        let requests =
            query_manager.connect().list_http_requests(&workspace_id).expect("list requests");
        assert_eq!(requests.len(), 2, "rename must not duplicate");
        assert!(requests.iter().any(|r| r.id == root_id && r.name == "Root Request Renamed"));
    }

    #[test]
    fn keep_mine_conflicts_advance_and_are_not_offered_again() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();
        let root_id = committed
            .http_requests
            .iter()
            .find(|r| r.name == "Root Request")
            .expect("root request")
            .id
            .clone();

        query_manager
            .with_tx(|db| {
                let root = db.get_http_request(&root_id)?;
                db.upsert_http_request(
                    &HttpRequest { url: "https://example.com/root-local".to_string(), ..root },
                    &UpdateSource::Background,
                )
            })
            .expect("edit root locally");

        let mut resources = imported_resources();
        resources.http_requests[0].url = "https://example.com/root-v2".to_string();

        let plan = replan(&query_manager, &workspace_id, resources.clone());
        let root = item_by_name(&plan, "Root Request");
        assert_eq!(root.action, ImportPlanAction::Conflict);
        assert_eq!(root.resolution, Some(ImportConflictResolution::KeepMine));
        commit_import_plan(&query_manager, plan).expect("commit keep-mine");

        assert_eq!(
            query_manager.connect().get_http_request(&root_id).expect("get root").url,
            "https://example.com/root-local",
            "keep-mine must not overwrite the local edit"
        );

        // The decision was recorded, so the same source version stops nagging.
        let plan = replan(&query_manager, &workspace_id, resources);
        assert_eq!(item_by_name(&plan, "Root Request").action, ImportPlanAction::KeepLocal);

        // A newer source version conflicts again; taking it overwrites the local edit.
        let mut resources = imported_resources();
        resources.http_requests[0].url = "https://example.com/root-v3".to_string();
        let mut plan = replan(&query_manager, &workspace_id, resources.clone());
        assert_eq!(item_by_name(&plan, "Root Request").action, ImportPlanAction::Conflict);
        for item in plan.items.iter_mut() {
            if item.action == ImportPlanAction::Conflict {
                item.resolution = Some(ImportConflictResolution::TakeSource);
            }
        }
        commit_import_plan(&query_manager, plan).expect("commit take-source");
        assert_eq!(
            query_manager.connect().get_http_request(&root_id).expect("get root").url,
            "https://example.com/root-v3"
        );
        let plan = replan(&query_manager, &workspace_id, resources);
        assert_eq!(item_by_name(&plan, "Root Request").action, ImportPlanAction::Unchanged);
    }

    #[test]
    fn deselected_update_is_offered_again_next_import() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();

        let mut resources = imported_resources();
        resources.http_requests[0].url = "https://example.com/root-v2".to_string();

        let mut plan = replan(&query_manager, &workspace_id, resources.clone());
        for item in plan.items.iter_mut() {
            if item.action == ImportPlanAction::Update {
                item.selected = false;
            }
        }
        commit_import_plan(&query_manager, plan).expect("commit with deselected update");

        let db = query_manager.connect();
        let root = db
            .list_http_requests(&workspace_id)
            .expect("list requests")
            .into_iter()
            .find(|r| r.name == "Root Request")
            .expect("root request");
        assert_eq!(root.url, "https://example.com/root", "deselected update must not apply");
        drop(db);

        let plan = replan(&query_manager, &workspace_id, resources);
        assert_eq!(item_by_name(&plan, "Root Request").action, ImportPlanAction::Update);
    }

    #[test]
    fn source_removals_are_deselected_offers_until_applied() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();

        let mut resources = imported_resources();
        resources.http_requests.remove(1);

        let plan = replan(&query_manager, &workspace_id, resources.clone());
        let removal = item_by_name(&plan, "Nested Request");
        assert_eq!(removal.action, ImportPlanAction::Delete);
        assert!(!removal.selected, "deletions default to deselected");
        commit_import_plan(&query_manager, plan).expect("commit with default selection");
        assert_eq!(
            query_manager.connect().list_http_requests(&workspace_id).expect("list").len(),
            2,
            "deselected deletion must not delete"
        );

        let mut plan = replan(&query_manager, &workspace_id, resources.clone());
        assert_eq!(item_by_name(&plan, "Nested Request").action, ImportPlanAction::Delete);
        for item in plan.items.iter_mut() {
            if item.action == ImportPlanAction::Delete {
                item.selected = true;
            }
        }
        commit_import_plan(&query_manager, plan).expect("commit with deletion");
        assert_eq!(
            query_manager.connect().list_http_requests(&workspace_id).expect("list").len(),
            1
        );

        let plan = replan(&query_manager, &workspace_id, resources);
        assert!(
            plan.items.iter().all(|i| i.action != ImportPlanAction::Delete),
            "applied deletion must not be offered again: {:?}",
            plan.items
        );
    }

    #[test]
    fn locally_deleted_mapped_model_is_not_resurrected() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();
        let root_id = committed
            .http_requests
            .iter()
            .find(|r| r.name == "Root Request")
            .expect("root request")
            .id
            .clone();

        query_manager
            .with_tx(|tx| tx.delete_http_request_by_id(&root_id, &UpdateSource::Background))
            .expect("delete root locally");

        let plan = replan(&query_manager, &workspace_id, imported_resources());
        let root = item_by_name(&plan, "Root Request");
        assert_eq!(root.action, ImportPlanAction::Ignored, "deleting it means not wanting it");
        assert!(!root.selected);
        assert_ne!(root.model_id, root_id);

        commit_import_plan(&query_manager, plan).expect("commit re-import");
        assert_eq!(
            query_manager.connect().list_http_requests(&workspace_id).expect("list").len(),
            1,
            "a locally deleted resource must not come back"
        );

        let plan = replan(&query_manager, &workspace_id, imported_resources());
        assert_eq!(item_by_name(&plan, "Root Request").action, ImportPlanAction::Ignored);
    }

    #[test]
    fn deselected_create_is_not_offered_again() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();

        let mut resources = imported_resources();
        resources.http_requests.push(extra_request());

        let mut plan = replan(&query_manager, &workspace_id, resources.clone());
        assert_eq!(item_by_name(&plan, "Extra Request").action, ImportPlanAction::Create);
        select(&mut plan, "Extra Request", false);
        commit_import_plan(&query_manager, plan).expect("commit with deselected create");
        assert_eq!(
            query_manager.connect().list_http_requests(&workspace_id).expect("list").len(),
            2,
            "a deselected create must not be created"
        );

        let plan = replan(&query_manager, &workspace_id, resources);
        let extra = item_by_name(&plan, "Extra Request");
        assert_eq!(extra.action, ImportPlanAction::Ignored, "deselecting it is remembered");
        assert!(!extra.selected);
    }

    #[test]
    fn restoring_an_ignored_item_relinks_its_source_key() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();

        let mut resources = imported_resources();
        resources.http_requests.push(extra_request());

        let mut plan = replan(&query_manager, &workspace_id, resources.clone());
        select(&mut plan, "Extra Request", false);
        commit_import_plan(&query_manager, plan).expect("commit with deselected create");

        let mut plan = replan(&query_manager, &workspace_id, resources.clone());
        assert_eq!(item_by_name(&plan, "Extra Request").action, ImportPlanAction::Ignored);
        select(&mut plan, "Extra Request", true);
        commit_import_plan(&query_manager, plan).expect("commit with restored item");

        let extra = query_manager
            .connect()
            .list_http_requests(&workspace_id)
            .expect("list")
            .into_iter()
            .find(|r| r.name == "Extra Request")
            .expect("restored request exists");
        let rows = source_rows(&query_manager, &workspace_id);
        let row = rows.iter().find(|r| r.source_key == "op:extra").expect("row for the same key");
        assert_eq!(row.model_id.as_deref(), Some(extra.id.as_str()), "the key links to the model");

        let plan = replan(&query_manager, &workspace_id, resources);
        assert_eq!(item_by_name(&plan, "Extra Request").action, ImportPlanAction::Unchanged);
    }

    #[test]
    fn moving_into_an_ignored_folder_waits_for_the_folder() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();
        let root_id = committed
            .http_requests
            .iter()
            .find(|r| r.name == "Root Request")
            .expect("root request")
            .id
            .clone();

        let with_extra_folder = |root_inside: bool| {
            let mut resources = imported_resources();
            resources.folders.push(Folder {
                id: "fl_extra".to_string(),
                model: "folder".to_string(),
                workspace_id: "wk_source".to_string(),
                name: "Extra Folder".to_string(),
                ..Default::default()
            });
            if root_inside {
                resources.http_requests[0].folder_id = Some("fl_extra".to_string());
            }
            resources
        };

        let mut plan = replan(&query_manager, &workspace_id, with_extra_folder(false));
        select(&mut plan, "Extra Folder", false);
        commit_import_plan(&query_manager, plan).expect("commit without the new folder");

        // The source moves an imported request into the folder that was turned down.
        let plan = replan(&query_manager, &workspace_id, with_extra_folder(true));
        assert_eq!(item_by_name(&plan, "Extra Folder").action, ImportPlanAction::Ignored);
        let root = item_by_name(&plan, "Root Request");
        assert_eq!(root.action, ImportPlanAction::Update, "a move is not a removal");
        assert!(!root.selected, "it has nowhere to go until the folder is imported");
        assert_eq!(root.reason, Some(ImportPlanReason::MovedIntoIgnoredFolder));

        // Anything new inside that folder can't be created either, so it waits for the folder.
        let mut resources = with_extra_folder(true);
        resources
            .http_requests
            .push(HttpRequest { folder_id: Some("fl_extra".to_string()), ..extra_request() });
        let plan = replan(&query_manager, &workspace_id, resources);
        let extra = item_by_name(&plan, "Extra Request");
        assert_eq!(extra.action, ImportPlanAction::Create);
        assert!(!extra.selected, "a create with nowhere to go starts unchecked");

        // Leaving it alone keeps the request where it is.
        let plan = replan(&query_manager, &workspace_id, with_extra_folder(true));
        commit_import_plan(&query_manager, plan).expect("commit the default selection");
        let root_folder = query_manager
            .connect()
            .get_http_request(&root_id)
            .expect("root request survives")
            .folder_id;
        assert_eq!(root_folder, None, "an unapplied move leaves it in place");

        // Importing the folder is what follows the move, in one pass.
        let mut plan = replan(&query_manager, &workspace_id, with_extra_folder(true));
        select(&mut plan, "Extra Folder", true);
        select(&mut plan, "Root Request", true);
        commit_import_plan(&query_manager, plan).expect("commit the folder and the move");

        let db = query_manager.connect();
        let folder = db
            .list_folders(&workspace_id)
            .expect("list folders")
            .into_iter()
            .find(|f| f.name == "Extra Folder")
            .expect("the folder is imported");
        let root = db.get_http_request(&root_id).expect("root request still exists");
        assert_eq!(root.folder_id, Some(folder.id), "the request follows the move");
    }

    #[test]
    fn a_source_that_moved_still_merges_and_updates_its_origin() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();

        let moved =
            ImportOrigin { origin: "/tmp/api/v1.yaml".to_string(), label: "v1.yaml".to_string() };
        let mut resources = imported_resources();
        resources.http_requests[0].url = "https://example.com/root-v2".to_string();

        let plan = replan_from(&query_manager, &workspace_id, resources, moved.clone());
        assert!(plan.warnings.iter().all(|w| w.title != "Imported as new"), "{:?}", plan.warnings);
        assert_eq!(item_by_name(&plan, "Root Request").action, ImportPlanAction::Update);
        commit_import_plan(&query_manager, plan).expect("commit merge from the new path");

        let db = query_manager.connect();
        assert_eq!(
            db.list_http_requests(&workspace_id).expect("list").len(),
            2,
            "a renamed file must not duplicate what it created"
        );
        let sources = db.list_import_sources(&workspace_id).expect("list import sources");
        assert_eq!(sources.len(), 1, "the link follows the file: {sources:?}");
        assert_eq!(sources[0].origin, moved.origin);
        assert_eq!(sources[0].origin_label, moved.label);
    }

    #[test]
    fn an_ambiguous_overlap_warns_instead_of_merging() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();

        // A second source claiming the same keys leaves nothing to merge into safely.
        query_manager
            .with_tx(|db| {
                let other = db.upsert_import_source(
                    &ImportSource {
                        workspace_id: workspace_id.clone(),
                        importer: "OpenAPI".to_string(),
                        origin: "/tmp/copy.yaml".to_string(),
                        origin_label: "copy.yaml".to_string(),
                        ..Default::default()
                    },
                    &UpdateSource::Import,
                )?;
                for key in ["env:base", "folder:src", "op:root", "op:nested"] {
                    db.upsert_import_source_resource(&ImportSourceResource {
                        import_source_id: other.id.clone(),
                        source_key: key.to_string(),
                        model_type: "http_request".to_string(),
                        ..Default::default()
                    })?;
                }
                Ok::<_, yaak_models::error::Error>(())
            })
            .expect("claim the same keys");

        let third =
            ImportOrigin { origin: "/tmp/third.yaml".to_string(), label: "third.yaml".to_string() };
        let plan = replan_from(&query_manager, &workspace_id, imported_resources(), third);
        assert!(
            plan.items.iter().all(|i| i.action == ImportPlanAction::Create),
            "an ambiguous link must never guess: {:?}",
            plan.items
        );
        let warning = plan
            .warnings
            .iter()
            .find(|w| w.title == "Imported as new")
            .expect("ambiguity is surfaced");
        assert!(warning.detail.contains("api.yaml"), "{warning:?}");
        assert!(warning.detail.contains("copy.yaml"), "{warning:?}");
    }

    #[test]
    fn a_stray_shared_key_does_not_link_an_unrelated_document() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();
        let root_id = committed
            .http_requests
            .iter()
            .find(|r| r.name == "Root Request")
            .expect("root request")
            .id
            .clone();

        // Another document that happens to name one operation the same way.
        let resources = ImportResources {
            http_requests: vec![HttpRequest {
                id: "rq_root".to_string(),
                model: "http_request".to_string(),
                workspace_id: "wk_source".to_string(),
                name: "Unrelated Request".to_string(),
                method: "GET".to_string(),
                url: "https://unrelated.example.com".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let origin =
            ImportOrigin { origin: "/tmp/other.yaml".to_string(), label: "other.yaml".to_string() };

        let plan = replan_from(&query_manager, &workspace_id, resources, origin);
        let unrelated = item_by_name(&plan, "Unrelated Request");
        assert_eq!(unrelated.action, ImportPlanAction::Create, "one key in common proves nothing");
        assert_ne!(unrelated.model_id, root_id, "it must not adopt another document's model");

        commit_import_plan(&query_manager, plan).expect("commit the unrelated import");
        let db = query_manager.connect();
        assert_eq!(
            db.get_http_request(&root_id).expect("root request survives").url,
            "https://example.com/root"
        );
        assert_eq!(db.list_http_requests(&workspace_id).expect("list").len(), 3);
    }

    #[test]
    fn an_ignored_key_stays_ignored_while_the_source_omits_it() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();

        let mut with_extra = imported_resources();
        with_extra.http_requests.push(extra_request());

        let mut plan = replan(&query_manager, &workspace_id, with_extra.clone());
        select(&mut plan, "Extra Request", false);
        commit_import_plan(&query_manager, plan).expect("commit with the create turned down");

        // The source drops it for a release, then brings it back.
        let plan = replan(&query_manager, &workspace_id, imported_resources());
        assert!(plan.items.iter().all(|i| i.name != "Extra Request"), "{:?}", plan.items);
        commit_import_plan(&query_manager, plan).expect("commit without it");

        let plan = replan(&query_manager, &workspace_id, with_extra);
        let extra = item_by_name(&plan, "Extra Request");
        assert_eq!(extra.action, ImportPlanAction::Ignored, "the answer outlives the absence");
        assert!(!extra.selected);
    }

    #[test]
    fn an_unrecognized_hash_degrades_to_a_conflict() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();

        query_manager
            .with_tx(|db| {
                let sources = db.list_import_sources(&workspace_id)?;
                let row = db
                    .list_import_source_resources(&sources[0].id)?
                    .into_iter()
                    .find(|r| r.source_key == "op:root")
                    .expect("row for the root request");
                db.upsert_import_source_resource(&ImportSourceResource {
                    content_hash: Some("v99:from-the-future".to_string()),
                    ..row
                })
            })
            .expect("write an unreadable hash");

        let plan = replan(&query_manager, &workspace_id, imported_resources());
        assert_eq!(
            item_by_name(&plan, "Root Request").action,
            ImportPlanAction::Unchanged,
            "with nothing to compare against, matching sides are still unchanged"
        );

        let mut resources = imported_resources();
        resources.http_requests[0].url = "https://example.com/root-v2".to_string();
        let plan = replan(&query_manager, &workspace_id, resources);
        let root = item_by_name(&plan, "Root Request");
        assert_eq!(root.action, ImportPlanAction::Conflict, "a difference can't be attributed");
        assert_eq!(root.resolution, Some(ImportConflictResolution::KeepMine));
    }

    #[test]
    fn folder_environment_names_do_not_cause_reimport_updates() {
        for legacy_hash in [false, true] {
            let (query_manager, _blob_manager, _rx) =
                yaak_models::init_in_memory().expect("initialize database");
            let mut resources = imported_resources();
            resources.environments.push(Environment {
                id: "ev_source_folder".to_string(),
                name: "Folder Environment".to_string(),
                parent_model: "folder".to_string(),
                parent_id: Some("fl_source".to_string()),
                ..resources.environments[0].clone()
            });
            let committed = first_import_with(&query_manager, resources.clone());
            let workspace_id = &committed.workspaces[0].id;
            let environment = committed
                .environments
                .iter()
                .find(|e| e.parent_model == "folder")
                .expect("folder environment");
            assert_eq!(environment.name, "Imported Folder Environment");

            if legacy_hash {
                // Reproduce the pre-fix hash, which included the name generated on save.
                let mut value = comparable(serde_json::to_value(environment).unwrap());
                value["name"] = json!(environment.name);
                let canonical = serde_json::to_string(&sorted_keys(value)).unwrap();
                let hash = format!("v1:{}", hex::encode(Sha256::digest(canonical.as_bytes())));
                let row = source_rows(&query_manager, workspace_id)
                    .into_iter()
                    .find(|r| r.model_id.as_deref() == Some(environment.id.as_str()))
                    .unwrap();
                query_manager
                    .with_tx(|db| {
                        db.upsert_import_source_resource(&ImportSourceResource {
                            content_hash: Some(hash),
                            ..row
                        })
                    })
                    .expect("write legacy hash");

                let mut changed = resources.clone();
                changed.environments[1].variables[0].value = "changed".to_string();
                let plan = replan(&query_manager, workspace_id, changed);
                assert_eq!(
                    item_by_name(&plan, "Folder Environment").action,
                    ImportPlanAction::Conflict,
                    "an old hash cannot attribute a real difference"
                );
            }

            let plan = replan(&query_manager, workspace_id, resources.clone());
            let item = item_by_name(&plan, "Folder Environment");
            assert_eq!(item.action, ImportPlanAction::Unchanged);
            assert!(item.changed_fields.is_empty());
            commit_import_plan(&query_manager, plan).expect("record name-independent hash");

            let mut changed = resources.clone();
            changed.environments[1].variables[0].value = "changed".to_string();
            let plan = replan(&query_manager, workspace_id, changed.clone());
            let item = item_by_name(&plan, "Folder Environment");
            assert_eq!(item.action, ImportPlanAction::Update);
            assert_eq!(item.changed_fields, vec!["variables"]);

            query_manager
                .with_tx(|db| {
                    let mut local = db.get_environment(&environment.id)?;
                    local.variables[0].value = "local".to_string();
                    db.upsert_environment(&local, &UpdateSource::Background)
                })
                .expect("edit folder variables locally");
            let plan = replan(&query_manager, workspace_id, resources);
            assert_eq!(
                item_by_name(&plan, "Folder Environment").action,
                ImportPlanAction::KeepLocal
            );
            let plan = replan(&query_manager, workspace_id, changed);
            assert_eq!(
                item_by_name(&plan, "Folder Environment").action,
                ImportPlanAction::Conflict
            );
        }
    }

    #[test]
    fn base_and_named_environment_names_remain_import_content() {
        for parent_model in ["workspace", "environment"] {
            let original = Environment {
                model: "environment".to_string(),
                parent_model: parent_model.to_string(),
                name: "Original".to_string(),
                ..Default::default()
            };
            let renamed = Environment { name: "Renamed".to_string(), ..original.clone() };
            let original = comparable(serde_json::to_value(original).unwrap());
            let renamed = comparable(serde_json::to_value(renamed).unwrap());
            assert_eq!(changed_fields(&renamed, &original), vec!["name"]);
            assert_ne!(hash_comparable(&original), hash_comparable(&renamed));
            assert!(hash_comparable(&original).starts_with("v1:"));
        }
    }

    #[test]
    fn filling_in_editor_row_ids_is_not_an_edit() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let mut resources = imported_resources();
        resources.http_requests[0].headers = vec![HttpRequestHeader {
            enabled: true,
            name: "Accept".to_string(),
            value: "application/json".to_string(),
            id: None,
        }];
        let committed = first_import_with(&query_manager, resources.clone());
        let workspace_id = committed.workspaces[0].id.clone();
        let root_id = committed
            .http_requests
            .iter()
            .find(|r| r.name == "Root Request")
            .expect("root request")
            .id
            .clone();

        // Opening the request in the editor stamps a row ID onto every header it renders.
        query_manager
            .with_tx(|db| {
                let root = db.get_http_request(&root_id)?;
                let headers = root
                    .headers
                    .iter()
                    .map(|h| HttpRequestHeader {
                        id: Some("hd_generated".to_string()),
                        ..h.clone()
                    })
                    .collect();
                db.upsert_http_request(&HttpRequest { headers, ..root }, &UpdateSource::Background)
            })
            .expect("stamp row ids");

        let plan = replan(&query_manager, &workspace_id, resources);
        assert_eq!(
            item_by_name(&plan, "Root Request").action,
            ImportPlanAction::Unchanged,
            "a row ID is not content: {:?}",
            item_by_name(&plan, "Root Request").changed_fields,
        );
    }

    #[test]
    fn reordering_the_source_document_changes_nothing() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();

        // Inserting anything ahead of an existing resource renumbers everything after it.
        let mut resources = imported_resources();
        for (i, request) in resources.http_requests.iter_mut().enumerate() {
            request.sort_priority = (i as f64 + 1.0) * 1000.0;
        }
        resources.folders[0].sort_priority = 500.0;

        let plan = replan(&query_manager, &workspace_id, resources);
        assert!(
            plan.items.iter().all(|i| i.action == ImportPlanAction::Unchanged),
            "a reorder is not a change: {:?}",
            plan.items
        );
    }

    #[test]
    fn deselecting_a_new_folder_skips_its_descendants() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let mut plan = plan_import_resources(
            &query_manager,
            "OpenAPI".to_string(),
            ImportDestination::NewWorkspace,
            imported_resources(),
            Some(importer_keys()),
            Some(linked_origin()),
        )
        .expect("plan import");

        assert_eq!(plan.items.len(), 4, "one create item per non-workspace resource");
        assert!(plan.items.iter().all(|i| i.action == ImportPlanAction::Create && i.selected));

        for item in plan.items.iter_mut() {
            if item.model == ImportResourceType::Folder {
                item.selected = false;
            }
        }
        let committed = commit_import_plan(&query_manager, plan).expect("commit import");
        let workspace_id = committed.workspaces[0].id.clone();

        let db = query_manager.connect();
        assert!(db.list_folders(&workspace_id).expect("list folders").is_empty());
        let requests = db.list_http_requests(&workspace_id).expect("list requests");
        assert_eq!(requests.len(), 1, "requests inside the skipped folder are skipped too");
        assert_eq!(requests[0].name, "Root Request");

        let source = db
            .find_import_source(&workspace_id, "OpenAPI", "/tmp/api.yaml")
            .expect("query import source")
            .expect("import source recorded");
        let rows = db.list_import_source_resources(&source.id).expect("list resource rows");
        assert_eq!(rows.len(), 4, "every key is remembered, wanted or not: {rows:?}");
        let not_wanted = rows.iter().filter(|r| r.model_id.is_none()).count();
        assert_eq!(not_wanted, 2, "the skipped folder and its request are remembered: {rows:?}");
    }

    #[test]
    fn desktop_style_json_roundtrip_records_source() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let plan = plan_import_resources(
            &query_manager,
            "OpenAPI".to_string(),
            ImportDestination::NewWorkspace,
            imported_resources(),
            None,
            Some(linked_origin()),
        )
        .expect("plan import");
        let json = serde_json::to_string(&plan).expect("serialize plan");
        let plan: ImportPlan = serde_json::from_str(&json).expect("deserialize plan");
        let committed = commit_import_plan(&query_manager, plan).expect("commit");
        let workspace_id = committed.workspaces[0].id.clone();
        let source = query_manager
            .connect()
            .find_import_source(&workspace_id, "OpenAPI", "/tmp/api.yaml")
            .expect("query")
            .expect("source recorded after JSON round-trip");
        assert_eq!(source.origin_label, "api.yaml");
    }

    #[test]
    fn selected_keep_local_reverts_the_local_edit() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let committed = first_import(&query_manager);
        let workspace_id = committed.workspaces[0].id.clone();
        let root_id = committed
            .http_requests
            .iter()
            .find(|r| r.name == "Root Request")
            .expect("root request")
            .id
            .clone();

        query_manager
            .with_tx(|db| {
                let root = db.get_http_request(&root_id)?;
                db.upsert_http_request(
                    &HttpRequest { url: "https://example.com/root-local".to_string(), ..root },
                    &UpdateSource::Background,
                )
            })
            .expect("edit root locally");

        let mut plan = replan(&query_manager, &workspace_id, imported_resources());
        let root = item_by_name(&plan, "Root Request");
        assert_eq!(root.action, ImportPlanAction::KeepLocal);
        assert!(!root.selected, "keep-local defaults to keeping the local edit");
        for item in plan.items.iter_mut() {
            if item.action == ImportPlanAction::KeepLocal {
                item.selected = true;
            }
        }
        commit_import_plan(&query_manager, plan).expect("commit revert");

        assert_eq!(
            query_manager.connect().get_http_request(&root_id).expect("get root").url,
            "https://example.com/root",
            "selected keep-local must revert to the source version"
        );
        let plan = replan(&query_manager, &workspace_id, imported_resources());
        assert_eq!(item_by_name(&plan, "Root Request").action, ImportPlanAction::Unchanged);
    }

    fn plan_yaak(
        query_manager: &QueryManager,
        destination: ImportDestination,
        resources: ImportResources,
    ) -> ImportPlan {
        plan_import_resources(
            query_manager,
            "Yaak".to_string(),
            destination,
            resources,
            None,
            Some(ImportOrigin { origin: "/export.json".into(), label: "export.json".into() }),
        )
        .expect("plan Yaak import")
    }

    fn into_existing(workspace_id: &str) -> ImportDestination {
        ImportDestination::ExistingWorkspace { workspace_id: workspace_id.into(), folder_id: None }
    }

    /// QA sweep bug 2: `yaak import req_in_existing_folder.json --workspace-id <W>`, where the
    /// file's request names a folder that W already has.
    #[test]
    fn a_folder_id_naming_an_existing_folder_is_kept() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let destination = destination_workspace();
        query_manager
            .with_tx(|tx| {
                tx.upsert_workspace(&destination, &UpdateSource::Import)?;
                tx.upsert_folder(
                    &Folder {
                        id: "fl_existing".into(),
                        workspace_id: destination.id.clone(),
                        name: "Existing".into(),
                        ..Default::default()
                    },
                    &UpdateSource::Import,
                )
            })
            .expect("seed destination");

        let request = |id: &str, folder_id: &str| HttpRequest {
            id: id.into(),
            model: "http_request".into(),
            workspace_id: destination.id.clone(),
            folder_id: Some(folder_id.into()),
            name: id.into(),
            ..Default::default()
        };
        let resources = ImportResources {
            http_requests: vec![
                request("rq_into_existing", "fl_existing"),
                request("rq_dangling", "fl_missing"),
            ],
            ..Default::default()
        };
        let plan = plan_yaak(&query_manager, into_existing(&destination.id), resources);
        let folder_of = |name: &str| {
            plan.resources.http_requests.iter().find(|r| r.name == name).unwrap().folder_id.clone()
        };
        assert_eq!(folder_of("rq_into_existing").as_deref(), Some("fl_existing"));
        assert_eq!(
            folder_of("rq_dangling"),
            None,
            "an unknown folder still falls back to the root"
        );
        commit_import_plan(&query_manager, plan).expect("commit");
        let stored = query_manager.connect().get_http_request("rq_into_existing").expect("stored");
        assert_eq!(stored.folder_id.as_deref(), Some("fl_existing"));
    }

    /// QA sweep bug 3: `yaak export e.json <W>`, edit the file, then
    /// `yaak import e.json --workspace-id <W>`.
    #[test]
    fn importing_a_yaak_export_into_its_own_workspace_updates_in_place() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let workspace_id = "wk_ownexport1".to_string();
        let exported = query_manager
            .with_tx(|tx| {
                let source = &UpdateSource::Background;
                let workspace = tx.upsert_workspace(
                    &Workspace {
                        id: workspace_id.clone(),
                        name: "Own".into(),
                        ..Default::default()
                    },
                    source,
                )?;
                let base = tx.ensure_base_environment(&workspace.id)?;
                let staging = tx.upsert_environment(
                    &Environment {
                        workspace_id: workspace.id.clone(),
                        name: "Staging".into(),
                        parent_model: "environment".into(),
                        ..Default::default()
                    },
                    source,
                )?;
                let folder = tx.upsert_folder(
                    &Folder {
                        workspace_id: workspace.id.clone(),
                        name: "Folder".into(),
                        ..Default::default()
                    },
                    source,
                )?;
                let request = tx.upsert_http_request(
                    &HttpRequest {
                        workspace_id: workspace.id.clone(),
                        folder_id: Some(folder.id.clone()),
                        name: "Request".into(),
                        url: "https://example.com/v1".into(),
                        ..Default::default()
                    },
                    source,
                )?;
                Ok::<_, yaak_models::error::Error>(ImportResources {
                    workspaces: vec![workspace],
                    environments: vec![base, staging],
                    folders: vec![folder],
                    http_requests: vec![request],
                    ..Default::default()
                })
            })
            .expect("seed workspace");

        let mut edited = exported.clone();
        edited.http_requests[0].url = "https://example.com/v2".into();
        edited.environments[0].variables = vec![EnvironmentVariable {
            enabled: true,
            name: "host".into(),
            value: "example.com".into(),
            id: None,
        }];

        let plan = plan_yaak(&query_manager, into_existing(&workspace_id), edited);
        assert!(
            plan.items.iter().all(|i| i.action != ImportPlanAction::Create),
            "nothing in the workspace's own export is new: {:?}",
            plan.items
        );
        commit_import_plan(&query_manager, plan).expect("commit");

        let db = query_manager.connect();
        let requests = db.list_http_requests(&workspace_id).expect("list requests");
        assert_eq!(requests.len(), 1, "no copies: {requests:?}");
        assert_eq!(requests[0].id, exported.http_requests[0].id);
        assert_eq!(requests[0].url, "https://example.com/v2");
        assert_eq!(db.list_folders(&workspace_id).expect("list folders").len(), 1);

        let environments = db.list_environments(&workspace_id).expect("list environments");
        assert_eq!(environments.len(), 2, "no second base or Imported copies: {environments:?}");
        assert!(environments.iter().all(|e| !e.name.contains("(Imported)")), "{environments:?}");
        let base = db.get_base_environment(&workspace_id).expect("one base environment");
        assert_eq!(base.id, exported.environments[0].id);
        assert_eq!(base.variables.len(), 1);
    }

    /// QA sweep bug 7: `yaak import ci-export.json` into a fresh `--data-dir`, then the same
    /// file again next to the copy it made.
    #[test]
    fn a_yaak_export_keeps_its_ids_where_they_are_free() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let plan = plan_yaak(&query_manager, ImportDestination::NewWorkspace, imported_resources());
        let ids = |plan: &ImportPlan| {
            let r = &plan.resources;
            r.workspaces
                .iter()
                .map(|v| v.id.clone())
                .chain(r.environments.iter().map(|v| v.id.clone()))
                .chain(r.folders.iter().map(|v| v.id.clone()))
                .chain(r.http_requests.iter().map(|v| v.id.clone()))
                .collect::<BTreeSet<_>>()
        };
        let source_ids = BTreeSet::from(
            [
                "wk_source",
                "ev_source_base",
                "fl_source",
                "rq_root",
                "rq_nested",
            ]
            .map(String::from),
        );
        assert_eq!(ids(&plan), source_ids);
        assert!(plan.warnings.iter().all(|w| w.title != "New IDs assigned"), "{:?}", plan.warnings);
        commit_import_plan(&query_manager, plan).expect("commit");
        let nested = query_manager.connect().get_http_request("rq_nested").expect("kept ID");
        assert_eq!(nested.folder_id.as_deref(), Some("fl_source"));

        // The IDs now belong to another workspace, so a second copy gets fresh ones
        let again =
            plan_yaak(&query_manager, ImportDestination::NewWorkspace, imported_resources());
        assert!(ids(&again).is_disjoint(&source_ids), "{:?}", ids(&again));
        let warning = again.warnings.iter().find(|w| w.title == "New IDs assigned").expect("warns");
        assert_eq!(
            warning.detail,
            "5 resources already exist in Imported, so the imported copies get new IDs"
        );

        // Other importers' IDs are placeholders and are never kept
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let other = plan_import_resources(
            &query_manager,
            "OpenAPI".to_string(),
            ImportDestination::NewWorkspace,
            imported_resources(),
            None,
            None,
        )
        .expect("plan");
        assert!(ids(&other).is_disjoint(&source_ids));
    }

    /// Keeping IDs must not let an import put a folder inside itself: neither when the import
    /// goes into a folder the document also contains, nor when the document's parents and the
    /// destination's form a loop.
    #[test]
    fn kept_folder_ids_never_form_a_cycle() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let destination = destination_workspace();
        let folder = |id: &str, parent: Option<&str>| Folder {
            id: id.into(),
            model: "folder".into(),
            workspace_id: destination.id.clone(),
            name: id.into(),
            folder_id: parent.map(String::from),
            ..Default::default()
        };
        query_manager
            .with_tx(|tx| {
                tx.upsert_workspace(&destination, &UpdateSource::Import)?;
                tx.upsert_folder(&folder("fl_outer", None), &UpdateSource::Import)?;
                tx.upsert_folder(&folder("fl_inner", Some("fl_outer")), &UpdateSource::Import)
            })
            .expect("seed destination");

        // Into fl_outer, with fl_outer itself in the document
        let resources =
            ImportResources { folders: vec![folder("fl_outer", None)], ..Default::default() };
        let plan = plan_yaak(
            &query_manager,
            ImportDestination::ExistingWorkspace {
                workspace_id: destination.id.clone(),
                folder_id: Some("fl_outer".into()),
            },
            resources,
        );
        let planned = &plan.resources.folders[0];
        assert_ne!(planned.id, "fl_outer");
        assert_eq!(planned.folder_id.as_deref(), Some("fl_outer"));

        // The document puts fl_outer under fl_inner, which the destination keeps in fl_outer
        let resources = ImportResources {
            folders: vec![folder("fl_outer", Some("fl_inner"))],
            ..Default::default()
        };
        let plan = plan_yaak(&query_manager, into_existing(&destination.id), resources);
        let planned = &plan.resources.folders[0];
        assert_eq!(planned.id, "fl_outer");
        assert_eq!(planned.folder_id, None, "the loop is broken at the top level");
        assert!(plan.warnings.iter().any(|w| w.title == "Folder moved to the top level"));
        commit_import_plan(&query_manager, plan).expect("commit");
    }

    /// The preview can apply one folder's move and not another's, so the commit checks the moves
    /// it actually makes.
    #[test]
    fn a_selection_that_would_loop_folders_is_refused() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let destination = destination_workspace();
        let folder = |id: &str, parent: Option<&str>| Folder {
            id: id.into(),
            model: "folder".into(),
            workspace_id: destination.id.clone(),
            name: id.into(),
            folder_id: parent.map(String::from),
            ..Default::default()
        };
        query_manager
            .with_tx(|tx| {
                tx.upsert_workspace(&destination, &UpdateSource::Import)?;
                tx.upsert_folder(&folder("fl_a", None), &UpdateSource::Import)?;
                tx.upsert_folder(&folder("fl_b", Some("fl_a")), &UpdateSource::Import)
            })
            .expect("seed destination");

        let resources = ImportResources {
            folders: vec![folder("fl_a", Some("fl_b")), folder("fl_b", None)],
            ..Default::default()
        };
        let mut plan = plan_yaak(&query_manager, into_existing(&destination.id), resources);
        select(&mut plan, "fl_b", false);
        let error = commit_import_plan(&query_manager, plan).expect_err("refused");
        assert!(error.to_string().contains("would put the folder fl_a inside itself"), "{error}");
        let stored = query_manager.connect().get_folder("fl_a").expect("unchanged");
        assert_eq!(stored.folder_id, None);
    }

    /// Re-importing an export of a copy into that copy, from the file the copy was first
    /// imported from: the linked source's old key and the document's ID name the same request,
    /// and the stale removal offer must not cancel its update.
    #[test]
    fn an_id_match_is_not_cancelled_by_a_stale_removal_offer() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let original = Workspace {
            id: "wk_original".into(),
            model: "workspace".into(),
            name: "Original".into(),
            ..Default::default()
        };
        let request = HttpRequest {
            id: "rq_original".into(),
            model: "http_request".into(),
            workspace_id: original.id.clone(),
            name: "Request".into(),
            url: "https://example.com/v1".into(),
            ..Default::default()
        };
        query_manager
            .with_tx(|tx| {
                tx.upsert_workspace(&original, &UpdateSource::Import)?;
                tx.upsert_http_request(&request, &UpdateSource::Import)
            })
            .expect("seed original");
        let origin = || ImportOrigin { origin: "/export.json".into(), label: "export.json".into() };
        let keys = |ids: &[&str]| {
            Some(ids.iter().map(|id| (id.to_string(), id.to_string())).collect::<BTreeMap<_, _>>())
        };

        let copy = plan_import_resources(
            &query_manager,
            "Yaak".into(),
            ImportDestination::NewWorkspace,
            ImportResources {
                workspaces: vec![original.clone()],
                http_requests: vec![request.clone()],
                ..Default::default()
            },
            keys(&["wk_original", "rq_original"]),
            Some(origin()),
        )
        .expect("plan copy");
        let copy = commit_import_plan(&query_manager, copy).expect("commit copy");
        let (copy_workspace, copy_request) = (&copy.workspaces[0], &copy.http_requests[0]);
        assert_ne!(copy_request.id, request.id);

        let plan = plan_import_resources(
            &query_manager,
            "Yaak".into(),
            into_existing(&copy_workspace.id),
            ImportResources {
                workspaces: vec![copy_workspace.clone()],
                http_requests: vec![HttpRequest {
                    url: "https://example.com/v2".into(),
                    ..copy_request.clone()
                }],
                ..Default::default()
            },
            keys(&[&copy_workspace.id, &copy_request.id]),
            Some(origin()),
        )
        .expect("plan re-import");
        assert!(
            plan.items.iter().all(|i| i.action != ImportPlanAction::Delete),
            "{:?}",
            plan.items
        );
        commit_import_plan(&query_manager, plan).expect("commit re-import");
        let stored = query_manager.connect().get_http_request(&copy_request.id).expect("stored");
        assert_eq!(stored.url, "https://example.com/v2");
    }

    /// A Yaak export's sort priorities are the user's sidebar order, so changing only that is
    /// an update, not an unchanged resource.
    #[test]
    fn a_sort_priority_change_in_a_yaak_export_is_applied() {
        let (query_manager, _blob_manager, _rx) =
            yaak_models::init_in_memory().expect("initialize database");
        let destination = destination_workspace();
        let request = HttpRequest {
            id: "rq_ordered".into(),
            model: "http_request".into(),
            workspace_id: destination.id.clone(),
            name: "Ordered".into(),
            sort_priority: 1.0,
            ..Default::default()
        };
        query_manager
            .with_tx(|tx| {
                tx.upsert_workspace(&destination, &UpdateSource::Import)?;
                tx.upsert_http_request(&request, &UpdateSource::Import)
            })
            .expect("seed destination");

        // The first import matches by ID; the second goes through the import source the first
        // one linked, and is compared against the hashes it recorded.
        for (round, priority) in [(1, 42.0), (2, 7.0)] {
            let resources = ImportResources {
                http_requests: vec![HttpRequest { sort_priority: priority, ..request.clone() }],
                ..Default::default()
            };
            let plan = plan_yaak(&query_manager, into_existing(&destination.id), resources);
            if round == 2 {
                let db = query_manager.connect();
                assert_eq!(db.list_import_sources(&destination.id).expect("sources").len(), 1);
            }
            let item = item_by_name(&plan, "Ordered");
            assert_eq!(item.action, ImportPlanAction::Update, "round {round}");
            assert_eq!(item.changed_fields, ["sortPriority"], "round {round}");
            commit_import_plan(&query_manager, plan).expect("commit");
            let stored = query_manager.connect().get_http_request("rq_ordered").expect("stored");
            assert_eq!(stored.sort_priority, priority, "round {round}");
        }
    }
}
