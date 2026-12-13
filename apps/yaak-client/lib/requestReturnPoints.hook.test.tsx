// @vitest-environment happy-dom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, test, vi } from "vite-plus/test";

const mocks = vi.hoisted(() => ({ rpc: vi.fn() }));

vi.mock("./rpc", () => ({ rpc: mocks.rpc }));
vi.mock("./queryClient", () => ({ queryClient: {} }));

let root: Root;
let client: QueryClient;
let seen: unknown[];

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  // The app's own defaults, refetchOnMount off included
  client = new QueryClient({
    defaultOptions: { queries: { retry: false, refetchOnMount: false } },
  });
  seen = [];
  root = createRoot(document.createElement("div"));
  mocks.rpc.mockReset();
});

afterEach(async () => {
  await act(async () => root.unmount());
  client.clear();
});

async function mount(Probe: () => null) {
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <Probe />
      </QueryClientProvider>,
    ),
  );
}

test("a way back changed while no pane showed it is read again when one mounts", async () => {
  const { useReturnPoint } = await import("./requestReturnPoints");
  function Probe() {
    seen.push(useReturnPoint("rq_1"));
    return null;
  }

  mocks.rpc.mockResolvedValue({ version: { id: "mv_draft" }, differs: true });
  await mount(Probe);
  await vi.waitFor(() => expect(seen.at(-1)).toMatchObject({ version: { id: "mv_draft" } }));

  // The pane goes away; meanwhile a send elsewhere ends the way back
  await act(async () => root.render(<QueryClientProvider client={client} />));
  mocks.rpc.mockResolvedValue(null);
  await act(async () => client.invalidateQueries({ queryKey: ["request_return_point", "rq_1"] }));

  seen = [];
  await mount(Probe);
  await vi.waitFor(() => expect(seen.at(-1)).toBeNull());
  expect(mocks.rpc).toHaveBeenCalledTimes(2);
});
