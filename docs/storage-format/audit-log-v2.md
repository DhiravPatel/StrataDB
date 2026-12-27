# Audit log format, versions 1 and 2

Directory `<data_dir>/audit` (0700), files 0600. Code:
`apps/stratadb-server/src/audit/`. Decisions: ADR-0022, ADR-0069.

## Files

| Name | Content |
|---|---|
| `audit.log` | the newest records; the only file that is written to |
| `audit-<seq:020>.log` | finished by a rotation; `<seq>` is the `seq` of its first record. Never written to again |
| `audit-<seq:020>-<hash>.torn` | bytes that a crash left of an append, moved out of `audit.log`; `<seq>` is the `seq` of the record that reports them, `<hash>` the first 16 hex digits of their SHA-256 |
| `audit.log.tmp`, `audit-….torn.tmp` | unfinished; the next writer deletes them |

Version 1 has only `audit.log`. A log becomes version 2 with its first
rotation; lines that exist are never rewritten.

## Line
UTF-8 JSON, one object per line, each ended by `\n`, at most 1 MiB with it:

```text
{"hash":"<64 lowercase hex>","record":{…}}
```

`hash` is the SHA-256 of `record` serialized without spaces and with sorted
keys, as it stands in the line.

| Field of `record` | |
|---|---|
| `seq` | 0, 1, 2, … without a gap, through all files |
| `prev` | `hash` of the previous record, also across files; `"genesis"` for `seq` 0 |
| `ts` | RFC 3339, UTC |
| `event` | see below; readers must accept events they do not know |
| `token_id`, `tenant` | the caller, or `null` |
| `details` | an object that depends on the event; never a secret |

## Records about the log itself

| `event` | `details` | |
|---|---|---|
| `audit_rotated` | `format` (2), `previous_file`, `previous_hash` | first record of every file but the first one ever, and nowhere else. `previous_hash` equals `prev` |
| `audit_file_removed` | `file`, `bytes`, `first_seq`, `last_seq`, `last_hash`, `torn_files` | written and fsynced before the finished file `file`, and the torn ends named, are deleted |
| `audit_tail_moved` | `files`: a list of `file`, `bytes`, `sha256` | the end of an append cut off by a crash was moved to `file` |

Readers and writers refuse a file whose `audit_rotated` record has a `format`
greater than they know. A change of the line, the names or the rules below needs a new
`format`. New events and new fields in `details` do not.

## Rules of an intact log
1. Every line is byte for byte as described, and its `hash` matches: no other
   field beside `record`, no repeated key, no added space.
2. In the order of the names, with `audit.log` last, `seq` and `prev` run on from
   line to line and from file to file.
3. The `seq` in the name of a finished file is that of its first record.
4. The first record of a file after another one is `audit_rotated` and names that
   file and its last hash.
5. The first record there is has `seq` 0. Otherwise it is `audit_rotated`, and a
   later `audit_file_removed` has `last_seq` = its `seq` − 1 and `last_hash` = its
   `prev`.
6. `audit.log` exists and is not empty if there is a finished file.

Two exceptions, which a crash leaves and the next writer resolves:
- **Unfinished rotation:** the last finished file begins with the same `seq` as
  `audit.log`, and is the same file (hard link) or, in a copy of the directory, a
  prefix of it. It does not count.
- **Torn end** of `audit.log`: after the last complete record, either the
  beginning of a line, which stops in the middle of the JSON object, or bytes that
  include zeros and are not followed by a complete record; at most 16 MiB.

## Order of writes
See ADR-0069. In short: a torn end is durable in its own file before it is cut
off; a finished file is durable under its final name before `audit.log` is
replaced; the new `audit.log` is complete and durable before it takes the name;
the record about a removal is durable before the deletion.

## Compatibility
`apps/stratadb-server/tests/audit_log.rs` holds a version 1 log written by the
last version without rotation, as a literal. It must verify, continue and rotate
in place; do not change the literal to fix a failure.

An older version can append to `audit.log` of a version 2 log, but reports a
broken chain when it verifies one.
