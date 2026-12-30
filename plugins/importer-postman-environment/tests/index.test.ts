import * as fs from "node:fs";
import * as path from "node:path";
import { describe, expect, test } from "vite-plus/test";
import { convertPostmanEnvironment } from "../src";

describe("importer-postman-environment", () => {
  const p = path.join(__dirname, "fixtures");
  const fixtures = fs.readdirSync(p);

  for (const fixture of fixtures) {
    if (fixture.includes(".output")) {
      continue;
    }

    test(`Imports ${fixture}`, () => {
      const contents = fs.readFileSync(path.join(p, fixture), "utf-8");
      const expected = fs.readFileSync(path.join(p, fixture.replace(".input", ".output")), "utf-8");
      const result = convertPostmanEnvironment(contents);
      expect(result).toEqual(JSON.parse(expected));
    });
  }

  const importValue = (value: string) => {
    const result = convertPostmanEnvironment(
      JSON.stringify({
        name: "Dynamic Variables",
        values: [{ key: "variable", value, type: "default", enabled: true }],
        _postman_variable_scope: "environment",
      }),
    );
    return result?.resources.environments[0]?.variables?.[0]?.value;
  };

  test.each([
    ["{{$guid}}", "${[uuid.v4()]}"],
    ["{{$randomUUID}}", "${[uuid.v4()]}"],
    ["{{$timestamp}}", "${[timestamp.unix()]}"],
    ["{{$isoTimestamp}}", "${[timestamp.iso8601()]}"],
    ["{{$randomInt}}", "${[random.range(min='0',max='1000',decimals='0')]}"],
    ["{{  $guid  }}", "${[uuid.v4()]}"],
    ["{{$guid}}/{{base_url}}", "${[uuid.v4()]}/${[base_url]}"],
  ])("Converts the dynamic variable in %s", (value, expected) => {
    expect(importValue(value)).toBe(expected);
  });

  test("Leaves variables without an equivalent alone", () => {
    expect(importValue("{{$randomFirstName}}")).toBe("${[$randomFirstName]}");
    expect(importValue("{{constructor}}")).toBe("${[constructor]}");
  });
});
