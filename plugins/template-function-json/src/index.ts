import type { XPathResult } from "@yaak/template-function-xml";
import type { CallTemplateFunctionArgs, Context, PluginDefinition } from "@yaakapp/api";
import { JSONPath } from "jsonpath-plus";

const RETURN_FIRST = "first";
const RETURN_ALL = "all";
const RETURN_JOIN = "join";

export const plugin: PluginDefinition = {
  templateFunctions: [
    {
      name: "json.jsonpath",
      description: "Filter JSON-formatted text using JSONPath syntax",
      previewArgs: ["query"],
      args: [
        {
          type: "editor",
          name: "input",
          label: "Input",
          language: "json",
          placeholder: '{ "foo": "bar" }',
        },
        {
          type: "h_stack",
          inputs: [
            {
              type: "select",
              name: "result",
              label: "Return Format",
              defaultValue: RETURN_FIRST,
              options: [
                { label: "First result", value: RETURN_FIRST },
                { label: "All results", value: RETURN_ALL },
                { label: "Join with separator", value: RETURN_JOIN },
              ],
            },
            {
              name: "join",
              type: "text",
              label: "Separator",
              optional: true,
              defaultValue: ", ",
              dynamic(_ctx, args) {
                return { hidden: args.values.result !== RETURN_JOIN };
              },
            },
          ],
        },
        {
          type: "checkbox",
          name: "formatted",
          label: "Pretty Print",
          description: "Format the output as JSON",
          dynamic(_ctx, args) {
            return { hidden: args.values.result === RETURN_JOIN };
          },
        },
        { type: "text", name: "query", label: "Query", placeholder: "$..foo" },
      ],
      async onRender(_ctx: Context, args: CallTemplateFunctionArgs): Promise<string | null> {
        try {
          return filterJSONPath(
            String(args.values.input),
            String(args.values.query),
            (args.values.result || RETURN_FIRST) as XPathResult,
            args.values.join == null ? null : String(args.values.join),
            Boolean(args.values.formatted),
          );
        } catch {
          return null;
        }
      },
    },
    {
      name: "json.escape",
      description: "Escape a JSON string, useful when using the output in JSON values",
      args: [
        {
          type: "text",
          name: "input",
          label: "Input",
          multiLine: true,
          placeholder: 'Hello "World"',
        },
      ],
      async onRender(_ctx: Context, args: CallTemplateFunctionArgs): Promise<string | null> {
        const input = String(args.values.input ?? "");
        // JSON.stringify produces a spec-correct string literal: it escapes
        // the backslash and quote this used to handle, and also the control
        // characters it did not. Slicing off the surrounding quotes leaves
        // the escaped inner text this function is meant to emit.
        return JSON.stringify(input).slice(1, -1);
      },
    },
    {
      name: "json.minify",
      description: "Remove unnecessary whitespace from a valid JSON string.",
      args: [
        {
          type: "editor",
          language: "json",
          name: "input",
          label: "Input",
          placeholder: '{ "foo": "bar" }',
        },
      ],
      async onRender(_ctx: Context, args: CallTemplateFunctionArgs): Promise<string | null> {
        const input = String(args.values.input ?? "");
        try {
          return minifyJSON(input);
        } catch {
          return input;
        }
      },
    },
  ],
};

interface JsonParseContext {
  source?: string;
}

interface JsonWithSourceAccess {
  parse(
    text: string,
    reviver?: (this: unknown, key: string, value: unknown, context?: JsonParseContext) => unknown,
  ): unknown;
  rawJSON?: (text: string) => object;
}

interface JSONPathMatch {
  value: unknown;
  parent: unknown;
  parentProperty: string | number | null;
}

const jsonWithSourceAccess = JSON as unknown as JsonWithSourceAccess;

function minifyJSON(input: string): string {
  // Validate first so invalid JSON still returns the caller's original text.
  JSON.parse(input);

  let out = "";
  let chunkStart = 0;
  let inString = false;

  for (let i = 0; i < input.length; i++) {
    const code = input.charCodeAt(i);
    if (inString) {
      if (code === 0x5c /* \ */) {
        i += 1;
      } else if (code === 0x22 /* " */) {
        inString = false;
      }
      continue;
    }

    if (code === 0x22 /* " */) {
      inString = true;
    } else if (
      code === 0x20 /* space */ ||
      code === 0x09 /* \t */ ||
      code === 0x0a /* \n */ ||
      code === 0x0d /* \r */
    ) {
      if (chunkStart < i) {
        out += input.slice(chunkStart, i);
      }
      chunkStart = i + 1;
    }
  }

  if (chunkStart < input.length) {
    out += input.slice(chunkStart);
  }

  return out;
}

