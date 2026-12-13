import { generateId } from "@yaakapp-internal/lib/generateId";
import { useEffect, useRef, useState } from "react";
import { acceptLanguages } from "../../lib/data/acceptLanguages";
import { cacheControlDirectives } from "../../lib/data/cacheControl";
import { charsets } from "../../lib/data/charsets";
import { connections } from "../../lib/data/connections";
import { encodings } from "../../lib/data/encodings";
import type { HeaderValuePreset } from "../../lib/data/headerValuePresets";
import { headerNames } from "../../lib/data/headerNames";
import { mimeTypes } from "../../lib/data/mimetypes";
import { userAgents } from "../../lib/data/userAgents";
import { validateHttpHeader } from "../../lib/validateHttpHeader";
import type { GenericCompletion, GenericCompletionConfig, HostInputProps } from "../EditorHost";
import type { Pair, PairEditorProps } from "../pairs/PairEditor";
import { PairOrBulkEditor } from "../pairs/PairOrBulkEditor";
import { InheritedPairRows } from "./InheritedPairRows";
import type { HttpPairView } from "./types";

export type HeadersEditorInherited = {
  rows: {
    pair: HttpPairView;
    source: { label: string };
    action: "override" | "dynamic" | null;
  }[];
  resolveName: (name: string) => string | null;
  override: (pair: HttpPairView, enabled: boolean, id: string) => Promise<string>;
};

type Props = {
  forceUpdateKey: string;
  headers: HttpPairView[];
  inheritedHeaders?: HeadersEditorInherited;
  inheritedHeadersLabel?: string;
  stateKey: string;
  onChange?: PairEditorProps["onChange"];
  /** Show the headers without a way to change them */
  readOnly?: boolean;
  label?: string;
};

export function HeadersEditor({
  stateKey,
  headers,
  inheritedHeaders,
  inheritedHeadersLabel = "Inherited",
  onChange = ignoreChange,
  readOnly,
  forceUpdateKey,
}: Props) {
  const rows = inheritedHeaders?.rows ?? [];
  // Reset the form or bulk editor only after the new row reaches the model.
  const pending = useRef<string | null>(null);
  const [overrideKey, setOverrideKey] = useState("");
  useEffect(() => {
    const id = pending.current;
    if (id && headers.some((h) => h.id === id)) {
      pending.current = null;
      setOverrideKey(id);
    }
  }, [headers]);

  function override(pair: HttpPairView, enabled: boolean) {
    const id = generateId();
    pending.current = id;
    return inheritedHeaders?.override(pair, enabled, id);
  }

  const headerType = (pair: Pair) => {
    const resolved = inheritedHeaders ? inheritedHeaders.resolveName(pair.name) : pair.name;
    return resolved == null || valueType(pair) === "password"
      ? "password"
      : valueType({ ...pair, name: resolved });
  };
  return (
    <div
      className={
        rows.length > 0
          ? "@container w-full h-full grid grid-rows-[auto_minmax(0,1fr)] gap-y-1.5"
          : "@container w-full h-full"
      }
    >
      <InheritedPairRows
        label={inheritedHeadersLabel}
        rows={rows}
        sourceLabel={({ source }) => source.label}
        maskValue={(pair) => headerType(pair) === "password"}
        onOverride={readOnly ? undefined : ({ pair }, enabled) => override(pair, enabled)}
      />
      <PairOrBulkEditor
        forceUpdateKey={forceUpdateKey + overrideKey}
        nameAutocomplete={nameAutocomplete}
        nameAutocompleteFunctions
        nameAutocompleteVariables
        namePlaceholder="Header-Name"
        nameValidate={validateHttpHeader}
        onChange={onChange}
        pairs={headers}
        readOnly={readOnly}
        preferenceName="headers"
        stateKey={stateKey}
        valueType={headerType}
        valueAutocomplete={valueAutocomplete}
        valueAutocompleteFunctions
        valueAutocompleteVariables
      />
    </div>
  );
}

const MIN_MATCH = 3;

const headerOptionsMap: Record<string, HeaderValuePreset[]> = {
  "content-type": mimeTypes,
  accept: ["*/*", ...mimeTypes],
  "accept-encoding": encodings,
  "content-encoding": encodings,
  connection: connections,
  "accept-charset": charsets,
  "accept-language": acceptLanguages,
  "cache-control": cacheControlDirectives,
  "user-agent": userAgents,
  pragma: ["no-cache"],
  te: ["trailers", "compress", "deflate", "gzip"],
  dnt: ["1", "0"],
  "upgrade-insecure-requests": ["1"],
  "x-requested-with": ["XMLHttpRequest"],
};

function ignoreChange() {}

const valueType = (pair: Pair): HostInputProps["type"] => {
  const name = pair.name.toLowerCase().trim();
  if (
    name.includes("authorization") ||
    name.includes("api-key") ||
    name.includes("access-token") ||
    name.includes("auth") ||
    name.includes("secret") ||
    name.includes("token") ||
    name === "cookie" ||
    name === "set-cookie"
  ) {
    return "password";
  }
  return "text";
};

const valueAutocomplete = (headerName: string): GenericCompletionConfig | undefined => {
  const name = headerName.toLowerCase().trim();
  const options: GenericCompletion[] =
    headerOptionsMap[name]?.map((o) =>
      typeof o === "string"
        ? {
            label: o,
            type: "constant",
            boost: 1, // Put above other completions
          }
        : {
            // Show the short label but insert the full value (e.g. User-Agent)
            label: o.label,
            apply: o.value,
            type: "constant",
            boost: 1,
          },
    ) ?? [];
  return { minMatch: MIN_MATCH, options };
};

const nameAutocomplete: PairEditorProps["nameAutocomplete"] = {
  minMatch: MIN_MATCH,
  options: headerNames.map((t) =>
    typeof t === "string"
      ? {
          label: t,
          type: "constant",
          boost: 1, // Put above other completions
        }
      : {
          ...t,
          boost: 1, // Put above other completions
        },
  ),
};
