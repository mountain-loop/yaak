import type { Context } from "@yaakapp/api";
import { describe, expect, it } from "vite-plus/test";
import { plugin } from "../src";

describe("json.minify", () => {
  const minifyFunction = plugin.templateFunctions?.find((f) => f.name === "json.minify");

  const minify = async (input: unknown) =>
    await minifyFunction?.onRender({} as Context, {
      values: { input } as Record<string, string>,
      purpose: "send",
    });

  it("removes whitespace outside strings while keeping string contents intact", async () => {
    const input = '{\n  "msg": "hello   \\t \\"world\\" \\\\  ",\n  "nums": [ 1, 2, 3 ]\n}';
    expect(await minify(input)).toBe('{"msg":"hello   \\t \\"world\\" \\\\  ","nums":[1,2,3]}');
  });

  it("preserves large integers without rounding", async () => {
    const input =
      '{\n  "id": 1234567890123456789,\n  "neg": -9007199254740993,\n  "u64": 18446744073709551615\n}';
    expect(await minify(input)).toBe(
      '{"id":1234567890123456789,"neg":-9007199254740993,"u64":18446744073709551615}',
    );
  });

  it("preserves decimal precision, trailing zeros, and large exponents", async () => {
    const input = '{\n  "price": 10.00,\n  "rate": 0.1234567890123456789,\n  "huge": 1e500\n}';
    expect(await minify(input)).toBe('{"price":10.00,"rate":0.1234567890123456789,"huge":1e500}');
  });

  it("returns invalid or empty input unchanged", async () => {
    expect(await minify("{ invalid")).toBe("{ invalid");
    expect(await minify("")).toBe("");
    expect(await minify(undefined)).toBe("");
  });
});
