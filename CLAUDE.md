# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Cloudflare R2 Client — a cross-platform desktop app for managing S3-compatible storage (Cloudflare R2, AWS S3, MinIO, RustFS). Built with Tauri v2 (Rust backend) + Next.js (React frontend).

## Commands

```bash
bun run ffmpeg:fetch     # ffmpeg sidecar for src-tauri/binaries — once per clone or worktree, before any cargo command
bun run dev              # Next.js dev server (port 3000, turbopack)
bun run tauri dev        # Full Tauri desktop app in dev mode
bun run tauri:dev        # Same, with tauri-connector for UI debugging (also fetches ffmpeg)
bun run tauri build      # Production build (also fetches ffmpeg); add --no-sign locally, only CI has the updater key
bun run check            # format:check + typecheck + lint (oxlint) + bun test — the frontend CI gate; never builds
bun run lint             # oxlint
bun run lint:fix         # oxlint --fix
```

Rust backend (from `src-tauri/`):

```bash
cargo test --workspace   # Rust tests (root crate + crates/range-dl)
cargo fmt --all --check                                # CI gate
cargo clippy --workspace --all-targets -- -D warnings  # CI gate
```

Until the ffmpeg sidecar is there, `tauri-build` fails every cargo command that compiles, `check` and `clippy` included.

## CI & Releases

- **Before pushing**, run the gates above and the offline self-tests listed in the "Acceptance harness self-tests" step of `.github/workflows/ci.yml`. CI runs them on macOS, Windows and Linux, then builds the app, the only step that covers x64 macOS
- **Windows**: `ci.yml` only compiles the Rust tests there. `windows-native.yml` runs them plus real NFS mounts, on PRs that touch `src-tauri/**` but never on a push to `main`: after pushing such a change directly, run `gh workflow run windows-native.yml --ref main`. `docs/engineering/r2-audit/verification.md` covers its artifact as acceptance evidence
- **Release**: use the `/r2-release` skill. `./publish.sh <patch|minor|major|x.y.z>` needs a clean tree and a notes entry for that version in r2-home's `data/releases.json`, the single source of all release notes; it then bumps, commits, tags and pushes. The macOS jobs of `release.yml` run on the self-hosted MacBook runner (`r2-mac`), so a release waits until that machine is online
- **Lockfile churn**: `bun install` and builds also rewrite `bun.lock`, `Cargo.lock` and `package.json` — revert unintended changes before committing

### Dependency updates

On macOS the gates above still pass with each of these wrong:

- **turso**: `src-tauri/patches/turso_sdk_kit` is a patched copy of one exact version. When turso moves in `Cargo.lock`, refresh the copy as `src-tauri/patches/README.md` describes. The only local signs of a stale copy are a cargo warning and a `[[patch.unused]]` entry in `Cargo.lock`; the Windows link then fails (CVT1100 / LNK1123)
- **Tauri**: each `@tauri-apps/*` npm package must match its crate's major.minor, or `tauri build` refuses to run — bump both sides together
- **Next.js, `@file-viewer/*`, `monaco-editor`**: run `bun run build`. It also restages the gitignored `public/file-viewer/` and `public/monaco-editor/`, and fails if Monaco drops its deprecated AMD build
- **ffmpeg** (pinned in `scripts/fetch-ffmpeg.ts`): update `src-tauri/licenses/FFMPEG-NOTICE.md` too; nothing checks it

## Architecture

### Frontend (`src/app/`)

