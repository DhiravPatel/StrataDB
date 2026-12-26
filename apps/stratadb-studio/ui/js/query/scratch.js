// The Scratch Pad: text beside the query that is never run or saved.

import { h } from '../dom.js';

export function createScratchPad() {
  const text = h('textarea', { class: 'scratch', 'aria-label': 'Scratch Pad', spellcheck: 'false' });
  return { el: text, focus: () => text.focus() };
}
