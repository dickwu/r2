#!/usr/bin/env node
// Stages the file-viewer runtime payload (Workers, WASM, fonts, vendor bundles)
// into public/file-viewer so Next's static export ships it in dist/ and the
// Tauri bundle serves it at <origin>/file-viewer/. The copy is ~200 MB, so it
// is skipped when the manifest already matches the installed CLI version.
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync, rmSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, resolve } from 'node:path';

const require = createRequire(import.meta.url);
const targetDir = resolve(process.env.FILE_VIEWER_PUBLIC_DIR || 'public/file-viewer');
const { version } = require('file-viewer-copy-assets/package.json');
const manifestPath = resolve(targetDir, 'flyfish-viewer-manifest.json');

function isCurrent() {
  if (existsSync(manifestPath)) {
    try {
      const manifest = JSON.parse(readFileSync(manifestPath, 'utf8'));
      if (manifest.version === version) {
        console.log(`[file-viewer-assets] ${targetDir} already at ${version}, skipping copy`);
        return true;
      }
    } catch {
      // Unreadable manifest: fall through and recopy.
    }
  }
}
if (!isCurrent()) {
  // Replace a stale payload ourselves: the CLI's own clean mode moves the old
  // tree into os.tmpdir() with rename(), which fails with EXDEV (and leaves the
  // target deleted) whenever the temp dir is on another filesystem.
  rmSync(targetDir, { recursive: true, force: true });
  const { copyFileViewerAssets } = await import('file-viewer-copy-assets');
  const result = await copyFileViewerAssets({ targetDir });
  if (result.validation.missingOptional.length) {
    console.warn(
      `[file-viewer-assets] optional assets missing: ${result.validation.missingOptional
        .map((asset) => asset.relativePath)
        .join(', ')}`
    );
  }
  console.log(`[file-viewer-assets] copied ${version} payload to ${result.targetDir}`);
}

// The 3D tools bundle workers against the installed peers, independently of
// the Full manifest. Invoke Node directly so Windows needs no shell shims.
const rendererDir = dirname(require.resolve('@file-viewer/renderer-3d/package.json'));
for (const name of ['ifc', 'geo3d']) {
  execFileSync(
    process.execPath,
    [
      resolve(rendererDir, 'bin', 'copy-' + name + '-assets.mjs'),
      resolve(targetDir, 'vendor', name),
    ],
    { stdio: 'inherit' }
  );
}
