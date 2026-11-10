import type { RequestVersionComparison } from "@yaakapp-internal/models";
import { stringify } from "yaml";
import { showDialog } from "../lib/dialog";
import { DiffViewer } from "./core/Editor/DiffViewer";

/** The request a response was sent from, against the request as it is now. */
export function showRequestVersionDiff(comparison: RequestVersionComparison) {
  showDialog({
    id: "request-version-diff",
    title: "Request Changes Since This Response",
    size: "full",
    noPadding: true,
    render: () => (
      <div className="h-full flex flex-col px-4 pb-4">
        <DiffViewer
          original={toYaml(comparison.version.document)}
          modified={toYaml(comparison.currentDocument)}
          className="flex-1 min-h-0"
        />
      </div>
    ),
  });
}

/** Matches how the Git dialog renders a model for diffing. */
function toYaml(document: unknown): string {
  return stringify(document, { indent: 2, lineWidth: 0 });
}
