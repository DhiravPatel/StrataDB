// Results of the Query Tool: Data Output, Messages and the Graph Visualiser.
//
// createResults(host) and createExplain(host) (js/explain/index.js) return a
// "result view", which the Query Tool feeds:
//
//   panels            [{ id, title, create, closable, transient }] for its dock
//                     (js/shell/dock.js). transient panels open with host.show.
//   started(run)      a statement, or the next page of one, was sent
//   received(run)     it was answered: run.resp is new, run.pages may have grown
//   failed(run, e)    it was refused or failed; e is an ApiError
//   message(text, kind)   optional: a line for the user, kind 'warn' or ''
//   dispose()         optional
//
// run is described in js/query/runner.js. host:
//
//   host.tool         the Query Tool, once it is built
//   host.args         pass it as args to createToolbar and commands.item, so
//                     that their commands act on this tool: { tool }
//   host.server()     name of its server
//   host.columnTypes()   Map of column → declared type
//   host.isRunning()
//   host.loadPage()   fetch the next page of the run; received(run) follows
//   host.rerun()      run the last statement again
//   host.show(panelId, { focus })   open and activate a panel of the tool
//   host.close(panelId)
//   host.rowsSelected(n)   for the status bar
//
// Data for other areas, on tool.results: canExport(), exportRows('csv' | 'json')
// and selection(), for the filters: the selected rows as { column: value } of
// their selected columns, read one by one.

import { plural, stamp } from '../util.js';
import { toCSV, toJSON, download } from '../export.js';
import { valueAt } from '../json.js';
import { toast } from '../ui/toast.js';
import { commands } from '../shell/commands.js';
import { prefs } from '../shell/prefs.js';
import { createDataOutput } from './output.js';
import { createGraph } from './graph.js';
import { createMessages } from './messages.js';

const CSV = { section: 'Query Tool', category: 'CSV/TXT Output' };
prefs.define([
  { key: 'results.csvQuoting', default: 'strings', type: 'select', options: [['none', 'None'], ['all', 'All'], ['strings', 'Strings']], ...CSV, label: 'CSV quoting', help: 'Values that contain the separator, a quote or a line break are always quoted.' },
  { key: 'results.csvQuote', default: '"', type: 'select', options: [['"', '"'], ["'", "'"]], ...CSV, label: 'CSV quote character' },
  { key: 'results.csvSeparator', default: ',', type: 'select', options: [[';', ';'], [',', ','], ['|', '|'], ['\t', 'Tab']], ...CSV, label: 'CSV field separator' },
  { key: 'results.csvNull', default: 'NULL', type: 'text', ...CSV, label: 'Replace null values with', help: 'The text that represents a null value in a downloaded CSV file. A missing value is always empty.' },
]);

const csvOptions = () => ({ quoting: prefs.get('results.csvQuoting'), quote: prefs.get('results.csvQuote'), separator: prefs.get('results.csvSeparator'), nulls: prefs.get('results.csvNull') });

export function createResults(host) {
  const output = createDataOutput(host);
  const messages = createMessages(host);
  let graph = null; // while its panel is open

  return {
    panels: [
      { id: 'data', title: 'Data Output', closable: false, create: () => output },
      { id: 'messages', title: 'Messages', closable: false, create: () => messages },
      { id: 'graph', title: 'Graph Visualiser', transient: true, create: () => {
        graph = createGraph({ output, isRunning: host.isRunning, onDispose: () => { graph = null; } });
        return graph;
      } },
    ],
    started(r) {
      output.started(r);
      if (r.pages.length) return;
      if (r.part.index === 0) messages.clear();
      if (!r.explain) host.show('data');
    },
    received(r) {
      output.received(r);
      messages.received(r);
      if (graph && !r.explain && r.pages.length === 1) graph.newResult();
    },
    failed(r, e) {
      output.failed(r, e);
      messages.failed(r, e);
      host.show('messages');
    },
    message: messages.add,
    openGraph: () => host.show('graph', { focus: true }),
    * selection() {
      const s = output.selection();
      for (const row of s ? s.rows : []) yield s.columns.map(column => ({ column, value: valueAt(row, column) }));
    },
    canExport: () => output.total() > 0,
    /** Saves the whole result: the pages that are still missing are fetched first. */
    async exportRows(kind) {
      if (!(await output.ensure(Infinity))) return; // cancelled or failed: Messages says why
      const list = output.rows(), columns = output.columns();
      const name = `strata-${output.server()}-${stamp()}`;
      if (kind === 'json') download(`${name}.json`, toJSON(columns, list), 'application/json');
      else download(`${name}.csv`, toCSV(columns, list, csvOptions()), 'text/csv;charset=utf-8');
      if (output.more()) toast(`Saved the first ${plural(list.length, 'row')}: the query has more. Execute it again with a filter, or use Export Data... of the table.`, 'warn');
      else toast(`Saved ${plural(list.length, 'row')}.`, 'ok');
    },
  };
}

const toolOf = (ctx, args) => args.tool || (ctx.tab && ctx.tab.kind === 'query' ? ctx.view : null);

function hasRows(ctx, args) {
  const t = toolOf(ctx, args);
  if (t && t.running) return 'A query is running.';
  return t ? t.results.canExport() || 'Execute a query that returns rows first.' : 'Open a Query Tool first.';
}

export function register() {
  const save = (id, label, kind, shortcut) => ({ id, label, icon: 'download', shortcut, scope: 'query', enabled: hasRows, run: (ctx, args) => toolOf(ctx, args).results.exportRows(kind) });
  const readOnly = (id, label, icon, shortcut) => ({ id, label, icon, shortcut, scope: 'query', enabled: () => 'StrataDB results are read-only: events cannot be edited, only written by ingest.', run: () => {} });
  commands.register(
    save('results.download.csv', 'Save results to file', 'csv', 'F8'), save('results.download.json', 'Save results as JSON', 'json'),
    readOnly('results.addRow', 'Add row', 'row-add', 'Alt+Shift+A'), readOnly('results.paste', 'Paste', 'paste', 'Alt+Shift+P'),
    readOnly('results.deleteRow', 'Delete', 'trash', 'Alt+Shift+D'), readOnly('results.save', 'Save Data Changes', 'save-data', 'F6'),
    { id: 'results.graph', label: 'Graph Visualiser', icon: 'graph', enabled: hasRows, run: (ctx, args) => toolOf(ctx, args).results.openGraph() },
  );
}
