'use client';

import { useTranslation } from 'react-i18next';
import { t as i18nT } from '@/i18n';
import { useEffect, useMemo, useState } from 'react';
import { Button, Typography } from 'antd';
import { CloudDownloadOutlined, FileOutlined } from '@ant-design/icons';
import FileViewer, { type ViewerOptions } from '@file-viewer/react-full';
import DownloadProgress from '@/app/components/preview/DownloadProgress';
import {
  fetchPreviewBytes,
  PreviewFetchAbortedError,
  type PreviewDownloadProgress,
} from '@/app/components/preview/fetchPreviewBytes';
import { configureFileViewerAssetBase } from '@/app/components/preview/fileViewerAssets';
import {
  binaryLimit,
  exceedsBinaryLimit,
  extraRenderers,
  isFileViewerFormat,
} from '@/app/components/preview/fileViewerFormats';
import {
  AUTO_LOAD_LIMIT_BYTES,
  getPreviewExtension,
  toViewerFilename,
} from '@/app/components/preview/previewKind';
import { useThemeStore } from '@/app/stores/themeStore';
import { formatBytes } from '@/app/utils/formatBytes';

const { Text } = Typography;

// Workers, WASM and fonts are staged by scripts/copy-file-viewer-assets.mjs
// into public/file-viewer, which Next's export ships at <origin>/file-viewer/.
// Pin the base explicitly: the library's inference reads script URLs, and
// Next's /_next/static/chunks layout is not one it recognises.
if (typeof window !== 'undefined') {
  configureFileViewerAssetBase(window.location.href);
}

interface FileViewerPaneProps {
  url: string;
  filename: string;
  /** Format to render the object as; defaults to the name's extension. */
  extension?: string;
  /** Object size in bytes when the listing knows it. */
  size?: number;
  /** CSS height of the viewer; the library needs an explicit one. */
  height: string;
}

export default function FileViewerPane({
  url,
  filename,
  extension,
  size,
  height,
}: FileViewerPaneProps) {
  const { t } = useTranslation();
  const [file, setFile] = useState<File | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [progress, setProgress] = useState<PreviewDownloadProgress>({ loaded: 0, total: null });
  // The URL the user confirmed a large download for; cleared by moving to another file.
  const [confirmedUrl, setConfirmedUrl] = useState<string | null>(null);
  const appTheme = useThemeStore((s) => s.theme);
  const format = extension ?? getPreviewExtension(filename);
  const supported = isFileViewerFormat(format);
  const isLarge = (size ?? 0) > AUTO_LOAD_LIMIT_BYTES;
  const tooLarge = exceedsBinaryLimit(format, size);
  const shouldLoad = supported && !tooLarge && (!isLarge || confirmedUrl === url);

  const loadKey = `${url}:${filename}:${format}:${shouldLoad}`;
  const [seenLoadKey, setSeenLoadKey] = useState(loadKey);
  if (loadKey !== seenLoadKey) {
    setSeenLoadKey(loadKey);
    setFile(null);
    setError(null);
    setProgress({ loaded: 0, total: null });
  }

  useEffect(() => {
    if (!shouldLoad) return;
    const controller = new AbortController();

    fetchPreviewBytes(url, { signal: controller.signal, onProgress: setProgress })
      .then((bytes) => {
        if (controller.signal.aborted) return;
        if (exceedsBinaryLimit(format, bytes.byteLength)) {
          setError(i18nT('preview.binaryLimit', { size: formatBytes(binaryLimit) }));
          return;
        }
        setFile(new File([bytes as BlobPart], toViewerFilename(filename, format)));
      })
      .catch((err: unknown) => {
        if (controller.signal.aborted || err instanceof PreviewFetchAbortedError) return;
        console.error('Failed to fetch preview:', err);
        setError(err instanceof Error ? err.message : i18nT('preview.loadFailed'));
      });

    return () => controller.abort();
  }, [url, filename, format, shouldLoad]);

  // The component reloads whenever this object's identity changes.
  const options = useMemo<ViewerOptions>(
    () => ({
      rendererMode: 'extend',
      renderers: extraRenderers,
      theme: appTheme === 'dark' ? 'dark' : 'light',
      // Download, print and HTML export go through <a download> and
      // window.open(), which the Tauri webview has no handler for: the click
      // would do nothing or throw. The modal's Open/Copy URL covers downloads.
      toolbar: { position: 'bottom-right', download: false, print: false, exportHtml: false },
      archive: { entryActions: { download: false } },
    }),
    [appTheme]
  );

  if (!supported || tooLarge) {
    return (
      <div className="flex flex-col items-center justify-center gap-2 py-10">
        <FileOutlined style={{ fontSize: 40, color: 'var(--accent)' }} />
        <Text type="secondary" style={{ fontSize: 12.5 }}>
          {tooLarge
            ? t('preview.binaryLimit', { size: formatBytes(binaryLimit) })
            : t('preview.noPreviewType')}
        </Text>
      </div>
    );
  }

  if (!shouldLoad) {
    return (
      <div className="flex flex-col items-center justify-center gap-3 py-10">
        <FileOutlined style={{ fontSize: 40, color: 'var(--accent)' }} />
        <Text type="secondary" style={{ fontSize: 12.5 }}>
          {t('preview.largeHint', { size: formatBytes(size ?? 0) })}
        </Text>
        <Button icon={<CloudDownloadOutlined />} onClick={() => setConfirmedUrl(url)}>
          {t('preview.loadPreview')}
        </Button>
      </div>
    );
  }

  if (error) {
    return (
      <div className="flex h-96 w-full items-center justify-center">
        <Text type="danger">{error}</Text>
      </div>
    );
  }

  if (!file) {
    return <DownloadProgress loaded={progress.loaded} total={progress.total} filename={filename} />;
  }

  return (
    <div
      data-scrollable
      style={{ height, textAlign: 'left' }}
      className="overflow-hidden rounded-lg"
    >
      <FileViewer
        file={file}
        filename={file.name}
        type={format}
        size={file.size}
        options={options}
      />
    </div>
  );
}
