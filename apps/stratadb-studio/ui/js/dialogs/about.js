// Help > About StrataStudio.

import { h } from '../dom.js';
import { fmt } from '../util.js';
import { openDialog } from '../ui/dialog.js';
import { highlight } from '../sql.js';
import { servers } from '../shell/servers.js';

function browserName() {
  const brand = navigator.userAgentData && navigator.userAgentData.brands.find(b => !/not/i.test(b.brand) && b.brand !== 'Chromium');
  if (brand) return `${brand.brand} ${brand.version}`;
  const m = /(Firefox|Edg|Chrome|Version)\/([\d.]+)/.exec(navigator.userAgent);
  return m ? `${{ Version: 'Safari', Edg: 'Edge' }[m[1]] || m[1]} ${m[2]}` : navigator.userAgent;
}

/** The limits the studio was started with, as its configuration file names them. */
function configuration({ limits = {} }) {
  return Object.entries(limits).map(([k, v]) => `${k} = ${v}`).join('\n');
}

export function showAbout(session) {
  const licence = (text, href) => h('a', { href, target: '_blank', rel: 'noopener' }, text);
  const rows = [
    ['Version', session.version],
    ['Application Mode', session.auth_required ? 'Server (password protected)' : 'Desktop'],
    ['Browser', browserName()],
    ['Operating System', (navigator.userAgentData && navigator.userAgentData.platform) || navigator.platform],
    ['Registered Servers', fmt.num(servers.list().length)],
    ['API Tokens', 'Kept by the studio process; they never reach the browser.'],
    ['Fonts', ['Roboto (', licence('Apache License 2.0', '/assets/fonts/LICENSE-APACHE-2.0.txt'), '), Source Code Pro (', licence('SIL Open Font License 1.1', '/assets/fonts/LICENSE-OFL-1.1.txt'), ')']],
  ];
  const config = configuration(session);
  openDialog({
    title: 'About StrataStudio', width: 750, height: config ? 470 : undefined, maximise: true, cls: 'dialog-about',
    body: h('div', { class: 'dialog-about-body', role: 'region', tabindex: 0, 'aria-label': 'About StrataStudio' },
      h('dl', {}, rows.map(([k, v]) => [h('dt', {}, k), h('dd', {}, v)])),
      config ? [h('h3', {}, 'StrataStudio Server Configuration'), h('pre', { class: 'dialog-about-config' }, highlight(config))] : null),
  });
}
