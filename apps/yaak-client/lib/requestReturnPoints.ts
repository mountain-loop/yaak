import { useQuery } from "@tanstack/react-query";
import type { ModelPayload, RequestVersionComparison } from "@yaakapp-internal/models";
import { queryClient } from "./queryClient";
import { rpc } from "./rpc";

/**
 * Where "Back to current request" goes.
 *
 * The backend owns it: Load saves what the request held as its return point,
 * and the backend lets it go on Back, on any send (the CLI's included, app
 * open or not), when the request reaches that content again, and when the
 * request is deleted. All a client does is ask for it, and ask again when a
 * write touches the request.
 */
function queryKey(requestId: string | null) {
  return ["request_return_point", requestId];
}

/** The request's return point next to the live request, or null when there is none. */
export function useReturnPoint(requestId: string | null): RequestVersionComparison | null {
  const { data } = useQuery({
    queryKey: queryKey(requestId),
    enabled: requestId != null,
    queryFn: () =>
      rpc<RequestVersionComparison | null>("models_request_return_point", {
        requestId: requestId!,
      }),
  });
  return requestId == null ? null : (data ?? null);
}

/** What a send creates, one per send, each naming the request it sent */
const SEND_MODELS = ["http_response", "grpc_connection", "websocket_connection"];
const REQUEST_MODELS = ["http_request", "grpc_request", "websocket_request"];

/**
 * The requests whose return point a batch of writes could have changed: the
 * request itself written or deleted (Load, Back, an edit that reaches the saved
 * content), or a send of it starting. Covers writes from this window, other
 * windows and other processes alike, so every open client stays in step.
 */
export function requestsTouchedBy(payloads: ModelPayload[]): string[] {
  const ids = new Set<string>();
  for (const payload of payloads) {
    const model = payload.model as { model: string; id: string; requestId?: string };
    if (REQUEST_MODELS.includes(model.model)) {
      ids.add(model.id);
    } else if (
      SEND_MODELS.includes(model.model) &&
      payload.change.type === "upsert" &&
      payload.change.created &&
      model.requestId
    ) {
      ids.add(model.requestId);
    }
  }
  return Array.from(ids);
}

export function refreshReturnPoints(payloads: ModelPayload[]) {
  for (const requestId of requestsTouchedBy(payloads)) {
    refreshReturnPoint(requestId);
  }
}

export function refreshReturnPoint(requestId: string) {
  void queryClient.invalidateQueries({ queryKey: queryKey(requestId) });
}
