import type { Folder, HttpUrlParameter, Workspace } from "@yaakapp-internal/models";
import { extractPathPlaceholders } from "./pathPlaceholders";

export type InheritedParameter = {
  pair: HttpUrlParameter;
  source: Folder | Workspace;
  first: boolean;
};

// Ancestors arrive nearest first. Claim names after each layer, including disabled
// rows, so repeated values from a single source stay together.
export function inheritedQueryParameters(
  ancestors: (Folder | Workspace)[],
  local: HttpUrlParameter[],
  url = "",
): InheritedParameter[] {
  const claimed = new Set([...local.map((p) => p.name), ...extractPathPlaceholders(url)]);
  const query = url.split("#")[0]?.match(/\?(.*)/s)?.[1];
  if (query) {
    for (const name of new URLSearchParams(query).keys()) claimed.add(name);
  }
  const layers = ancestors.map((source) => {
    const pairs = source.urlParameters ?? [];
    const seen = new Set<string>();
    const rows = pairs
      .filter((p) => p.name && p.enabled !== false && !claimed.has(p.name))
      .map((pair) => {
        const first = !seen.has(pair.name);
        seen.add(pair.name);
        return { pair, source, first };
      });
    for (const p of pairs) claimed.add(p.name);
    return rows;
  });
  return layers.reverse().flat();
}
