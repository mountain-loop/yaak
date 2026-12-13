import type { Folder, Workspace } from "@yaakapp-internal/models";
import { expect, test } from "vite-plus/test";
import { inheritedQueryParameters } from "./inheritedQueryParameters";
import { prepareImportQuerystring } from "./prepareImportQuerystring";

const pair = (name: string, value = "", enabled = true) => ({ name, value, enabled });
const workspace = {
  model: "workspace",
  urlParameters: [pair("tag", "base"), pair("Tag"), pair("app name"), pair("hide")],
} as Workspace;
const folder = {
  model: "folder",
  urlParameters: [pair("tag", "one"), pair("hide", "", false), pair("tag", "two")],
} as Folder;
const child = { model: "folder", urlParameters: [pair("page", "1")] } as Folder;
const parents = [child, folder, workspace];

test("sources and repeated names follow the closest definition, including disabled rows", () => {
  const inherited = inheritedQueryParameters(parents, []);
  expect(inherited.map(({ pair, source }) => [pair.name, pair.value, source])).toEqual([
    ["Tag", "", workspace],
    ["app name", "", workspace],
    ["tag", "one", folder],
    ["tag", "two", folder],
    ["page", "1", child],
  ]);
  for (const enabled of [true, false]) {
    const result = inheritedQueryParameters(parents, [pair("tag", "override", enabled)]);
    expect(result).toEqual(inherited.filter((p) => p.source !== folder));
  }
  expect(inheritedQueryParameters(parents, [])).toEqual(inherited);
});

test("typing, removing and pasting a query agree without importing parent values", () => {
  const url = "https://example.test/:id?app%20name=a%2Bb&tag=&tag=2#frag?Tag=no";
  const typed = inheritedQueryParameters(parents, [], url);
  expect(typed.map((p) => p.pair.name)).toEqual(["Tag", "page"]);
  const pasted = prepareImportQuerystring(url)!;
  expect(pasted.url).toBe("https://example.test/:id#frag?Tag=no");
  expect(pasted.urlParameters.map((p) => [p.name, p.value])).toEqual([
    ["app name", "a+b"],
    ["tag", ""],
    ["tag", "2"],
  ]);
  expect(inheritedQueryParameters(parents, pasted.urlParameters, pasted.url)).toEqual(typed);
  expect(inheritedQueryParameters(parents, [], pasted.url)).toHaveLength(5);
  expect(prepareImportQuerystring(pasted.url)).toBeNull();
  expect(inheritedQueryParameters([], [], url)).toEqual([]);
});
