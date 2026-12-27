// The help articles behind the "?" buttons, and Help > Help Topics.
//
//   showHelp('backup')   openHelp()   findHelp('text')

import { h, replace } from '../dom.js';
import { infoDialog, openDialog } from '../ui/dialog.js';
import { createSplit } from '../ui/split.js';

// A paragraph is a string, a described field a pair.
const ARTICLES = {
  server: { title: 'Server Dialog', text: [
    'Registers a StrataDB server with the studio, or changes a registered one. The browser talks only to the studio; the studio calls the server with the saved token.',
    ['Name', 'How the server is called in the Object Explorer: letters, digits, _ and -, up to 64 characters. It cannot be changed later.'],
    ['Connect now?', 'When on, Save connects first and keeps the dialog open if that fails. Turn it off to register a server that is not running yet.'],
    ['Host name/address, Port', 'Where strata-server listens. A whole address such as https://db.example:7070 can be pasted into the first field.'],
    ['API token', 'Created with "strata-server token create". It is stored by the studio, in a file only its user can read, and is never sent back to the browser.'],
    ['SSL mode', 'disable: plain HTTP. require: HTTPS with any certificate, for test servers. verify-full: HTTPS, and the certificate must be valid for the host.'],
    ['Root certificate', 'A PEM file, on the machine the studio runs on, that is trusted instead of the public roots.'],
    'Changing the address, or weakening or replacing the certificate check, asks for the API token again: a saved token is only ever sent to the server it was entered for.',
    ['Test', 'Tries the connection and lists what the token may do. Nothing is saved or changed.'],
  ] },
  backup: { title: 'Backup Dialog', text: [
    'Writes a consistent backup of the whole server into the backup directory the server was started with (--backup-dir). The memtable is flushed first, so everything acknowledged is included.',
    ['Filename', 'The name of the new backup: 1 to 64 letters, digits, _ and -. An existing name is refused.'],
    'The token needs the permission backup.create. A backup is restored with the server stopped, on its command line: strata backup restore.',
  ] },
  maintenance: { title: 'Maintenance Dialog', text: [
    'Runs maintenance now instead of waiting for the background task.',
    ['COMPACT', 'Merges small segments until nothing is left to merge, and deletes the ones that were replaced. Queries keep running; the merge uses disk I/O and CPU.'],
    'The token needs the permission cluster.admin.',
  ] },
  retention: { title: 'Retention Dialog', text: [
    "How long the events of the token's tenant are kept. The server's background task deletes older events for good.",
    ['Maximum age (days)', 'Events whose event time is older than this are deleted.'],
    ['Hold?', 'While the hold is on, the policy is kept but nothing is deleted.'],
    ['Remove policy', "Events are kept, or follow the server's default retention."],
    'The token needs the permission retention.manage.',
  ] },
  export: { title: 'Export Data Dialog', text: [
    'Saves rows of a table to a file. The studio reads them page by page and the browser writes the file; nothing is stored on the server.',
    ['Filename, Format', 'csv: one line per row. json: one object per line, with nested values kept.'],
    ['Row limit', 'At most this many rows, up to 100,000. For more, run "strata export" on the machine of the server.'],
    ['Filter', "A condition as in WHERE, for example: severity = 'ERROR' AND service = 'auth'."],
    ['Header, Delimiter, Quote, NULL string', 'How the csv file is written. Text that a spreadsheet would run as a formula gets a leading apostrophe.'],
    ['Columns to export', 'All columns, unless some are removed.'],
    'The export runs in the background. The Processes panel shows it and can stop it.',
  ] },
  connection: { title: 'New Connection Dialog', text: [
    'Gives a Query Tool another connection: choose a registered server, and it is connected if it was not. Database and user follow from the token of that server, which belongs to one tenant.',
  ] },
  preferences: { title: 'Preferences', text: [
    'Settings of this browser. Choose a category on the left, or search. Changes apply when they are saved.',
    ['Keyboard shortcuts', 'Turn on the modifiers, then press the key in the box at the end. Delete the key to remove a shortcut.'],
    ['Reset all preferences', 'Every setting and every shortcut gets its default value.'],
  ] },
  shortcuts: { title: 'Keyboard Shortcuts', text: [
    'Help > Keyboard Shortcuts lists the keys that work now. File > Preferences changes them: Browser, Editor and Query Tool have a page of shortcuts each.',
    'A shortcut of the Object Explorer or the Query Tool works while that part has the focus.',
  ] },
  tokens: { title: 'Tokens and Permissions', text: [
    'An API token belongs to one tenant and has a list of permissions. The studio adds none of its own: what a token may not do is disabled, or refused by the server.',
    ['query', 'Run StrataQL, read the schema.'],
    ['cluster.read', 'The dashboard, metrics and the state of the server.'],
    ['cluster.admin', 'Maintenance.'],
    ['backup.create', 'Create and list backups.'],
    ['retention.manage', 'Read and change the retention policy.'],
  ] },
};

function article({ text }) {
  return h('div', { class: 'dialog-article' }, text.map(x => (Array.isArray(x) ? h('p', {}, h('strong', {}, x[0]), h('br'), x[1]) : h('p', {}, x))));
}

export const showHelp = id => infoDialog({ title: `Help: ${ARTICLES[id].title}`, details: article(ARTICLES[id]), width: 700 });

/** Articles with `text` in their title or body: [{ id, title }]. */
export function findHelp(text) {
  return Object.entries(ARTICLES).filter(([, a]) => `${a.title} ${a.text.flat().join(' ')}`.toLowerCase().includes(text.toLowerCase())).map(([id, a]) => ({ id, title: a.title }));
}

/** Help > Help Topics: the articles in one window. */
export function openHelp() {
  const page = h('div', { class: 'dialog-help-page', tabindex: 0, role: 'region', 'aria-label': 'Topic' });
  const links = Object.values(ARTICLES).map(a => h('button', { class: 'dialog-help-link', type: 'button', onclick: () => open(a) }, a.title));
  function open(a) {
    links.forEach(b => b.setAttribute('aria-current', String(b.textContent === a.title)));
    replace(page, h('h3', {}, a.title), article(a));
    page.setAttribute('aria-label', a.title);
    page.scrollTop = 0;
  }
  open(ARTICLES.server);
  const el = createSplit({ first: h('nav', { class: 'dialog-help-list', 'aria-label': 'Help topics' }, links), second: page, size: 220, min: 140, label: 'Resize the topics' }).el;
  openDialog({ title: 'Help Topics', icon: 'help', modal: false, body: el, width: 800, height: 500 });
  links[0].focus();
}
