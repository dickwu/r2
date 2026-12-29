import { describe, expect, test } from 'bun:test';
import { fileViewerFullPreset } from '@file-viewer/react-full';
import {
  binaryLimit,
  exceedsBinaryLimit,
  extraRenderers,
  isFileViewerFormat,
} from './fileViewerFormats';
import {
  CONTENT_TYPE_EXTENSIONS,
  getDetectedPreview,
  getPreviewKind,
  getPreviewExtension,
  mayBePlainText,
  NATIVE_AUDIO_EXTENSIONS,
  NATIVE_IMAGE_EXTENSIONS,
  NATIVE_VIDEO_EXTENSIONS,
} from './previewKind';

describe('isFileViewerFormat', () => {
  test('knows what the bundled full preset renders', () => {
    for (const extension of ['pdf', 'docx', 'xlsx', 'pptx', 'zip', 'tiff', 'heic', 'psd']) {
      expect(isFileViewerFormat(extension)).toBe(true);
    }
    expect(isFileViewerFormat('')).toBe(false);
    expect(isFileViewerFormat('xyz123')).toBe(false);
  });

  test('every format a Content-Type maps to has a preview surface', () => {
    const native = [
      ...NATIVE_IMAGE_EXTENSIONS,
      ...NATIVE_VIDEO_EXTENSIONS,
      ...NATIVE_AUDIO_EXTENSIONS,
    ];
    const unrenderable = Object.entries(CONTENT_TYPE_EXTENSIONS).filter(
      ([, extension]) => !native.includes(extension) && !isFileViewerFormat(extension)
    );
    expect(unrenderable).toEqual([]);
  });
});

describe('opt-in preview routes', () => {
  const text = ['txt', 'xml', 'json', 'csv'];
  const groups = [
    'bpmn dcm dicom',
    'p7m p7s p7c p7b pkcs7 cms cmsc tsd tst tsq tsr asics scs asice sce ers asc sig pgp gpg jws',
    'icml idms inx fla xfl psb pdd psdt ait idml xd indd indt ps ase aco abr csh pat grd asl',
    'bin hex elf exe dll class macho',
    'ifc las laz copc geotiff cog cityjson 3tz',
  ];

  test('the Full catalog has handlers except for notice-only Rhino', () => {
    const missing = fileViewerFullPreset.renderers?.flatMap(
      (plugin) =>
        plugin.definitions?.flatMap((definition) =>
          definition.extensions.filter((ext) => !isFileViewerFormat(ext))
        ) ?? []
    );
    // Rhino is notice-only but was reachable before; keep it reachable.
    expect(missing).toEqual([]);
    expect(isFileViewerFormat('3dtiles')).toBe(false);
  });

  test('each opt-in extension has a handler, including the IFC model enhancement', () => {
    const installed = extraRenderers.flatMap(
      (plugin) =>
        plugin.definitions?.flatMap((def) =>
          plugin.handlers?.some((h) => h.rendererId === def.id && typeof h.handler === 'function')
            ? [...def.extensions, ...(def.enhancesExtensions ?? [])]
            : []
        ) ?? []
    );
    for (const ext of groups.join(' ').split(' ')) {
      expect(installed.includes(ext)).toBe(true);
      expect(isFileViewerFormat(ext)).toBe(true);
      expect(getPreviewKind('sample.' + ext.toUpperCase(), text)).toBe('viewer');
    }
  });

  test('recognizes compound dataset names without taking ordinary JSON and ZIP', () => {
    expect(getPreviewExtension('map.CITY.JSON')).toBe('cityjson');
    expect(getPreviewExtension('tiles.3dtiles.zip')).toBe('3tz');
    expect(getPreviewExtension('cloud.copc.laz')).toBe('copc');
    expect(getPreviewExtension('archive.zip')).toBe('zip');
    expect(getPreviewKind('tileset.json', text)).toBe('text');
  });

  test('uses precise MIME types when the detector has no usable extension or only sees a container', () => {
    const route = (mime: string, extension: string, contentType: string | null) =>
      getDetectedPreview({ mime, extension, contentType, name: mime }, text, isFileViewerFormat)
        ?.extension;
    expect(route('application/dicom', '', null)).toBe('dcm');
    expect(route('application/x-java-applet; charset=binary', '', null)).toBe('class');
    expect(route('application/zip', 'zip', 'application/vnd.adobe.indesign-idml-package')).toBe(
      'idml'
    );
    expect(route('application/zip', 'zip', 'application/vnd.etsi.asic-e+zip')).toBe('asice');
    expect(route('application/xml', 'xml', 'application/bpmn+xml')).toBe('bpmn');
    expect(route('application/json', 'json', 'application/city+json')).toBe('cityjson');
    expect(route('application/json', 'json', 'application/pdf')).toBe('json');
    expect(route('text/plain', 'txt', 'model/ifc')).toBe('ifc');
    expect(route('text/plain', 'txt', 'application/pgp-signature')).toBe('sig');
    expect(route('text/plain', 'txt', 'application/octet-stream')).toBe('txt');
    expect(route('application/octet-stream', '', 'application/octet-stream')).toBe(undefined);
    for (const ext of ['asc', 'hex', 'bin', 'class']) expect(mayBePlainText(ext)).toBe(true);
  });

  test('enforces the inspector ceiling only on binary routes', () => {
    expect(binaryLimit).toBe(16 * 1024 * 1024);
    expect(exceedsBinaryLimit('bin', binaryLimit)).toBe(false);
    expect(exceedsBinaryLimit('EXE', binaryLimit + 1)).toBe(true);
    expect(exceedsBinaryLimit('zip', binaryLimit + 1)).toBe(false);
  });
});
