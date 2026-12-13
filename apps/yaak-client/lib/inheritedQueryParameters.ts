import type { Folder, HttpUrlParameter, Workspace } from "@yaakapp-internal/models";
import type { Tokens } from "@yaakapp-internal/templates";
import { extractPathPlaceholders } from "./pathPlaceholders";

type ResolveName = (text: string) => string | null;

// Use the template parser, never the renderer. Rendering a function (including
// one inside a variable) can run a plugin or prompt the user.
export function queryNameResolver(
  variables: ReadonlyMap<string, string>,
  parse: (text: string) => Tokens,
): ResolveName {
  return (text) => {
    // Bound work for recursive variables, including branching cycles.
    let remaining = 100;
    function expand(input: string): string | null {
      if (--remaining < 0) return null;
      if (!input.includes("${[")) return input;
      let result = "";
      for (const token of parse(input).tokens) {
        if (token.type === "raw") result += token.text;
        if (token.type !== "tag") continue;
        const val = token.val;
        if (val.type === "fn") return null;
        if (val.type === "bool") result += String(val.value);
        if (val.type === "var" || val.type === "str") {
          const value = val.type === "var" ? variables.get(val.name) : val.text;
          if (value == null) return null;
          const nested = expand(value);
          if (nested == null) return null;
          result += nested;
        }
      }
      return result;
    }
    try {
      return expand(text);
    } catch {
      // A template may be incomplete while typing.
      return null;
    }
  };
}

export type InheritedParameter = {
  pair: HttpUrlParameter;
  source: Folder | Workspace;
  action: "override" | "dynamic" | null;
  resolveName: ResolveName;
};

function localNames(local: HttpUrlParameter[], url: string, resolveName: ResolveName) {
  const names = new Set(local.map((p) => resolveName(p.name)));
  const resolvedUrl = resolveName(url);
  if (resolvedUrl == null) names.add(null);
  const target = resolvedUrl ?? url;
  for (const name of extractPathPlaceholders(target)) names.add(name);
  const query = target.split("#")[0]?.match(/\?(.*)/s)?.[1];
  if (query) {
    for (const name of new URLSearchParams(query).keys()) names.add(name);
  }
  return names;
}

// The editor may have pending local changes when the action is clicked.
export function canOverrideQueryParameter(
  { pair, resolveName }: InheritedParameter,
  local: HttpUrlParameter[],
  url: string,
) {
  const name = resolveName(pair.name);
  const claimed = localNames(local, url, resolveName);
  return !!name && !claimed.has(null) && !claimed.has(name);
}

const literal: ResolveName = (name) => name;

// Ancestors arrive nearest first. Claim names after each layer, including disabled
// rows, so repeated values from a single source stay together.
export function inheritedQueryParameters(
  ancestors: (Folder | Workspace)[],
  local: HttpUrlParameter[],
  url = "",
  resolveName: ResolveName = literal,
): InheritedParameter[] {
  const claimed = localNames(local, url, resolveName);
  return inheritedRows(ancestors, (source) => source.urlParameters ?? [], claimed, resolveName);
}

export function inheritedRows<S, P extends { name: string; enabled?: boolean }>(
  ancestors: S[],
  pairs: (source: S) => P[],
  claimed: Set<string | null>,
  resolveName: ResolveName,
) {
  const layers = ancestors.map((source) => {
    const names = new Set<string>();
    const seen = new Set<string>();
    const rows: {
      pair: P;
      source: S;
      action: InheritedParameter["action"];
      resolveName: ResolveName;
    }[] = [];
    for (const pair of pairs(source)) {
      const name = resolveName(pair.name);
      if (name === "" || (name != null && claimed.has(name))) continue;
      if (name != null) names.add(name);
      if (pair.enabled === false) continue;
      const action =
        name == null || claimed.has(null) ? "dynamic" : seen.has(name) ? null : "override";
      if (name != null) seen.add(name);
      rows.push({ pair, source, action, resolveName });
    }
    for (const name of names) claimed.add(name);
    return rows;
  });
  return layers.reverse().flat();
}
