// The icon set, drawn for StrataStudio on a 24×24 grid (no third-party art).
//
//   icon('save')                      decorative <svg>
//   icon('error', { label: 'Error' }) announced to assistive technology
//   icon('table', { size: 16 })       default 20
//
// A shape is a path string: "f:" filled, "s:" stroked (width 2), "t:" thin
// stroke (1.5), "k:" cut out in the background colour, "b:" a badge in the
// error colour. Object icons get their hue from css/components.css.

import { svg } from './dom.js';

const cyl = 's:M4 6.2c0-1.7 3.6-3 8-3s8 1.3 8 3-3.6 3-8 3-8-1.3-8-3z';
const DB_SMALL = ['f:M2.5 5.6C2.5 4 5.9 2.8 10 2.8S17.5 4 17.5 5.6 14.1 8.4 10 8.4 2.5 7.2 2.5 5.6z', 'f:M2.5 8.1c1.5 1.3 4.3 2 7.5 2s6-.7 7.5-2v2.3c-2.8-.5-5.6.3-7.2 2.3-4.3.1-7.8-1.2-7.8-2.8z', 'f:M2.5 13c1.5 1.2 4 1.9 6.9 2-.3 1.1-.4 2.3-.1 3.5C5.4 18.3 2.5 17 2.5 15.6z'];

