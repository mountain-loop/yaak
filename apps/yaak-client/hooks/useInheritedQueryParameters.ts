import type {
  Folder,
  GrpcRequest,
  HttpRequest,
  WebsocketRequest,
  Workspace,
} from "@yaakapp-internal/models";
import { parseTemplate } from "@yaakapp-internal/templates";
import { useMemo } from "react";
import { inheritedQueryParameters, queryNameResolver } from "../lib/inheritedQueryParameters";
import { useActiveEnvironment } from "./useActiveEnvironment";
import { useEnvironmentsBreakdown } from "./useEnvironmentsBreakdown";

export function useInheritedQueryParameters(
  model: HttpRequest | WebsocketRequest | Folder | null,
  ancestors: (Folder | Workspace)[],
) {
  const resolveName = useInheritedNameResolver(model, ancestors);
  return useMemo(() => {
    if (!model || !ancestors.some((a) => a.urlParameters?.length)) return [];
    return inheritedQueryParameters(
      ancestors,
      model.urlParameters ?? [],
      "url" in model ? model.url : "",
      resolveName,
    );
  }, [ancestors, model, resolveName]);
}

export function useInheritedNameResolver(
  model: Folder | Workspace | HttpRequest | WebsocketRequest | GrpcRequest | null,
  ancestors: (Folder | Workspace)[],
) {
  const active = useActiveEnvironment();
  const { baseEnvironment, folderEnvironments } = useEnvironmentsBreakdown();
  return useMemo(() => {
    // Match the sender's variable precedence. Folder settings can be open
    // while the active request belongs to a different folder.
    const chain = [baseEnvironment, active];
    const scopes = ancestors.toReversed();
    if (model?.model === "folder") scopes.push(model);
    for (const parent of scopes) {
      if (parent.model !== "folder") continue;
      const env = folderEnvironments
        .filter((e) => e.parentId === parent.id)
        .sort((a, b) => b.updatedAt.localeCompare(a.updatedAt))[0];
      if (env) chain.push(env);
    }
    const variables = new Map<string, string>();
    for (const env of chain) {
      for (const v of env?.variables ?? []) {
        if (v.enabled !== false) variables.set(v.name, v.value);
      }
    }
    return queryNameResolver(variables, parseTemplate);
  }, [active, ancestors, baseEnvironment, folderEnvironments, model]);
}
