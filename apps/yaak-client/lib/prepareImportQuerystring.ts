import type { HttpUrlParameter } from "@yaakapp-internal/models";
import { generateId } from "@yaakapp-internal/lib/generateId";

export function prepareImportQuerystring(
  url: string,
): { url: string; urlParameters: HttpUrlParameter[] } | null {
  const hash = url.indexOf("#");
  const beforeFragment = hash < 0 ? url : url.slice(0, hash);
  const question = beforeFragment.indexOf("?");
  if (question < 0) return null;
  const baseUrl = beforeFragment.slice(0, question) + (hash < 0 ? "" : url.slice(hash));
  const querystring = beforeFragment.slice(question + 1);

  // No querystring in url
  if (!querystring) {
    return null;
  }

  const parsedParams = Array.from(new URLSearchParams(querystring).entries());
  const urlParameters: HttpUrlParameter[] = parsedParams.map(([name, value]) => ({
    name,
    value,
    enabled: true,
    id: generateId(),
  }));

  return { url: baseUrl, urlParameters };
}
