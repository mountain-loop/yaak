import { flushAllModelWrites, mergeModelsInStore } from "@yaakapp-internal/models";
import type { AnyModel, ModelVersion } from "@yaakapp-internal/models";
import type { RestoredRequestVersion } from "@yaakapp-internal/rpc-schema";
import { wasUpdatedExternally } from "../hooks/useRequestUpdateKey";
import { fireAndForget } from "./fireAndForget";
import { refreshReturnPoint } from "./requestReturnPoints";
import { rpc } from "./rpc";
import { navigateToRequestOrFolderOrWorkspace } from "./setWorkspaceSearchParams";
import { showToast } from "./toast";

/**
 * "Load this request": put an older response's request content back into the
 * live request, in place.
 *
 * The backend saves what the request held a moment ago (unsent edits included,
 * as they are flushed first) as its return point, unless one already exists:
 * loading again from another response keeps the way back to where all this
 * started.
 */
export function loadRequestVersion(version: ModelVersion) {
  fireAndForget(
    (async () => {
      await applyRequestVersion(version.id);
      refreshReturnPoint(version.modelId);
      showToast({
        id: "request-version-restored",
        color: "success",
        message: "Loaded the request that produced this response",
      });
    })(),
  );
}

/** "Back to current request": return to what the request held before loading. */
export function backToReturnPoint(requestId: string) {
  fireAndForget(
    (async () => {
      // Anything still in a debounce lands first, so the backend sees the request as it is
      await flushAllModelWrites();
      const restored = await rpc<AnyModel | null>("models_back_to_return_point", { requestId });
      refreshReturnPoint(requestId);
      if (restored == null) return;
      putInStoreAndRefreshEditors(restored);
      showToast({
        id: "request-version-restored",
        color: "success",
        message: "Back to the current request",
      });
    })(),
  );
}

/** "Duplicate as new request": a new request beside the original, with this content. */
export function duplicateRequestVersion(version: ModelVersion) {
  fireAndForget(
    (async () => {
      const newId = await rpc<string>("models_duplicate_request_version", {
        versionId: version.id,
      });
      navigateToRequestOrFolderOrWorkspace(newId, version.modelType as RequestModelType);
    })(),
  );
}

type RequestModelType = "http_request" | "grpc_request" | "websocket_request";

/**
 * Write a version's content over its request, in the order the editors need it.
 * Returns the version of what the request held just before.
 */
export async function applyRequestVersion(versionId: string): Promise<string> {
  // The backend restores from the database, so anything still sitting in a
  // debounce has to land first — otherwise it would overwrite the restore, and
  // the return point would miss it
  await flushAllModelWrites();
  const { request, rescueVersionId } = await rpc<RestoredRequestVersion>(
    "models_restore_request_version",
    { versionId },
  );
  putInStoreAndRefreshEditors(request);
  return rescueVersionId;
}

function putInStoreAndRefreshEditors(request: AnyModel) {
  // Editors re-read from the store when told to, and the change event can
  // arrive after this resolves, so put the restored request there first. The
  // event re-applying it later changes nothing.
  mergeModelsInStore(request.model, [request]);
  // The write came from this window, so the store's echo suppression would
  // otherwise leave open editors showing what was there before
  wasUpdatedExternally(request.id);
}
