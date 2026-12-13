// @vitest-environment happy-dom
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
import type { Folder, HttpRequest, WebsocketRequest, Workspace } from "@yaakapp-internal/models";
import { EditorHostProvider } from "@yaakapp-internal/ui";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, test, vi } from "vite-plus/test";
import { useInheritedQueryParameters } from "../hooks/useInheritedQueryParameters";
import { inheritedQueryParameters } from "../lib/inheritedQueryParameters";
import { UrlParametersEditor } from "./UrlParameterEditor";

// Focus traps need layout, which happy-dom doesn't provide.
vi.mock("focus-trap-react", () => ({
  FocusTrap: ({ children }: { children: React.ReactNode }) => children,
}));

async function selectAction(host: HTMLElement, action: string, count: number) {
  const buttons = host.querySelectorAll<HTMLButtonElement>("details button[aria-haspopup]");
  expect(buttons).toHaveLength(count);
  const button = buttons[count - 1]!;
  expect(button.tabIndex).toBe(0);
  await act(async () => button.click());
  expect(button.getAttribute("aria-expanded")).toBe("true");
  const menu = document.querySelector('[role="menu"]');
  expect(menu?.textContent).toContain(action);
  const press = async (key: string) => {
    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key }));
    });
  };
  await press("ArrowDown");
  await vi.waitFor(() => expect(document.activeElement?.textContent).toBe("Override"));
  if (action === "Disable") {
    await press("ArrowDown");
    await vi.waitFor(() => expect(document.activeElement?.textContent).toBe("Disable"));
  }
  await press("Enter");
  expect(button.getAttribute("aria-expanded")).toBe("false");
}

vi.mock("@yaakapp-internal/platform", () => ({ platform: { osType: () => "macos" } }));
const patch = vi.hoisted(() => vi.fn());
vi.mock("@yaakapp-internal/models", () => ({ patchModelById: patch }));
vi.mock("@yaakapp-internal/templates", async () => {
  const base = pathToFileURL(
    resolve(import.meta.dirname, "../../../crates/yaak-templates/pkg") + "/",
  );
  const bindings = await import(new URL("yaak_templates_bg.js", base).href);
  const { instance } = await WebAssembly.instantiate(
    await readFile(new URL("yaak_templates_bg.wasm", base)),
    { "./yaak_templates_bg.js": bindings },
  );
  bindings.__wbg_set_wasm(instance.exports);
  (instance.exports.__wbindgen_start as () => void)();
  return { parseTemplate: bindings.parse_template };
});
const environment = vi.hoisted(() => ({ key: "tag" }));
vi.mock("../hooks/useActiveEnvironment", () => ({
  useActiveEnvironment: () => ({ variables: [{ name: "key", value: environment.key }] }),
}));
vi.mock("../hooks/useEnvironmentsBreakdown", () => ({
  useEnvironmentsBreakdown: () => ({
    baseEnvironment: {
      variables: [
        { name: "key", value: "base" },
        { name: "alias", value: "${[ key ]}" },
      ],
    },
    folderEnvironments: [{ parentId: "fl_test", variables: [{ name: "key", value: "tag" }] }],
  }),
}));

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
    model: Workspace | Folder | HttpRequest | WebsocketRequest,
    parents: (Workspace | Folder)[],
  ) => {
    await act(async () =>
      root.render(
        <EditorHostProvider
          value={{
            Input: ({ defaultValue, disabled, readOnly, autocompleteVariables }) => (
              <input
                disabled={disabled}
                readOnly={readOnly}
                data-templates={autocompleteVariables === true}
                defaultValue={defaultValue ?? ""}
              />
            ),
          }}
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
    expect(host.querySelector("details button")?.getAttribute("aria-label")).toContain(
      "Workspace · Shared",
    );
    expect(
      host.querySelector('details input[value="${[ client ]}"][data-templates="true"]'),
    ).toBeTruthy();
    await render(request, [folder, workspace]);
    expect(host.querySelector("summary")?.textContent).toContain("3");
    expect(host.querySelector("details")?.textContent).not.toContain("Disable");
    expect(host.querySelector("details [inert]")).toBeTruthy();
    expect(host.querySelector('details [title*="Folder · Catalog"]')).toBeTruthy();
    expect(host.querySelector('details input[value="second"]')).toBeTruthy();
    expect(host.querySelectorAll('input[value="tag"][disabled][readonly]')).toHaveLength(2);
    for (const action of ["Override", "Disable"]) {
      await selectAction(host, action, 2);
      const [type, id, update] = patch.mock.lastCall!;
      expect([type, id]).toEqual(["http_request", "rq_test"]);
      const updated = update(request);
      expect(updated.urlParameters).toEqual([
        ...request.urlParameters,
        { name: "tag", value: "", enabled: action === "Override", id: expect.any(String) },
      ]);
      await render(updated, [folder, workspace]);
      expect(host.querySelector("summary")?.textContent).toContain("1");
      await render(request, [folder, workspace]);
      expect(host.querySelector("summary")?.textContent).toContain("3");
    }
    expect(folder.urlParameters).toHaveLength(2);
    const socket = {
      model: "websocket_request",
      id: "ws_test",
      urlParameters: request.urlParameters,
    } as WebsocketRequest;
    await render(socket, [workspace]);
    await selectAction(host, "Disable", 1);
    const [type, id, update] = patch.mock.lastCall!;
    expect([type, id]).toEqual(["websocket_request", "ws_test"]);
    expect(update(socket).urlParameters).toEqual([
      ...request.urlParameters,
      { name: "client", value: "", enabled: false, id: expect.any(String) },
    ]);
  } finally {
    await act(async () => root.unmount());
    vi.unstubAllGlobals();
  }
});

