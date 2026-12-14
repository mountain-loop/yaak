import { expect, test } from "vite-plus/test";
import { decodeJsonEscapes } from "./decodeJsonEscapes";

test("decodes Unicode and slashes in the outer JSON only", () => {
  const text = String.raw`{"label":"\u4f60\u597d","path":"a\/b","nested":"{\"url\":\"a\\u0026b\"}"}`;
  expect(decodeJsonEscapes(text)).toBe(
    String.raw`{"label":"你好","path":"a/b","nested":"{\"url\":\"a\\u0026b\"}"}`,
  );
});

test("preserves JSON values across escaped backslashes and special characters", () => {
  for (const escape of ["u0026", "u0022", "u005c", "u000a", "uD83D\\uDE00", "/"]) {
    for (let count = 1; count <= 4; count++) {
      const text = '"' + "\\".repeat(count) + escape + '"';
      expect(JSON.parse(decodeJsonEscapes(text))).toBe(JSON.parse(text));
    }
  }
});
