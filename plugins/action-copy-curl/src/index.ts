import type { HttpRequest, PluginDefinition } from "@yaakapp/api";

const NEWLINE = "\\\n ";

export const plugin: PluginDefinition = {
  httpRequestActions: [
    {
      label: "Copy as Curl",
      icon: "copy",
      async onSelect(ctx, args) {
        const rendered_request = await ctx.httpRequest.render({
          httpRequest: args.httpRequest,
          purpose: "send",
        });
        const data = await convertToCurl(rendered_request);
        await ctx.clipboard.copyText(data);
        await ctx.toast.show({
          message: "Command copied to clipboard",
          icon: "copy",
          color: "success",
        });
      },
    },
  ],
};

export async function convertToCurl(request: Partial<HttpRequest>) {
  const xs = ["curl"];

  // Add method and URL all on first line
  if (request.method) xs.push("-X", request.method);

  // Build final URL with parameters (compatible with old curl)
  let finalUrl = request.url || "";
  const urlParams = (request.urlParameters ?? []).filter(onlyEnabled);
  if (urlParams.length > 0) {
    // Build url
    const [base, hash] = finalUrl.split("#");
    const separator = base?.includes("?") ? "&" : "?";
    const queryString = urlParams
      .map((p) => `${encodeURIComponent(p.name)}=${encodeURIComponent(p.value)}`)
      .join("&");
    finalUrl = base + separator + queryString + (hash ? `#${hash}` : "");
  }

  // Add API key authentication
  if (request.authenticationType === "apikey" && request.authentication?.disabled !== true) {
    if (request.authentication?.location === "query") {
      const sep = finalUrl.includes("?") ? "&" : "?";
      finalUrl = [
        finalUrl,
        sep,
        encodeURIComponent(request.authentication?.key ?? "token"),
        "=",
        encodeURIComponent(request.authentication?.value ?? ""),
      ].join("");
    } else {
      request.headers = request.headers ?? [];
      request.headers.push({
        name: request.authentication?.key ?? "X-Api-Key",
        value: request.authentication?.value ?? "",
      });
    }
  }

  xs.push(quote(finalUrl));
  xs.push(NEWLINE);

  // Add headers
  for (const h of (request.headers ?? []).filter(onlyEnabled)) {
    xs.push("--header", quote(`${h.name}: ${h.value}`));
    xs.push(NEWLINE);
  }

  // Add form params
  const type = request.bodyType ?? "none";
  if (
    (type === "multipart/form-data" || type === "application/x-www-form-urlencoded") &&
    Array.isArray(request.body?.form)
  ) {
    for (const p of (request.body?.form ?? []).filter(onlyEnabled)) {
      if (type === "application/x-www-form-urlencoded") {
        xs.push(
          "--data",
          quote(`${encodeFormComponent(p.name)}=${encodeFormComponent(p.value ?? "")}`),
        );
      } else if (p.file) {
        let v = `${p.name}=@${p.file}`;
        v += p.contentType ? `;type=${p.contentType}` : "";
        // A bare `;` separates commands and a path can hold spaces, so this
        // argument needs quoting like every other one.
        xs.push("--form", quote(v));
      } else {
        // `--form` reads a value starting with `@` or `<` from a local file.
        const flag = /^[@<]/.test(p.value ?? "") ? "--form-string" : "--form";
        xs.push(flag, quote(`${p.name}=${p.value}`));
      }
      xs.push(NEWLINE);
    }
  } else if (type === "graphql" && typeof request.body?.query === "string") {
    const body = {
      query: request.body.query || "",
      variables: maybeParseJSON(request.body.variables, undefined),
      operationName: request.body.operationName || undefined,
    };
    xs.push("--data", quote(JSON.stringify(body)));
    xs.push(NEWLINE);
  } else if (type === "binary") {
    // The body is the file itself, and any leftover `text` is never sent.
    if (typeof request.body?.filePath === "string" && request.body.filePath) {
      xs.push("--data-binary", quote(`@${request.body.filePath}`));
      xs.push(NEWLINE);
    }
  } else if (type !== "none" && typeof request.body?.text === "string") {
    xs.push("--data", quote(request.body.text));
    xs.push(NEWLINE);
  }

  // Add basic/digest authentication
  if (request.authentication?.disabled !== true) {
    if (request.authenticationType === "basic" || request.authenticationType === "digest") {
      if (request.authenticationType === "digest") xs.push("--digest");
      xs.push(
        "--user",
        quote(
          `${request.authentication?.username ?? ""}:${request.authentication?.password ?? ""}`,
        ),
      );
      xs.push(NEWLINE);
    }

    // Add bearer authentication
    if (request.authenticationType === "bearer") {
      const value =
        `${request.authentication?.prefix ?? "Bearer"} ${request.authentication?.token ?? ""}`.trim();
      xs.push("--header", quote(`Authorization: ${value}`));
      xs.push(NEWLINE);
    }

    if (request.authenticationType === "auth-aws-sig-v4") {
      xs.push(
        "--aws-sigv4",
        [
          "aws",
          "amz",
          request.authentication?.region ?? "",
          request.authentication?.service ?? "",
        ].join(":"),
      );
      xs.push(NEWLINE);
      xs.push(
        "--user",
        quote(
          `${request.authentication?.accessKeyId ?? ""}:${request.authentication?.secretAccessKey ?? ""}`,
        ),
      );
      if (request.authentication?.sessionToken) {
        xs.push(NEWLINE);
        xs.push("--header", quote(`X-Amz-Security-Token: ${request.authentication.sessionToken}`));
      }
      xs.push(NEWLINE);
    }
  }

  // Remove trailing newline
  if (xs[xs.length - 1] === NEWLINE) {
    xs.splice(xs.length - 1, 1);
  }

  return xs.join(" ");
}

function encodeFormComponent(value: string): string {
  // Match the native HTTP sender, which only leaves RFC 3986 unreserved characters as-is.
  return encodeURIComponent(value).replace(
    /[!'()*]/g,
    (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`,
  );
}

function quote(arg: string): string {
  // A single-quoted POSIX string takes no escapes, so `\'` does not close it:
  // the string ends one character early and the rest of the command is left
  // dangling. Step out of the quotes, emit an escaped quote, step back in.
  const escaped = arg.replace(/'/g, `'\\''`);
  return `'${escaped}'`;
}

function onlyEnabled(v: { name?: string; enabled?: boolean }): boolean {
  return v.enabled !== false && !!v.name;
}

function maybeParseJSON<T>(v: string, fallback: T) {
  try {
    return JSON.parse(v);
  } catch {
    return fallback;
  }
}
