import type { HttpResponse } from "@yaakapp-internal/models";
import { deleteModel } from "@yaakapp-internal/models";
import { HStack, Icon, formatMillis, HttpStatusTag, SizeTag } from "@yaakapp-internal/ui";
import { differenceInHours, differenceInMinutes, format, isToday, isYesterday } from "date-fns";
import { useDeleteHttpResponses } from "../hooks/useDeleteHttpResponses";
import { useKeyValue } from "../hooks/useKeyValue";
import { useRequestVersion } from "../hooks/useRequestVersion";
import { useReturnPoint } from "../lib/requestReturnPoints";
import { historyButtonState, requestVersionMenuActions } from "../lib/responseHistoryState";
import {
  backToReturnPoint,
  duplicateRequestVersion,
  loadRequestVersion,
} from "../lib/restoreRequestVersion";
import { Button } from "./core/Button";
import { DismissibleBanner } from "./core/DismissibleBanner";
import { Dropdown, type DropdownItem } from "./core/Dropdown";
import { IconButton } from "./core/IconButton";
import { showRequestVersionDiff } from "./RequestVersionDiff";

interface Props {
  responses: HttpResponse[];
  activeResponse: HttpResponse;
  onPinnedResponseId: (id: string) => void;
  className?: string;
}

export const RecentHttpResponsesDropdown = function ResponsePane({
  activeResponse,
  responses,
  onPinnedResponseId,
}: Props) {
  const deleteAllResponses = useDeleteHttpResponses(activeResponse?.requestId);
  const movedActionsBannerId = "response-actions-moved-to-response-menu-2026-07-02-v2";
  const { value: dismissedMovedActions } = useKeyValue<boolean>({
    namespace: "global",
    key: ["dismiss-banner", movedActionsBannerId],
    fallback: false,
  });
  const latestResponseId = responses[0]?.id ?? "n/a";
  const requestId = activeResponse.requestId;

  // The selected response's request against the live one, and the way back from
  // a loaded one. Reading these never writes to the request; only Load and Back do.
  const comparison = useRequestVersion(activeResponse.versionId, requestId);
  const returnPoint = useReturnPoint(requestId);
  const returnComparison = useRequestVersion(returnPoint, requestId);
  const buttonState = historyButtonState({
    isLatest: activeResponse.id === latestResponseId,
    comparison,
    // No way back to content the request already has
    canGoBack: returnComparison?.differs === true,
  });
  const versionItems: DropdownItem[] = requestVersionMenuActions(comparison, {
    viewDiff: showRequestVersionDiff,
    duplicate: (c) => duplicateRequestVersion(c.version),
    load: (c) => loadRequestVersion(c.version),
  }).map((action) => ({
    label: action.label,
    leftSlot: <Icon icon={action.icon} />,
    onSelect: action.onSelect,
  }));

  const responseHistoryItems: DropdownItem[] = [];
  let lastHistoryGroup: string | null = null;
  let hasRecentResponses = false;
  let hasShownRecentEmptyState = false;
  const now = new Date();

  for (const r of responses) {
    const createdAt = `${r.createdAt}Z`;
    const createdAtDate = new Date(createdAt);
    const minutesAgo = differenceInMinutes(now, createdAtDate);
    const hoursAgo = differenceInHours(now, createdAtDate);
    let historyGroup = format(createdAtDate, "MMM d, yyyy");
    if (minutesAgo < 5) historyGroup = "Just now";
    else if (minutesAgo < 15) historyGroup = "5 minutes ago";
    else if (minutesAgo < 60) historyGroup = "15 minutes ago";
    else if (hoursAgo < 3) historyGroup = "1 hour ago";
    else if (hoursAgo < 6) historyGroup = "3 hours ago";
    else if (isToday(createdAtDate)) historyGroup = "Today";
    else if (isYesterday(createdAtDate)) historyGroup = "Yesterday";
    else if (createdAtDate.getFullYear() === now.getFullYear())
      historyGroup = format(createdAtDate, "MMM d");
    const absoluteTime = format(createdAt, "MMM d, yyyy, h:mm:ss a O");

    if (historyGroup === "Just now") {
      hasRecentResponses = true;
    } else if (!hasRecentResponses && !hasShownRecentEmptyState) {
      responseHistoryItems.push({
        type: "content",
        label: <span className="block px-4 py-1 text-sm text-text-subtle">No recent requests</span>,
      });
      hasShownRecentEmptyState = true;
    }

    if (historyGroup !== "Just now" && historyGroup !== lastHistoryGroup) {
      responseHistoryItems.push({
        type: "separator",
        label: <span title={absoluteTime}>{historyGroup}</span>,
      });
      lastHistoryGroup = historyGroup;
    }

    responseHistoryItems.push({
      label: (
        <HStack space={2} className="text-sm" title={absoluteTime}>
          <HttpStatusTag short className="text-xs" response={r} />
          <span className="text-text-subtlest">&bull;</span>
          <span className="font-mono">{r.elapsed >= 0 ? formatMillis(r.elapsed) : "n/a"}</span>
          <span className="text-text-subtlest">&bull;</span>
          <SizeTag
            className="text-xs"
            contentLength={r.contentLength ?? 0}
            contentLengthCompressed={r.contentLengthCompressed}
          />
        </HStack>
      ),
      leftSlot: activeResponse?.id === r.id ? <Icon icon="check" /> : <Icon icon="empty" />,
      onSelect: () => {
        onPinnedResponseId(r.id);
      },
    });
  }

  if (!hasRecentResponses && !hasShownRecentEmptyState) {
    responseHistoryItems.push({
      type: "content",
      label: <span className="block px-4 py-1 text-sm text-text-subtle">No recent requests</span>,
    });
  }

  const historyDropdown = (
    <Dropdown
      items={[
        {
          label: "Delete",
          leftSlot: <Icon icon="trash" />,
          onSelect: () => deleteModel(activeResponse),
        },
        {
          label: "Delete all",
          leftSlot: <Icon icon="trash" />,
          onSelect: deleteAllResponses.mutate,
          disabled: responses.length === 0,
        },
        {
          label: "Unpin Response",
          onSelect: () => onPinnedResponseId(activeResponse.id),
          leftSlot: <Icon icon="unpin" />,
          hidden: latestResponseId === activeResponse.id,
          disabled: responses.length === 0,
        },
        ...(versionItems.length > 0
          ? [{ type: "separator", label: "Request" } satisfies DropdownItem, ...versionItems]
          : []),
        {
          type: "content",
          hidden: dismissedMovedActions === true,
          label: (
            <DismissibleBanner
              id={movedActionsBannerId}
              color="info"
              size="xs"
              className="max-w-72"
            >
              <p>Copy and save actions moved to the Response tab menu.</p>
            </DismissibleBanner>
          ),
        },
        {
          type: "separator",
          label: "Recent",
        },
        ...responseHistoryItems,
      ]}
    >
      {buttonState === "older_request" ? (
        <Button
          size="2xs"
          variant="border"
          color="notice"
          // The same height as the icon button it stands in for, so the status line doesn't shift
          className="font-sans mx-0.5 my-1"
          title="This request has changed since this response was sent"
          leftSlot={<Icon icon="pin" size="sm" />}
          forDropdown
        >
          Older request
        </Button>
      ) : (
        <IconButton
          title="Show response history"
          icon={activeResponse?.id === latestResponseId ? "history" : "pin"}
          className="m-0.5 text-text-subtle"
          size="sm"
          iconSize="md"
        />
      )}
    </Dropdown>
  );

  if (buttonState !== "back") return historyDropdown;

  // The way back takes one click, and the history menu stays beside it, so
  // loading from another response is still a choice while it is open
  return (
    <HStack space={1}>
      <Button
        size="2xs"
        variant="border"
        color="notice"
        className="font-sans"
        title="Return to the request as it was before loading an older one"
        leftSlot={<Icon icon="arrow_left" size="sm" />}
        onClick={() => backToReturnPoint(requestId)}
      >
        Back to current request
      </Button>
      {historyDropdown}
    </HStack>
  );
};
