import { generateId } from "@yaakapp-internal/lib/generateId";
import type { Folder, HttpRequest, WebsocketRequest, Workspace } from "@yaakapp-internal/models";
import { patchModelById } from "@yaakapp-internal/models";
import {
  InheritedPairRows,
  type EditablePair,
  type PairEditorHandle,
  type PairEditorProps,
  UrlParametersEditor as BaseUrlParametersEditor,
} from "@yaakapp-internal/ui";
import { useCallback, useEffect, useRef, useState } from "react";
import { useRequestEditor, useRequestEditorEvent } from "../hooks/useRequestEditor";
import {
  canOverrideQueryParameter,
  type InheritedParameter,
} from "../lib/inheritedQueryParameters";

type Props = {
  model: Workspace | Folder | HttpRequest | WebsocketRequest;
  inherited?: InheritedParameter[];
  forceUpdateKey: string;
  pairs: EditablePair[];
  stateKey: PairEditorProps["stateKey"];
  onChange: PairEditorProps["onChange"];
};

/** The shared parameters editor, wired to the request editor's focus events */
export function UrlParametersEditor({
  model,
  inherited = [],
  pairs,
  forceUpdateKey,
  onChange,
  stateKey,
}: Props) {
  const pairEditorRef = useRef<PairEditorHandle>(null);
  const handleInitPairEditorRef = useCallback((ref: PairEditorHandle) => {
    pairEditorRef.current = ref;
  }, []);

  const [{ urlParametersKey }] = useRequestEditor();
  // The model update can arrive after the write completes. Reset the form or
  // bulk editor only when its new local row is actually present.
  const pendingOverride = useRef<string | null>(null);
  const [overrideKey, setOverrideKey] = useState("");
  useEffect(() => {
    const id = pendingOverride.current;
    if (id && pairs.some((p) => p.id === id)) {
      pendingOverride.current = null;
      setOverrideKey(id);
    }
  }, [pairs]);

  async function override(row: InheritedParameter, enabled: boolean) {
    const id = generateId();
    pendingOverride.current = id;
    await patchModelById(model.model, model.id, (current) => {
      const local = current.urlParameters ?? [];
      if (!canOverrideQueryParameter(row, local, "url" in current ? current.url : ""))
        return current;
      const name = row.pair.name;
      return {
        ...current,
        urlParameters: [...local, { name, value: "", enabled, id }],
      };
    });
  }

  useRequestEditorEvent(
    "request_params.focus_value",
    (name) => {
      const pair = pairs.find((p) => p.name === name);
      if (pair?.id != null) {
        pairEditorRef.current?.focusValue(pair.id);
      } else {
        console.log(`Couldn't find pair to focus`, { name, pairs });
      }
    },
    [pairs],
  );

  return (
    <div
      className={
        inherited.length
          ? "@container h-full grid grid-rows-[auto_minmax(0,1fr)] gap-y-1.5"
          : "h-full"
      }
    >
      <InheritedPairRows
        rows={inherited}
        sourceLabel={({ source }) =>
          `${source.model === "workspace" ? "Workspace" : "Folder"} · ${source.name}`
        }
        onOverride={override}
      />
      <BaseUrlParametersEditor
        setRef={handleInitPairEditorRef}
        forceUpdateKey={forceUpdateKey + urlParametersKey + overrideKey}
        onChange={onChange}
        pairs={pairs}
        stateKey={stateKey}
      />
    </div>
  );
}
