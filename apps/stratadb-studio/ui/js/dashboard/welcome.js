// The Dashboard while no server is selected: Welcome, Quick Links, Getting
// Started. The links are the studio's own tools: StrataDB has no public site.

import { h, svg } from '../dom.js';
import { commands } from '../shell/commands.js';

/** The outline of a gear wheel around (cx, cy). */
function gear(cx, cy, r, teeth) {
  const inner = r * 0.76;
  const step = (2 * Math.PI) / teeth;
  const at = (radius, a) => `${(cx + radius * Math.sin(a)).toFixed(2)} ${(cy - radius * Math.cos(a)).toFixed(2)}`;
  let d = '';
  for (let i = 0; i < teeth; i++) {
    const a = i * step;
    d += `${i ? 'L' : 'M'}${at(r, a - step * 0.17)}L${at(r, a + step * 0.17)}L${at(inner, a + step * 0.3)}A${inner} ${inner} 0 0 1 ${at(inner, a + step * 0.7)}`;
  }
  return `${d}z`;
}

const dot = (cx, cy, r) => `M${cx - r} ${cy}a${r} ${r} 0 1 0 ${2 * r} 0a${r} ${r} 0 1 0-${2 * r} 0z`;
const box = (x, y, w, height, r) => `M${x + r} ${y}h${w - 2 * r}a${r} ${r} 0 0 1 ${r} ${r}v${height - 2 * r}a${r} ${r} 0 0 1-${r} ${r}h-${w - 2 * r}a${r} ${r} 0 0 1-${r}-${r}v-${height - 2 * r}a${r} ${r} 0 0 1 ${r}-${r}z`;
const keys = (y, xs) => xs.map(x => box(x, y, 5, 5, 1)).join('');

// Drawn on 70 × 56: [filled, cut out of it].
const ART = {
  servers: [box(10, 3, 50, 22, 5) + box(10, 31, 50, 22, 5), dot(43, 14, 2.6) + dot(52, 14, 2.6) + dot(43, 42, 2.6) + dot(52, 42, 2.6)],
  settings: [gear(24, 21, 19, 8) + gear(50, 40, 15, 8), dot(24, 21, 6.4) + dot(50, 40, 5)],
  query: [box(8, 4, 54, 48, 6), 'M13 15h44v32H13z', 'M19 23l8 7-8 7M32 38h14'],
  search: [`${dot(30, 24, 21)}M43 41l5-5 15 14a3.6 3.6 0 0 1-5 5z`, dot(30, 24, 14)],
  keyboard: [box(3, 9, 64, 38, 6), `${keys(16, [10, 19, 28, 37, 46, 55])}${keys(25, [10, 19, 28, 37, 46, 55])}${box(19, 34, 32, 5, 1)}`],
  about: [dot(35, 28, 26), `${dot(35, 15, 3.6)}M29 23h9v17h4v5H28v-5h4V28h-3z`],
};

function art(name) {
  const [fill, cut, line] = ART[name];
  return svg('svg', { class: 'quick-art', viewBox: '0 0 70 56', width: 70, height: 56, 'aria-hidden': 'true' },
    svg('path', { class: 'art-fill', d: fill }), svg('path', { class: 'art-cut', d: cut }), line ? svg('path', { class: 'art-line', d: line }) : null);
}

function card(title, ...body) {
  return h('section', { class: 'dash-card' }, h('div', { class: 'dash-card-head' }, h('h2', {}, title)), h('div', { class: 'dash-card-body' }, body));
}

const link = (name, label, id) => h('button', { class: 'quick-link', type: 'button', onclick: () => commands.run(id) }, art(name), h('span', {}, label));

export function createWelcome() {
  return {
    el: h('div', { class: 'dash-welcome' },
      card('Welcome',
        h('div', { class: 'welcome-brand' },
          h('img', { src: '/assets/favicon.svg', alt: '', width: 80, height: 80 }),
          h('div', {}, h('div', { class: 'welcome-name' }, 'Strata', h('strong', {}, 'Studio')), h('div', { class: 'welcome-line' }, 'Management Tools for StrataDB'))),
        h('p', { class: 'welcome-lead' }, 'Object Explorer | Query Tool | Dashboards'),
        h('p', {}, 'StrataStudio is an administration and management tool for the StrataDB database. It includes a graphical administration interface, a StrataQL query tool, query plans, a query log and much more. The tool is designed to answer the needs of developers, operators and system administrators alike.')),
      card('Quick Links', h('div', { class: 'quick-links' }, link('servers', 'Add New Server', 'server.register'), link('settings', 'Configure StrataStudio', 'preferences.open'))),
      card('Getting Started', h('div', { class: 'quick-links of-4' },
        link('query', 'Query Tool', 'query.open'), link('search', 'Quick Search', 'help.search'), link('keyboard', 'Keyboard Shortcuts', 'help.shortcuts'), link('about', 'About StrataStudio', 'help.about')))),
  };
}
