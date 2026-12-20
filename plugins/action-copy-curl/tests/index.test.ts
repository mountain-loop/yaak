import { describe, expect, test } from "vite-plus/test";
import { convertToCurl } from "../src";

describe("exporter-curl", () => {
  test("Exports GET with params", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        urlParameters: [
          { name: "a", value: "aaa" },
          { name: "b", value: "bbb", enabled: true },
          { name: "c", value: "ccc", enabled: false },
        ],
      }),
    ).toEqual([`curl 'https://yaak.app?a=aaa&b=bbb'`].join(" \\n  "));
  });

  test("Exports GET with params and hash", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app/path#section",
        urlParameters: [
          { name: "a", value: "aaa" },
          { name: "b", value: "bbb", enabled: true },
          { name: "c", value: "ccc", enabled: false },
        ],
      }),
    ).toEqual([`curl 'https://yaak.app/path?a=aaa&b=bbb#section'`].join(" \\n  "));
  });

  test("Exports POST with url form data", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        method: "POST",
        bodyType: "application/x-www-form-urlencoded",
        body: {
          form: [
            { name: "a", value: "aaa" },
            { name: "note=1", value: "A&B+C 50% café!", enabled: true },
            { name: "c", value: "ccc", enabled: false },
          ],
        },
      }),
    ).toEqual(
      [
        `curl -X POST 'https://yaak.app'`,
        `--data 'a=aaa'`,
        `--data 'note%3D1=A%26B%2BC%2050%25%20caf%C3%A9%21'`,
      ].join(" \\\n  "),
    );
  });

  test("Exports POST with GraphQL data", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        method: "POST",
        bodyType: "graphql",
        body: {
          query: "{foo,bar}",
          variables: '{"a": "aaa", "b": "bbb"}',
        },
      }),
    ).toEqual(
      [
        `curl -X POST 'https://yaak.app'`,
        `--data '{"query":"{foo,bar}","variables":{"a":"aaa","b":"bbb"}}'`,
      ].join(" \\\n  "),
    );
  });

  test("Exports POST with GraphQL operation name", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        method: "POST",
        bodyType: "graphql",
        body: {
          query: "query Foo { foo } query Bar { bar }",
          operationName: "Foo",
        },
      }),
    ).toEqual(
      [
        `curl -X POST 'https://yaak.app'`,
        `--data '{"query":"query Foo { foo } query Bar { bar }","operationName":"Foo"}'`,
      ].join(" \\\n  "),
    );
  });

  test("Exports POST with GraphQL data no variables", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        method: "POST",
        bodyType: "graphql",
        body: {
          query: "{foo,bar}",
        },
      }),
    ).toEqual(
      [`curl -X POST 'https://yaak.app'`, `--data '{"query":"{foo,bar}"}'`].join(" \\\n  "),
    );
  });

  test("Exports PUT with multipart form", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        method: "PUT",
        bodyType: "multipart/form-data",
        body: {
          form: [
            { name: "a", value: "aaa" },
            { name: "b", value: "bbb", enabled: true },
            { name: "c", value: "ccc", enabled: false },
            { name: "f", file: "/foo/bar.png", contentType: "image/png" },
          ],
        },
      }),
    ).toEqual(
      [
        `curl -X PUT 'https://yaak.app'`,
        `--form-string 'a=aaa'`,
        `--form-string 'b=bbb'`,
        "--form 'f=@/foo/bar.png;type=image/png'",
      ].join(" \\\n  "),
    );
  });

  test("Exports JSON body", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        method: "POST",
        bodyType: "application/json",
        body: {
          text: `{"foo":"bar's"}`,
        },
        headers: [{ name: "Content-Type", value: "application/json" }],
      }),
    ).toEqual(
      [
        `curl -X POST 'https://yaak.app'`,
        `--header 'Content-Type: application/json'`,
        `--data '{"foo":"bar'\\''s"}'`,
      ].join(" \\\n  "),
    );
  });

  test("Quotes an apostrophe so the command still parses", async () => {
    // POSIX single quotes take no escapes: `\'` ends the string one
    // character early and everything after it is left dangling, so the copied
    // command is a syntax error rather than a request.
    const command = await convertToCurl({
      url: "https://yaak.app/it's",
      method: "POST",
      bodyType: "application/json",
      body: { text: `{"note":"don't stop"}` },
      headers: [{ name: "X-Note", value: "it's fine" }],
    });

    expect(command).toEqual(
      [
        `curl -X POST 'https://yaak.app/it'\\''s'`,
        `--header 'X-Note: it'\\''s fine'`,
        `--data '{"note":"don'\\''t stop"}'`,
      ].join(" \\\n  "),
    );
  });

  test("Quotes a file form field so its type suffix survives", async () => {
    // A bare `;` separates commands, so an unquoted `f=@x.png;type=image/png`
    // reaches curl as `f=@x.png` and the rest runs as its own command.
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        method: "POST",
        bodyType: "multipart/form-data",
        body: { form: [{ name: "f", file: "/my files/a.png", contentType: "image/png" }] },
      }),
    ).toEqual(
      [`curl -X POST 'https://yaak.app'`, `--form 'f=@/my files/a.png;type=image/png'`].join(
        " \\\n  ",
      ),
    );
  });
  test("Exports multi-line JSON body", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        method: "POST",
        bodyType: "application/json",
        body: {
          text: `{"foo":"bar",\n"baz":"qux"}`,
        },
        headers: [{ name: "Content-Type", value: "application/json" }],
      }),
    ).toEqual(
      [
        `curl -X POST 'https://yaak.app'`,
        `--header 'Content-Type: application/json'`,
        `--data '{"foo":"bar",\n"baz":"qux"}'`,
      ].join(" \\\n  "),
    );
  });

  test("Exports headers", async () => {
    expect(
      await convertToCurl({
        headers: [
          { name: "a", value: "aaa" },
          { name: "b", value: "bbb", enabled: true },
          { name: "c", value: "ccc", enabled: false },
        ],
      }),
    ).toEqual([`curl ''`, `--header 'a: aaa'`, `--header 'b: bbb'`].join(" \\\n  "));
  });

  test("Basic auth", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "basic",
        authentication: {
          username: "user",
          password: "pass",
        },
      }),
    ).toEqual([`curl 'https://yaak.app'`, `--user 'user:pass'`].join(" \\\n  "));
  });

  test("Basic auth disabled", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "basic",
        authentication: {
          disabled: true,
          username: "user",
          password: "pass",
        },
      }),
    ).toEqual([`curl 'https://yaak.app'`].join(" \\\n  "));
  });

  test("Broken basic auth", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "basic",
        authentication: {},
      }),
    ).toEqual([`curl 'https://yaak.app'`, `--user ':'`].join(" \\\n  "));
  });

  test("Digest auth", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "digest",
        authentication: {
          username: "user",
          password: "pass",
        },
      }),
    ).toEqual([`curl 'https://yaak.app'`, `--digest --user 'user:pass'`].join(" \\\n  "));
  });

  test("Bearer auth", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "bearer",
        authentication: {
          token: "tok",
        },
      }),
    ).toEqual([`curl 'https://yaak.app'`, `--header 'Authorization: Bearer tok'`].join(" \\\n  "));
  });

  test("Bearer auth with custom prefix", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "bearer",
        authentication: {
          token: "abc123",
          prefix: "Token",
        },
      }),
    ).toEqual(
      [`curl 'https://yaak.app'`, `--header 'Authorization: Token abc123'`].join(" \\\n  "),
    );
  });

  test("Bearer auth with empty prefix", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "bearer",
        authentication: {
          token: "xyz789",
          prefix: "",
        },
      }),
    ).toEqual([`curl 'https://yaak.app'`, `--header 'Authorization: xyz789'`].join(" \\\n  "));
  });

  test("Broken bearer auth", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "bearer",
        authentication: {
          username: "user",
          password: "pass",
        },
      }),
    ).toEqual([`curl 'https://yaak.app'`, `--header 'Authorization: Bearer'`].join(" \\\n  "));
  });

  test("AWS v4 auth", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "auth-aws-sig-v4",
        authentication: {
          accessKeyId: "ak",
          secretAccessKey: "sk",
          sessionToken: "",
          region: "us-east-1",
          service: "s3",
        },
      }),
    ).toEqual(
      [`curl 'https://yaak.app'`, "--aws-sigv4 aws:amz:us-east-1:s3", `--user 'ak:sk'`].join(
        " \\\n  ",
      ),
    );
  });

  test("AWS v4 auth with session", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "auth-aws-sig-v4",
        authentication: {
          accessKeyId: "ak",
          secretAccessKey: "sk",
          sessionToken: "st",
          region: "us-east-1",
          service: "s3",
        },
      }),
    ).toEqual(
      [
        `curl 'https://yaak.app'`,
        "--aws-sigv4 aws:amz:us-east-1:s3",
        `--user 'ak:sk'`,
        `--header 'X-Amz-Security-Token: st'`,
      ].join(" \\\n  "),
    );
  });

  test("API key auth header", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "apikey",
        authentication: {
          location: "header",
          key: "X-Header",
          value: "my-token",
        },
      }),
    ).toEqual([`curl 'https://yaak.app'`, `--header 'X-Header: my-token'`].join(" \\\n  "));
  });

  test("API key auth header query", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app?hi=there",
        urlParameters: [{ name: "param", value: "hi" }],
        authenticationType: "apikey",
        authentication: {
          location: "query",
          key: "foo",
          value: "bar",
        },
      }),
    ).toEqual([`curl 'https://yaak.app?hi=there&param=hi&foo=bar'`].join(" \\\n  "));
  });

  test("API key auth header query with params", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        urlParameters: [{ name: "param", value: "hi" }],
        authenticationType: "apikey",
        authentication: {
          location: "query",
          key: "foo",
          value: "bar",
        },
      }),
    ).toEqual([`curl 'https://yaak.app?param=hi&foo=bar'`].join(" \\\n  "));
  });

  test("API key auth header default", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "apikey",
        authentication: {
          location: "header",
        },
      }),
    ).toEqual([`curl 'https://yaak.app'`, `--header 'X-Api-Key: '`].join(" \\\n  "));
  });

  test("API key auth query", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "apikey",
        authentication: {
          location: "query",
          key: "foo",
          value: "bar-baz",
        },
      }),
    ).toEqual([`curl 'https://yaak.app?foo=bar-baz'`].join(" \\\n  "));
  });

  test("API key auth query with existing", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app?foo=bar&baz=qux",
        authenticationType: "apikey",
        authentication: {
          location: "query",
          key: "hi",
          value: "there",
        },
      }),
    ).toEqual([`curl 'https://yaak.app?foo=bar&baz=qux&hi=there'`].join(" \\\n  "));
  });

  test("API key auth query default", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app?foo=bar&baz=qux",
        authenticationType: "apikey",
        authentication: {
          location: "query",
        },
      }),
    ).toEqual([`curl 'https://yaak.app?foo=bar&baz=qux&token='`].join(" \\\n  "));
  });

  test("API key auth disabled", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        authenticationType: "apikey",
        authentication: {
          disabled: true,
          location: "header",
          key: "X-Header",
          value: "my-token",
        },
      }),
    ).toEqual([`curl 'https://yaak.app'`].join(" \\\n  "));
  });

  test("Stale body data", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        bodyType: "none",
        body: {
          text: "ignore me",
        },
      }),
    ).toEqual([`curl 'https://yaak.app'`].join(" \\\n  "));
  });

  test("Exports the file of a binary body", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        method: "POST",
        bodyType: "binary",
        body: { filePath: "/my files/it's.bin", text: "stale" },
      }),
    ).toEqual(
      [`curl -X POST 'https://yaak.app'`, `--data-binary '@/my files/it'\\''s.bin'`].join(
        " \\\n  ",
      ),
    );
  });

  test("Exports no data for a binary body without a file", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        method: "POST",
        bodyType: "binary",
        body: {},
      }),
    ).toEqual(`curl -X POST 'https://yaak.app'`);
  });

  test("Keeps form text literal", async () => {
    expect(
      await convertToCurl({
        url: "https://yaak.app",
        method: "POST",
        bodyType: "multipart/form-data",
        body: {
          form: [
            { name: "handle", value: "@yaak" },
            { name: "xml", value: "<a>1</a>" },
            { name: "opts", value: "hello;type=text/plain" },
          ],
        },
      }),
    ).toEqual(
      [
        `curl -X POST 'https://yaak.app'`,
        `--form-string 'handle=@yaak'`,
        `--form-string 'xml=<a>1</a>'`,
        `--form-string 'opts=hello;type=text/plain'`,
      ].join(" \\\n  "),
    );
  });
});
