// A page of the dashboard with graphs and tables that poll the server.
//
//   livePage(ctx, add => nodes)   → a view { el, start(), stop(), dispose() }
//   cardRow(...cards)             cards side by side
//
// Each graph asks for its numbers at its own refresh rate (Preferences >
// Dashboards > Refresh rates). A failed read leaves a gap in the graph and
// shows its error once at the top of the page.

import { h, replace } from '../dom.js';
import { contextMenu } from '../ui/menu.js';
import { errorBox } from '../ui/state.js';
import { prefs } from '../shell/prefs.js';
import { commands } from '../shell/commands.js';
import { lineChart } from '../charts.js';

function menuItems(again) {
  const on = prefs.get('dashboard.autoRefresh');
  return [
    { label: 'Refresh', icon: 'refresh', onClick: again },
    { label: on ? 'Pause automatic refresh' : 'Resume automatic refresh', icon: on ? 'pause' : 'execute', onClick: () => prefs.set('dashboard.autoRefresh', !on) },
    { separator: true },
    { label: 'Refresh rates...', icon: 'settings', onClick: () => commands.run('preferences.open', { section: 'Dashboards', category: 'Refresh rates' }) },
  ];
}

/**
 * The view of a tab made of parts that poll. add.graph and add.reader return
 * what they made; layout(add) returns the content of the page.
 */
export function livePage(ctx, layout) {
  const pollers = [];
  const charts = [];
  const problem = h('div', { class: 'dash-problem' });
  const failed = new Map(); // read → its error
  const again = () => { for (const p of pollers) p.now(); };
  const say = (source, r) => {
    if (r.ok ? !failed.delete(source) : false) return;
    if (!r.ok) failed.set(source, r.e);
    replace(problem, failed.size ? errorBox([...failed.values()][0], { onRetry: again }) : null);
  };
  const add = {
    /** source: the name of a read of ctx; read(answer) → a value per series. */
    graph({ rate, source, read, ...options }) {
      const chart = lineChart({ ...options, every: () => prefs.get(`dashboard.rate.${rate}`) });
      charts.push(chart);
      add.reader(rate, source, r => { chart.push(r.ok ? read(r.v) : null); });
      return chart.el;
    },
    /** Calls show(settled answer) after each read. */
    reader(rate, source, show) {
      pollers.push(ctx.poll(rate, async alive => {
        const r = await ctx.source[source]();
        if (!alive()) return;
        say(source, r);
        await show(r);
      }));
    },
    /** Shows rows(answer) in a card of ./cards.js. */
    table(rate, source, card, rows) { add.reader(rate, source, r => { if (r.ok) card.show(rows(r.v)); }); },
    chart(c) { charts.push(c); return c; },
  };
  const el = h('div', { class: 'dash-page' }, problem, layout(add));
  contextMenu(el, () => menuItems(again));
  return {
    el,
    start() { for (const p of pollers) p.start(); },
    stop() { for (const p of pollers) p.stop(); },
    dispose() { for (const c of charts) if (c.dispose) c.dispose(); },
  };
}

export const cardRow = (...cards) => h('div', { class: ['dash-row', `of-${cards.length}`] }, cards);
