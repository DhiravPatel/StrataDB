// What is done to a server: the Backup, Maintenance and Retention dialogs.
// They only collect the settings: the work itself runs in the background, as
// an entry of the Processes panel (js/panels/processes.js).

import { server as api } from '../api.js';
import { fmt, plural, settle, stamp } from '../util.js';
import { confirmDialog, infoDialog } from '../ui/dialog.js';
import { errorBox } from '../ui/state.js';
import { commands } from '../shell/commands.js';
import { emit } from '../shell/events.js';
import { servers } from '../shell/servers.js';
import { inProgress } from '../panels/processes.js';
import { objectDialog } from '../ui/object-dialog.js';
import { createToggles } from '../ui/toggles.js';
import { showHelp } from './help.js';

const DAY_MS = 86400000;

/**
 * Runs work(note) and hands it to the Processes panel (command process.watch),
 * which notifies of its start and its end. note(text) adds a line while it
 * runs; it resolves with the lines to add at the end. cancel: stops it.
 */
export async function runProcess({ work, ...def }) {
  let entry = null;
  const promise = work(text => { if (entry) { entry.log.push({ at: Date.now(), text }); emit('processes', entry); } });
  entry = await commands.run('process.watch', { ...def, promise, describe: lines => lines });
}

// ---------------------------------------------------------------------------
// What a server and its token allow. True, or the reason why not.

export function allows(name, permission) {
  if (!name) return 'Select a server in the Object Explorer first.';
  if (!servers.isConnected(name)) return 'Connect to the server first.';
  const { who } = servers.data(name);
  return !who || !who.ok || who.v.permissions.includes(permission) || `The API token of this server lacks the permission ${permission}.`;
}

export function allowsBackup(name) {
  const ok = allows(name, 'backup.create');
  if (ok !== true) return ok;
  const { backups } = servers.data(name);
  return !(backups && backups.ok && backups.v.enabled === false) || 'Backups are not configured on this server: start strata-server with --backup-dir.';
}

export const place = name => `the server '${name} (${servers.get(name).url.replace(/^https?:\/\//, '')})'`;

// ---------------------------------------------------------------------------
// Backup

const BACKUP_NAME = /^[A-Za-z0-9_][A-Za-z0-9_-]{0,63}$/;

function startBackup(name, file) {
  return runProcess({
    type: 'Backup', server: name, object: file, title: 'Backing up the server', text: `Backing up ${place(name)} as '${file}'`, command: `POST /api/v1/admin/backup {"name": "${file}"}`,
    work: async () => {
      const r = await api(name).backup(file);
      servers.refresh(name);
      return [
        `Rows: ${fmt.num(r.rows)}, segments: ${fmt.num(r.segments)}, size: ${fmt.bytes(r.bytes)}`,
        `Manifest version ${fmt.num(r.manifest_version)}, complete through sequence ${fmt.num(r.flushed_through_seq)}`,
        `The server took ${fmt.ms(r.elapsed_ms)}.`,
      ];
    },
  });
}

export async function backupDialog(name) {
  const known = await settle(api(name).admin('backup'));
  const taken = new Set(((known.ok && known.v.backups) || []).map(b => b.name));
  const check = v => {
    if (!BACKUP_NAME.test(v.trim())) return "'Filename' may contain letters, digits, _ and -, up to 64 characters.";
    if (inProgress('Backup', name).includes(v.trim())) return `A backup named '${v.trim()}' is being written.`;
    return taken.has(v.trim()) ? `A backup named '${v.trim()}' already exists.` : null;
  };
  const values = await objectDialog({
    title: `Backup (Server: ${name})`, help: () => showHelp('backup'), saveText: 'Backup', requireChange: false,
    info: 'POST /api/v1/admin/backup {"name": "<Filename>"}\n\nThe token needs the permission backup.create.\nRestore, with the server stopped: strata backup restore.',
    tabs: [{ id: 'general', label: 'General', fields: [
      { name: 'file', label: 'Filename', required: true, value: `studio-${stamp()}`, maxlength: 64, validate: check, help: 'A new name in the backup directory of the server (--backup-dir).' },
      { name: 'format', label: 'Format', type: 'static', value: 'Directory' },
      { name: 'content', label: 'Content', type: 'static', value: 'Whole server, all tenants' },
      { name: 'last', label: 'Last backup', type: 'static', value: lastBackup(known) },
    ] }],
    onSave: async v => v,
  });
  if (values) startBackup(name, values.file.trim());
}

function lastBackup(known) {
  if (!known.ok) return 'unknown';
  const [b] = known.v.backups || [];
  return b ? `${b.name}, ${fmt.time(b.created_unix_ms)}` : 'none';
}

// ---------------------------------------------------------------------------
// Maintenance

function startCompaction(name) {
  return runProcess({
    type: 'Maintenance', server: name, object: 'default', title: 'Maintenance (COMPACT)', text: `COMPACT on database 'default' of ${place(name)}`, command: 'POST /api/v1/admin/compaction',
    work: async () => {
      const r = await api(name).compaction();
      const merged = r.groups ? `${plural(r.inputs_merged, 'segment')} merged in ${plural(r.groups, 'group')}` : 'There was nothing to merge';
      return [`${merged}. Obsolete segments deleted: ${fmt.num(r.obsolete_deleted)}, segments now: ${fmt.num(r.segments_now)}`];
    },
  });
}

