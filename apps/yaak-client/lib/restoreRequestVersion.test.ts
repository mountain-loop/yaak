import type { ModelVersion } from "@yaakapp-internal/models";
import { beforeEach, describe, expect, test, vi } from "vite-plus/test";

const mocks = vi.hoisted(() => ({
  calls: [] as string[],
  returnPoints: new Map<string, string | null>(),
  rescueVersionId: "mv_rescue",
  flushAllModelWrites: vi.fn(),
  mergeModelsInStore: vi.fn(),
  wasUpdatedExternally: vi.fn(),
  navigate: vi.fn(),
  rpc: vi.fn(),
}));

vi.mock("@yaakapp-internal/models", () => ({
  flushAllModelWrites: mocks.flushAllModelWrites,
  mergeModelsInStore: mocks.mergeModelsInStore,
}));
vi.mock("../hooks/useRequestUpdateKey", () => ({
  wasUpdatedExternally: mocks.wasUpdatedExternally,
}));
vi.mock("./requestReturnPoints", () => ({
  getReturnPoint: (requestId: string) => mocks.returnPoints.get(requestId) ?? null,
  setReturnPoint: async (requestId: string, versionId: string | null) => {
    mocks.calls.push(`return point ${versionId}`);
    mocks.returnPoints.set(requestId, versionId);
  },
}));
vi.mock("./rpc", () => ({ rpc: mocks.rpc }));
vi.mock("./setWorkspaceSearchParams", () => ({
  navigateToRequestOrFolderOrWorkspace: mocks.navigate,
}));
vi.mock("./toast", () => ({ showToast: vi.fn() }));
vi.mock("./fireAndForget", () => ({ fireAndForget: (p: Promise<unknown>) => p }));

const restored = { model: "http_request", id: "rq_1", url: "https://example.com/one" };
const version = { id: "mv_old", modelId: "rq_1", modelType: "http_request" } as ModelVersion;

async function settle() {
  await vi.waitFor(() => expect(mocks.calls.at(-1)).toMatch(/return point|editors/));
}

describe("request version actions", () => {
  beforeEach(() => {
    mocks.calls = [];
    mocks.returnPoints = new Map();
    mocks.flushAllModelWrites.mockImplementation(async () => mocks.calls.push("flush"));
    mocks.rpc.mockImplementation(async (cmd: string, args: { versionId: string }) => {
      mocks.calls.push(`${cmd} ${args.versionId}`);
      if (cmd === "models_duplicate_request_version") return "rq_copy";
      return { request: restored, rescueVersionId: mocks.rescueVersionId };
    });
    mocks.mergeModelsInStore.mockImplementation(() => mocks.calls.push("store"));
    mocks.wasUpdatedExternally.mockImplementation(() => mocks.calls.push("editors"));
  });

  test("restoring puts the request in the store before editors re-read it", async () => {
    const { applyRequestVersion } = await import("./restoreRequestVersion");
    const rescue = await applyRequestVersion("mv_old");

    expect(rescue).toBe("mv_rescue");
    expect(mocks.calls).toEqual([
      "flush",
      "models_restore_request_version mv_old",
      "store",
      "editors",
    ]);
    expect(mocks.mergeModelsInStore).toHaveBeenCalledWith("http_request", [restored]);
    expect(mocks.wasUpdatedExternally).toHaveBeenCalledWith("rq_1");
  });

  test("a failed restore leaves the store and editors alone", async () => {
    mocks.rpc.mockRejectedValue(new Error("no such version"));
    const { applyRequestVersion } = await import("./restoreRequestVersion");

    await expect(applyRequestVersion("mv_old")).rejects.toThrow("no such version");
    expect(mocks.mergeModelsInStore).not.toHaveBeenCalled();
    expect(mocks.wasUpdatedExternally).not.toHaveBeenCalled();
  });

  test("loading keeps what the request held as the return point", async () => {
    const { loadRequestVersion } = await import("./restoreRequestVersion");
    loadRequestVersion(version);
    await settle();

    expect(mocks.calls).toEqual([
      "flush",
      "models_restore_request_version mv_old",
      "store",
      "editors",
      "return point mv_rescue",
    ]);
    expect(mocks.returnPoints.get("rq_1")).toBe("mv_rescue");
  });

  test("loading again keeps the original return point", async () => {
    mocks.returnPoints.set("rq_1", "mv_first");
    const { loadRequestVersion } = await import("./restoreRequestVersion");
    loadRequestVersion(version);
    await vi.waitFor(() => expect(mocks.calls).toContain("editors"));
    await new Promise((r) => setTimeout(r, 0));

    expect(mocks.returnPoints.get("rq_1")).toBe("mv_first");
    expect(mocks.calls.some((c) => c.startsWith("return point"))).toBe(false);
  });

  test("back restores the return point and clears it", async () => {
    mocks.returnPoints.set("rq_1", "mv_first");
    const { backToReturnPoint } = await import("./restoreRequestVersion");
    backToReturnPoint("rq_1");
    await settle();

    expect(mocks.calls).toEqual([
      "flush",
      "models_restore_request_version mv_first",
      "store",
      "editors",
      "return point null",
    ]);
    expect(mocks.returnPoints.get("rq_1")).toBeNull();
  });

  test("back with no return point does nothing", async () => {
    const { backToReturnPoint } = await import("./restoreRequestVersion");
    backToReturnPoint("rq_1");
    await new Promise((r) => setTimeout(r, 0));
    expect(mocks.calls).toEqual([]);
  });

  test("duplicate makes a new request and opens it, leaving the original alone", async () => {
    const { duplicateRequestVersion } = await import("./restoreRequestVersion");
    duplicateRequestVersion(version);
    await vi.waitFor(() => expect(mocks.navigate).toHaveBeenCalledWith("rq_copy", "http_request"));
    expect(mocks.calls).toEqual(["models_duplicate_request_version mv_old"]);
    expect(mocks.returnPoints.size).toBe(0);
  });
});
