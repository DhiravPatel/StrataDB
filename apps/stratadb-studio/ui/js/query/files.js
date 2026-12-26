// The text of the editor as a file of this computer.
//
//   await pickFile()                        { name, text, eol, handle }, or null when nothing was chosen
//   await saveFile({ name, text, eol, handle })   writes to the file it came from when the browser
//                                           allows it; else as saveFileAs
//   await saveFileAs({ name, text, eol })   asks for a place, or downloads the file
//                                           both: { name, handle }, or null when the user gave up
//   await askToSave(name)                   'save', 'discard' or 'cancel'
//
// Browsers with the file system access API can write a file again. Others
// only offer a download, which is what "Save" does there.

import { h } from '../dom.js';
import { button } from '../ui/button.js';
import { openDialog } from '../ui/dialog.js';
import { toast } from '../ui/toast.js';
import { download } from '../export.js';

const MAX_BYTES = 1 << 20;
const TYPES = [{ description: 'SQL files', accept: { 'text/plain': ['.sql', '.txt'] } }];

/** 'CRLF' when the first line ends that way. */
const eolOf = text => (/^[^\n]*\r\n/.test(text) ? 'CRLF' : 'LF');

async function read(file, handle) {
  if (file.size > MAX_BYTES) { toast('The file is larger than 1 MiB.', 'bad'); return null; }
  const raw = await file.text();
  return { name: file.name, text: raw.replace(/\r\n?/g, '\n'), eol: eolOf(raw), handle };
}

const gaveUp = e => e && e.name === 'AbortError';

function pickWithInput() {
  return new Promise(resolve => {
    const input = h('input', { type: 'file', accept: '.sql,.txt,text/plain' });
    input.addEventListener('cancel', () => resolve(null));
    input.addEventListener('change', () => resolve(input.files[0] ? read(input.files[0], null) : null));
    input.click();
  });
}

export async function pickFile() {
  if (!window.showOpenFilePicker) return pickWithInput();
  try {
    const [handle] = await window.showOpenFilePicker({ types: TYPES });
    return await read(await handle.getFile(), handle);
  } catch (e) {
    if (gaveUp(e)) return null;
    throw e;
  }
}

const encoded = ({ text, eol }) => (eol === 'CRLF' ? text.replace(/\n/g, '\r\n') : text);

async function write(handle, file) {
  const out = await handle.createWritable();
  await out.write(encoded(file));
  await out.close();
}

export async function saveFileAs(file) {
  if (!window.showSaveFilePicker) {
    download(file.name, encoded(file), 'text/plain;charset=utf-8');
    return { name: file.name, handle: null };
  }
  try {
    const handle = await window.showSaveFilePicker({ suggestedName: file.name, types: TYPES });
    await write(handle, file);
    return { name: handle.name, handle };
  } catch (e) {
    if (gaveUp(e)) return null;
    throw e;
  }
}

export async function saveFile(file) {
  if (!file.handle) return saveFileAs(file);
  await write(file.handle, file);
  return { name: file.name, handle: file.handle };
}

export function askToSave(name) {
  return new Promise(resolve => {
    let answer = 'cancel';
    const choose = v => () => { answer = v; dlg.close(); };
    const save = button({ label: 'Save', icon: 'check', kind: 'primary', onClick: choose('save') });
    const dlg = openDialog({
      title: 'Save changes?', width: 500, onClosed: () => resolve(answer),
      body: h('div', { class: 'dialog-message' }, `The text of ${name} has changed. Do you want to save changes?`),
      right: [button({ label: 'Cancel', icon: 'close', onClick: choose('cancel') }), button({ label: "Don't save", icon: 'trash', onClick: choose('discard') }), save],
    });
    save.focus();
  });
}
