# Developer Setup

Yaak is a combined Node.js and Rust monorepo. It is a [Tauri](https://tauri.app) project, so
uses Rust and HTML/CSS/JS for the main application but there is also a plugin system powered
by a Node.js sidecar that communicates to the app over gRPC.

Because of the moving parts, there are a few setup steps required before development can
begin.

## Prerequisites

Make sure you have the following tools installed:

- [Node.js](https://nodejs.org/en/download/package-manager) (v24+)
- [Rust](https://www.rust-lang.org/tools/install)
- [Vite+](https://vite.dev/guide/vite-plus) (`vp` CLI)

Check the installations with the following commands:

```shell
node -v
npm -v
vp --version
rustc --version
```

Install the NPM dependencies:

```shell
npm install
```

Run the `bootstrap` command to do some initial setup:

```shell
npm run bootstrap
```

## Run the App

After bootstrapping, start the app in development mode:

```shell
npm start
```

## Run the App in a Browser

The client can also run as a plain web page, with no Tauri and no local process
behind it. Set `YAAK_TARGET=web` and start the frontend on its own:

```shell
YAAK_TARGET=web npm run dev --workspace @yaakapp/yaak-client
```

That flag picks the browser host in `packages/platform/src/web/`, which answers
commands from an IndexedDB database the page owns instead of from the Rust
engine. Data persists across reloads and is shared between tabs on the same
origin. Sending HTTP is not available yet — the Send button reports that and
everything else about the request is still saved. `packages/platform/src/web/README.md`
lists which commands the browser host implements and which it declines.

Desktop builds are unaffected: without the flag the platform package installs
the Tauri host exactly as before.

## SQLite Migrations

New migrations can be created from the `src-tauri/` directory:

```shell
npm run migration
```

Rerun the app to apply the migrations.

_Note: For safety, development builds use a separate database location from production builds._

## Linux AppImage Updates

Besides Yaak's own updater, Linux AppImages support AppImage managers and AppImageUpdate
(`scripts/appimage-update.mjs`):

- The AppImage's desktop entry carries `X-AppImage-Name`, `X-AppImage-Version`,
  `X-AppImage-Arch`, `X-AppImage-Homepage` and `X-AppImage-UpdateURL`, written for the
  version and architecture being built (Tauri's `beforeBundleCommand` on Linux).
- Stable AppImages embed `gh-releases-zsync|mountain-loop|yaak|latest|yaak_*_<arch>.AppImage.zsync`,
  and each release has `yaak_<version>_amd64.AppImage.zsync` and
  `yaak_<version>_aarch64.AppImage.zsync` beside the AppImages, made by the release job.
- Betas embed no update information, so AppImageUpdate can't update them. AppImageUpdate
  compares checksums, not versions, so a beta following `latest` would be "updated" to an
  older stable release. AppManager still checks betas by version through
  `X-AppImage-UpdateURL`.

The **AppImage dry run** in the Release App Artifacts workflow builds both architectures and runs the
same checks without releasing.

## Lezer Grammar Generation

```sh
# Example
lezer-generator components/core/Editor/<LANG>/<LANG>.grammar > components/core/Editor/<LANG>/<LANG>.ts
```

## Linting and Formatting

This repo uses [Vite+](https://vite.dev/guide/vite-plus) for linting (oxlint) and formatting (oxfmt).

- Lint the entire repo:

```sh
npm run lint
```

- Format code:

```sh
npm run format
```

Notes:

- A pre-commit hook runs `vp lint` automatically on commit.
- Some workspace packages also run `tsc --noEmit` for type-checking.
- VS Code users should install the recommended extensions for format-on-save support.