function parseJSONWithRawNumbers(body: string): {
  parsed: unknown;
  rawNumbers: WeakMap<object, Map<string, string>>;
  rootRawNumber: string | undefined;
} {
  const rawNumbers = new WeakMap<object, Map<string, string>>();
  const parsed = jsonWithSourceAccess.parse(body, function (key, value, context) {
    if (
      typeof value === "number" &&
      context?.source !== undefined &&
      context.source !== String(value) &&
      typeof this === "object" &&
      this !== null
    ) {
      let byKey = rawNumbers.get(this);
      if (byKey === undefined) {
        byKey = new Map();
        rawNumbers.set(this, byKey);
      }
      byKey.set(key, context.source);
    }
    return value;
  });

  let rootRawNumber: string | undefined;
  if (typeof parsed === "number") {
    const trimmed = body.trim();
    if (trimmed !== String(parsed)) {
      rootRawNumber = trimmed;
    }
  }

  return { parsed, rawNumbers, rootRawNumber };
}

function rawNumberForMatch(
  match: JSONPathMatch,
  rawNumbers: WeakMap<object, Map<string, string>>,
  rootRawNumber: string | undefined,
): string | undefined {
  if (typeof match.value !== "number") {
    return undefined;
  }
  if (match.parent == null && match.parentProperty == null) {
    return rootRawNumber;
  }
  if (typeof match.parent === "object" && match.parent !== null && match.parentProperty != null) {
    const key = String(match.parentProperty);
    if (
      Object.hasOwn(match.parent, key) &&
      Object.is((match.parent as Record<string, unknown>)[key], match.value)
    ) {
      return rawNumbers.get(match.parent)?.get(key);
    }
  }
  return undefined;
}

function toRawJSON(raw: string, fallback: unknown): unknown {
  return typeof jsonWithSourceAccess.rawJSON === "function"
    ? jsonWithSourceAccess.rawJSON(raw)
    : fallback;
}

function stringifyWithRawNumbers(
  o: unknown,
  rawNumbers: WeakMap<object, Map<string, string>>,
  formatted = false,
): string {
  return JSON.stringify(
    o,
    function (this: unknown, key: string, value: unknown): unknown {
      if (typeof value === "number" && typeof this === "object" && this !== null) {
        const raw = rawNumbers.get(this)?.get(key);
        if (raw !== undefined) {
          return toRawJSON(raw, value);
        }
      }
      return value;
    },
    formatted ? 2 : undefined,
  );
}

export type JSONPathResult = "first" | "join" | "all";

export function filterJSONPath(
  body: string,
  path: string,
  result: JSONPathResult,
  join: string | null,
  formatted = false,
): string {
  const { parsed, rawNumbers, rootRawNumber } = parseJSONWithRawNumbers(body);
  const matches = JSONPath({ path, json: parsed, resultType: "all" });

  if (matches == null) {
    return "";
  }

  if (!Array.isArray(matches)) {
    return objToStr(matches, rawNumbers, formatted);
  }

  const entries = matches as JSONPathMatch[];
  if (result === "first") {
    const first = entries[0];
    if (first == null) {
      return "";
    }
    const raw = rawNumberForMatch(first, rawNumbers, rootRawNumber);
    if (raw !== undefined) {
      return raw;
    }
    return objToStr(first.value ?? "", rawNumbers, formatted);
  }

  if (result === "join") {
    return entries
      .map((entry) => {
        const raw = rawNumberForMatch(entry, rawNumbers, rootRawNumber);
        return raw !== undefined ? raw : objToStr(entry.value, rawNumbers, false);
      })
      .join(join ?? "");
  }

  const allValues = entries.map((entry) => {
    const raw = rawNumberForMatch(entry, rawNumbers, rootRawNumber);
    return raw !== undefined ? toRawJSON(raw, entry.value) : entry.value;
  });
  return stringifyWithRawNumbers(allValues, rawNumbers, formatted);
}

function objToStr(
  o: unknown,
  rawNumbers: WeakMap<object, Map<string, string>>,
  formatted = false,
): string {
  if (
    Object.prototype.toString.call(o) === "[object Array]" ||
    Object.prototype.toString.call(o) === "[object Object]"
  ) {
    return stringifyWithRawNumbers(o, rawNumbers, formatted);
  }
  return String(o);
}
