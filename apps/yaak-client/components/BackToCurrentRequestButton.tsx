import { Icon } from "@yaakapp-internal/ui";
import { useReturnPoint } from "../lib/requestReturnPoints";
import { backToReturnPoint } from "../lib/restoreRequestVersion";
import { Button } from "./core/Button";

/** Whether a request has a way back that would change it. */
export function useCanGoBack(requestId: string | null): boolean {
  // The backend lets the return point go once the request reaches its content, so
  // this guards only the moment before that write's refresh arrives
  return useReturnPoint(requestId)?.differs === true;
}

/**
 * "Back to current request", while an older request's content is loaded.
 *
 * Shown beside the response history button, and in the empty response pane too:
 * deleting every response must not take away the only way back.
 */
export function BackToCurrentRequestButton({
  requestId,
  className,
}: {
  requestId: string | null;
  className?: string;
}) {
  const canGoBack = useCanGoBack(requestId);
  if (requestId == null || !canGoBack) return null;
  return (
    <Button
      size="2xs"
      variant="border"
      color="notice"
      className={className ?? "font-sans"}
      title="Return to the request as it was before loading an older one"
      leftSlot={<Icon icon="arrow_left" size="sm" />}
      onClick={() => backToReturnPoint(requestId)}
    >
      Back to current request
    </Button>
  );
}
