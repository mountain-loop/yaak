import type { RequestVersionComparison } from "@yaakapp-internal/models";

/**
 * What the response history button shows.
 *
 * - `history` / `pinned`: the plain icon, as it has always been.
 * - `older_request`: pinned to an older response whose request has since
 *   changed, so it says so.
 * - `back`: an older request's content is loaded, and the way back is open.
 */
export type HistoryButtonState = "history" | "pinned" | "older_request" | "back";

export function historyButtonState({
  isLatest,
  comparison,
  canGoBack,
}: {
  /** Whether the selected response is the newest one. */
  isLatest: boolean;
  /** The selected response's version against the live request, if it has one. */
  comparison: RequestVersionComparison | null;
  /** Whether a return point exists that differs from the live request. */
  canGoBack: boolean;
}): HistoryButtonState {
  if (canGoBack) return "back";
  if (isLatest) return "history";
  return comparison?.differs ? "older_request" : "pinned";
}

export interface RequestVersionMenuAction {
  label: string;
  icon: "git_branch" | "copy" | "history";
  onSelect: () => void;
}

/**
 * The history menu's entries for the selected response's request. Offered only
 * when that request differs from the live one, on any response — the newest
 * included, where they are the only sign of it.
 */
export function requestVersionMenuActions(
  comparison: RequestVersionComparison | null,
  actions: {
    viewDiff: (comparison: RequestVersionComparison) => void;
    duplicate: (comparison: RequestVersionComparison) => void;
    load: (comparison: RequestVersionComparison) => void;
  },
): RequestVersionMenuAction[] {
  if (comparison == null || !comparison.differs) return [];
  return [
    {
      label: "View request diff",
      icon: "git_branch",
      onSelect: () => actions.viewDiff(comparison),
    },
    {
      label: "Duplicate as new request",
      icon: "copy",
      onSelect: () => actions.duplicate(comparison),
    },
    { label: "Load this request", icon: "history", onSelect: () => actions.load(comparison) },
  ];
}