- **Stack**: Next.js 16 + React 19 static export, Ant Design 6, Tailwind CSS 4. Get `message`/`notification`/`modal` from `App.useApp()` — never import static methods from antd
- **State**: Zustand stores in `stores/` for local UI state; TanStack React Query for server/async state
- **Storage config**: `toStorageConfig()` returns a new object on every call. Memoize it on `currentConfig`, or effects that depend on it loop ("Maximum update depth")
- **Two account editors**: `ConfigModal` (sidebar) and `AccountEditModal` (Settings → Account) edit the same accounts and buckets — change both. A bucket's custom domain is `public_domain` on R2 but `public_domain_host` on the other providers
- **Dialogs**: most use `components/ui/Modal`. An antd `Modal` needs `useAntdModalFocusable()` when the transfer-failure or report dialog can open above it, or its focus trap steals the keyboard; add any new dialog raised above antd modals to that hook
- **Providers**: `providers/` holds the per-provider storage adapters (`r2/`, `aws/`, `minio/`, `rustfs/`); `providers.tsx` holds the React context providers
- **Preview** (`components/preview/`): `previewKind.ts` picks a viewer by extension and `usePreviewTarget.ts` checks it against the object's first 3 KB. `TextViewer` is read-only; editing lives in `components/editor/` and saves with an ETag check. Download object bytes through `fetchPreviewBytes.ts`: the HTTP plugin's scope allows only default ports, so endpoints such as `:9000` need its Rust fallback `fetch_url_bytes`
- **App updates** (`lib/updates/`): reach the Tauri updater plugins only through `updaterPlugins.ts`. In dev, `window.__r2UpdaterTest` (`devUpdaterSeam.ts`) fakes an update

### Backend (`src-tauri/src/`)

- **Adapters**: R2's is top-level `r2/`, not under `providers/`. `providers/rustfs.rs` only re-exports the MinIO one, so a change in `providers/minio/` changes RustFS too
- **S3 errors** (`providers/s3_client.rs`): turn an `SdkError` into text only with `describe_s3_error`; plain `Display` prints just "service error". Content writes use `describe_write_error`, because the editor recognizes conflicts by its `HTTP 412` prefix
- **S3 retries**: the SDK's own are off (`max_attempts(1)`). Listing, mount and Move retry single requests only through `providers/operation.rs::execute` and never blindly re-send a Copy, PUT, Complete or Delete — an uncertain outcome is reconciled first. App uploads retry in `upload_control.rs`, downloads in `crates/range-dl`
- **Conditions a storage ignores** (`providers/conditional.rs`): MinIO ignores `If-Match` on DELETE and every condition on the target of a CopyObject. R2 documents none for DELETE and checks a copy's target only through its own `cf-copy-destination-if-*` headers. Ask `supports_condition`, and look at the object again right before a DELETE that is not checked. A DELETE never names a version: that is permanent and brings back the version before it
- **Database** (SQLite via `turso`, `db/`): a new column needs `add_column_on` in `migrate_on` (`db/mod.rs`) as well as the `CREATE TABLE`, or existing databases never get it
- **Cache writes**: the cache scope is task-local (`db/cache_scope.rs`). A `tokio::spawn`ed task that writes the file cache must use `in_scope` to re-enter the scope captured before the request, or a direct cache write fails and invalidates the account's cache
- **Mount** (`mount/`): an in-process NFSv3 server on loopback plus the OS's own NFS client. A WRITE is acknowledged only once it is fsynced into the local stage; the upload follows later, always as a conditional write. Windows' NFS client behaves unlike its documentation: read the comments in `platform.rs`, `nfs_fs.rs` and `manager.rs` before changing mount options, handles, mode bits or file names. Only ASCII file names are reliable there
- **`crates/range-dl/`**, the ranged download engine, is a second workspace member — the reason cargo commands need `--workspace`

### Sync Pipeline

Bucket contents are cached in SQLite per account + bucket. The folder-listing query key and `bucketSyncTimes` also carry the provider and a storage namespace (a hash of endpoint, region and credentials); an exact lookup without them never matches. Two paths fill the cache, both going from `lib/r2cache.ts` into `commands/lazy_sync.rs`:

