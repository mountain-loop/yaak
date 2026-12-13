import type { ModelVersion } from "@yaakapp-internal/models";
import { beforeEach, describe, expect, test, vi } from "vite-plus/test";

const mocks = vi.hoisted(() => ({
  calls: [] as string[],
  backResult: null as Record<string, unknown> | null,
  flushAllModelWrites: vi.fn(),
  mergeModelsInStore: vi.fn(),
  wasUpdatedExternally: vi.fn(),
  refreshReturnPoint: vi.fn(),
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
vi.mock("./requestReturnPoints", () => ({ refreshReturnPoint: mocks.refreshReturnPoint }));
vi.mock("./rpc", () => ({ rpc: mocks.rpc }));
vi.mock("./setWorkspaceSearchParams", () => ({
  navigateToRequestOrFolderOrWorkspace: mocks.navigate,
}));
vi.mock("./toast", () => ({ showToast: vi.fn() }));
vi.mock("./fireAndForget", () => ({ fireAndForget: (p: Promise<unknown>) => p }));

const restored = { model: "http_request", id: "rq_1", url: "https://example.com/one" };
const draft = { model: "http_request", id: "rq_1", url: "https://example.com/draft" };
const version = { id: "mv_old", modelId: "rq_1", modelType: "http_request" } as ModelVersion;

describe("request version actions", () => {
  beforeEach(() => {
    mocks.calls = [];
    mocks.backResult = draft;
    mocks.flushAllModelWrites.mockImplementation(async () => mocks.calls.push("flush"));
    mocks.rpc.mockImplementation(
      async (cmd: string, args: { versionId?: string; requestId?: string }) => {
        mocks.calls.push(`${cmd} ${args.versionId ?? args.requestId}`);
        if (cmd === "models_duplicate_request_version") return "rq_copy";
        if (cmd === "models_back_to_return_point") return mocks.backResult;
        return { request: restored, rescueVersionId: "mv_rescue" };
      },
    );
    mocks.mergeModelsInStore.mockImplementation(() => mocks.calls.push("store"));
    mocks.wasUpdatedExternally.mockImplementation(() => mocks.calls.push("editors"));
    mocks.refreshReturnPoint.mockImplementation((id: string) => mocks.calls.push(`refresh ${id}`));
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

  test("load flushes unsent edits before the backend saves them as the way back", async () => {
    const { loadRequestVersion } = await import("./restoreRequestVersion");
    loadRequestVersion(version);
    await vi.waitFor(() => expect(mocks.calls.at(-1)).toBe("refresh rq_1"));

    // The client keeps no return point of its own; it only asks for it again
    expect(mocks.calls).toEqual([
      "flush",
      "models_restore_request_version mv_old",
      "store",
      "editors",
      "refresh rq_1",
    ]);
  });

  test("back flushes, asks the backend, then shows the restored draft", async () => {
    const { backToReturnPoint } = await import("./restoreRequestVersion");
    backToReturnPoint("rq_1");
    await vi.waitFor(() => expect(mocks.calls.at(-1)).toBe("editors"));

    expect(mocks.calls).toEqual([
      "flush",
      "models_back_to_return_point rq_1",
      "refresh rq_1",
      "store",
      "editors",
    ]);
    expect(mocks.mergeModelsInStore).toHaveBeenCalledWith("http_request", [draft]);
  });

  test("back with no way back left changes nothing but the client's view", async () => {
    mocks.backResult = null;
    const { backToReturnPoint } = await import("./restoreRequestVersion");
    backToReturnPoint("rq_1");
    await vi.waitFor(() => expect(mocks.calls.at(-1)).toBe("refresh rq_1"));
    await new Promise((r) => setTimeout(r, 0));

    expect(mocks.mergeModelsInStore).not.toHaveBeenCalled();
    expect(mocks.wasUpdatedExternally).not.toHaveBeenCalled();
  });

  test("duplicate makes a new request and opens it, leaving the original alone", async () => {
    const { duplicateRequestVersion } = await import("./restoreRequestVersion");
    duplicateRequestVersion(version);
    await vi.waitFor(() => expect(mocks.navigate).toHaveBeenCalledWith("rq_copy", "http_request"));
    expect(mocks.calls).toEqual(["models_duplicate_request_version mv_old"]);
  });
});
