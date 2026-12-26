import crypto from "node:crypto";
import { describe, expect, test } from "vite-plus/test";
import { plugin } from "../src";

const FORM = "application/x-www-form-urlencoded";

function authorization(url: string, body: string | null, contentType: string): string {
  const result = plugin.authentication!.onApply!(
    {} as never,
    {
      values: {
        consumerKey: "ck",
        consumerSecret: "cs",
        tokenKey: "tk",
        tokenSecret: "ts",
        nonce: "abc123",
        timestamp: "1700000000",
      },
      method: "POST",
      url,
      headers: [{ name: "Content-Type", value: contentType }],
      body,
    } as never,
  ) as { setHeaders: { name: string; value: string }[] };
  return result.setHeaders[0]!.value;
}

function signature(header: string): string {
  return decodeURIComponent(header.match(/oauth_signature="([^"]*)"/)![1]!);
}

// Signs the normalized request parameters (RFC 5849 3.4.1.3.2) without oauth-1.0a
function expected(url: string, before: string, after = ""): string {
  const oauth =
    "oauth_consumer_key=ck&oauth_nonce=abc123&oauth_signature_method=HMAC-SHA1" +
    "&oauth_timestamp=1700000000&oauth_token=tk&oauth_version=1.0";
  const base = ["POST", url, before + oauth + after].map(encodeURIComponent).join("&");
  return crypto.createHmac("sha1", "cs&ts").update(base).digest("base64");
}

describe("form-urlencoded body", () => {
  const url = "https://api.example.com/request";

  test("signs the body parameters", () => {
    const header = authorization(url, "status=hello%20world", FORM);
    expect(signature(header)).toBe(expected(url, "", "&status=hello%20world"));
    expect(header).not.toContain("status");
  });

  test("ignores the charset and case of the content type", () => {
    const header = authorization(
      url,
      "status=hi",
      "Application/X-WWW-Form-Urlencoded; charset=utf-8",
    );
    expect(signature(header)).toBe(expected(url, "", "&status=hi"));
  });

  // The query and body of the RFC 5849 3.4.1.3.1 example, where a3 is in both
  test("combines the body with the query", () => {
    const header = authorization(`${url}?b5=%3D%253D&a3=a&c%40=&a2=r%20b`, "c2&a3=2+q", FORM);
    expect(signature(header)).toBe(expected(url, "a2=r%20b&a3=2%20q&a3=a&b5=%3D%253D&c%40=&c2=&"));
  });

  test("leaves other bodies out of the signature", () => {
    const header = authorization(url, '{"status":"hi"}', "application/json");
    expect(signature(header)).toBe(expected(url, ""));
  });
});
