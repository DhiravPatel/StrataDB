# Durability guarantees (single node, v0)

See ADR-0009 for the mode table. Additional facts operators must know:

- **Failure model covered:** process crash (tested at every crash point in
  docs/testing/crash-matrix.md), OS crash / power loss in `sync` and
  `group_commit` modes *provided the storage device honours flush requests*.
  Power loss is tested by simulation: at every fsync of one writer's work
  (`tests/power_loss_sim.rs`), and at any point of writes, flushes, merges,
  retention and backups running at the same time (`tests/power_cut.rs`).
- **Power-loss model (simulated):** after power loss, bytes written but not
  fsynced may be lost, torn at 512-byte sector granularity, or persisted out of
  order; unwritten regions read as zeros; a file's size may revert; creates,
  renames and unlinks not followed by a directory fsync may be lost, but a
  rename is atomic (old or new name, never neither). An fsync of a file makes
  all bytes durable whose writes returned before it started. WAL v2 records the fsync
  watermark in every frame so recovery can prove an out-of-order tail was never
  synced (docs/storage-format/wal-v2.md).
- **Process crash, then power loss:** what a killed process left un-synced is
  still in the page cache when the next process starts, so recovery reads it
  and power loss can still take it. Before relying on it, opening a database
  fsyncs the data directory (`MANIFEST`, `KEYRING` and directory entries),
  `segments/`, `wal/`, the last WAL segment, and the directory that holds the
  data directory. A backup and a restore do the last for their destination. If
  that parent cannot be fsynced (no read permission, a read-only file system
  above a mount point), a warning is logged and the work goes on: a data
  directory created just before could then be lost with its name.
- **After a clean shutdown** the next start skips those fsyncs (ADR-0072).
  Closing the engine syncs the WAL, fsyncs each of the three directories that
  changed since the start, and writes their state to the `LOCK` file: inode,
  change time and size of each and of the last WAL segment. A start removes this
  mark and trusts it only if everything in it still fits exactly. So a killed
  process, a copied or restored directory, a renamed one, a repaired WAL or any
  file created, renamed or deleted in these directories brings all fsyncs back.
  An offline command that changes files under the lock (`strata keys`, `strata wal
  truncate-damaged`) removes the mark, too. The mark is not part of the storage
  format: losing it, or deleting `LOCK` while nothing runs, only makes the next
  start slower.
- **Not covered:** loss or corruption of the disk/machine. Single-node
  StrataDB cannot protect against it; keep backups in a separate failure domain.
- **Platform assumptions:** 512-byte sector writes are atomic; atomic `rename(2)` within a directory; directory
  fsync makes create/rename/unlink durable; on macOS Rust's `sync_all` /
  `sync_data` issue `F_FULLFSYNC`. Supported filesystems: APFS, ext4, XFS.
- **Write errors:** any WAL write/fsync failure or manifest commit failure puts
  the engine in a *failed* state (writes rejected with `unavailable`) until
  restart; recovery then establishes the true durable state.
- **Visibility:** a write is query-visible when acknowledged. A query sees a
  snapshot: committed segments + memtable rows at the snapshot instant, with
  no row missing or duplicated across a concurrent flush.
- **Disk full:** writes are refused with a retryable `resource_exhausted` while
  free space is below the reserve: the larger of `disk_reserve_bytes` (512 MiB)
  and `disk_reserve_ratio` (2 %) of the volume. Reads and flushes go on. If the
  volume fills anyway (another process, say), the write that hits it fails and
  poisons the WAL (restart required).
