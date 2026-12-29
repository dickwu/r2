import { fileViewerFullPreset } from '@file-viewer/react-full';
import { createGeo3dRenderer } from '@file-viewer/renderer-3d/geo3d';
import { createIfcRenderer } from '@file-viewer/renderer-3d/ifc';
import {
  binaryRenderer,
  binaryRendererDefinition,
  DEFAULT_BINARY_INSPECTOR_LIMITS,
} from '@file-viewer/renderer-binary';
import { designRenderer } from '@file-viewer/renderer-design';
import { dicomRenderer } from '@file-viewer/renderer-dicom';
import { bpmnRenderer } from '@file-viewer/renderer-drawing/bpmn';
import { signatureRenderer } from '@file-viewer/renderer-signature';
import { FILE_VIEWER_ASSET_PATH } from './fileViewerAssets';

// These plugin entries dynamically import their engines on first render.
export const extraRenderers = [
  designRenderer,
  dicomRenderer,
  bpmnRenderer,
  signatureRenderer,
  binaryRenderer,
  createIfcRenderer({ assetBaseUrl: FILE_VIEWER_ASSET_PATH + 'vendor/ifc/' }),
  createGeo3dRenderer({ assetBaseUrl: FILE_VIEWER_ASSET_PATH + 'vendor/geo3d/' }),
];

// Full also publishes definitions without handlers. Count only installed routes.
const supported = new Set<string>();
for (const plugin of [...(fileViewerFullPreset.renderers ?? []), ...extraRenderers]) {
  for (const definition of plugin.definitions ?? []) {
    if (plugin.handlers?.some((h) => h.rendererId === definition.id)) {
      for (const extension of definition.extensions) supported.add(extension.toLowerCase());
    }
  }
}
// Rhino (3dm) stays listed: the 3D renderer answers it with an explanatory notice, as before.
// Loose 3D Tiles need a URL for sibling resources, which a downloaded File cannot provide.
supported.delete('3dtiles');

export function isFileViewerFormat(extension: string): boolean {
  return supported.has(extension.toLowerCase());
}

export const binaryLimit = DEFAULT_BINARY_INSPECTOR_LIMITS.maxFileBytes;

export function exceedsBinaryLimit(extension: string, size = 0): boolean {
  return (
    size > binaryLimit && binaryRendererDefinition.extensions.includes(extension.toLowerCase())
  );
}
