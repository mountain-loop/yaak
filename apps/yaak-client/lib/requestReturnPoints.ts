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
    // The app's default is not to refetch on mount, but the way back can change
    // while no pane shows it (another window, the CLI), and an invalidation then
    // only marks it stale. Coming back to the request must read it again.
    refetchOnMount: true,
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

/** The last state seen of each send still open, to tell a step from progress */
const openSendStates = new Map<string, string | undefined>();

/**
 * The requests whose return point a batch of writes could have changed: the
 * request itself written or deleted (Load, Back, an edit that reaches the saved
 * content), or a send of it starting or finishing. Covers writes from this
 * window, other windows and other processes alike, so every open client stays
 * in step.
 *
 * Every step of a send counts, not only its start: the desktop creates a
 * response before the send reaches the step that ends the way back (it waits on
 * plugins in between), so a refresh on creation alone can read the way back
 * just before it ends. The send connecting comes after that step, which matters
 * for a stream that stays open for minutes, and so does it closing. Progress
 * writes that keep the same state are left out, so a streaming body doesn't
 * refetch on every chunk.
 */
export function requestsTouchedBy(payloads: ModelPayload[]): string[] {
  const ids = new Set<string>();
  for (const payload of payloads) {
    const model = payload.model as {
      model: string;
      id: string;
      requestId?: string;
      state?: string;
    };
    if (REQUEST_MODELS.includes(model.model)) {
      ids.add(model.id);
    } else if (SEND_MODELS.includes(model.model) && model.requestId) {
      if (payload.change.type !== "upsert") {
        openSendStates.delete(model.id);
        continue;
      }
      const stepped = payload.change.created || openSendStates.get(model.id) !== model.state;
      if (model.state === "closed") openSendStates.delete(model.id);
      else openSendStates.set(model.id, model.state);
      if (stepped) ids.add(model.requestId);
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
