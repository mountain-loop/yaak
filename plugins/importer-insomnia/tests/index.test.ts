import * as fs from "node:fs";
import * as path from "node:path";
import { describe, expect, test } from "vite-plus/test";
import YAML from "yaml";
import { convertInsomnia } from "../src";

const v4Export = JSON.stringify({
  _type: "export",
  __export_format: 4,
  resources: [
    { _id: "wrk_1", _type: "workspace", name: "Workspace" },
    {
      _id: "fld_1",
      _type: "request_group",
      parentId: "wrk_1",
      name: "Folder",
      headers: [{ name: "X-Team", value: "core" }],
      authentication: { type: "bearer", token: "folder-token" },
    },
    {
      _id: "ws-req_1",
      _type: "websocket_request",
      parentId: "fld_1",
      name: "Socket",
      url: "wss://yaak.app/socket",
      parameters: [{ name: "room", value: "1" }],
      headers: [{ name: "X-Client", value: "yaak" }],
      authentication: { type: "basic", username: "user", password: "pass" },
    },
    {
      _id: "ws-payload_1",
      _type: "websocket_payload",
      parentId: "ws-req_1",
      name: "New Payload",
      mode: "application/json",
      value: '{"hello":"world"}',
    },
  ],
});

describe("importer-yaak", () => {
  const p = path.join(__dirname, "fixtures");
  const fixtures = fs.readdirSync(p);

  for (const fixture of fixtures) {
    if (fixture.includes(".output")) {
      continue;
    }

    test(`Imports ${fixture}`, () => {
      const contents = fs.readFileSync(path.join(p, fixture), "utf-8");
      const expected = fs.readFileSync(
        path.join(p, fixture.replace(/.input\..*/, ".output.json")),
        "utf-8",
      );
      const result = convertInsomnia(contents);
      // console.log(JSON.stringify(result, null, 2))
      expect(result).toEqual(parseJsonOrYaml(expected));
    });
  }

  // An Insomnia v4 export of several workspaces lists every environment in one
  // flat array. Each workspace may only take its own base environment and the
  // sub-environments below it.
  test("Keeps v4 environments in the workspace that owns them", () => {
    const result = convertInsomnia(
      JSON.stringify({
        _type: "export",
        __export_format: 4,
        resources: [
          { _id: "wrk_a", _type: "workspace", name: "A", parentId: null },
          { _id: "wrk_b", _type: "workspace", name: "B", parentId: null },
          { _id: "env_a", _type: "environment", name: "Base", parentId: "wrk_a", data: { h: "a" } },
          {
            _id: "env_a2",
            _type: "environment",
            name: "Dev",
            parentId: "env_a",
            data: { h: "a2" },
          },
          { _id: "env_b", _type: "environment", name: "Base", parentId: "wrk_b", data: { h: "b" } },
          { _id: "env_x", _type: "environment", name: "Orphan", parentId: "fld_1", data: {} },
        ],
      }),
    );

    const environments = (result?.resources.environments ?? []).map((e) => ({
      id: e.id,
      workspaceId: e.workspaceId,
      parentModel: e.parentModel,
      name: e.name,
    }));
    expect(environments).toEqual([
      {
        id: "GENERATE_ID::env_a",
        workspaceId: "GENERATE_ID::wrk_a",
        parentModel: "workspace",
        name: "Base",
      },
      {
        id: "GENERATE_ID::env_a2",
        workspaceId: "GENERATE_ID::wrk_a",
        parentModel: "environment",
        name: "Dev",
      },
      {
        id: "GENERATE_ID::env_b",
        workspaceId: "GENERATE_ID::wrk_b",
        parentModel: "workspace",
        name: "Base",
      },
    ]);
  });

  test("Keys resources by their Insomnia _id, unchanged by a rename", () => {
    const collection = (requestName: string) =>
      YAML.stringify({
        type: "collection.insomnia.rest/5.0",
        name: "Keys",
        meta: { id: "wrk_1" },
        environments: { meta: { id: "env_1" }, name: "Base", data: {} },
        collection: [
          {
            meta: { id: "fld_1" },
            name: "Folder",
            children: [
              {
                meta: { id: "req_1" },
                name: requestName,
                method: "GET",
                url: "https://yaak.app",
              },
            ],
          },
        ],
      });

    const before = convertInsomnia(collection("Original"));
    const after = convertInsomnia(collection("Renamed"));

    expect(before?.sourceKeys?.[before.resources.httpRequests[0]!.id]).toBe("req_1");
    expect(after?.sourceKeys?.[after.resources.httpRequests[0]!.id]).toBe("req_1");
    expect(before?.sourceKeys?.[before.resources.folders[0]!.id]).toBe("fld_1");
    expect(before?.sourceKeys?.[before.resources.workspaces[0]!.id]).toBe("wrk_1");
  });

  test("Imports v4 WebSocket requests with their message", () => {
    expect(convertInsomnia(v4Export)?.resources.websocketRequests).toEqual([
      expect.objectContaining({
        id: "GENERATE_ID::ws-req_1",
        folderId: "GENERATE_ID::fld_1",
        model: "websocket_request",
        name: "Socket",
        url: "wss://yaak.app/socket",
        urlParameters: [{ enabled: true, name: "room", value: "1" }],
        headers: [{ enabled: true, name: "X-Client", value: "yaak" }],
        authenticationType: "basic",
        authentication: { username: "user", password: "pass" },
        message: '{"hello":"world"}',
      }),
    ]);
  });

  test("Keeps v4 folder headers and authentication", () => {
    expect(convertInsomnia(v4Export)?.resources.folders).toEqual([
      expect.objectContaining({
        headers: [{ enabled: true, name: "X-Team", value: "core" }],
        authenticationType: "bearer",
        authentication: { token: "folder-token" },
      }),
    ]);
  });
});

function parseJsonOrYaml(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return YAML.parse(text);
  }
}
