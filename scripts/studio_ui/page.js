// Helpers for scripts/studio_ui_test.py, put into every page before its own
// scripts. They only look: what a user does is done with real key and mouse
// events. The one thing replaced is the clipboard: the tests must not write to
// that of the person at the machine.
(() => {
  const t = { copied: [], toasts: [] };
  window.__t = t;
  if (navigator.clipboard) navigator.clipboard.writeText = async text => { t.copied.push(text); };
  new MutationObserver(list => {
    for (const n of list.flatMap(m => [...m.addedNodes])) {
      if (n.nodeType === 1 && n.matches('.toast')) t.toasts.push(n.querySelector('.toast-text').textContent);
    }
  }).observe(document, { childList: true, subtree: true });

  // -- Finding things

  const flat = s => (s || '').replace(/\s+/g, ' ').trim();
  t.visible = el => Boolean(el && el.isConnected && el.getClientRects().length && getComputedStyle(el).visibility !== 'hidden');
  t.nameOf = el => flat(el.getAttribute('aria-label') || el.innerText);
  const fits = (el, text) => text === null || text === undefined || t.nameOf(el) === text || flat(el.innerText) === text
    || (text.startsWith('/') && new RegExp(text.slice(1, -1)).test(`${t.nameOf(el)} ${flat(el.innerText)}`));
  /** The visible elements for a selector and, if given, a name or text ("/…/" is a pattern). */
  t.all = (css, text) => [...document.querySelectorAll(css)].filter(el => t.visible(el) && fits(el, text));
  t.one = (css, text) => t.all(css, text)[0] || null;

  /** Where to click an element, or why it cannot be clicked. */
  t.spot = (css, text, at) => {
    const el = at === 'last' ? t.all(css, text).pop() : t.one(css, text);
    if (!el) return { why: 'it is not on the page' };
    el.scrollIntoView({ block: 'nearest', inline: 'nearest' });
    const r = el.getBoundingClientRect();
    const x = r.left + r.width / 2, y = r.top + r.height / 2;
    const top = document.elementFromPoint(x, y);
    if (!top || !(el.contains(top) || top.contains(el))) return { why: `${top ? t.what(top) : 'nothing'} is there instead` };
    return { x, y };
  };

  t.what = el => {
    if (!el) return 'nothing';
    const cls = typeof el.className === 'string' && el.className ? `.${el.className.trim().split(/\s+/).join('.')}` : '';
    const name = t.nameOf(el).slice(0, 60);
    return `${el.tagName.toLowerCase()}${cls}${name ? ` "${name}"` : ''}`;
  };

  // -- Colours

  const pen = document.createElement('canvas').getContext('2d', { willReadFrequently: true });
  const known = new Map();
  /** Any CSS colour as [r, g, b, alpha]. */
  const rgba = css => {
    if (!known.has(css)) {
      const m = /^rgba?\((\d+), (\d+), (\d+)(?:, ([\d.]+))?\)$/.exec(css);
      if (m) known.set(css, [+m[1], +m[2], +m[3], m[4] === undefined ? 1 : +m[4]]);
      else {
        pen.clearRect(0, 0, 1, 1);
        pen.fillStyle = css;
        pen.fillRect(0, 0, 1, 1);
        const d = pen.getImageData(0, 0, 1, 1).data;
        known.set(css, [d[0], d[1], d[2], d[3] / 255]);
      }
    }
    return known.get(css);
  };
  const over = (top, below, alpha = top[3]) => [0, 1, 2].map(i => top[i] * alpha + below[i] * (1 - alpha));
  const light = c => { const [r, g, b] = c.map(v => { const x = v / 255; return x <= 0.04045 ? x / 12.92 : ((x + 0.055) / 1.055) ** 2.4; }); return 0.2126 * r + 0.7152 * g + 0.0722 * b; };
  const ratio = (a, b) => { const x = light(a), y = light(b); return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05); };

  /** The colour behind an element: its own background and those around it. */
  const backgroundOf = el => {
    const layers = [];
    for (let e = el; e; e = e.parentElement) {
      const c = rgba(getComputedStyle(e).backgroundColor);
      if (c[3] > 0) layers.push(c);
      if (c[3] === 1) break;
      if (e.matches('dialog, .menu-host, .tooltip')) break;
    }
    return layers.reverse().reduce((below, c) => over(c, below), [255, 255, 255]);
  };
  const opacityOf = el => { let o = 1; for (let e = el; e; e = e.parentElement) o *= Number(getComputedStyle(e).opacity); return o; };

  /** Texts below the contrast that WCAG 2.2 AA asks for (1.4.3). Disabled controls are exempt. */
  t.contrast = () => {
    const found = new Map(); // one line for all texts of a kind: ratio and element → the first text
    const check = (el, css, what = '') => {
      const s = getComputedStyle(el);
      const c = rgba(css);
      if (c[3] === 0 || s.visibility === 'hidden' || el.closest('.visually-hidden, .skip-link, [inert], [aria-disabled="true"], :disabled')) return;
      const size = parseFloat(s.fontSize);
      const need = size >= 24 || (size >= 18.66 && Number(s.fontWeight) >= 700) ? 3 : 4.5;
      const behind = backgroundOf(el);
      const r = ratio(over(c, behind, c[3] * opacityOf(el)), behind);
      const kind = el.closest('[class]') || el;
      const key = `${r.toFixed(2)}:1, needs ${need}:1, ${what}${kind.tagName.toLowerCase()}.${String(kind.getAttribute('class')).trim().replace(/\s+/g, '.')}`;
      if (r < need && !found.has(key)) found.set(key, flat(el.textContent || el.value).slice(0, 40));
    };
    const walk = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
    for (let n = walk.nextNode(); n; n = walk.nextNode()) {
      const el = n.parentElement;
      if (!n.data.trim() || !t.visible(el) || el.matches('script, style, title, option')) continue;
      const inSvg = el instanceof SVGElement;
      check(el, inSvg ? getComputedStyle(el).fill : getComputedStyle(el).color);
    }
    for (const el of t.all('input, textarea, select')) {
      if (el.matches('[type=checkbox], [type=radio]')) continue;
      if (el.value) check(el, getComputedStyle(el).color);
      else if (el.placeholder) check(el, getComputedStyle(el, '::placeholder').color, 'placeholder of ');
    }
    return [...found.keys()];
  };

  // -- Focus

  const LOOKS = ['outlineStyle', 'outlineWidth', 'outlineColor', 'boxShadow', 'borderTopColor', 'borderBottomColor', 'backgroundColor', 'color', 'textDecorationLine', 'stroke', 'strokeWidth'];
  /** How an element looks, and what is in it and next to it: the grid shows the focus on a cell. */
  const look = el => JSON.stringify([el.parentElement, el.nextElementSibling, el, ...[...el.querySelectorAll('*')].slice(0, 500)].filter(Boolean)
    .flatMap(e => [null, '::before', '::after'].map(p => { const s = getComputedStyle(e, p); return LOOKS.map(k => s[k]); })));
  /** The colour of the caret of a field that can be written in, else null. */
  const caretOf = el => (el.matches('textarea, input:not([type=checkbox], [type=radio])') && !el.readOnly ? getComputedStyle(el).caretColor : null);

  t.focused = () => { const el = document.activeElement; return el && el !== document.body && el !== document.documentElement ? el : null; };
  /** The focused element, and what is wrong with how it shows that. */
  t.stop = () => {
    const el = t.focused();
    if (!el) return null;
    if (!el.dataset.stop) { t.stops = (t.stops || 0) + 1; el.dataset.stop = String(t.stops); }
    const wrong = [];
    if (!t.visible(el)) wrong.push('it is not visible');
    const r = el.getBoundingClientRect();
    if (r.right <= 0 || r.bottom <= 0 || r.left >= innerWidth || r.top >= innerHeight) wrong.push('it is outside the window');
    const s = getComputedStyle(el);
    if (s.outlineStyle !== 'none' && parseFloat(s.outlineWidth) >= 1) {
      // The ring lies on the edge of the element: it must stand out from what is on one of its sides.
      const c = rgba(s.outlineColor);
      const best = Math.max(...[el, el.parentElement].filter(Boolean).map(e => { const b = backgroundOf(e); return ratio(over(c, b), b); }));
      if (best < 3) wrong.push(`its focus ring has a contrast of ${best.toFixed(2)}:1, needs 3:1`);
    } else if (caretOf(el)) {
      // The caret shows that a text field has the focus (WCAG 2.4.7, example 1).
      const b = backgroundOf(el), c = ratio(over(rgba(caretOf(el)), b), b);
      if (c < 3) wrong.push(`its caret has a contrast of ${c.toFixed(2)}:1, needs 3:1`);
    } else {
      const focused = look(el);
      t.quiet = true;
      el.blur();
      const plain = look(el);
      el.focus({ preventScroll: true });
      t.quiet = false;
      if (focused === plain) wrong.push('nothing shows that it has the focus');
    }
    return { id: el.dataset.stop, what: t.what(el), wrong };
  };

  // -- Layout

  const CONTROLS = 'a[href], button, input, select, textarea, [tabindex="0"], [role=tab], [role=treeitem], [role=option]';
  /** The part of an element that its scrolled surroundings and the window let through. */
  const part = el => {
    let { left, top, right, bottom } = el.getBoundingClientRect();
    const cut = r => { left = Math.max(left, r.left); top = Math.max(top, r.top); right = Math.min(right, r.right); bottom = Math.min(bottom, r.bottom); };
    for (let e = el; e && getComputedStyle(e).position !== 'fixed'; e = e.parentElement) {
      if (e.parentElement && getComputedStyle(e.parentElement).overflowX !== 'visible') cut(e.parentElement.getBoundingClientRect());
    }
    cut({ left: 0, top: 0, right: innerWidth, bottom: innerHeight });
    return { left, top, width: Math.max(0, right - left), height: Math.max(0, bottom - top) };
  };
  /** Controls that nobody can reach with the mouse, and a page that is wider or higher than the window. */
  t.layout = () => {
    const wrong = [];
    for (const el of [document.documentElement, document.body]) {
      if (el.scrollWidth > innerWidth + 1) wrong.push(`the page is ${el.scrollWidth} pixels wide in a window of ${innerWidth}`);
      if (el.scrollHeight > innerHeight + 1) wrong.push(`the page is ${el.scrollHeight} pixels high in a window of ${innerHeight}`);
    }
    const modal = [...document.querySelectorAll('dialog.modal[open]')].pop();
    // Notifications go away by themselves.
    const toasts = document.querySelector('.toasts');
    if (toasts) toasts.style.visibility = 'hidden';
    // What lies above the page covers it until it is closed or moved.
    const floating = modal || [...document.querySelectorAll('dialog[open], .menu-host, .value-viewer, .find-box')].pop();
    const places = new Map();
    for (const e of document.querySelectorAll('*')) if (e.scrollTop || e.scrollLeft) places.set(e, [e.scrollTop, e.scrollLeft]);
    for (const el of (floating || document).querySelectorAll(CONTROLS)) {
      if (!t.visible(el) || el.closest('[inert], .visually-hidden, .toasts') || el.matches('.skip-link')) continue;
      el.scrollIntoView({ block: 'nearest', inline: 'nearest' });
      if (el.offsetWidth < 1 || el.offsetHeight < 1) continue;
      // Of a large one, any part will do: a panel with a scrollbar, the grid, a wide row.
      const r = part(el);
      const spots = [[0.5, 0.5], [0.5, 0.1], [0.1, 0.5], [0.9, 0.5]].map(([x, y]) => [r.left + r.width * x, r.top + r.height * y]);
      const hit = spots.some(([x, y]) => { const top = document.elementFromPoint(x, y); return top && (el.contains(top) || (top.contains(el) && getComputedStyle(el).pointerEvents === 'none') || (top.closest('label') && top.closest('label').control === el)); });
      if (!hit) {
        const top = document.elementFromPoint(...spots[0]);
        wrong.push(`${t.what(el)} cannot be reached: ${top ? `${t.what(top)} is there` : 'it is outside the window'}`);
      }
    }
    if (toasts) toasts.style.visibility = '';
    for (const [e, [y, x]] of places) { e.scrollTop = y; e.scrollLeft = x; }
    for (const el of t.all('.btn-label, .tabs-tab, .dialog-title, .menubar-item')) if (el.scrollWidth > el.clientWidth + 1 && getComputedStyle(el).overflowX !== 'visible') wrong.push(`${t.what(el)} is cut off`);
    return [...new Set(wrong)];
  };
})();
