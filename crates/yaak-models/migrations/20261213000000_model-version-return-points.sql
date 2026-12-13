-- The version "Back to current request" returns to: what the request held before an older
-- request's content was loaded over it. At most one per request. A flag on the version, so it
-- goes wherever the version goes: deleted with the request or its workspace, and moved with
-- the request to another workspace.
ALTER TABLE model_versions ADD COLUMN return_point INTEGER NOT NULL DEFAULT 0;

CREATE UNIQUE INDEX model_versions_return_point ON model_versions (model_id) WHERE return_point = 1;

-- Unreleased builds kept the return point in the frontend, as key values; nothing reads them now.
DELETE FROM key_values WHERE namespace = 'global' AND key LIKE 'request\_return\_point::%' ESCAPE '\';
