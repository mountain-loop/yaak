/* oxlint-disable no-explicit-any */
import type { PartialImportResources } from "@yaakapp/api";
import {
  convertId,
  createSourceKeys,
  importAuthentication,
  importHeaders,
  importHttpBodyAndHeaders,
  isJSObject,
  type SourceKeys,
} from "./common";
import { convertTemplateSyntax } from "./templates";

export function convertInsomniaV4(parsed: any) {
  if (!Array.isArray(parsed.resources)) return null;

  const keys = createSourceKeys();
  const resources: PartialImportResources = {
    environments: [],
    folders: [],
    grpcRequests: [],
    httpRequests: [],
    websocketRequests: [],
    workspaces: [],
  };

  // Import workspaces
  const workspacesToImport = parsed.resources.filter(
    (r: any) => isJSObject(r) && r._type === "workspace",
  );
  const allEnvironments = parsed.resources.filter(
    (r: any) => isJSObject(r) && r._type === "environment",
  );

  for (const w of workspacesToImport) {
    resources.workspaces.push({
      id: keys.own(w._id),
      createdAt: w.created ? new Date(w.created).toISOString().replace("Z", "") : undefined,
      updatedAt: w.updated ? new Date(w.updated).toISOString().replace("Z", "") : undefined,
      model: "workspace",
      name: w.name,
      description: w.description || undefined,
    });
    // The resources are one flat list for every workspace in the export, so
    // keep this workspace's base environment and the ones nested below it,
    // wherever they appear in the list.
    const owners = new Set<string>([w._id]);
    for (let grew = true; grew;) {
      grew = false;
      for (const e of allEnvironments) {
        if (owners.has(e.parentId) && !owners.has(e._id)) {
          owners.add(e._id);
          grew = true;
        }
      }
    }
    const environmentsToImport = allEnvironments.filter((e: any) => owners.has(e._id));
    resources.environments.push(
      ...environmentsToImport.map((r: any) => importEnvironment(r, w._id, keys)),
    );

    const nextFolder = (parentId: string) => {
      const children = parsed.resources.filter((r: any) => r.parentId === parentId);
      for (const child of children) {
        if (!isJSObject(child)) continue;

        if (child._type === "request_group") {
          resources.folders.push(importFolder(child, w._id, keys));
          nextFolder(child._id);
        } else if (child._type === "request") {
          resources.httpRequests.push(importHttpRequest(child, w._id, keys));
        } else if (child._type === "grpc_request") {
          resources.grpcRequests.push(importGrpcRequest(child, w._id, keys));
        } else if (child._type === "websocket_request") {
          // The message is exported as a separate resource, parented to the request
          const payload = parsed.resources.find(
            (r: any) => r._type === "websocket_payload" && r.parentId === child._id,
          );
          resources.websocketRequests.push(importWebsocketRequest(child, payload, w._id, keys));
        }
      }
    };

    // Import folders
    nextFolder(w._id);
  }

  // Filter out any `null` values
  resources.httpRequests = resources.httpRequests.filter(Boolean);
  resources.grpcRequests = resources.grpcRequests.filter(Boolean);
  resources.websocketRequests = resources.websocketRequests.filter(Boolean);
  resources.environments = resources.environments.filter(Boolean);
  resources.workspaces = resources.workspaces.filter(Boolean);

  return {
    resources: convertTemplateSyntax(resources, new Set(resources.httpRequests.map((r) => r.id))),
    sourceKeys: keys.all(),
  };
}

function importHttpRequest(
  r: any,
  workspaceId: string,
  keys: SourceKeys,
): PartialImportResources["httpRequests"][0] {
  return {
    id: keys.own(r.meta?.id ?? r._id),
    createdAt: r.created ? new Date(r.created).toISOString().replace("Z", "") : undefined,
    updatedAt: r.modified ? new Date(r.modified).toISOString().replace("Z", "") : undefined,
    workspaceId: convertId(workspaceId),
    folderId: r.parentId === workspaceId ? null : convertId(r.parentId),
    model: "http_request",
    sortPriority: r.metaSortKey,
    name: r.name,
    description: r.description || undefined,
    url: r.url,
    urlParameters: (r.parameters ?? []).map((p: any) => ({
      enabled: !p.disabled,
      name: p.name ?? "",
      value: p.value ?? "",
    })),
    ...importHttpBodyAndHeaders(r),
    ...importAuthentication(r),
    method: r.method,
  };
}

