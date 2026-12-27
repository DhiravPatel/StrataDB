# ADR-0069: Audit log rotation and repair of a torn end

- **Status:** Accepted
- **Spec references:** §18.7
- **Extends:** ADR-0022 (the hash chain, the file lock, fail-closed
  administrative actions). Its limits, "no rotation" and a torn last line that
  blocks the log, are lifted here.
- **Format:** audit log version 2, for rotated logs only
  ([audit-log-v2.md](../storage-format/audit-log-v2.md)). Every version 1 line
  and file stays valid.

## Context
- **A torn last line blocked everything.** A crash in the middle of an append
  left half a line. Every later record was refused, and with it the server's
  start and every administrative action, until somebody edited the file. An
  edited audit log is the opposite of what the log is for.
- **The log only grew.** Failed logins can add 50 records per second.
- **Verification read the whole file into memory.**

## Decision
### Torn end or altered log
Appends only add bytes at the end and are fsynced before they count, so a
crash can leave only two things after the last complete record. Everything
else means that a stored record was changed.

| What follows the last good record | Verdict |
|---|---|
| nothing | intact |
| a complete record without its newline | kept; the newline is added |
| text without a newline that stops in the middle of a JSON object | torn |
| bytes with zeros among them, and no complete record after them | torn: blocks that the disk never got. No record contains a zero byte |
| anything else: a whole line that is wrong, also one without a newline, other text, or a complete record after the damage | altered: refused with the line number, as before |

The check runs in every append, under the lock, because the process that died
may be a token command while the server runs. It reads the last line only. If
that line is not a complete record with the right hash, it verifies the file
from its start before anything is changed.

A torn end is never deleted:
1. Copy it to `audit-<seq>-<hash>.torn` (temporary file, fsync, rename, fsync of
   the directory).
2. Cut it off `audit.log`, and fsync that.
3. Append the record `audit_tail_moved` with the name, size and SHA-256 of the
   copy.

`<seq>` is the number of the record written in step 3. A copy with the number of
the next record therefore has no record yet, and the next process writes one,
wherever the one before it died. If the end differs at the second attempt
(because the record of step 3 was torn itself), the hash gives the copy another
name; one record then names both.

### Rotation
- **`audit.log` stays the file that is written to**, so existing tools keep
  working. A finished file is named `audit-<number of its first record>.log`.
- **One chain.** Numbers and hashes run on through all files. The first record
  of a new file, `audit_rotated`, names the previous file and its last hash. A
  file that is missing, cut, renamed or replaced breaks the chain.
- **When:** before an append, if the file has reached `rotate_bytes` (default
  64 MiB) or its first record is `rotate_days` old (default: never by age), and
  it has more than one record. An idle server does not rotate.
- **Who:** the server, with its `[audit]` settings. The token commands know no
  configuration file and only append.
- **How:**
  1. hard-link `audit.log` to its final name, and fsync the directory;
  2. write the new file with its first record under a temporary name, fsync it,
     rename it over `audit.log`, and fsync the directory.

  `audit.log` exists at every moment and never begins without its first record,
  so a missing or empty `audit.log` beside finished files is an altered log, and
  no process ever starts a second chain. A rotation that stops between the steps
  leaves one file with two names. Reading counts it once, and the next rotation
  finishes the job.
- **Two processes.** After it got the lock, a process checks that `audit.log`
  still names the file it opened, and opens it again if not.
- **A rotation that fails** (disk full, a filesystem without hard links) is
  logged, and the record goes to the file there is. Rotation must not be a new
  way to block administrative actions.

### Removing old files
Everything is kept by default. With `keep_files` or `keep_days`, the oldest
files are removed after a rotation, and at most once an hour otherwise.
- **The record comes first.** `audit_file_removed` (name, size, first and last
  number, last hash, torn ends removed with it) is durable before the file is
  deleted, and each deletion before the next record. What is left is always the
  end of the chain.
- **Verification starts at the first file left** and needs the record that
  explains the start: one that names exactly the number and hash before it.
  Without it, the oldest file was deleted by somebody else, and verification
  fails. The explaining record is always in a file that is left, because it was
  written after everything it describes and only the oldest files go.
- A file whose last record is damaged, or which the next file does not
  continue, is not removed: it is evidence.

### Verifying and showing
`strata-server audit-verify` and `audit-show` read all files, one line at a
time. They take the lock only to note the length of `audit.log` and the names of
the other files, so a long verification does not hold up writers.
Exit codes: 0 intact, 3 altered, 1 not readable. A torn end is reported in the
output and by `strata doctor` (`warn`), but is not a failure: nothing
acknowledged is missing, and the next writer moves it.

## Alternatives
- **Rename `audit.log`, then create a new one.** In between there is no
  `audit.log`. A process that starts then would begin a second chain, and a
  deleted `audit.log` could not be told from a crash.
- **Write to numbered files only.** It breaks every tool that reads `audit.log`.
- **Truncate the torn end.** It destroys the evidence that something was
  written, which an attacker could use to hide the last record.
- **A separate lock file.** Older versions lock `audit.log` itself. With the
  same lock, one of them can still append while a newer one runs.
- **Let the token commands rotate with the default limits.** They would override
  what the server's operator configured.

## Consequences
- **Cost per append:** a directory listing and two short reads. An extra fsync is
  needed only when another process wrote last, since that process may have died
  before its own fsync, and a power loss could then leave a gap below the new
  record.
- **Stricter:** an append is now refused when the last line does not match its
  own hash. Before, any JSON object passed. A line must also be exactly the
  text its record gives when written. The hash covers the parsed record, so a
  repeated key or a field beside `record` used to pass verification.
- **Not covered:**
  - Tamper-evident, not tamper-proof (ADR-0022). Records removed from the end
    are only detected against a number and hash noted elsewhere, which
    `audit-verify` now prints. Records at the end that somebody overwrites with
    zeros or cuts in the middle look like a crash: they are moved aside and
    reported, not refused.
  - Security events that arrive while earlier ones are being written (a flood of
    failed logins) are appended together with one fsync. A power loss that
    persists a later part of such a batch and loses an earlier part looks like
    damage below complete records: verification reports it as altered, though
    nothing acknowledged is missing. The records about the log itself are
    appended one by one.
  - Removing an old file (`keep_files`, `keep_days`) also ends what it proved.
    Only its last record and the link to the next file are checked before, not
    every line, because the log is locked meanwhile. If somebody altered an
    earlier line of it, or deleted a file older than it, verification reports
    that until the file is removed, and not afterwards. With a limit set, run
    `audit-verify` more often than files are removed.
  - Verification covers the chain, not the content of `.torn` files.
- **Older versions** read and append to `audit.log`, but their `audit-verify`
  and `doctor` report a broken chain once the log was rotated. An older
  process that waits for the lock during a rotation would append to the finished
  file: do not run its token commands beside a newer server.
