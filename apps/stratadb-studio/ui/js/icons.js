// Inline SVG icons for menus, toolbars and the object explorer. Drawn for
// StrataStudio (no third-party artwork); built with createElementNS, so the
// CSP needs no inline markup.

import { svg } from './dom.js';

// name → list of [element, attributes]. 16×16 viewBox; strokes use
// currentColor unless an element sets its own class (filled shapes).
const ICONS = {
  servers: [['rect', { x: 2, y: 2, width: 12, height: 4, rx: 1 }], ['rect', { x: 2, y: 10, width: 12, height: 4, rx: 1 }], ['circle', { cx: 4.5, cy: 4, r: 0.6, class: 'fill' }], ['circle', { cx: 4.5, cy: 12, r: 0.6, class: 'fill' }]],
  server: [['rect', { x: 2.5, y: 2, width: 11, height: 12, rx: 1.5 }], ['path', { d: 'M2.5 6h11M2.5 10h11' }], ['circle', { cx: 5, cy: 4, r: 0.6, class: 'fill' }], ['circle', { cx: 5, cy: 8, r: 0.6, class: 'fill' }], ['circle', { cx: 5, cy: 12, r: 0.6, class: 'fill' }]],
  database: [['ellipse', { cx: 8, cy: 3.5, rx: 5.5, ry: 2 }], ['path', { d: 'M2.5 3.5v9c0 1.1 2.5 2 5.5 2s5.5-.9 5.5-2v-9M2.5 8c0 1.1 2.5 2 5.5 2s5.5-.9 5.5-2' }]],
  folder: [['path', { d: 'M1.5 4.5V12.5a1 1 0 0 0 1 1h11a1 1 0 0 0 1-1V6a1 1 0 0 0-1-1H7.5L6 3.5H2.5a1 1 0 0 0-1 1z' }]],
  table: [['rect', { x: 1.5, y: 2.5, width: 13, height: 11, rx: 1 }], ['path', { d: 'M1.5 6h13M1.5 9.5h13M6 6v7.5M10.5 6v7.5' }], ['rect', { x: 1.5, y: 2.5, width: 13, height: 3.5, class: 'fill soft' }]],
  systable: [['rect', { x: 1.5, y: 2.5, width: 13, height: 11, rx: 1 }], ['path', { d: 'M1.5 6h13M1.5 9.5h13M6 6v7.5' }], ['circle', { cx: 11.5, cy: 11, r: 2.6, class: 'fill paper' }], ['path', { d: 'M11.5 9.6v1.6l1 .6' }]],
  column: [['rect', { x: 5, y: 1.5, width: 6, height: 13, rx: 1 }], ['path', { d: 'M5 5h6M5 8.5h6M5 12h6' }]],
  key: [['circle', { cx: 5, cy: 8, r: 2.8 }], ['path', { d: 'M7.8 8h6.7M12 8v2.5M14.5 8v2' }]],
  attribute: [['path', { d: 'M2 4.5h12M2 8h12M2 11.5h8' }], ['circle', { cx: 13, cy: 11.5, r: 1.3 }]],
  role: [['circle', { cx: 8, cy: 5, r: 2.8 }], ['path', { d: 'M2.5 14c.6-3 2.8-4.5 5.5-4.5s4.9 1.5 5.5 4.5' }]],
  clock: [['circle', { cx: 8, cy: 8, r: 6 }], ['path', { d: 'M8 4.5V8l2.5 1.6' }]],
  archive: [['rect', { x: 1.5, y: 2.5, width: 13, height: 3.5, rx: .8 }], ['path', { d: 'M2.5 6v7.5h11V6M6 8.5h4' }]],
  log: [['path', { d: 'M3.5 1.5h6l3 3v10h-9z' }], ['path', { d: 'M9.5 1.5v3h3M5.5 8h5M5.5 10.5h5M5.5 13h3' }]],
  gear: [['circle', { cx: 8, cy: 8, r: 2.2 }], ['path', { d: 'M8 1.5v2M8 12.5v2M1.5 8h2M12.5 8h2M3.4 3.4l1.4 1.4M11.2 11.2l1.4 1.4M3.4 12.6l1.4-1.4M11.2 4.8l1.4-1.4' }]],
  dashboard: [['path', { d: 'M2 12.5a6 6 0 0 1 12 0' }], ['path', { d: 'M8 12.5l3-4' }], ['path', { d: 'M1.5 14.5h13' }]],
  querytool: [['rect', { x: 1.5, y: 2.5, width: 13, height: 11, rx: 1 }], ['path', { d: 'M4 6.5l2 1.5-2 1.5M7.5 10.5h4' }]],
  viewdata: [['rect', { x: 1.5, y: 2.5, width: 13, height: 11, rx: 1 }], ['path', { d: 'M1.5 6h13M5.5 6v7.5' }], ['path', { d: 'M8 9.8h4.5M8 12h3' }]],
  search: [['circle', { cx: 7, cy: 7, r: 4.5 }], ['path', { d: 'M10.4 10.4l4 4' }]],
  refresh: [['path', { d: 'M13.5 8a5.5 5.5 0 1 1-1.6-3.9' }], ['path', { d: 'M12.5 1.8v2.8H9.7' }]],
  plus: [['path', { d: 'M8 2.5v11M2.5 8h11' }]],
  trash: [['path', { d: 'M2.5 4h11M6 4V2.5h4V4M4 4l.8 10h6.4L12 4M6.5 6.5v5M9.5 6.5v5' }]],
  play: [['path', { d: 'M4.5 2.5v11l9-5.5z', class: 'fill' }]],
  stop: [['rect', { x: 3.5, y: 3.5, width: 9, height: 9, rx: 1, class: 'fill' }]],
  explain: [['rect', { x: 1.5, y: 2, width: 5, height: 3.5, rx: .6 }], ['rect', { x: 9.5, y: 7, width: 5, height: 3.5, rx: .6 }], ['rect', { x: 9.5, y: 12, width: 5, height: 2.8, rx: .6 }], ['path', { d: 'M4 5.5v3.3h5.5M7 8.8v4.6h2.5' }]],
  analyze: [['rect', { x: 1.5, y: 2, width: 5, height: 3.5, rx: .6 }], ['path', { d: 'M4 5.5v3.3h3' }], ['path', { d: 'M9 13.5l2-3.5 1.6 2 1.9-4' }]],
  download: [['path', { d: 'M8 2v8M4.8 7l3.2 3.2L11.2 7M2.5 12.5v1.5h11v-1.5' }]],
  open: [['path', { d: 'M1.5 4.5v8.5a.5.5 0 0 0 .5.5h11l1.5-6H4.5L3 12.5' }], ['path', { d: 'M1.5 4.5h4l1.2 1.5H13v1.5' }]],
  save: [['path', { d: 'M2.5 2.5h9l2 2v9h-11z' }], ['path', { d: 'M5 2.5v3.5h5.5V2.5M5 13.5v-4h6v4' }]],
  clear: [['path', { d: 'M5 13.5h8.5M3 10.5l6-6 4 4-5 5H5.5z' }]],
  history: [['path', { d: 'M2.5 8a5.5 5.5 0 1 0 1.6-3.9' }], ['path', { d: 'M2 2.5v3h3' }], ['path', { d: 'M8 5v3.2l2.2 1.3' }]],
  filter: [['path', { d: 'M2 3h12l-4.5 5.5v5l-3-1.5V8.5z' }]],
  sun: [['circle', { cx: 8, cy: 8, r: 3 }], ['path', { d: 'M8 1v2M8 13v2M1 8h2M13 8h2M3 3l1.4 1.4M11.6 11.6 13 13M3 13l1.4-1.4M11.6 4.4 13 3' }]],
  moon: [['path', { d: 'M13 9.5A5.5 5.5 0 1 1 6.5 3a4.5 4.5 0 0 0 6.5 6.5z' }]],
  logout: [['path', { d: 'M6 2.5H3v11h3M10 5l3 3-3 3M13 8H6' }]],
  caret: [['path', { d: 'M4 6l4 4 4-4' }]],
  close: [['path', { d: 'M4 4l8 8M12 4l-8 8' }]],
  help: [['circle', { cx: 8, cy: 8, r: 6 }], ['path', { d: 'M6.2 6.2a1.9 1.9 0 1 1 2.6 1.8c-.5.2-.8.6-.8 1.2V10' }], ['circle', { cx: 8, cy: 12, r: .6, class: 'fill' }]],
  properties: [['rect', { x: 2, y: 1.5, width: 12, height: 13, rx: 1 }], ['path', { d: 'M4.5 5h1M7 5h4.5M4.5 8h1M7 8h4.5M4.5 11h1M7 11h4.5' }]],
  sql: [['path', { d: 'M5 4 1.5 8 5 12M11 4l3.5 4-3.5 4M9.5 2.5l-3 11' }]],
  stats: [['path', { d: 'M2 14h12' }], ['rect', { x: 3, y: 8, width: 2.5, height: 6 }], ['rect', { x: 6.75, y: 4, width: 2.5, height: 10 }], ['rect', { x: 10.5, y: 10, width: 2.5, height: 4 }]],
  deps: [['circle', { cx: 4, cy: 4, r: 2 }], ['circle', { cx: 12, cy: 4, r: 2 }], ['circle', { cx: 8, cy: 12.5, r: 2 }], ['path', { d: 'M5 5.6l2 5M11 5.6l-2 5' }]],
  compact: [['path', { d: 'M2.5 3.5h11M2.5 6.5h11M5 9.5h6M6.5 12.5h3' }]],
  backup: [['path', { d: 'M8 1.5v7M5 5.5 8 8.5l3-3' }], ['path', { d: 'M2 9.5v4h12v-4' }]],
  connect: [['path', { d: 'M6.5 9.5l3-3M5 7 3.5 8.5a2.5 2.5 0 0 0 3.5 3.5L8.5 11M11 9l1.5-1.5A2.5 2.5 0 0 0 9 4L7.5 5.5' }]],
  check: [['path', { d: 'M3 8.5l3 3 7-7' }]],
};

/** An icon element: <svg class="ico ico-NAME">. */
export function icon(name, { title, cls } = {}) {
  const parts = ICONS[name] || ICONS.folder;
  const el = svg('svg', {
    class: `ico ico-${name}${cls ? ` ${cls}` : ''}`,
    viewBox: '0 0 16 16',
    width: 16,
    height: 16,
    'aria-hidden': title ? null : 'true',
    role: title ? 'img' : null,
    'aria-label': title || null,
    focusable: 'false',
  });
  for (const [tag, attrs] of parts) el.append(svg(tag, attrs));
  return el;
}

export const ICON_NAMES = Object.keys(ICONS);
