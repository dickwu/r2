**English** | [简体中文](./README.zh-CN.md) | [हिन्दी](./README.hi.md) | [Español](./README.es.md) | [日本語](./README.ja.md)

# Cloudflare R2 Client — Free, Open-Source S3 Desktop GUI for macOS, Windows, and Linux

**Cloudflare R2 Client** is a free, open-source desktop application (GUI) for managing **Cloudflare R2**, **AWS S3**, **MinIO**, and **RustFS** object storage from your Mac, Windows PC, or Linux machine. Browse buckets, upload and download files with resumable multipart transfers, preview images / videos / PDFs / code, manage multiple accounts and tokens, and move files between providers — all from a fast native app built with **Tauri**, **Next.js**, and **React**.

> Looking for a free Cloudflare R2 GUI, an S3 client for Mac, a MinIO desktop browser, or a RustFS file manager? This is the all-in-one S3-compatible storage client you've been looking for.

**Keywords:** Cloudflare R2 desktop client, R2 GUI, S3 client macOS, S3 GUI Windows, MinIO browser, RustFS GUI, S3 file manager, object storage desktop app, Tauri R2 uploader.

## Features

- **Multi-Provider Support** - R2, AWS S3, MinIO, and RustFS (path-style forced)
- **Multi-Account Support** - Manage multiple accounts across providers
- **Multiple Tokens per Account (R2)** - Each account can have multiple API tokens with different bucket access
- Browse and manage files in S3-compatible buckets
- Upload files and folders with resumable multipart uploads
- **File Preview** - Preview files directly in the app:
  - **Images**: jpg, jpeg, png, gif, webp, svg, bmp, ico, avif
  - **Videos**: mp4, webm, ogv, mov, m4v
  - **Audio**: mp3, wav, ogg, m4a, flac, aac, opus
  - **Documents and more**: PDF, Office files, archives, CAD drawings, 3D models, e-books, e-mail, and design files
  - **Text/Code**: Syntax-highlighted viewer with Monaco Editor supporting:
    - Code: js, ts, jsx, tsx, css, scss, less, html, vue, svelte
    - Config: json, yaml, yml, toml, xml, ini, env
    - Documents: txt, md, markdown, rst, log
    - Scripts: sh, bash, zsh, fish, ps1, bat, cmd
    - Data: csv, sql
- **File Editing** - Edit files in the app and save them back to the bucket (a save first checks that nobody changed the object in the meantime):
  - Text and code in Monaco Editor, Markdown with a live preview, JSON with validation, and CSV/TSV as a table
  - Rotate, flip, and crop PNG, JPEG, and WebP images
- **Batch Operations** - Multi-select files and folders for:
  - **Batch Download** - Download multiple files with progress tracking, pause/resume support
  - **Batch Move** - Move files to different folders with folder tree picker
  - **Batch Delete** - Delete multiple files with confirmation and progress indicator
  - **Batch Rename for files in folder** - Rename files in a folder with confirmation and progress indicator
- **Cross-Account Transfer** - High-performance file transfer between different accounts/providers:
  - Transfer files between R2, AWS S3, MinIO, and RustFS
  - Server-side copy when possible (same provider)
  - Streaming transfer for cross-provider moves; only parts over 128 MB are buffered on disk
  - Parallel multipart uploads for large files (4 concurrent parts)
  - Up to 5 concurrent transfers
  - Real-time progress tracking with speed display
  - Pause/Resume/Cancel individual or all transfers
  - Background processing - queue continues even when modal is closed
  - Automatic queue continuation after each transfer completes
- **Mount as Local Drive** - Mount any bucket to a local folder and work with it in Finder / Explorer:
  - Read-write by default — save, rename, and delete files right in the folder; a per-mount toggle makes it read-only
  - NFS mount served by the app itself — no macFUSE, WinFsp, or kernel extensions
  - Manage every active mount from Settings → Mounts
  - Works with all providers (R2, AWS S3, MinIO, RustFS)
  - macOS mounts instantly with no extra software; Linux needs nfs-utils; Windows (Pro/Enterprise) needs the "Client for NFS" feature and mounts to a drive letter
  - All mounts are removed automatically when the app quits
- Video thumbnail generation (ffmpeg is bundled with the app — no separate install needed)
- Copy signed or public URLs to clipboard (provider-aware link building)
- List, grid, and Finder-style column views
- Interface in English, Simplified Chinese, Hindi, Spanish, and Japanese
- Dark mode support
- Auto-updates
- One-click "Report a problem" that opens a pre-filled GitHub issue draft with app version, OS, and the last 5 minutes of app errors (access keys and secrets redacted; you review it and nothing is filed until you press Submit)

