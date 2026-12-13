import type { RequestVersionComparison } from "@yaakapp-internal/models";
import { describe, expect, test, vi } from "vite-plus/test";
import { historyButtonState, requestVersionMenuActions } from "./responseHistoryState";

function comparison(differs: boolean): RequestVersionComparison {
  return {
    version: { id: "mv_1", modelId: "rq_1" },
    currentDocument: {},
    differs,
  } as unknown as RequestVersionComparison;
}

describe("historyButtonState", () => {
  test("the newest response shows the plain icon, even when its request changed", () => {
    expect(
      historyButtonState({ isLatest: true, comparison: comparison(true), canGoBack: false }),
    ).toBe("history");
    expect(historyButtonState({ isLatest: true, comparison: null, canGoBack: false })).toBe(
      "history",
    );
  });

  test("an older response shows the plain pin unless its request differs", () => {
    expect(
      historyButtonState({ isLatest: false, comparison: comparison(false), canGoBack: false }),
    ).toBe("pinned");
    // Recorded before versioning existed: nothing to compare, nothing to say
    expect(historyButtonState({ isLatest: false, comparison: null, canGoBack: false })).toBe(
      "pinned",
    );
  });

  test("an older response whose request differs says so", () => {
    expect(
      historyButtonState({ isLatest: false, comparison: comparison(true), canGoBack: false }),
    ).toBe("older_request");
  });

  test("a way back wins on any selected response", () => {
    for (const isLatest of [true, false]) {
      for (const c of [null, comparison(true), comparison(false)]) {
        expect(historyButtonState({ isLatest, comparison: c, canGoBack: true })).toBe("back");
      }
    }
  });
});

describe("requestVersionMenuActions", () => {
  const actions = () => ({ viewDiff: vi.fn(), duplicate: vi.fn(), load: vi.fn() });

  test("offers diff, duplicate and load when the request differs", () => {
    const a = actions();
    const c = comparison(true);
    const items = requestVersionMenuActions(c, a);

    expect(items.map((i) => i.label)).toEqual([
      "View request diff",
      "Duplicate as new request",
      "Load this request",
    ]);
    items[0]!.onSelect();
    items[1]!.onSelect();
    items[2]!.onSelect();
    expect(a.viewDiff).toHaveBeenCalledWith(c);
    expect(a.duplicate).toHaveBeenCalledWith(c);
    expect(a.load).toHaveBeenCalledWith(c);
  });

  test("offers nothing when the request is unchanged or has no version", () => {
    expect(requestVersionMenuActions(comparison(false), actions())).toEqual([]);
    expect(requestVersionMenuActions(null, actions())).toEqual([]);
  });
});
