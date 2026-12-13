import type { ModelPayload } from "@yaakapp-internal/models";
import { beforeEach, describe, expect, test, vi } from "vite-plus/test";

const mocks = vi.hoisted(() => ({ invalidateQueries: vi.fn() }));

vi.mock("./queryClient", () => ({
  queryClient: { invalidateQueries: mocks.invalidateQueries },
}));
vi.mock("./rpc", () => ({ rpc: vi.fn() }));

function payload(
  model: Record<string, unknown>,
  change: ModelPayload["change"],
  updateSource: ModelPayload["updateSource"] = { type: "background" },
): ModelPayload {
  return { model, updateSource, change } as unknown as ModelPayload;
}

const created = { type: "upsert", created: true } as const;
const updated = { type: "upsert", created: false } as const;

describe("return point refresh", () => {
  beforeEach(() => mocks.invalidateQueries.mockReset());

  test("a send of the request, from any window or process, refreshes its way back", async () => {
    const { requestsTouchedBy } = await import("./requestReturnPoints");
    expect(
      requestsTouchedBy([
        // The CLI's send while the app is open arrives through the change poller
        payload({ model: "http_response", id: "rs_1", requestId: "rq_http" }, created),
        payload({ model: "grpc_connection", id: "gc_1", requestId: "rq_grpc" }, created),
        payload({ model: "websocket_connection", id: "wc_1", requestId: "rq_ws" }, created),
      ]),
    ).toEqual(["rq_http", "rq_grpc", "rq_ws"]);
  });

  test("a write to the request itself refreshes it: Load, Back, or an edit reaching its saved content", async () => {
    const { requestsTouchedBy } = await import("./requestReturnPoints");
    expect(
      requestsTouchedBy([
        payload({ model: "http_request", id: "rq_1" }, updated, {
          type: "window",
          label: "other",
        }),
        payload({ model: "websocket_request", id: "rq_2" }, { type: "delete" }),
      ]),
    ).toEqual(["rq_1", "rq_2"]);
  });

  test("CLI and MCP writes and sends refresh it the same as any other (#882)", async () => {
    const { requestsTouchedBy } = await import("./requestReturnPoints");
    const cli = { type: "cli" } as unknown as ModelPayload["updateSource"];
    const mcp = { type: "mcp" } as unknown as ModelPayload["updateSource"];
    expect(
      requestsTouchedBy([
        payload({ model: "http_request", id: "rq_cli" }, updated, cli),
        payload({ model: "http_response", id: "rs_1", requestId: "rq_mcp" }, created, mcp),
      ]),
    ).toEqual(["rq_cli", "rq_mcp"]);
  });

  test("a send finishing refreshes it too, since the desktop ends the way back after creating the response", async () => {
    const { requestsTouchedBy } = await import("./requestReturnPoints");
    expect(
      requestsTouchedBy([
        payload(
          { model: "http_response", id: "rs_1", requestId: "rq_http", state: "closed" },
          updated,
        ),
        payload(
          { model: "websocket_connection", id: "wc_1", requestId: "rq_ws", state: "closed" },
          updated,
        ),
      ]),
    ).toEqual(["rq_http", "rq_ws"]);
  });

  test("a send connecting refreshes it once, since a stream can stay open long after the way back ends", async () => {
    const { requestsTouchedBy } = await import("./requestReturnPoints");
    const streaming = (state: string) =>
      payload({ model: "http_response", id: "rs_sse", requestId: "rq_sse", state }, updated);
    expect(
      requestsTouchedBy([
        payload(
          { model: "http_response", id: "rs_sse", requestId: "rq_sse", state: "initialized" },
          created,
        ),
      ]),
    ).toEqual(["rq_sse"]);
    expect(requestsTouchedBy([streaming("initialized")])).toEqual([]);
    expect(requestsTouchedBy([streaming("connected")])).toEqual(["rq_sse"]);
    expect(requestsTouchedBy([streaming("connected")])).toEqual([]);
    expect(requestsTouchedBy([streaming("closed")])).toEqual(["rq_sse"]);
  });

  test("a response streaming in, or an unrelated model, refreshes nothing", async () => {
    const { requestsTouchedBy } = await import("./requestReturnPoints");
    const chunk = payload(
      { model: "http_response", id: "rs_chunks", requestId: "rq_1", state: "connected" },
      updated,
    );
    requestsTouchedBy([chunk]);
    expect(
      requestsTouchedBy([
        chunk,
        chunk,
        payload({ model: "folder", id: "fl_1" }, updated),
        payload({ model: "key_value", id: "kv_1" }, created),
      ]),
    ).toEqual([]);
  });

  test("each touched request's query is invalidated once", async () => {
    const { refreshReturnPoints } = await import("./requestReturnPoints");
    refreshReturnPoints([
      payload({ model: "http_request", id: "rq_1" }, updated),
      payload({ model: "http_response", id: "rs_1", requestId: "rq_1" }, created),
    ]);
    expect(mocks.invalidateQueries).toHaveBeenCalledTimes(1);
    expect(mocks.invalidateQueries).toHaveBeenCalledWith({
      queryKey: ["request_return_point", "rq_1"],
    });
  });
});