test("Override checks rendered names in the active environment and again against pending edits", async () => {
  const name = "${[ key ]}";
  const workspace = {
    model: "workspace",
    urlParameters: [
      { name, value: "first" },
      { name: "${[ alias ]}", value: "second" },
    ],
  } as Workspace;
  const request = {
    id: "rq_test",
    model: "http_request",
    url: "https://example.test/items",
    urlParameters: [
      { name: "tag", value: "one" },
      { name: "tag", value: "two" },
    ],
  } as HttpRequest;
  function Editor({ folder }: { folder?: Folder }) {
    const inherited = useInheritedQueryParameters(
      request,
      folder ? [folder, workspace] : [workspace],
    );
    return (
      <EditorHostProvider value={{ Input: ({ defaultValue }) => <span>{defaultValue}</span> }}>
        <UrlParametersEditor
          model={request}
          inherited={inherited}
          pairs={request.urlParameters}
          stateKey={request.id}
          forceUpdateKey={request.id}
          onChange={vi.fn()}
        />
      </EditorHostProvider>
    );
  }

  const host = document.createElement("div");
  const root = createRoot(host);
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const render = async (key: string, folder?: Folder) => {
    environment.key = key;
    await act(async () => root.render(<Editor folder={folder} />));
  };
  try {
    await render("tag");
    expect(host.querySelector("details")).toBeNull();
    await render("Tag", { model: "folder", id: "fl_test" } as Folder);
    expect(host.querySelector("details")).toBeNull();
    await render("Tag");
    expect(host.textContent).toContain("first");
    expect(host.textContent).toContain("second");
    for (const action of ["Override", "Disable"]) {
      await selectAction(host, action, 1);
      const update = patch.mock.lastCall![2];
      const updated = update(request);
      expect(updated.urlParameters).toEqual([
        ...request.urlParameters,
        { name, value: "", enabled: action === "Override", id: expect.any(String) },
      ]);
      expect(update(updated)).toBe(updated);
      for (const pending of [
        { ...request, urlParameters: [{ name: "Tag", value: "", enabled: false }] },
        { ...request, urlParameters: [{ name: "${[ alias ]}", value: "local" }] },
        { ...request, url: request.url + "?%54ag=local" },
      ]) {
        expect(update(pending)).toBe(pending);
      }
      await render("tag");
      expect(host.querySelector("details")).toBeNull();
      await render("Tag");
    }
    for (const dynamic of ["${[ prompt() ]}", "${[ key ]}"]) {
      await render(dynamic);
      expect(host.textContent).toContain("Resolved at send time");
      expect(host.querySelector("details button[aria-haspopup]")).toBeNull();
    }
    await render("tag");
    expect(host.querySelector("details")).toBeNull();
  } finally {
    await act(async () => root.unmount());
    vi.unstubAllGlobals();
  }
});
