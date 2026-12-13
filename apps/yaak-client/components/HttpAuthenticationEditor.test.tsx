// @vitest-environment happy-dom
import type { HttpRequest } from "@yaakapp-internal/models";
import { Provider } from "jotai";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, test, vi } from "vite-plus/test";
import { wasUpdatedExternally } from "../hooks/useRequestUpdateKey";
import { jotaiStore } from "../lib/jotai";
import { HttpAuthenticationEditor } from "./HttpAuthenticationEditor";

vi.mock("@yaakapp-internal/platform", () => ({
  platform: { osType: () => "macos", listen: vi.fn(), window: { label: "main" } },
}));
vi.mock("@yaakapp-internal/models", async () => {
  const { atom } = await import("jotai");
  return { patchModel: vi.fn(), foldersAtom: atom([]), httpRequestsAtom: atom([]) };
});
vi.mock("../lib/defaultHeaders", () => ({ defaultHeaders: [] }));
vi.mock("../hooks/useInheritedAuthentication", () => ({
  useInheritedAuthentication: (model: unknown) => model,
}));
vi.mock("../hooks/useHttpAuthenticationConfig", () => ({
  useHttpAuthenticationConfig: () => ({
    data: {
      args: [
        { type: "text", name: "token", label: "Token", password: true },
        { type: "editor", name: "claims", label: "Claims" },
      ],
    },
  }),
}));
vi.mock("../hooks/useAuthTab", () => ({ useAuthDropdownOptions: () => null }));
vi.mock("../hooks/useRenderTemplate", () => ({ useRenderTemplate: () => ({ data: "" }) }));

// The real inputs are uncontrolled: they read their value when they mount and
// again only when their force update key changes, which these stand-ins mirror.
vi.mock("./core/Input", () => ({
  Input: ({ name, defaultValue, forceUpdateKey }: Record<string, string>) => (
    <input key={forceUpdateKey} name={name} defaultValue={defaultValue} />
  ),
}));
vi.mock("./core/PlainInput", () => ({ PlainInput: () => null }));
vi.mock("./core/Button", () => ({ Button: () => null }));
vi.mock("./core/IconButton", () => ({ IconButton: () => null }));
vi.mock("./core/Dropdown", () => ({ Dropdown: () => null }));
vi.mock("./core/RadioDropdown", () => ({ RadioDropdown: () => null }));
vi.mock("./core/Link", () => ({ Link: () => null }));
vi.mock("../commands/openFolderSettings", () => ({ openFolderSettings: vi.fn() }));
vi.mock("../commands/openWorkspaceSettings", () => ({ openWorkspaceSettings: vi.fn() }));
vi.mock("../hooks/useActiveRequest", () => ({ useActiveRequest: () => null }));
vi.mock("../lib/dialog", () => ({ showDialog: vi.fn() }));
vi.mock("./core/Editor/LazyEditor", () => ({
  Editor: ({ id, defaultValue, forceUpdateKey }: Record<string, string>) => (
    <textarea key={forceUpdateKey} name={id} defaultValue={defaultValue} />
  ),
}));

test("an open Auth tab shows the credentials Load or Back put in the request", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const host = document.createElement("div");
  const root = createRoot(host);
  const request = (token: string, claims: string) =>
    ({
      model: "http_request",
      id: "rq_auth",
      authenticationType: "bearer",
      authentication: { token, claims },
    }) as unknown as HttpRequest;
  const editor = (model: HttpRequest) => (
    <Provider store={jotaiStore}>
      <HttpAuthenticationEditor model={model} />
    </Provider>
  );
  const render = (model: HttpRequest) => act(async () => root.render(editor(model)));
  // What Load and Back do: put the restored request in the store, then signal it
  const restore = (model: HttpRequest) =>
    act(async () => {
      root.render(editor(model));
      wasUpdatedExternally(model.id);
    });
  const shown = () => ({
    token: host.querySelector<HTMLInputElement>('input[name="token"]')!.value,
    claims: host.querySelector<HTMLTextAreaElement>('textarea[name="input-claims"]')!.value,
  });

  try {
    await render(request("dummy-live", "live"));
    expect(shown()).toEqual({ token: "dummy-live", claims: "live" });

    // Typing in the tab writes the request back to it; the input is left alone
    const typedInto = host.querySelector('input[name="token"]');
    await render(request("dummy-live-typed", "live"));
    expect(host.querySelector('input[name="token"]')).toBe(typedInto);

    // Load puts another version's credentials under the open inputs
    await restore(request("dummy-old", "old"));
    expect(shown()).toEqual({ token: "dummy-old", claims: "old" });

    // And Back puts the live ones back the same way
    await restore(request("dummy-live-typed", "live"));
    expect(shown()).toEqual({ token: "dummy-live-typed", claims: "live" });
  } finally {
    await act(async () => root.unmount());
    vi.unstubAllGlobals();
  }
});
