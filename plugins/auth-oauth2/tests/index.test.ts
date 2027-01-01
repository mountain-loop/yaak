import { beforeEach, describe, expect, test, vi } from "vite-plus/test";

const getAuthorizationCode = vi.fn();
vi.mock("../src/grants/authorizationCode", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../src/grants/authorizationCode")>()),
  getAuthorizationCode: (...args: unknown[]) => getAuthorizationCode(...args),
}));

import { plugin } from "../src/index";

type Input = { name?: string; label?: string; inputs?: Input[] };

function findInput(inputs: Input[], label: string): Input | undefined {
  for (const input of inputs) {
    if (input.label === label) return input;
    const nested = input.inputs ? findInput(input.inputs, label) : undefined;
    if (nested) return nested;
  }
  return undefined;
}

describe("authorization code PKCE code verifier", () => {
  beforeEach(() => {
    getAuthorizationCode.mockReset();
    getAuthorizationCode.mockResolvedValue({ response: { access_token: "tok" } });
  });

  async function apply(values: Record<string, string | boolean>) {
    await plugin.authentication?.onApply?.(
      // oxlint-disable-next-line no-explicit-any
      {} as any,
      {
        values: {
          grantType: "authorization_code",
          authorizationUrl: "https://auth.example.com/authorize",
          accessTokenUrl: "https://auth.example.com/token",
          clientId: "client",
          usePkce: true,
          ...values,
        },
        contextId: "ctx",
        // oxlint-disable-next-line no-explicit-any
      } as any,
    );
    return getAuthorizationCode.mock.calls[0]?.[2];
  }

  test("uses the value typed into the Code Verifier input", async () => {
    const args = await plugin.authentication?.args;
    const input = findInput((args ?? []) as Input[], "Code Verifier");
    expect(input?.name).toBeTruthy();

    const opts = await apply({ [input?.name ?? ""]: "my-custom-verifier" });
    expect(opts.pkce.codeVerifier).toBe("my-custom-verifier");
  });

  test("generates a verifier when none is set", async () => {
    const opts = await apply({});
    expect(opts.pkce.codeVerifier).toMatch(/^[A-Za-z0-9\-._~]{43,128}$/);
  });
});
