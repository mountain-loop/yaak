import type { Context } from "@yaakapp/api";
import { describe, expect, it } from "vite-plus/test";
import { filterJSONPath, plugin } from "../src";

describe("json.jsonpath / filterJSONPath", () => {
  const jsonpathFunction = plugin.templateFunctions?.find((f) => f.name === "json.jsonpath");

  const query = async (
    input: string,
    path: string,
    result = "first",
    join: string | null = ", ",
    formatted = false,
  ) =>
    await jsonpathFunction?.onRender({} as Context, {
      values: { input, query: path, result, join, formatted },
      purpose: "send",
    });

  it("preserves large integers beyond Number.MAX_SAFE_INTEGER", async () => {
    const body =
      '{"id": 1234567890123456789, "neg": -9007199254740993, "u64": 18446744073709551615}';
    expect(filterJSONPath(body, "$.id", "first", null)).toBe("1234567890123456789");
    expect(filterJSONPath(body, "$.neg", "first", null)).toBe("-9007199254740993");
    expect(filterJSONPath(body, "$.u64", "first", null)).toBe("18446744073709551615");
    expect(await query(body, "$.id")).toBe("1234567890123456789");
  });

  it("preserves large integers with all and join result formats", () => {
    const body = '{"ids": [1234567890123456789, 1234567890123456790, 42]}';
    expect(filterJSONPath(body, "$.ids[*]", "all", null, false)).toBe(
      "[1234567890123456789,1234567890123456790,42]",
    );
    expect(filterJSONPath(body, "$.ids[*]", "all", null, true)).toBe(
      "[\n  1234567890123456789,\n  1234567890123456790,\n  42\n]",
    );
    expect(filterJSONPath(body, "$.ids[*]", "join", ",")).toBe(
      "1234567890123456789,1234567890123456790,42",
    );
  });

  it("preserves large integers inside returned objects and nested arrays", () => {
    const body = '{"user": {"id": 1234567890123456789, "refs": [9007199254740993]}}';
    expect(filterJSONPath(body, "$.user", "first", null, false)).toBe(
      '{"id":1234567890123456789,"refs":[9007199254740993]}',
    );
    expect(filterJSONPath(body, "$.user", "first", null, true)).toBe(
      '{\n  "id": 1234567890123456789,\n  "refs": [\n    9007199254740993\n  ]\n}',
    );
    expect(filterJSONPath(body, "$.user", "all", null, false)).toBe(
      '[{"id":1234567890123456789,"refs":[9007199254740993]}]',
    );
  });

  it("preserves high-precision decimals, trailing zeros, and large exponents", () => {
    const body = '{"rate": 0.1234567890123456789, "price": 10.00, "huge": 1e500}';
    expect(filterJSONPath(body, "$.rate", "first", null)).toBe("0.1234567890123456789");
    expect(filterJSONPath(body, "$.price", "first", null)).toBe("10.00");
    expect(filterJSONPath(body, "$.huge", "first", null)).toBe("1e500");
    expect(filterJSONPath(body, "$", "first", null)).toBe(
      '{"rate":0.1234567890123456789,"price":10.00,"huge":1e500}',
    );
  });

  it("preserves a root scalar number and empty-string object keys", () => {
    expect(filterJSONPath("  1234567890123456789  ", "$", "first", null)).toBe(
      "1234567890123456789",
    );
    expect(filterJSONPath("  1234567890123456789  ", "$", "all", null)).toBe(
      "[1234567890123456789]",
    );
    expect(filterJSONPath('{"": 1234567890123456789}', '$[""]', "first", null)).toBe(
      "1234567890123456789",
    );
  });

  it("preserves large integers through filter expressions and type selectors", () => {
    const body = '{"items": [{"id": 1234567890123456789, "n": 0}]}';
    expect(filterJSONPath(body, "$.items[?(@.id + 1 > 10)].id", "first", null)).toBe(
      "1234567890123456789",
    );
    expect(filterJSONPath(body, "$..*@number()", "all", null)).toBe("[1234567890123456789,0]");
  });

  it("keeps existing behavior for default args, safe values, falsy values, and invalid JSON", async () => {
    const body = '{"items": [{"id": 42, "n": 0, "ok": false, "empty": null}]}';
    expect(
      await jsonpathFunction?.onRender({} as Context, {
        values: { input: body, query: "$.items[0].id" },
        purpose: "send",
      }),
    ).toBe("42");
    expect(filterJSONPath(body, "$.items.length", "first", null)).toBe("1");
    expect(filterJSONPath(body, "$.items[0].id~", "first", null)).toBe("id");
    expect(filterJSONPath(body, "$.items[0].n", "first", null)).toBe("0");
    expect(filterJSONPath(body, "$.items[0].ok", "first", null)).toBe("false");
    expect(filterJSONPath(body, "$.items[0].empty", "first", null)).toBe("");
    expect(filterJSONPath(body, "$.missing", "first", null)).toBe("");
    expect(() => filterJSONPath("<xml/>", "$.a", "first", null)).toThrow();
    expect(await query("<xml/>", "$.a")).toBeNull();
  });
});