function importGrpcRequest(
  r: any,
  workspaceId: string,
  keys: SourceKeys,
): PartialImportResources["grpcRequests"][0] {
  const parts = r.protoMethodName.split("/").filter((p: any) => p !== "");
  const service = parts[0] ?? null;
  const method = parts[1] ?? null;

  return {
    id: keys.own(r.meta?.id ?? r._id),
    createdAt: r.created ? new Date(r.created).toISOString().replace("Z", "") : undefined,
    updatedAt: r.modified ? new Date(r.modified).toISOString().replace("Z", "") : undefined,
    workspaceId: convertId(workspaceId),
    folderId: r.parentId === workspaceId ? null : convertId(r.parentId),
    model: "grpc_request",
    sortPriority: r.metaSortKey,
    name: r.name,
    description: r.description || undefined,
    url: r.url,
    service,
    method,
    message: r.body?.text ?? "",
    metadata: (r.metadata ?? [])
      .map((h: any) => ({
        enabled: !h.disabled,
        name: h.name ?? "",
        value: h.value ?? "",
      }))
      .filter(({ name, value }: any) => name !== "" || value !== ""),
  };
}

function importWebsocketRequest(
  r: any,
  payload: any,
  workspaceId: string,
  keys: SourceKeys,
): PartialImportResources["websocketRequests"][0] {
  return {
    id: keys.own(r.meta?.id ?? r._id),
    createdAt: r.created ? new Date(r.created).toISOString().replace("Z", "") : undefined,
    updatedAt: r.modified ? new Date(r.modified).toISOString().replace("Z", "") : undefined,
    workspaceId: convertId(workspaceId),
    folderId: r.parentId === workspaceId ? null : convertId(r.parentId),
    model: "websocket_request",
    sortPriority: r.metaSortKey,
    name: r.name,
    description: r.description || undefined,
    url: r.url,
    urlParameters: (r.parameters ?? []).map((p: any) => ({
      enabled: !p.disabled,
      name: p.name ?? "",
      value: p.value ?? "",
    })),
    message: payload?.value ?? "",
    ...importHeaders(r),
    ...importAuthentication(r),
  };
}

function importFolder(
  f: any,
  workspaceId: string,
  keys: SourceKeys,
): PartialImportResources["folders"][0] {
  return {
    id: keys.own(f._id),
    createdAt: f.created ? new Date(f.created).toISOString().replace("Z", "") : undefined,
    updatedAt: f.modified ? new Date(f.modified).toISOString().replace("Z", "") : undefined,
    folderId: f.parentId === workspaceId ? null : convertId(f.parentId),
    workspaceId: convertId(workspaceId),
    description: f.description || undefined,
    model: "folder",
    name: f.name,
    ...importAuthentication(f),
    ...importHeaders(f),
  };
}

function importEnvironment(
  e: any,
  workspaceId: string,
  keys: SourceKeys,
  isParentOg?: boolean,
): PartialImportResources["environments"][0] {
  const isParent = isParentOg ?? e.parentId === workspaceId;
  return {
    id: keys.own(e._id),
    createdAt: e.created ? new Date(e.created).toISOString().replace("Z", "") : undefined,
    updatedAt: e.modified ? new Date(e.modified).toISOString().replace("Z", "") : undefined,
    workspaceId: convertId(workspaceId),
    sortPriority: e.metaSortKey,
    parentModel: isParent ? "workspace" : "environment",
    parentId: null,
    model: "environment",
    name: e.name,
    variables: Object.entries(e.data).map(([name, value]) => ({
      enabled: true,
      name,
      value: String(value),
    })),
  };
}