/** Read-only fields with what the server says about its segments. */
async function storageFields(name) {
  const r = await settle(api(name).families());
  if (!r.ok) return [];
  const value = metric => { const f = r.v.families.find(x => x.name === metric); return f && f.samples[0] ? f.samples[0].value : null; };
  const rate = value('stratadb_merge_write_rate_bytes');
  return [
    ['Segments', fmt.num(value('stratadb_segments'))],
    ['Data in segments', fmt.bytes(value('stratadb_segment_bytes'))],
    ['Write limit', rate === null ? '–' : rate ? `${fmt.bytes(rate)}/s` : 'none'],
  ].map(([label, text], i) => ({ name: `info${i}`, label, type: 'static', value: text }));
}

export async function maintenanceDialog(name) {
  const storage = await storageFields(name);
  const ok = await objectDialog({
    title: 'Maintenance', help: () => showHelp('maintenance'), saveText: 'OK', saveIcon: 'check', requireChange: false,
    info: 'POST /api/v1/admin/compaction\n\nThe token needs the permission cluster.admin.',
    tabs: [{ id: 'options', label: 'Options', fields: [
      {
        name: 'operation', label: 'Maintenance operation', type: 'custom', control: createToggles({ options: [['compact', 'COMPACT']], value: 'compact', label: 'Maintenance operation' }),
        help: 'Merges small segments until nothing is left to merge. It uses disk I/O and CPU while it runs, and may take a while on a large data set.',
      },
      { name: 'server', label: 'Server', type: 'static', value: name },
      ...storage,
    ] }],
    onSave: async v => v,
  });
  if (ok) startCompaction(name);
}

// ---------------------------------------------------------------------------
// Retention

const days = policy => Math.max(1, Math.round(policy.max_age_ms / DAY_MS));

function policyText(policy) {
  if (!policy) return 'none: data is kept until a policy is set';
  return `delete data older than ${fmt.num(policy.max_age_ms / DAY_MS, 2)} day(s)${policy.hold ? ', on hold: nothing is deleted' : ''}`;
}

/** Changes the policy as a process, so that it is on record. */
const changePolicy = (name, title, command, work) => runProcess({
  type: 'Retention', server: name, object: servers.tenant(name) || 'default', title, text: `${title} on ${place(name)}`, command,
  work: async () => { await work(); servers.refresh(name); return []; },
});

const confirmPolicy = (name, v) => confirmDialog({
  title: 'Set the retention policy', confirmText: 'Set policy', cancelText: 'Cancel', danger: !v.hold, typeToConfirm: v.hold ? undefined : String(v.days),
  message: v.hold
    ? `The policy will keep ${v.days} day(s) of data, but with the hold on nothing is deleted until the hold is lifted.`
    : `The background retention task will permanently DELETE this tenant's events older than ${v.days} day(s) on "${name}". This cannot be undone.`,
});

const confirmNoPolicy = name => confirmDialog({
  title: 'Remove the retention policy?',
  message: `The tenant's data on "${name}" will be kept indefinitely, or per the server's default retention.\n\nDo you want to continue?`,
});

export async function retentionDialog(name) {
  const srv = api(name);
  let state;
  try { state = await srv.retention(); } catch (e) { await infoDialog({ title: `Retention (Server: ${name})`, details: errorBox(e) }); return; }
  const { tenant, policy } = state;
  const next = await objectDialog({
    title: `Retention (Server: ${name})`, help: () => showHelp('retention'), requireChange: Boolean(policy),
    info: 'PUT /api/v1/retention {"max_age_days": <days>, "hold": <true or false>}\nDELETE /api/v1/retention\n\nThe token needs the permission retention.manage. The policy applies to its tenant only.',
    tabs: [{ id: 'general', label: 'General', fields: [
      { name: 'tenant', label: 'Tenant', type: 'static', value: tenant },
      { name: 'now', label: 'Current policy', type: 'static', value: policyText(policy) },
      {
        name: 'days', label: 'Maximum age (days)', type: 'number', required: true, min: 1, step: 1, value: policy ? days(policy) : 30, help: 'Events older than this are deleted for good by the background task of the server.',
        validate: v => (Number.isInteger(v) ? null : "'Maximum age (days)' must be a whole number."),
      },
      { name: 'hold', label: 'Hold?', type: 'switch', value: Boolean(policy && policy.hold), help: 'While the hold is on, nothing is deleted.' },
    ] }],
    extra: [{ label: 'Remove policy', icon: 'trash', enabled: policy ? true : 'No policy is set.', onClick: async (v, finish) => { if (await confirmNoPolicy(name)) finish({ remove: true }); } }],
    confirm: v => confirmPolicy(name, v),
    onSave: async v => v,
  });
  if (!next) return;
  if (next.remove) await changePolicy(name, 'Removing the retention policy', 'DELETE /api/v1/retention', () => srv.clearRetention());
  else await changePolicy(name, `Setting the retention to ${next.days} day(s)${next.hold ? ', on hold' : ''}`, `PUT /api/v1/retention {"max_age_days": ${next.days}, "hold": ${next.hold}}`, () => srv.setRetention(next.days, next.hold));
}
