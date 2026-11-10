import type { ModelPayload } from "@yaakapp-internal/models";
import { useKeyValue } from "../hooks/useKeyValue";
import { getKeyValue, setKeyValue } from "./keyValueStore";

/**
 * Where "Back to current request" goes.
 *
 * Loading an older request's content saves what the request held first — the
 * restore's rescue version — and that version is the return point. One per
 * request, stored as a key value so it outlives a restart. Loading again keeps
 * the first one: going back should land on the request as it was before any
 * of this started, not on the previous detour.
 */
const NAMESPACE = "global";

function returnPointKey(requestId: string) {
  return ["request_return_point", requestId];
}

export function getReturnPoint(requestId: string): string | null {
  return getKeyValue<string | null>({
    namespace: NAMESPACE,
    key: returnPointKey(requestId),
    fallback: null,
  });
}

export function setReturnPoint(requestId: string, versionId: string | null): Promise<void> {
  return setKeyValue<string | null>({
    namespace: NAMESPACE,
    key: returnPointKey(requestId),
    value: versionId,
  });
}

export function useReturnPoint(requestId: string | null): string | null {
  const { value } = useKeyValue<string | null>({
    namespace: NAMESPACE,
    key: returnPointKey(requestId ?? "n/a"),
    fallback: null,
  });
  return requestId == null ? null : value;
}

/** What a send creates, one per send, each naming the request it sent */
const SEND_MODELS = ["http_response", "grpc_connection", "websocket_connection"];

/** The requests a batch of writes shows being sent. */
export function requestsSentIn(payloads: ModelPayload[]): string[] {
  const ids = new Set<string>();
  for (const payload of payloads) {
    if (payload.change.type !== "upsert" || !payload.change.created) continue;
    if (!SEND_MODELS.includes(payload.model.model)) continue;
    const requestId = (payload.model as { requestId?: string }).requestId;
    if (requestId) ids.add(requestId);
  }
  return Array.from(ids);
}

/**
 * A send settles which request is current, so it ends the way back: what was
 * sent is now the request, whichever content it came from.
 */
export function clearReturnPointsOnSend(payloads: ModelPayload[]) {
  for (const requestId of requestsSentIn(payloads)) {
    if (getReturnPoint(requestId) == null) continue;
    setReturnPoint(requestId, null).catch((err: unknown) => {
      console.warn("Failed to clear request return point", err);
    });
  }
}
