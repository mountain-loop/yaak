// @vitest-environment happy-dom
import type { Folder, HttpRequest, Workspace } from "@yaakapp-internal/models";
import { EditorHostProvider } from "@yaakapp-internal/ui";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, test, vi } from "vite-plus/test";
import { inheritedQueryParameters } from "../lib/inheritedQueryParameters";
import { UrlParametersEditor } from "./UrlParameterEditor";

vi.mock("@yaakapp-internal/platform", () => ({ platform: { osType: () => "macos" } }));
const patch = vi.hoisted(() => vi.fn());
vi.mock("@yaakapp-internal/models", () => ({ patchModelById: patch }));

test("settings and request editors keep inherited groups separate from editable rows", async () => {
  const workspace = {
    id: "wk_test",
    model: "workspace",
    name: "Shared",
    urlParameters: [{ name: "client", value: "${[ client ]}" }],
  } as Workspace;
  const folder = {
    id: "fl_test",
    model: "folder",
    name: "Catalog",
    urlParameters: [
      { name: "tag", value: "first" },
      { name: "tag", value: "second" },
    ],
  } as Folder;
  const request = {
    id: "rq_test",
    model: "http_request",
    urlParameters: [{ name: "page", value: "2" }],
  } as HttpRequest;
  const host = document.createElement("div");
  const root = createRoot(host);
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const render = async (
    model: Workspace | Folder | HttpRequest,
    parents: (Workspace | Folder)[],
  ) => {
    await act(async () =>
      root.render(
        <EditorHostProvider
          value={{ Input: ({ defaultValue }) => <input defaultValue={defaultValue ?? ""} /> }}
        >
          <UrlParametersEditor
            model={model}
            inherited={inheritedQueryParameters(parents, model.urlParameters)}
            pairs={model.urlParameters}
            stateKey={model.id}
            forceUpdateKey={model.id}
            onChange={vi.fn()}
          />
        </EditorHostProvider>,
      ),
    );
  };
  try {
    await render(workspace, []);
    expect(host.querySelector("details")).toBeNull();
    expect(host.querySelector('input[value="client"]')).toBeTruthy();
    await render(folder, [workspace]);
    expect(host.textContent).toContain("Workspace · Shared");
    await render(request, [folder, workspace]);
    expect(host.textContent).toContain("Folder · Catalog");
    expect(host.textContent).toContain("second");
    expect(host.querySelector('input[value="tag"]')).toBeNull();
    for (const action of ["Override", "Disable"]) {
      const buttons = [...host.querySelectorAll("button")].filter((b) => b.textContent === action);
      expect(buttons).toHaveLength(2);
      await act(async () => buttons[1]?.click());
      const [type, id, update] = patch.mock.lastCall!;
      expect([type, id]).toEqual(["http_request", "rq_test"]);
      expect(update(request).urlParameters).toEqual([
        ...request.urlParameters,
        { name: "tag", value: "", enabled: action === "Override", id: expect.any(String) },
      ]);
    }
    expect(folder.urlParameters).toHaveLength(2);
  } finally {
    await act(async () => root.unmount());
    vi.unstubAllGlobals();
  }
});