## Install

### Homebrew (macOS)

```bash
brew install dickwu/tap/r2
```

### Download

Download the latest release for your platform from the [Releases page](https://github.com/dickwu/r2/releases/latest):

- macOS: .dmg (Apple Silicon & Intel)
- Windows: .msi or .exe installer
- Linux: .deb, .rpm, or .AppImage

## Screenshots

![Prerequisites](./images/create-account.png)

### Required

- [Node.js](https://nodejs.org/) (v22.12+)
- [Bun](https://bun.sh/) - Package manager
- [Rust](https://www.rust-lang.org/tools/install) - For Tauri backend

### Video thumbnails

No extra setup is needed: the app ships with its own bundled ffmpeg for video thumbnail generation, so you do not need to install ffmpeg on your system.

## macOS Installation

On macOS, you need to manually allow the app to run:

1. Open System Preferences → Privacy & Security
2. Click "Open Anyway" next to the blocked app message

If the app doesn't appear in Privacy & Security settings, run:

```bash
sudo xattr -d com.apple.quarantine /Applications/r2.app/
```

if you are getting error that can not run, try to run:

```bash
rm -rf ~/Library/Application\ Support/com.lifefarmer.r2/
rm -rf ~/Library/Caches/com.lifefarmer.r2/
rm -rf ~/Library/Saved\ Application\ State/com.lifefarmer.r2.savedState/
```

## Development

```bash
# Install dependencies
bun install

# Fetch the bundled ffmpeg (once per clone)
bun run ffmpeg:fetch

# Run development server
bun run tauri dev
```

### Debugging with tauri-connector

[tauri-connector](https://github.com/dickwu/tauri-connector) is integrated for AI-assisted debugging and testing. It provides DOM inspection, element interaction, screenshots, and console log access via CLI or MCP server.

```bash
# Start with connector enabled (pinned ports: WS 9568, MCP 9567)
bun run tauri:dev

# CLI commands (after app is running)
tauri-connector snapshot -i          # AI DOM snapshot with element refs
tauri-connector click @e5            # Click element by ref
tauri-connector fill @e18 "query"    # Fill search box
tauri-connector screenshot /tmp/r2.png  # Take screenshot
tauri-connector logs -n 20           # View console logs
```

Install the CLI: `cargo install connector-cli`

## Build

```bash
# Build for production (--no-sign: only CI has the updater signing key)
bun run tauri build --no-sign
```

### Cross-compiling for Windows (from macOS/Linux)

To build Windows binaries from macOS or Linux, you need additional tools:

```bash
# Install required dependencies
# macOS
brew install cmake ninja llvm nsis

# Ubuntu/Debian
sudo apt-get install cmake ninja-build llvm nsis

# Install cargo-xwin
cargo install --locked cargo-xwin

# Setup Windows toolchain
cargo xwin setup

# Add Windows target
rustup target add x86_64-pc-windows-msvc

# Build for Windows
bun run tauri build --no-sign --runner cargo-xwin --target x86_64-pc-windows-msvc
```

Note: Cross-compilation is experimental. For production builds, consider using GitHub Actions or a Windows VM.

## Configuration

### Adding an Account

1. On first launch, the "Add Account" dialog will open automatically
2. Choose the provider (R2, AWS, MinIO, RustFS) via the clickable tags
3. Enter provider-specific credentials:
   - R2:
     - Account ID (required) - Cloudflare account ID (from dashboard URL)
     - Token Name (optional)
     - API Token - R2 read/write token
     - Access Key ID / Secret Access Key
   - AWS S3:
     - Access Key ID / Secret Access Key
     - Region (required)
     - Endpoint (optional custom scheme + host)
     - Force Path Style (optional)
   - MinIO:
     - Access Key ID / Secret Access Key
     - Endpoint (scheme + host/port)
     - Force Path Style (optional)
   - RustFS:
     - Access Key ID / Secret Access Key
     - Endpoint (scheme + host/port)
     - Force Path Style is always enabled (not configurable)
4. Click "Load" to fetch available buckets, or manually add bucket names
5. Configure public domain per bucket (optional)

Endpoint/Domain Tips

- Endpoint and domain inputs accept full URLs (scheme + host) and normalize automatically.
- For public domains, you can select http/https explicitly.

### Managing Multiple Accounts

- Sidebar - Shows all configured accounts with bucket counts
- Click account - Expands or collapses its tokens and buckets
- Click bucket - Switches to that bucket
- Context menu - Edit or delete accounts/tokens
- Collapse sidebar - Click the collapse icon to minimize to icon-only view

### Sync to a Different Account (Move/Copy)

Use the Batch Move workflow to sync files between accounts/providers:

1. Add both the source and destination accounts.
2. Switch to the source bucket in the sidebar.
3. Select files/folders -> Batch Move.
4. Choose the destination account + bucket, and an optional target folder.
5. Toggle Delete original:
   - On = move (source files removed after transfer)
   - Off = copy (source files preserved)
6. Start the transfer and track progress in the Move modal/status bar.

Transfers are queued (up to 5 concurrent), and same-provider transfers prefer server-side copy.

### Mounting a Bucket as a Local Drive

Mount any bucket to a local folder and work with it like a normal disk:

1. Open the bucket's menu in the sidebar (⋯) → Mount as local drive.
2. Pick a local folder (defaults to `~/CloudMounts/<bucket>`; on Windows, a free drive letter). Mounts are writable by default — turn off "Allow changes" for a read-only mount.
3. Use the folder in Finder / your file manager: open, copy, save, rename, and delete files. Changes upload to the bucket in the background a moment after you finish writing.
4. Manage active mounts in Settings → Mounts (reveal, unmount), or from the bucket menu. All mounts are removed when the app quits.

How it works: the app runs a small NFSv3 server on a loopback address (`127.0.0.1`, or `127.88.x.y` on Windows) and mounts it with your OS's built-in NFS client — no macFUSE, WinFsp, or kernel extensions required. Renaming or moving files inside a mount is done server-side in the bucket (no re-upload), the same way the app's own move works. Note: like any local mount, while a bucket is mounted its files are readable — and, for writable mounts, changeable — by other apps on your machine; the server is never reachable from the network.

Good to know for writable mounts:

- Uploads finish in the background — keep the app running until they do. Unmounting waits for pending uploads; quitting mid-upload keeps the unsent file in the app's cache folder and logs its location.
- Deletes and overwrites in the folder are real bucket operations.
- macOS writes its usual `.DS_Store` and `._*` helper files into the folder, so they end up in the bucket too.
- Moving files between two mounted buckets streams the data through your machine (an NFSv3 limit) — for large transfers across buckets, the app's Batch Move is much faster because it copies server-side.

Platform notes:

- macOS - Mounts instantly; no extra software, no sudo.
- Linux - Requires `nfs-utils` (or `nfs-common`). If your distro needs root for NFS mounts, the app shows the exact `sudo mount` command to run once in a terminal.
- Windows - Requires Windows Pro or Enterprise with the "Client for NFS" feature turned on (Windows Features → Services for NFS → Client for NFS). Buckets mount to a drive letter. Use ASCII file names: Windows' NFS client does not handle most other characters reliably. The app enforces read-only mode, so Explorer still shows the drive as writable.

### Getting API Credentials

Cloudflare R2

1. Go to [Cloudflare Dashboard](https://dash.cloudflare.com/)
2. Navigate to R2 → Overview → Manage R2 API Tokens
3. Create a token with appropriate permissions
4. Note the Access Key ID and Secret Access Key (shown only once)

AWS S3

- Create an IAM user with S3 permissions and generate access keys.
- Note the Region for your buckets.

MinIO / RustFS

- Use the access/secret keys from your deployment.
- Set the endpoint host/port and scheme (http/https).

## Data Storage

Account configurations are stored locally in a SQLite database:

- macOS: `~/Library/Application Support/com.lifefarmer.r2/uploads-turso.db`
- Windows: `%APPDATA%\com.lifefarmer.r2\uploads-turso.db`
- Linux: `~/.local/share/com.lifefarmer.r2/uploads-turso.db`

## Tech Stack

- **Frontend**: Next.js, React, Ant Design, Zustand
- **Backend**: Tauri (Rust)
- **Storage**: Cloudflare R2, AWS S3, MinIO, RustFS (S3-compatible)
- **Database**: SQLite (via Turso - Rust-based SQLite-compatible database)
- **State**: TanStack Query, Zustand

## IDE Setup

- [VS Code](https://code.visualstudio.com/) + [Tauri](https://marketplace.visualstudio.com/items?itemName=tauri-apps.tauri-vscode) + [rust-analyzer](https://marketplace.visualstudio.com/items?itemName=rust-lang.rust-analyzer)
