// @vitest-environment happy-dom
import {
  type HttpRequest,
  type ModelPayload,
  type UpdateSource,
  httpRequestsAtom,
  initModelStore,
} from "@yaakapp-internal/models";
import { CodeEditor } from "@yaakapp-internal/ui/editor";
import { Provider, useAtomValue } from "jotai";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, test, vi } from "vite-plus/test";
import { jotaiStore } from "../lib/jotai";
import { useRequestUpdateKey } from "./useRequestUpdateKey";

const listeners = vi.hoisted(() => new Set<(batch: ModelPayload[]) => void>());
// The editor barrel also exports the query language, which fetches WASM on import.
vi.mock("@yaakapp-internal/query", () => ({}));
vi.mock("@yaakapp-internal/platform", () => ({
  platform: {
    window: { label: "main" },
    listen(event: string, listener: (batch: ModelPayload[]) => void) {
      if (event === "model_writes") listeners.add(listener);
    },
  },
}));

function RequestEditor() {
  const [request] = useAtomValue(httpRequestsAtom);
  const key = useRequestUpdateKey(request!.id);
  return (
    <CodeEditor
      singleLine
      stateKey={request!.id}
      defaultValue={request!.url}
      forceUpdateKey={key}
    />
  );
}

test("CLI and MCP events refresh the open request editor", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  initModelStore(jotaiStore);
  const host = document.createElement("div");
  const root = createRoot(host);
  const write = (updateSource: UpdateSource, url: string) => {
    const model = { model: "http_request", id: "rq_test", url } as HttpRequest;
    for (const listener of listeners) {
      listener([{ model, updateSource, change: { type: "upsert", created: false } }]);
    }
  };
  const editor = () => host.querySelector(".cm-content");
  try {
    write({ type: "window", label: "main" }, "/initial");
    await act(async () =>
      root.render(
        <Provider store={jotaiStore}>
          <RequestEditor />
        </Provider>,
      ),
    );
    expect(editor()?.textContent).toBe("/initial");
    for (const type of ["cli", "mcp"] as const) {
      const previous = editor();
      await act(async () => write({ type }, "/" + type));
      expect(editor()).not.toBe(previous);
      expect(editor()?.textContent).toBe("/" + type);
    }
  } finally {
    await act(async () => root.unmount());
    vi.unstubAllGlobals();
  }
});