const ICONS = {
  // Object explorer
  servers: ['s:M5 3.5h14v4.7H5zM5 9.7h14v4.7H5zM5 15.9h14v4.7H5z', 'f:M7 5.2h2v1.5H7zM7 11.3h2v1.5H7zM7 17.5h2v1.5H7z'],
  server: ['s:M4.5 4h15v6.5h-15zM4.5 13.5h15V20h-15z', 'f:M7 6.3h2v2H7zM7 15.8h2v2H7zM11 6.6h6v1.3h-6zM11 16.1h6v1.3h-6z'],
  'server-off': ['s:M3.5 6h13v6h-13zM3.5 14.5h13V20h-13z', 'f:M6 8h1.8v1.8H6zM6 16.4h1.8v1.8H6z', 'k:M14 1h9v9h-9z', 'b:M15.8 2.8l5.4 5.4M21.2 2.8l-5.4 5.4'],
  databases: ['f:M4 5.3C4 3.7 7.6 2.5 12 2.5s8 1.2 8 2.8-3.6 2.8-8 2.8-8-1.2-8-2.8z', 'f:M4 7.7c1.6 1.2 4.6 1.9 8 1.9s6.4-.7 8-1.9v2.6c0 1.6-3.6 2.8-8 2.8s-8-1.2-8-2.8z', 'f:M4 12.6c1.6 1.2 4.6 1.9 8 1.9s6.4-.7 8-1.9v2.6c0 1.6-3.6 2.8-8 2.8s-8-1.2-8-2.8z', 'f:M4 17.5c1.6 1.2 4.6 1.9 8 1.9s6.4-.7 8-1.9v1.2c0 1.6-3.6 2.8-8 2.8s-8-1.2-8-2.8z'],
  database: [cyl, 's:M4 6.2v11.6c0 1.7 3.6 3 8 3s8-1.3 8-3V6.2', 's:M4 12c0 1.7 3.6 3 8 3s8-1.3 8-3'],
  tables: ['s:M7.5 7.5h13v13h-13z', 's:M4 16.5V4h12.5', 'f:M7.5 7.5h13v3.5h-13z', 't:M7.5 15.7h13M14 11v9.5'],
  table: ['s:M3.5 4.5h17v15h-17z', 'f:M3.5 4.5h17V9h-17z', 't:M3.5 14.2h17M9.2 9v10.5M14.9 9v10.5'],
  'table-system': ['s:M3.5 4.5h17v15h-17z', 'f:M3.5 4.5h17V9h-17z', 't:M9.2 9v10.5M3.5 14.2h8', 'k:M12 11.5h11V23H12z', 's:M17.5 13.5a4 4 0 1 0 .01 0z', 't:M17.5 15.3v2.4l1.7 1'],
  columns: ['s:M3.5 4.5h7v15h-7zM13.5 4.5h7v15h-7z', 'f:M3.5 4.5h7V8h-7zM13.5 4.5h7V8h-7z'],
  column: ['s:M7.5 3.5h9v17h-9z', 'f:M7.5 3.5h9v4h-9z', 't:M7.5 12h9M7.5 16.2h9'],
  keys: ['s:M8 5.5a3.5 3.5 0 1 0 .01 0z', 's:M11.3 9H21v3M17 9v3', 's:M9 15.5a2.8 2.8 0 1 0 .01 0z', 's:M11.9 18.3H20v2.2'],
  key: ['s:M7.5 8a4 4 0 1 0 .01 0z', 's:M11.5 12H21v3.5M17 12v3'],
  roles: ['f:M8.5 5a3.2 3.2 0 1 0 .01 0zM2 19c.3-4.2 2.9-6.3 6.5-6.3S14.7 14.8 15 19z', 'f:M16.5 6.5a2.6 2.6 0 1 0 .01 0zM16.7 19H22c-.2-3.6-2.3-5.5-5.3-5.5-.7 0-1.3.1-1.9.3 1.2 1.3 1.8 3 1.9 5.2z'],
  role: ['f:M12 4a4 4 0 1 0 .01 0zM4 20.5c.4-5 3.6-7.5 8-7.5s7.6 2.5 8 7.5z'],
  retention: ['s:M12 4a8 8 0 1 0 .01 0z', 's:M12 7.5V12l3 2'],
  backups: ['s:M3.5 8.5h17v12h-17z', 'f:M2.5 3.5h19v5h-19z', 's:M12 11v6M9.3 14.5 12 17.2l2.7-2.7'],
  backup: ['s:M4 8.5h16v12H4z', 'f:M3 3.5h18v5H3z', 's:M9.5 12.5h5'],
  log: ['s:M5.5 3h9l4 4v14h-13z', 't:M8.5 10h7M8.5 13.5h7M8.5 17h4.5', 'f:M14 3l4.5 4.5H14z'],
  segment: ['s:M12 3.5 20.5 8 12 12.5 3.5 8z', 's:M3.5 12 12 16.5 20.5 12M3.5 16 12 20.5l8.5-4.5'],
  group: ['s:M4 5h5.5l2 2.5H20v12H4z'],

  // Workspaces and tabs
  workspace: ['f:M2.5 4h7v6h-7zM14.5 4h7v6h-7zM14.5 14h7v6h-7z', 's:M9 7h6M11.7 7v10H15'],
  'query-tool': [...DB_SMALL, 'f:M11 11.8l10.5 5.7L11 23.2z'],
  dashboard: ['s:M4 18.5a9 9 0 1 1 16 0z', 's:M12 14.5l3.8-4.6', 'f:M12 13a1.7 1.7 0 1 0 .01 0z'],
  properties: ['s:M4 4h16v16H4z', 't:M7 8.5h3M12.5 8.5H17M7 12h3M12.5 12H17M7 15.5h3M12.5 15.5H17'],
  statistics: ['f:M4 12h3.5v8H4zM10.2 4h3.5v16h-3.5zM16.5 9H20v11h-3.5z'],
  dependencies: ['s:M12 3.2a2.5 2.5 0 1 0 .01 0zM5.5 15.7a2.5 2.5 0 1 0 .01 0zM18.5 15.7a2.5 2.5 0 1 0 .01 0z', 's:M12 8.2V12M5.5 15.5V12h13v3.5'],
  dependents: ['s:M12 15.7a2.5 2.5 0 1 0 .01 0zM5.5 3.2a2.5 2.5 0 1 0 .01 0zM18.5 3.2a2.5 2.5 0 1 0 .01 0z', 's:M12 15.5V12M5.5 8.2V12h13V8.2'],
  settings: ['f:M10.3 2h3.4l.5 2.7 1.9.8L18.4 4l2.4 2.4-1.6 2.2.8 1.9 2.7.5v3.4l-2.7.5-.8 1.9 1.6 2.2-2.4 2.4-2.3-1.5-1.9.8-.5 2.7h-3.4l-.5-2.7-1.9-.8L5.6 21.4 3.2 19l1.6-2.2-.8-1.9-2.7-.5V11l2.7-.5.8-1.9L3.2 6.4 5.6 4l2.3 1.5 1.9-.8z', 'k:M12 8.9a3.5 3.5 0 1 0 .01 0z'],

  // Files, editing
  open: ['f:M3 5h6.5l2 2.5H21V20H3z'],
  save: ['f:M3.5 3.5h13.5l3.5 3.5v13.5h-17z', 'k:M6.5 5.5h8.5V10H6.5zM12 13a2.6 2.6 0 1 0 .01 0z'],
  'save-as': ['f:M3 3h12.5L19 6.5V11l-7.5 7.5V20H3z', 'k:M5.5 5h8v4h-8z', 'f:M13.5 19.3l6.2-6.2 2.7 2.7-6.2 6.2h-2.7z'],
  edit: ['f:M3.5 17.2 14 6.7l3.7 3.7L7.2 20.9H3.5zM15.3 5.4l1.9-1.9c.5-.5 1.2-.5 1.7 0l2 2c.5.5.5 1.2 0 1.7L19 9.1z'],
  search: ['s:M10 4a6 6 0 1 0 .01 0z', 's:M14.5 14.5 20.5 20.5'],
  copy: ['f:M4 2.5h11.5v3H7v11H4z', 'f:M8.5 7H20v14.5H8.5z'],
  paste: ['s:M5 5h14v16H5z', 'f:M8.5 2.5h7V7h-7z'],
  trash: ['f:M5.5 7.5h13L17.5 21h-11z', 'f:M4 4h5l1-1.5h4L15 4h5v2H4z'],
  'trash-cascade': ['f:M3 7.5h11l-.8 13.5H3.8z', 'f:M2 4h4l1-1.5h3L11 4h4v2H2z', 's:M19 4.5v13M15.8 14.5l3.2 3.2 3.2-3.2'],
  clear: ['f:M9 5.5h12.5v13H9L2.5 12z', 'k:M11.5 8.5l7 7M18.5 8.5l-7 7'],
  format: ['s:M4 6h16M4 10.5h9M4 15h16M4 19.5h9'],
  case: ['s:M3 18 7.5 6 12 18M4.5 14h6M17.3 11.5a3.2 3.2 0 1 0 .01 0zM20.7 11v7.5'],
  comment: ['s:M8 4 5 20M13 4l-3 16'],
  sql: ['f:M4.7 7C6.6 7 7.7 8 7.8 9.5H6.2C6.1 8.8 5.6 8.4 4.7 8.4S3.3 8.7 3.3 9.3c0 .7.6.9 1.7 1.2 1.7.4 3 .9 3 2.9C8 15.2 6.7 16.3 4.8 16.3 2.7 16.3 1.5 15.2 1.4 13.5H3c.1.9.7 1.4 1.8 1.4 1 0 1.6-.4 1.6-1.2 0-.9-.7-1.1-1.9-1.4C3 11.9 1.7 11.4 1.7 9.5 1.7 8 2.9 7 4.7 7z', 's:M12.3 8a3.6 3.7 0 1 0 .01 0zM13 13.5l3 3.2', 'f:M17.7 7.2h1.7v7.4h3.4v1.5h-5.1z'],

  // Running queries
  execute: ['f:M6 3.5 20 12 6 20.5z'],
  'execute-cursor': ['f:M4 4 15 11l-5.5 3.5L4 18z', 's:M17 9h4M19 9v11M17 20h4'],
  stop: ['f:M7 5h10a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2z'],
  terminate: ['s:M12 3.5a8.5 8.5 0 1 0 .01 0z', 's:M6.3 17.7 17.7 6.3'],
  busy: ['s:M6 3.5h12M6 20.5h12', 's:M7.5 3.5v3.7l4.5 4.8 4.5-4.8V3.5M7.5 20.5v-3.7l4.5-4.8 4.5 4.8v3.7', 'f:M9 18.5l3-3 3 3z'],
  pause: ['f:M6 4.5h4v15H6zM14 4.5h4v15h-4z'],
  explain: ['f:M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z', 'k:M8.5 6.8h7v2h-4.7v2.2h4v2h-4v2.2h4.7v2h-7z'],
  analyze: ['f:M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z', 'k:M7 11h2v6H7zM11 7h2v10h-2zM15 13h2v4h-2z'],
  commit: [...DB_SMALL, 'f:M16.5 11.5a5.5 5.5 0 1 0 .01 0z', 'k:m13.7 17.2 2 2 3.6-3.8'],
  rollback: [...DB_SMALL, 'f:M16.5 11.5a5.5 5.5 0 1 0 .01 0z', 'k:M14 16h4.3a1.7 1.7 0 0 1 0 3.4H16M15.8 13.9 13.7 16l2.1 2.1'],
  macros: ['s:M9.5 5.5H21M9.5 12H21M9.5 18.5H21', 't:M3.5 4.5 5 3.5V8M3.3 10.5c.4-1 2.7-1 2.5.5-.1.9-1.3 1.5-2.5 2.8h2.7M3.3 16.5h2.5l-1.4 1.7c2 0 2 2.8.1 2.8-.7 0-1.2-.3-1.4-.9'],
  graph: ['s:M3.5 17l5-6 4 3.5 7.5-8.5', 'f:M3.5 15a2 2 0 1 0 .01 0zM8.5 9a2 2 0 1 0 .01 0zM12.5 12.5a2 2 0 1 0 .01 0zM20 4a2 2 0 1 0 .01 0z'],
  history: ['s:M5 8a8 8 0 1 1-1 5', 's:M4.5 3.5V8.5H9.5', 's:M12.5 8v4.5l3 1.8'],

  // Data output
  'row-add': ['s:M3 6h12M3 11h12M3 16h7M17.5 13v8M13.5 17h8'],
  'save-data': [...DB_SMALL, 'f:M12 12h8l2 2v8.5H12z', 'k:M14 13.5h4.5v2H14zM17 18a1.5 1.5 0 1 0 .01 0z'],
  download: ['f:M9.5 3h5v6.5H19L12 16.5 5 9.5h4.5z', 'f:M5 18.5h14V21H5z'],
  'view-data': ['f:M3 4.5h18v15H3z', 'k:M5 9.5h4v3H5zM10.7 9.5h3.5v3h-3.5zM15.9 9.5H19v3h-3.1zM5 14.3h4v3H5zM10.7 14.3h3.5v3h-3.5zM15.9 14.3H19v3h-3.1z'],
  'view-filtered': ['f:M9.5 8.5H22V21H9.5z', 'k:M11.5 12.7h3.7v2.2h-3.7zM16.8 12.7H20v2.2h-3.2zM11.5 16.6h3.7v2.2h-3.7zM16.8 16.6H20v2.2h-3.2z', 'k:M1 2h13v9.5H1z', 'f:M2 3h11L8.8 8v5l-2.6-1.7V8z'],
  filter: ['f:M3.5 4h17l-6.6 8.2V20l-3.8-2.4v-5.4z'],
  'first-page': ['f:M5 5h2.6v14H5zM19 5v14L9 12z'],
  'prev-page': ['f:M12 5.5v13L3 12zM21 5.5v13L12 12z'],
  'next-page': ['f:M12 5.5v13l9-6.5zM3 5.5v13l9-6.5z'],
  'last-page': ['f:M16.4 5H19v14h-2.6zM5 5v14l10-7z'],
  lock: ['f:M5.5 10.5h13V21h-13z', 's:M8.5 10.5V7.5a3.5 3.5 0 0 1 7 0v3'],
  'sort-asc': ['s:M6 14.5l6-6 6 6'],
  'sort-desc': ['s:M6 9.5l6 6 6-6'],

  // Actions
  refresh: ['s:M19 8.5A8 8 0 1 0 20 13', 's:M20 3.5V9h-5.5'],
  renew: ['s:M18.5 14v-2A6.5 6.5 0 0 0 8 6.9M15.3 11l3.2 3.2 3.2-3.2M5.5 10v2A6.5 6.5 0 0 0 16 17.1M2.3 13l3.2-3.2L8.7 13'],
  reset: ['s:M5 8a8 8 0 1 1-1 5', 's:M4.5 3.5V8.5H9.5', 'f:M12 10.5a2 2 0 1 0 .01 0z'],
  add: ['s:M12 4.5v15M4.5 12h15'],
  minus: ['s:M4.5 12h15'],
  close: ['s:M6 6l12 12M18 6 6 18'],
  check: ['s:M4.5 12.5l5 5 10-11'],
  connect: ['s:M7 12.5l4.5 4.5M9 10.5l4.5 4.5-1.8 1.8a3.2 3.2 0 0 1-4.5-4.5zM10.5 9l4.5 4.5 1.8-1.8a3.2 3.2 0 0 0-4.5-4.5zM3.5 20.5l3.2-3.2M17.3 6.7l3.2-3.2'],
  disconnect: ['s:M9 10.5l4.5 4.5-1.8 1.8a3.2 3.2 0 0 1-4.5-4.5zM14 5.5a3.2 3.2 0 0 1 4.5 4.5L17 11.5 12.5 7zM3.5 20.5l3.2-3.2M18.3 5.7l2.2-2.2', 's:M3.5 6.5 8 8M6.5 3.5 8 8'],
  maximise: ['s:M13.5 10.5 20 4M14.5 4H20v5.5M10.5 13.5 4 20M9.5 20H4v-5.5'],
  restore: ['s:M20.5 3.5 14 10M14 4.5V10h5.5M3.5 20.5 10 14M10 19.5V14H4.5'],
  logout: ['s:M10 4H4.5v16H10M9.5 12H20M16 7.5l4.5 4.5-4.5 4.5'],
  compact: ['s:M4 4.5h16M4 19.5h16M12 6.5v4M9.5 8.5l2.5 2.5 2.5-2.5M12 17.5v-4M9.5 15.5 12 13l2.5 2.5'],
  maintenance: ['f:M21 6.5a5.5 5.5 0 0 1-7.3 6.2L7 19.9a2.2 2.2 0 0 1-3.1-3.1l7.3-6.6A5.5 5.5 0 0 1 17.5 3l-3 3.1 3.3 3.4z'],
  function: ['s:M18.5 7V4.5H6L12.5 12 6 19.5h12.5V17'],
  keyboard: ['s:M2.5 6h19v12h-19z', 'f:M5 8.5h2v2H5zM9 8.5h2v2H9zM13 8.5h2v2h-2zM17 8.5h2v2h-2zM7.5 13.5h9v2h-9z'],
  tag: ['s:M4 4h8l8.5 8.5-8 8L4 12z', 'f:M8 6.7a1.5 1.5 0 1 0 .01 0z'],
  light: ['s:M12 8a4 4 0 1 0 .01 0z', 's:M12 2v2.5M12 19.5V22M2 12h2.5M19.5 12H22M5 5l1.7 1.7M17.3 17.3 19 19M5 19l1.7-1.7M17.3 6.7 19 5'],
  dark: ['f:M20.5 14.5A8.5 8.5 0 1 1 9.5 3.5a7 7 0 0 0 11 11z'],
  'zoom-in': ['s:M10 4a6 6 0 1 0 .01 0z', 's:M14.5 14.5 20.5 20.5M10 7.5v5M7.5 10h5'],
  'zoom-out': ['s:M10 4a6 6 0 1 0 .01 0z', 's:M14.5 14.5 20.5 20.5M7.5 10h5'],
  'zoom-fit': ['s:M4 9V4h5M15 4h5v5M20 15v5h-5M9 20H4v-5'],

  // Carets and dots
  'caret-down': ['s:M6 9.5l6 6 6-6'],
  'caret-up': ['s:M6 14.5l6-6 6 6'],
  'caret-right': ['s:M9.5 6l6 6-6 6'],
  'select-arrow': ['f:M6.5 9.5h11L12 15.5z'],
  more: ['f:M5 10a2 2 0 1 0 .01 0zM12 10a2 2 0 1 0 .01 0zM19 10a2 2 0 1 0 .01 0z'],
  kebab: ['f:M12 4a2 2 0 1 0 .01 0zM12 10a2 2 0 1 0 .01 0zM12 16a2 2 0 1 0 .01 0z'],

  // Messages
  help: ['f:M12 2.5a9.5 9.5 0 1 0 .01 0z', 'k:M9 9.7a3 3 0 1 1 4.5 2.6c-1 .6-1.5 1.1-1.5 2.2', 'k:M12 17.3v.4'],
  info: ['f:M12 2.5a9.5 9.5 0 1 0 .01 0z', 'k:M12 11v6M12 7.3v.4'],
  error: ['s:M12 3.5a8.5 8.5 0 1 0 .01 0z', 's:M12 7.5v5.5M12 16v.4'],
  warning: ['s:M12 4 21.5 20h-19z', 's:M12 10v4.5M12 17v.3'],
  success: ['s:M12 3.5a8.5 8.5 0 1 0 .01 0z', 's:M8 12.2l2.8 2.8L16 9.5'],
  chart: ['s:M4 4v16h16', 's:M7.5 14.5l3.5-4 3 2.5 5-6'],
};

const KINDS = { f: 'fill', s: 'line', t: 'line thin', k: 'cut', b: 'line badge-mark' };

/** An icon element: <svg class="ico ico-NAME">. Unknown names draw nothing. */
export function icon(name, { size = 20, label, cls } = {}) {
  const el = svg('svg', {
    class: `ico ico-${name}${cls ? ` ${cls}` : ''}`, viewBox: '0 0 24 24', width: size, height: size, focusable: 'false',
    'aria-hidden': label ? null : 'true', role: label ? 'img' : null, 'aria-label': label || null,
  });
  for (const shape of ICONS[name] || []) {
    const kind = shape[0];
    // Cut-outs are strokes when their path is open, areas when it is closed.
    const cut = kind === 'k' ? (shape.endsWith('z') ? 'cut-fill' : 'cut-line') : KINDS[kind];
    el.append(svg('path', { d: shape.slice(2), class: cut }));
  }
  return el;
}