1. **Opening a folder** (`useR2Files` → `loadFolderItems`): `get_prefix_cache_page` serves the cached rows when the folder's own snapshot is complete or a finished whole-bucket sync covers it; unless the folder was listed under 60 s ago, `list_prefix_stream` re-lists the prefix and streams `folder-page` events
2. **Whole bucket** (`useFilesSync`, on bucket open and on refresh): `start_background_sync` lists into `cached_files_staging`, then one transaction swaps `cached_files` and rebuilds `directory_tree`; `background-sync-*` events feed `syncStore.backgroundSync`

`SYNC_STRUCTURE.md` covers the events, the tables and how writes made in the app reach the cache.

Dead code: `syncBucket`, the `sync_bucket` and `sync_{aws,minio,rustfs}_bucket` commands, `hooks/useLazySync.ts`, `list_prefix`, the `store_all_files`, `build_directory_tree` and `get_prefix_cache` commands (not `getPrefixCache`, which is live), and the `sync-phase`/`sync-progress`/`indexing-progress` events. Build on the two paths above.

### Debugging with tauri-connector

`bun run tauri:dev` embeds the [tauri-connector](https://github.com/dickwu/tauri-connector) MCP server for DOM snapshots, clicks, screenshots and logs in the running app. Its CLI is installed separately; `README.md` has the command and basic usage.

- It is pinned to WS 9568 and MCP 9567 so that it never reaches another connector app. The ports do not fall back: if one is busy, the connector logs an error and does not start
- `.mcp.json` is gitignored, so every checkout needs its own, pointing at `http://127.0.0.1:9567/mcp`
- Pass `--project r2` to the CLI when several connector apps run

## Key Conventions

- **Package manager**: Bun (not npm/yarn)
- **Formatting**: Prettier checks Markdown, JSON and YAML too — run `bun run format` after editing docs, locale files or workflows
- **State classes**: never put the separating space inside `${}`. `prettier-plugin-tailwindcss` trims it, so `` `a${on ? ' b' : ''}` `` ends up rendering `ab`. Choose between whole strings: `on ? 'a b' : 'a'`
- **Provider pattern**: each storage provider (R2, AWS, MinIO, RustFS) has parallel command, DB, and provider modules — keep them consistent when adding features
- **Accounts are scoped**: sync data and file cache are per-account + per-bucket, never mixed across accounts
- **i18n**: user-visible text goes through i18next — `useTranslation()` in components, `import { t as i18nT } from '@/i18n'` elsewhere, called at use time (a module-scope call freezes the startup language). Add each key to all five `src/i18n/locales/*.json`; nothing checks parity. Plural keys follow each language: `es` adds `_many`, `zh-CN` and `ja` have only `_other`. Rust backend text, logs and the GitHub issue report stay English
- **README**: four translations share `README.md`'s structure — edit all five together
- **Tests**: `*.test.ts` files beside the code, run by `bun test` (no vitest/jest), which skips the folders listed in `bunfig.toml`. A matcher missing from the hand-written stub `src/app/utils/bun-test.d.ts` fails `bun run typecheck` — declare it there. All files share one process, in an order that differs by OS, so what one leaves behind can fail another only in CI: `mock.module` is process-wide (spread the real module's exports into the mock), and a React root has to be unmounted
- **Static export outputs to `dist/`**, which Tauri consumes as `../dist` — there is no `out/`
- **Fonts are self-hosted** (`public/fonts/`, `src/app/fonts.css`) — never use `next/font/google`, whose build-time download makes `next build` flaky
- **`src-tauri/capabilities/connector.json` is generated** by `build.rs` and gitignored — never hand-edit
- **macOS Local Network privacy**: keep `NSLocalNetworkUsageDescription` in `src-tauri/Info.plist`; without it macOS 15+ blocks LAN endpoints (self-hosted RustFS/MinIO) with "No route to host" (os error 65)
- **Next.js docs**: this version differs from your training data — read the relevant guide in `node_modules/next/dist/docs/` before writing Next.js code, and heed deprecation notices
- **AGENTS.md**: gitignored and local to each checkout — keep it a short pointer to this file for Codex; `next dev` adds its own block there. Project instructions live in this file only
