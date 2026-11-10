import type { ModelPayload } from "@yaakapp-internal/models";
import { beforeEach, describe, expect, test, vi } from "vite-plus/test";

const mocks = vi.hoisted(() => ({
  values: new Map<string, unknown>(),
  setKeyValue: vi.fn(),
}));

vi.mock("../hooks/useKeyValue", () => ({ useKeyValue: vi.fn() }));
vi.mock("./keyValueStore", () => ({
  getKeyValue: ({ key, fallback }: { key: string[]; fallback: unknown }) =>
    mocks.values.has(key.join("::")) ? mocks.values.get(key.join("::")) : fallback,
  setKeyValue: mocks.setKeyValue,
}));

function created(model: string, requestId: string): ModelPayload {
  return {
    model: { model, id: `${model}_x`, requestId },
    updateSource: { type: "background" },
    change: { type: "upsert", created: true },
  } as unknown as ModelPayload;
}

describe("return points", () => {
  beforeEach(() => {
    mocks.values = new Map();
    mocks.setKeyValue.mockReset();
    mocks.setKeyValue.mockImplementation(
      async ({ key, value }: { key: string[]; value: unknown }) => {
        mocks.values.set(key.join("::"), value);
      },
    );
  });

  test("a send clears the sent request's return point", async () => {
    const { clearReturnPointsOnSend, getReturnPoint } = await import("./requestReturnPoints");
    mocks.values.set("request_return_point::rq_1", "mv_rescue");
    mocks.values.set("request_return_point::rq_2", "mv_other");

    clearReturnPointsOnSend([created("http_response", "rq_1")]);

    await vi.waitFor(() => expect(getReturnPoint("rq_1")).toBeNull());
    expect(getReturnPoint("rq_2")).toBe("mv_other");
  });

  test("gRPC and WebSocket connections count as sends", async () => {
    const { requestsSentIn } = await import("./requestReturnPoints");
    expect(
      requestsSentIn([created("grpc_connection", "rq_g"), created("websocket_connection", "rq_w")]),
    ).toEqual(["rq_g", "rq_w"]);
  });

  test("a response update, an edit or a restore is not a send", async () => {
    const { clearReturnPointsOnSend, requestsSentIn } = await import("./requestReturnPoints");
    mocks.values.set("request_return_point::rq_1", "mv_rescue");
    const updated = {
      ...created("http_response", "rq_1"),
      change: { type: "upsert", created: false },
    } as ModelPayload;
    const edited = {
      model: { model: "http_request", id: "rq_1" },
      updateSource: { type: "background" },
      change: { type: "upsert", created: false },
    } as unknown as ModelPayload;

    expect(requestsSentIn([updated, edited])).toEqual([]);
    clearReturnPointsOnSend([updated, edited]);
    expect(mocks.setKeyValue).not.toHaveBeenCalled();
  });

  test("a send with no return point writes nothing", async () => {
    const { clearReturnPointsOnSend } = await import("./requestReturnPoints");
    clearReturnPointsOnSend([created("http_response", "rq_1")]);
    expect(mocks.setKeyValue).not.toHaveBeenCalled();
  });
});
