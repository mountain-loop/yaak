import type { Context } from "@yaakapp/api";
import { describe, expect, it } from "vite-plus/test";
import { plugin } from "../src";

describe("random.range", () => {
  const range = plugin.templateFunctions?.find((f) => f.name === "random.range");

  const render = async (values: Record<string, string>) =>
    Number(await range?.onRender({} as Context, { values, purpose: "send" }));

  it("keeps fractional bounds", async () => {
    for (let i = 0; i < 50; i++) {
      const value = await render({ min: "0.25", max: "0.75", decimals: "3" });
      expect(value).toBeGreaterThanOrEqual(0.25);
      expect(value).toBeLessThanOrEqual(0.75);
    }
  });

  it("keeps negative fractional bounds", async () => {
    for (let i = 0; i < 50; i++) {
      const value = await render({ min: "-1.5", max: "-0.5", decimals: "3" });
      expect(value).toBeGreaterThanOrEqual(-1.5);
      expect(value).toBeLessThanOrEqual(-0.5);
    }
  });

  it("stays within integer bounds", async () => {
    for (let i = 0; i < 50; i++) {
      const value = await render({ min: "5", max: "10", decimals: "0" });
      expect(value).toBeGreaterThanOrEqual(5);
      expect(value).toBeLessThanOrEqual(10);
    }
  });
});
