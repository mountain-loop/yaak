import type {
  Folder,
  GrpcRequest,
  HttpRequest,
  HttpRequestHeader,
  WebsocketRequest,
  Workspace,
} from "@yaakapp-internal/models";
import { patchModelById } from "@yaakapp-internal/models";
import { useMemo } from "react";
import { defaultHeaders } from "../lib/defaultHeaders";
import { inheritedRows } from "../lib/inheritedQueryParameters";
import { useInheritedNameResolver } from "./useInheritedQueryParameters";
import { useModelAncestors } from "./useModelAncestors";

export type HeaderModel = HttpRequest | GrpcRequest | WebsocketRequest | Folder | Workspace;

function localHeaders(model: HeaderModel) {
  return model.model === "grpc_request" ? model.metadata : model.headers;
}

export function useInheritedHeaders(model: HeaderModel | null) {
  const ancestors = useModelAncestors(model);
  const resolve = useInheritedNameResolver(model, ancestors);
  return useMemo(() => {
    if (!model) return undefined;
    const resolveName = (name: string) => resolve(name)?.toLowerCase() ?? null;
    const claims = (local: HttpRequestHeader[]) => new Set(local.map((p) => resolveName(p.name)));
    const layers = [
      ...ancestors.map((parent) => ({
        label: (parent.model === "folder" ? "Folder" : "Workspace") + " · " + parent.name,
        headers: parent.headers,
      })),
      { label: "Defaults", headers: defaultHeaders },
    ];
    const rows = inheritedRows(
      layers,
      (layer) => layer.headers,
      claims(localHeaders(model)),
      resolveName,
    );
    return {
      rows,
      resolveName,
      override(pair: HttpRequestHeader, enabled: boolean, id: string) {
        // Read through the pending patch, including edits still being debounced.
        return patchModelById(model.model, model.id, (current) => {
          const local = localHeaders(current);
          const name = resolveName(pair.name);
          const claimed = claims(local);
          if (!name || claimed.has(null) || claimed.has(name)) return current;
          const headers = [...local, { name: pair.name, value: "", enabled, id }];
          return current.model === "grpc_request"
            ? { ...current, metadata: headers }
            : { ...current, headers };
        });
      },
    };
  }, [ancestors, model, resolve]);
}
