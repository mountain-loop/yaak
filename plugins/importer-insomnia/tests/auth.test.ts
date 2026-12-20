import { describe, expect, test } from "vite-plus/test";
import YAML from "yaml";
import { convertInsomnia } from "../src";

const importers = {
  v4: (authentication: unknown) =>
    JSON.stringify({
      _type: "export",
      __export_format: 4,
      resources: [
        { _id: "wrk_1", _type: "workspace", name: "Auth" },
        {
          _id: "req_1",
          _type: "request",
          parentId: "wrk_1",
          name: "Request",
          method: "GET",
          url: "https://yaak.app",
          authentication,
        },
      ],
    }),
  v5: (authentication: unknown) =>
    YAML.stringify({
      type: "collection.insomnia.rest/5.0",
      name: "Auth",
      meta: { id: "wrk_1" },
      environments: { meta: { id: "env_1" }, name: "Base", data: {} },
      collection: [
        {
          meta: { id: "req_1" },
          name: "Request",
          method: "GET",
          url: "https://yaak.app",
          authentication,
        },
      ],
    }),
};

describe.each(Object.entries(importers))("importer-insomnia %s authentication", (_, build) => {
  const convert = (authentication: unknown) => {
    const request = convertInsomnia(build(authentication))!.resources.httpRequests[0]!;
    return {
      authenticationType: request.authenticationType,
      authentication: request.authentication,
    };
  };

  test.each([
    ["header", { location: "header", key: "X-Key", value: "secret" }],
    ["queryParams", { location: "query", key: "X-Key", value: "secret" }],
    ["cookie", { location: "header", key: "Cookie", value: "X-Key=secret" }],
  ])("API key added to %s", (addTo, expected) => {
    expect(convert({ type: "apikey", key: "X-Key", value: "secret", addTo })).toEqual({
      authenticationType: "apikey",
      authentication: expected,
    });
  });

  test("OAuth 2 authorization code with PKCE", () => {
    expect(
      convert({
        type: "oauth2",
        grantType: "authorization_code",
        authorizationUrl: "https://example.com/authorize",
        accessTokenUrl: "https://example.com/token",
        clientId: "id",
        clientSecret: "secret",
        redirectUrl: "https://example.com/callback",
        scope: "read",
        usePkce: true,
      }),
    ).toEqual({
      authenticationType: "oauth2",
      authentication: {
        grantType: "authorization_code",
        authorizationUrl: "https://example.com/authorize",
        accessTokenUrl: "https://example.com/token",
        clientId: "id",
        clientSecret: "secret",
        redirectUri: "https://example.com/callback",
        scope: "read",
        usePkce: true,
        pkceChallengeMethod: "S256",
        credentials: "basic",
        headerPrefix: "Bearer",
      },
    });
  });

  test("OAuth 2 client credentials sent in the body without a prefix", () => {
    expect(
      convert({
        type: "oauth2",
        grantType: "client_credentials",
        accessTokenUrl: "https://example.com/token",
        clientId: "id",
        clientSecret: "secret",
        credentialsInBody: true,
        tokenPrefix: "NO_PREFIX",
      }),
    ).toEqual({
      authenticationType: "oauth2",
      authentication: {
        grantType: "client_credentials",
        accessTokenUrl: "https://example.com/token",
        clientId: "id",
        clientSecret: "secret",
        credentials: "body",
        headerPrefix: "",
      },
    });
  });

  test("Digest", () => {
    expect(convert({ type: "digest", username: "user", password: "pass" })).toEqual({
      authenticationType: "digest",
      authentication: { username: "user", password: "pass" },
    });
  });

  test("NTLM", () => {
    expect(convert({ type: "ntlm", username: "user", password: "pass" })).toEqual({
      authenticationType: "windows",
      authentication: { username: "user", password: "pass" },
    });
  });

  test("AWS IAM", () => {
    const values = {
      accessKeyId: "key",
      secretAccessKey: "secret",
      sessionToken: "token",
      region: "us-east-1",
      service: "s3",
    };
    expect(convert({ type: "iam", ...values })).toEqual({
      authenticationType: "awsv4",
      authentication: values,
    });
  });

  test("OAuth 1", () => {
    const values = {
      signatureMethod: "HMAC-SHA256",
      consumerKey: "ck",
      consumerSecret: "cs",
      tokenKey: "tk",
      tokenSecret: "ts",
    };
    expect(convert({ type: "oauth1", ...values })).toEqual({
      authenticationType: "oauth1",
      authentication: values,
    });
  });

  test("No auth does not inherit", () => {
    expect(convert({ type: "none" })).toEqual({ authenticationType: "none", authentication: {} });
  });

  test("Disabled auth stays disabled", () => {
    expect(convert({ type: "bearer", token: "secret", disabled: true })).toEqual({
      authenticationType: "bearer",
      authentication: { token: "secret", disabled: true },
    });
  });
});
