// @vitest-environment happy-dom
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
import type {
  GrpcRequest,
  HttpRequest,
  HttpRequestHeader,
  WebsocketRequest,
} from "@yaakapp-internal/models";
import { EditorHostProvider, HeadersEditor } from "@yaakapp-internal/ui";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, test, vi } from "vite-plus/test";
import { useInheritedHeaders } from "../hooks/useInheritedHeaders";

// Focus traps need layout, which happy-dom doesn't provide.
vi.mock("focus-trap-react", () => ({
  FocusTrap: ({ children }: { children: React.ReactNode }) => children,
}));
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

vi.mock("../lib/defaultHeaders", () => ({ defaultHeaders: [{ name: "Accept", value: "*/*" }] }));
vi.mock("../hooks/useModelAncestors", () => ({
  useModelAncestors: () => [
    {
      model: "folder",
      id: "fl_catalog",
      name: "Catalog",
      headers: [
        { name: "${[ alias ]}", value: "synthetic-first" },
        { name: "${[ key ]}", value: "synthetic-second" },
        { name: "ACCEPT", value: "hidden", enabled: false },
      ],
    },
    { model: "workspace", name: "Shared", headers: [{ name: "x-team", value: "workspace" }] },
  ],
}));

test.each(["http_request", "grpc_request", "websocket_request"] as const)(
  "%s actions respect pending rows, environment changes and restoring inheritance",
  async (model) => {
    const host = document.createElement("div");
    const root = createRoot(host);
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
    const field = model === "grpc_request" ? "metadata" : "headers";
    const request = (pairs: HttpRequestHeader[]) =>
      ({ model, id: "rq_test", [field]: pairs }) as unknown as
        | HttpRequest
        | GrpcRequest
        | WebsocketRequest;
    function Editor({ pairs, readOnly }: { pairs: HttpRequestHeader[]; readOnly: boolean }) {
      const inherited = useInheritedHeaders(request(pairs));
      return (
        <EditorHostProvider value={{ Input: ({ defaultValue }) => <span>{defaultValue}</span> }}>
          <HeadersEditor
            readOnly={readOnly}
            inheritedHeaders={inherited}
            headers={pairs}
            stateKey="headers"
            forceUpdateKey="rq_test"
            onChange={vi.fn()}
          />
        </EditorHostProvider>
      );
    }
    const render = async (key: string, pairs: HttpRequestHeader[] = [], readOnly = false) => {
      environment.key = key;
      await act(async () => root.render(<Editor pairs={pairs} readOnly={readOnly} />));
    };
    try {
      await render("X-TEAM", [], true);
      expect(host.querySelector("details button")).toBeNull();
      await render("X-TEAM");
      expect(host.querySelector("summary")?.textContent).toContain("2");
      expect(host.querySelector("details")?.textContent).not.toContain("Override");
      expect(host.textContent).toContain("synthetic-first");
      expect(host.textContent).toContain("synthetic-second");
      expect(host.textContent).not.toContain("workspace");
      expect(host.textContent).not.toContain("*/*");
      for (const action of ["Override", "Disable"]) {
        const buttons = host.querySelectorAll<HTMLButtonElement>("details button[aria-haspopup]");
        expect(buttons).toHaveLength(1);
        expect(buttons[0]!.getAttribute("aria-label")).toContain("Folder · Catalog");
        await act(async () => buttons[0]!.click());
        const menu = document.querySelector('[role="menu"]');
        expect(menu?.textContent).toContain("Folder · Catalog");
        const item = [...menu!.querySelectorAll("button")].find((b) => b.textContent === action);
        await act(async () => item!.click());
        const [type, id, update] = patch.mock.lastCall!;
        expect([type, id]).toEqual([model, "rq_test"]);
        const pending = request([{ name: "X-Team", value: "pending", enabled: false }]);
        expect(update(pending)).toBe(pending);
        const dynamic = request([{ name: "${[ prompt() ]}", value: "pending" }]);
        expect(update(dynamic)).toBe(dynamic);
        const local = [{ name: "keep", value: "pending" }];
        const rows = update(request(local))[field];
        expect(rows).toEqual([
          ...local,
          {
            id: expect.any(String),
            name: "${[ alias ]}",
            value: "",
            enabled: action === "Override",
          },
        ]);
        await render("X-TEAM", rows);
        expect(host.querySelector("details")).toBeNull();
        await render("X-TEAM");
        expect(host.textContent).toContain("synthetic-first");
      }
      await render("Authorization");
      expect(host.querySelector('[title*="Workspace · Shared"]')).toBeTruthy();
      expect(host.innerHTML).not.toContain("synthetic-first");
      expect(host.innerHTML).not.toContain("synthetic-second");
      expect(host.textContent).toContain("••••");
      const masked = host.querySelector<HTMLButtonElement>('details button[aria-label*="Folder"]')!;
      await act(async () => masked.click());
      expect(document.querySelector('[role="menu"]')!.innerHTML).not.toContain("synthetic");
      await act(async () => masked.click());
      await render("${[ prompt() ]}");
      expect(host.innerHTML).not.toContain("synthetic");
      expect(host.textContent).toContain("Resolved at send time");
      for (const name of ["${[ alias ]}", "${[ key ]}"]) {
        const row = host.querySelector(`[role="group"][title*="${name}"]`);
        expect(row?.textContent).toContain("Resolved at send time");
        expect(row?.querySelector("button")).toBeNull();
      }
      await render("X-Team", [{ name: "${[ prompt() ]}", value: "pending" }]);
      expect(host.querySelector("details button[aria-haspopup]")).toBeNull();
    } finally {
      await act(async () => root.unmount());
      vi.unstubAllGlobals();
    }
  },
);
