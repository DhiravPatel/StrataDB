//! Records every change to a directory tree in order, and builds the disks a
//! power cut could leave behind at any point of the record.
//!
//! The recorder in [`super`] copies the tree around each fsync, which is exact
//! only while nothing else touches the tree. Here every write, truncation,
//! creation, rename, unlink, directory creation and fsync of
//! [`crate::fsutil`] is a [step](Log), taken under one lock, so any number of
//! threads can write, flush, merge and back up at once. Several trees can be
//! recorded at the same time.
//!
//! # Model
//! * An fsync covers the writes to its file that returned before it started,
//!   once it has returned. A write that lands in between is not covered.
//! * A directory fsync covers in the same way the entries created, renamed or
//!   removed in that directory. A rename is one change: it reaches the disk
//!   whole or not at all, and the changes before it to the same names or the
//!   same file reach it no later.
//! * Everything not covered is up to the disk ([`Survival`]): independently
//!   per file, its writes are kept, lost, kept up to one of them (which may be
//!   torn at a sector boundary), or mixed sector by sector; independently per
//!   group of related names, the first *n* of their changes are kept.
//! * Assumptions as in [`super`]: a sector is written atomically, regions
//!   never written read as zeros, and the device honours flushes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use super::{Rng, SECTOR};

/// Identity of a file or directory, never reused (inode numbers are).
type Id = u64;
const ROOT: Id = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Node {
    File(Id),
    Dir(Id),
}

/// A name in a directory.
type Entry = (Id, OsString);
/// Names set (or removed) by one operation.
type Links = Vec<(Entry, Option<Node>)>;
type Tree = HashMap<Id, BTreeMap<OsString, Node>>;

#[derive(Debug, Clone)]
enum Op {
    Link(Links),
    Write(Id, u64, Arc<Vec<u8>>),
    SetLen(Id, u64),
    SyncStarted(Node),
    /// The fsync that started at this step returned.
    Synced(usize),
    Mark(u64),
}

#[derive(Debug, Clone)]
struct Step {
    op: Op,
    /// For people: thread, operation, path.
    what: String,
}

#[derive(Debug, Clone)]
enum Change {
    Write(u64, Arc<Vec<u8>>),
    SetLen(u64),
}

impl Change {
    fn apply(&self, content: &mut Vec<u8>) {
        match self {
            Change::Write(offset, data) => {
                let (from, to) = (*offset as usize, *offset as usize + data.len());
                if content.len() < to {
                    content.resize(to, 0);
                }
                content[from..to].copy_from_slice(data);
            }
            Change::SetLen(len) => content.resize(*len as usize, 0),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct FileState {
    synced: Arc<Vec<u8>>,
    /// Changes no fsync covers yet, with their steps.
    pending: Vec<(usize, Change)>,
}

/// What a disk is known to hold at one point of a [`Log`], and what it might
/// hold besides.
#[derive(Debug, Clone, Default)]
pub struct Disk {
    /// Steps applied since the first recording.
    steps: usize,
    files: HashMap<Id, FileState>,
    dirs: Tree,
    /// Name changes no directory fsync covers yet, with their steps.
    pending: Vec<(usize, Links)>,
    /// Fsyncs that have not returned, by the step they started at.
    syncing: HashMap<usize, Node>,
}

/// What of the changes no fsync covered is on the disk after the power cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Survival {
    /// Nothing.
    Synced,
    /// Everything, as after a process crash.
    All,
    /// Some of it, chosen by the seed.
    Random(u64),
}

/// How [`Survival::Random`] treats this disk as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    /// Every file and every group of names on its own.
    Independent,
    /// Names change in the order of a file system journal; files on their own.
    Journal,
    /// All name changes, none of the unsynced contents.
    NamesOnly,
    /// None of the name changes, all contents.
    ContentsOnly,
}

fn style(seed: u64) -> Style {
    match Rng(seed).next() % 8 {
        0..=3 => Style::Independent,
        4 | 5 => Style::Journal,
        6 => Style::NamesOnly,
        _ => Style::ContentsOnly,
    }
}

fn link(tree: &mut Tree, links: &Links) {
    for ((dir, name), node) in links {
        let entries = tree.entry(*dir).or_default();
        match node {
            Some(n) => entries.insert(name.clone(), *n),
            None => entries.remove(name),
        };
        if let Some(Node::Dir(id)) = node {
            tree.entry(*id).or_default();
        }
    }
}

/// What makes two name changes depend on each other: a common name or node.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Name(Entry),
    Node(Node),
}

fn keys(links: &Links) -> impl Iterator<Item = Key> + '_ {
    links
        .iter()
        .flat_map(|(entry, node)| [Some(Key::Name(entry.clone())), node.map(Key::Node)])
        .flatten()
}

impl Disk {
    fn apply(&mut self, op: &Op) {
        let step = self.steps;
        self.steps += 1;
        let mut change = |id: Id, c: Change| {
            let file = self.files.entry(id).or_default();
            file.pending.push((step, c));
        };
        match op {
            Op::Link(links) => self.pending.push((step, links.clone())),
            Op::Write(id, offset, data) => change(*id, Change::Write(*offset, Arc::clone(data))),
            Op::SetLen(id, len) => change(*id, Change::SetLen(*len)),
            Op::SyncStarted(node) => {
                self.syncing.insert(step, *node);
            }
            Op::Synced(at) => match self.syncing.remove(at) {
                Some(Node::File(id)) => {
                    let file = self.files.entry(id).or_default();
                    let covered = file.pending.partition_point(|(step, _)| step < at);
                    if covered > 0 {
                        let content = Arc::make_mut(&mut file.synced);
                        for (_, c) in file.pending.drain(..covered) {
                            c.apply(content);
                        }
                    }
                }
                Some(Node::Dir(dir)) => self.dir_synced(dir, *at),
                None => {}
            },
            Op::Mark(_) => {}
        }
    }

    /// The highest id of a file or directory, also of those that have no
    /// content or are only named by a pending change.
    fn last_id(&self) -> Id {
        let named = self.dirs.values().flat_map(|d| d.values().copied());
        let pending = self.pending.iter().flat_map(|(_, links)| links);
        let nodes = named.chain(pending.filter_map(|(_, node)| *node));
        let ids = nodes.map(|n| match n {
            Node::File(id) | Node::Dir(id) => id,
        });
        ids.chain(self.files.keys().copied()).max().unwrap_or(ROOT)
    }

    fn dir_synced(&mut self, dir: Id, started: usize) {
        // From the newest change to the oldest, so that a covered change
        // takes the ones it depends on along.
        let mut needed: HashSet<Key> = HashSet::new();
        let mut covered = vec![false; self.pending.len()];
        for (i, (step, links)) in self.pending.iter().enumerate().rev() {
            let here = *step < started && links.iter().any(|((d, _), _)| *d == dir);
            if here || keys(links).any(|k| needed.contains(&k)) {
                covered[i] = true;
                needed.extend(keys(links));
            }
        }
        let mut covered = covered.into_iter();
        let dirs = &mut self.dirs;
        self.pending.retain(|(_, links)| {
            let gone = covered.next().unwrap_or(false);
            if gone {
                link(dirs, links);
            }
            !gone
        });
    }

    /// Which pending name changes are on the disk.
    fn surviving_links(&self, what: Survival) -> Vec<bool> {
        let n = self.pending.len();
        let seed = match what {
            Survival::Synced => return vec![false; n],
            Survival::All => return vec![true; n],
            Survival::Random(seed) => seed,
        };
        let mut rng = Rng(seed ^ 0x006e_616d_6573);
        let upto = |n: usize, rng: &mut Rng| match rng.next() % 3 {
            0 => 0,
            1 => n,
            _ => (rng.next() % (n as u64 + 1)) as usize,
        };
        match style(seed) {
            Style::NamesOnly => return vec![true; n],
            Style::ContentsOnly => return vec![false; n],
            Style::Journal => {
                let kept = upto(n, &mut rng);
                return (0..n).map(|i| i < kept).collect();
            }
            Style::Independent => {}
        }
        // Groups of changes connected by common keys.
        let mut group: Vec<usize> = (0..n).collect();
        let mut last: HashMap<Key, usize> = HashMap::new();
        for (i, (_, links)) in self.pending.iter().enumerate() {
            for k in keys(links) {
                if let Some(j) = last.insert(k, i) {
                    let (from, to) = (group[j], group[i]);
                    for g in group.iter_mut().filter(|g| **g == from) {
                        *g = to;
                    }
                }
            }
        }
        let mut left: HashMap<usize, usize> = HashMap::new();
        for g in &group {
            *left.entry(*g).or_default() += 1;
        }
        let mut order: Vec<usize> = left.keys().copied().collect();
        order.sort_unstable();
        for g in order {
            if let Some(n) = left.get_mut(&g) {
                *n = upto(*n, &mut rng);
            }
        }
        group
            .iter()
            .map(|g| match left.get_mut(g) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    true
                }
                _ => false,
            })
            .collect()
    }

    fn content(&self, id: Id, what: Survival) -> Vec<u8> {
        let Some(file) = self.files.get(&id) else {
            return Vec::new();
        };
        let mut content = file.synced.to_vec();
        let n = file.pending.len();
        let all = |content: &mut Vec<u8>, n: usize| {
            for (_, c) in &file.pending[..n] {
                c.apply(content);
            }
        };
        let seed = match what {
            Survival::Synced => return content,
            Survival::All => {
                all(&mut content, n);
                return content;
            }
            Survival::Random(seed) => seed,
        };
        let mut rng = Rng(seed ^ (id + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        match (style(seed), rng.next() % 4) {
            (Style::NamesOnly, _) => content,
            (Style::ContentsOnly, _) => {
                all(&mut content, n);
                content
            }
            (_, 0) => content,
            // The first changes, the last of them torn.
            (_, 1) if n > 0 => {
                let kept = (rng.next() % n as u64) as usize;
                all(&mut content, kept);
                if let Change::Write(offset, data) = &file.pending[kept].1 {
                    let first = (*offset as usize).next_multiple_of(SECTOR);
                    let end = *offset as usize + data.len();
                    let boundaries = end.saturating_sub(first).div_ceil(SECTOR) as u64 + 1;
                    let cut = first + (rng.next() % boundaries) as usize * SECTOR;
                    let len = cut.min(end) - *offset as usize;
                    if cut > *offset as usize {
                        Change::Write(*offset, Arc::new(data[..len].to_vec())).apply(&mut content);
                    }
                }
                content
            }
            (_, 2) => {
                let kept = (rng.next() % (n as u64 + 1)) as usize;
                all(&mut content, kept);
                content
            }
            _ => mix(&file.synced, &file.pending, &mut rng),
        }
    }

    /// Write this disk into the directory `out` (created if needed).
    pub fn materialize(&self, what: Survival, out: &Path) -> io::Result<()> {
        let mut dirs = self.dirs.clone();
        for ((_, links), keep) in self.pending.iter().zip(self.surviving_links(what)) {
            if keep {
                link(&mut dirs, links);
            }
        }
        fs::create_dir_all(out)?;
        let mut stack = vec![(ROOT, out.to_path_buf())];
        // A file with several names stays one file.
        let mut written: HashMap<Id, PathBuf> = HashMap::new();
        while let Some((dir, path)) = stack.pop() {
            for (name, node) in dirs.get(&dir).into_iter().flatten() {
                let p = path.join(name);
                match node {
                    Node::Dir(id) => {
                        fs::create_dir(&p)?;
                        stack.push((*id, p));
                    }
                    Node::File(id) => match written.get(id) {
                        Some(first) => fs::hard_link(first, p)?,
                        None => {
                            fs::write(&p, self.content(*id, what))?;
                            written.insert(*id, p);
                        }
                    },
                }
            }
        }
        Ok(())
    }

    /// Continue after a process crash at this point: write what the next
    /// process finds (everything) into the directory `root` and record there.
    /// What no fsync covered is still not covered.
    pub fn resume(&self, root: &Path, max_sync_delay: Duration) -> io::Result<Recorder> {
        self.materialize(Survival::All, root)?;
        let mut start = self.clone();
        start.syncing.clear();
        let mut tree = self.dirs.clone();
        for (_, links) in &self.pending {
            link(&mut tree, links);
        }
        let mut inodes = HashMap::new();
        let mut stack = vec![(ROOT, root.to_path_buf())];
        while let Some((dir, path)) = stack.pop() {
            for (name, node) in tree.get(&dir).into_iter().flatten() {
                let p = path.join(name);
                match node {
                    Node::Dir(id) => stack.push((*id, p)),
                    Node::File(id) => {
                        inodes.insert(fs::metadata(p)?.ino(), *id);
                    }
                }
            }
        }
        Ok(Recorder::register(
            root,
            start,
            tree,
            inodes,
            max_sync_delay,
        ))
    }
}

/// Each sector as any one of its versions since the last fsync, and the length
/// as any one of its lengths.
fn mix(synced: &[u8], pending: &[(usize, Change)], rng: &mut Rng) -> Vec<u8> {
    let mut now = synced.to_vec();
    let mut out = synced.to_vec();
    let mut lengths = vec![now.len()];
    let mut versions: HashMap<usize, u64> = HashMap::new();
    for (_, c) in pending {
        let before = now.len();
        c.apply(&mut now);
        lengths.push(now.len());
        if out.len() < now.len() {
            out.resize(now.len(), 0);
        }
        let (from, to) = match c {
            Change::Write(offset, data) => (*offset as usize, *offset as usize + data.len()),
            Change::SetLen(len) => (*len as usize, before),
        };
        for s in from / SECTOR..to.div_ceil(SECTOR) {
            let seen = versions.entry(s).or_insert(1);
            *seen += 1;
            if rng.next().is_multiple_of(*seen) {
                let end = ((s + 1) * SECTOR).min(out.len());
                for (i, b) in out[s * SECTOR..end].iter_mut().enumerate() {
                    *b = now.get(s * SECTOR + i).copied().unwrap_or(0);
                }
            }
        }
    }
    let len = lengths[(rng.next() % lengths.len() as u64) as usize];
    out.resize(len, 0);
    out
}

// ---------------------------------------------------------------------------
// Recording

#[derive(Debug)]
struct State {
    start: Disk,
    steps: Vec<Step>,
    /// The tree as the process sees it.
    tree: Tree,
    /// Open or linked files by inode number.
    inodes: HashMap<u64, Id>,
    next_id: Id,
    /// Changes to files or directories the recorder does not know.
    unknown: Vec<String>,
}

#[derive(Debug)]
struct Shared {
    root: PathBuf,
    max_sync_delay: Duration,
    state: Mutex<State>,
}

static ACTIVE: RwLock<Vec<Arc<Shared>>> = RwLock::new(Vec::new());
static NO_OS_SYNCS: AtomicBool = AtomicBool::new(false);

/// From now on no fsync of this process reaches the operating system: what a
/// power cut leaves is simulated, and a real fsync only costs time.
pub fn skip_os_syncs() {
    NO_OS_SYNCS.store(true, Ordering::SeqCst);
}

pub(crate) fn os_syncs_skipped() -> bool {
    NO_OS_SYNCS.load(Ordering::Relaxed)
}

fn find(path: &Path) -> Option<Arc<Shared>> {
    let active = ACTIVE.read().unwrap_or_else(|e| e.into_inner());
    active.iter().find(|r| path.starts_with(&r.root)).cloned()
}

/// Records the tree under a directory until [stopped](Recorder::stop).
#[derive(Debug)]
pub struct Recorder(Arc<Shared>);

/// A finished recording.
#[derive(Debug)]
pub struct Log {
    start: Disk,
    steps: Vec<Step>,
}

impl Recorder {
    /// Record the directory `root`; what it holds now counts as synced. Each
    /// fsync in it takes up to `max_sync_delay`, so that other threads get
    /// something done meanwhile.
    pub fn start(root: &Path, max_sync_delay: Duration) -> io::Result<Self> {
        let mut disk = Disk::default();
        let mut inodes = HashMap::new();
        let mut next: Id = ROOT;
        let mut stack = vec![(ROOT, root.to_path_buf())];
        while let Some((dir, path)) = stack.pop() {
            let mut entries = BTreeMap::new();
            for e in fs::read_dir(&path)? {
                let e = e?;
                next += 1;
                let node = if e.file_type()?.is_dir() {
                    stack.push((next, e.path()));
                    Node::Dir(next)
                } else {
                    let synced = Arc::new(fs::read(e.path())?);
                    let pending = Vec::new();
                    disk.files.insert(next, FileState { synced, pending });
                    inodes.insert(e.metadata()?.ino(), next);
                    Node::File(next)
                };
                entries.insert(e.file_name(), node);
            }
            disk.dirs.insert(dir, entries);
        }
        let tree = disk.dirs.clone();
        Ok(Self::register(root, disk, tree, inodes, max_sync_delay))
    }

    fn register(
        root: &Path,
        start: Disk,
        tree: Tree,
        inodes: HashMap<u64, Id>,
        max_sync_delay: Duration,
    ) -> Self {
        let next_id = start.last_id() + 1;
        let shared = Arc::new(Shared {
            root: root.to_path_buf(),
            max_sync_delay,
            state: Mutex::new(State {
                start,
                steps: Vec::new(),
                tree,
                inodes,
                next_id,
                unknown: Vec::new(),
            }),
        });
        let mut active = ACTIVE.write().unwrap_or_else(|e| e.into_inner());
        active.push(Arc::clone(&shared));
        Self(shared)
    }

    /// Note in the record that something happened (an acknowledgement, say).
    pub fn mark(&self, value: u64) {
        self.0.lock().push(Op::Mark(value), "mark", Path::new(""));
    }

    /// Paths under the root that are not as the record says: something changed
    /// them without [`crate::fsutil`]. Empty while the record is complete.
    pub fn missed(&self) -> io::Result<Vec<String>> {
        let s = self.0.lock();
        let mut out = s.unknown.clone();
        let mut disk = s.start.clone();
        for step in &s.steps {
            disk.apply(&step.op);
        }
        let mut stack = vec![(ROOT, self.0.root.clone())];
        while let Some((dir, path)) = stack.pop() {
            let mut expected = s.tree.get(&dir).cloned().unwrap_or_default();
            for e in fs::read_dir(&path)? {
                let e = e?;
                let same = match expected.remove(&e.file_name()) {
                    Some(Node::Dir(id)) if e.file_type()?.is_dir() => {
                        stack.push((id, e.path()));
                        true
                    }
                    Some(Node::File(id)) if e.file_type()?.is_file() => {
                        fs::read(e.path())? == disk.content(id, Survival::All)
                    }
                    _ => false,
                };
                if !same {
                    out.push(e.path().display().to_string());
                }
            }
            out.extend((expected.keys()).map(|n| path.join(n).display().to_string()));
        }
        Ok(out)
    }

    pub fn stop(self) -> Log {
        let mut s = self.0.lock();
        Log {
            start: std::mem::take(&mut s.start),
            steps: std::mem::take(&mut s.steps),
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let mut active = ACTIVE.write().unwrap_or_else(|e| e.into_inner());
        active.retain(|r| !Arc::ptr_eq(r, &self.0));
    }
}

impl Log {
    /// The disk before the first step.
    pub fn start(&self) -> Disk {
        self.start.clone()
    }

    pub fn len(&self) -> usize {
        self.steps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// Apply step `i` to `disk`, which has all steps before it.
    pub fn advance(&self, disk: &mut Disk, i: usize) {
        disk.apply(&self.steps[i].op);
    }

    /// The value of step `i` if it is a [mark](Recorder::mark).
    pub fn mark(&self, i: usize) -> Option<u64> {
        match self.steps[i].op {
            Op::Mark(v) => Some(v),
            _ => None,
        }
    }

    /// Whether step `i` creates, renames or removes something.
    pub fn changes_names(&self, i: usize) -> bool {
        matches!(self.steps[i].op, Op::Link(_))
    }

    /// Whether step `i` changes names or starts or ends an fsync.
    pub fn is_transition(&self, i: usize) -> bool {
        let op = &self.steps[i].op;
        matches!(op, Op::Link(_) | Op::SyncStarted(_) | Op::Synced(_))
    }

    /// Whether step `i` is the success of an fsync.
    pub fn ends_sync(&self, i: usize) -> bool {
        matches!(self.steps[i].op, Op::Synced(_))
    }

    /// Thread, operation and path of step `i`.
    pub fn describe(&self, i: usize) -> &str {
        &self.steps[i].what
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `path` is a name in a directory of the tree.
    fn entry(&self, s: &mut State, path: &Path) -> Option<Entry> {
        let name = path.file_name()?.to_owned();
        let dir = self.dir(s, path.parent()?)?;
        Some((dir, name))
    }

    fn dir(&self, s: &mut State, path: &Path) -> Option<Id> {
        let mut at = ROOT;
        for part in path.strip_prefix(&self.root).ok()?.components() {
            let next = s.tree.get(&at).and_then(|d| d.get(part.as_os_str()));
            let Some(Node::Dir(id)) = next else {
                s.unknown.push(path.display().to_string());
                return None;
            };
            at = *id;
        }
        Some(at)
    }
}

impl State {
    /// Take the next step; returns its number.
    fn push(&mut self, op: Op, what: &str, path: &Path) -> usize {
        let thread = std::thread::current();
        self.steps.push(Step {
            op,
            what: format!(
                "[{}] {what} {}",
                thread.name().unwrap_or("?"),
                path.display()
            ),
        });
        self.start.steps + self.steps.len() - 1
    }

    fn links(&mut self, links: Links, what: &str, path: &Path) {
        link(&mut self.tree, &links);
        self.push(Op::Link(links), what, path);
    }

    fn new_id(&mut self) -> Id {
        self.next_id += 1;
        self.next_id - 1
    }

    fn file(&mut self, f: &File, path: &Path) -> Option<Id> {
        let id = f.metadata().ok().and_then(|m| self.inodes.get(&m.ino()));
        if id.is_none() {
            self.unknown.push(path.display().to_string());
        }
        id.copied()
    }
}

/// Create a file with `open`.
pub(crate) fn create(path: &Path, open: impl FnOnce() -> io::Result<File>) -> io::Result<File> {
    let Some(r) = find(path) else { return open() };
    let mut s = r.lock();
    let f = open()?;
    if let Some(entry) = r.entry(&mut s, path) {
        let id = s.new_id();
        s.inodes.insert(f.metadata()?.ino(), id);
        s.links(vec![(entry, Some(Node::File(id)))], "create", path);
    }
    Ok(f)
}

/// Create a directory with `make`.
pub(crate) fn create_dir(path: &Path, make: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let Some(r) = find(path) else { return make() };
    let mut s = r.lock();
    make()?;
    if let Some(entry) = r.entry(&mut s, path) {
        let id = s.new_id();
        s.links(vec![(entry, Some(Node::Dir(id)))], "mkdir", path);
    }
    Ok(())
}

/// Remove a file or an empty directory with `remove`.
pub(crate) fn remove(path: &Path, remove: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let Some(r) = find(path) else { return remove() };
    let mut s = r.lock();
    remove()?;
    if let Some(entry) = r.entry(&mut s, path) {
        s.links(vec![(entry, None)], "remove", path);
    }
    Ok(())
}

pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let Some(r) = find(from) else {
        return fs::rename(from, to);
    };
    let mut s = r.lock();
    fs::rename(from, to)?;
    let (Some(old), Some(new)) = (r.entry(&mut s, from), r.entry(&mut s, to)) else {
        return Ok(());
    };
    let node = s.tree.get(&old.0).and_then(|d| d.get(&old.1)).copied();
    if node.is_none() {
        s.unknown.push(from.display().to_string());
    }
    s.links(vec![(old, None), (new, node)], "rename to", to);
    Ok(())
}

pub(crate) fn hard_link(path: &Path, to: &Path) -> io::Result<()> {
    let Some(r) = find(to) else {
        return fs::hard_link(path, to);
    };
    let mut s = r.lock();
    fs::hard_link(path, to)?;
    let (Some(old), Some(new)) = (r.entry(&mut s, path), r.entry(&mut s, to)) else {
        return Ok(());
    };
    let node = s.tree.get(&old.0).and_then(|d| d.get(&old.1)).copied();
    if node.is_none() {
        s.unknown.push(path.display().to_string());
    }
    s.links(vec![(new, node)], "link to", to);
    Ok(())
}

pub(crate) fn write_at(f: &File, path: &Path, data: &[u8], offset: u64) -> io::Result<usize> {
    let Some(r) = find(path) else {
        return f.write_at(data, offset);
    };
    let mut s = r.lock();
    let n = f.write_at(data, offset)?;
    if let Some(id) = s.file(f, path) {
        let op = Op::Write(id, offset, Arc::new(data[..n].to_vec()));
        s.push(op, &format!("write {n} bytes at {offset} of"), path);
    }
    Ok(n)
}

pub(crate) fn set_len(f: &File, path: &Path, len: u64) -> io::Result<()> {
    let Some(r) = find(path) else {
        return f.set_len(len);
    };
    let mut s = r.lock();
    f.set_len(len)?;
    if let Some(id) = s.file(f, path) {
        s.push(Op::SetLen(id, len), &format!("truncate to {len}"), path);
    }
    Ok(())
}

/// An fsync between its start and its success. Dropped if it fails.
#[derive(Debug)]
pub(crate) struct Syncing(Option<(Arc<Shared>, usize)>);

impl Syncing {
    pub(crate) fn done(self, path: &Path) {
        if let Some((r, started)) = self.0 {
            r.lock().push(Op::Synced(started), "synced", path);
        }
    }
}

fn sync(r: Arc<Shared>, node: impl FnOnce(&mut State) -> Option<Node>, path: &Path) -> Syncing {
    let mut s = r.lock();
    let Some(node) = node(&mut s) else {
        return Syncing(None);
    };
    let step = s.push(Op::SyncStarted(node), "sync", path);
    drop(s);
    let max = r.max_sync_delay.as_micros() as u64;
    if max > 0 {
        let delay = Rng(step as u64).next() % max;
        std::thread::sleep(Duration::from_micros(delay));
    }
    Syncing(Some((r, step)))
}

pub(crate) fn sync_file(f: &File, path: &Path) -> Syncing {
    match find(path) {
        Some(r) => sync(r, |s| s.file(f, path).map(Node::File), path),
        None => Syncing(None),
    }
}

pub(crate) fn sync_dir(dir: &Path) -> Syncing {
    match find(dir) {
        Some(r) => {
            let shared = Arc::clone(&r);
            sync(r, |s| shared.dir(s, dir).map(Node::Dir), dir)
        }
        None => Syncing(None),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::fsutil;
    use crate::io::write_all_at;

    /// The disk after each step, as `check(step, survival, dir)` sees it.
    fn each_disk(log: &Log, seeds: u64, mut check: impl FnMut(usize, Survival, &Path)) {
        let work = tempfile::tempdir().unwrap();
        let mut disk = log.start();
        for step in 0..=log.len() {
            if step > 0 {
                log.advance(&mut disk, step - 1);
            }
            let random = (0..seeds).map(Survival::Random);
            for (i, s) in [Survival::Synced, Survival::All]
                .into_iter()
                .chain(random)
                .enumerate()
            {
                let dir = work.path().join(format!("{step}-{i}"));
                disk.materialize(s, &dir).unwrap();
                check(step, s, &dir);
                fs::remove_dir_all(&dir).unwrap();
            }
        }
    }

    fn read(dir: &Path, name: &str) -> Option<Vec<u8>> {
        fs::read(dir.join(name)).ok()
    }

    #[test]
    fn an_fsync_covers_only_the_writes_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::start(dir.path(), Duration::ZERO).unwrap();
        let path = dir.path().join("wal");
        let f = fsutil::create_new_file(&path).unwrap();
        fsutil::fsync_dir(dir.path()).unwrap();
        fsutil::write_at(&f, &path, &[1; 600], 0).unwrap();
        // Written while the fsync runs, as by another thread.
        let syncing = sync_file(&f, &path);
        fsutil::write_at(&f, &path, &[2; 1000], 600).unwrap();
        syncing.done(&path);
        recorder.mark(7);
        assert!(recorder.missed().unwrap().is_empty());
        let log = recorder.stop();
        let last = log.len();
        assert_eq!(log.mark(last - 1), Some(7));
        let mut lengths = HashSet::new();
        let (mut torn, mut mixed) = (false, false);
        each_disk(&log, 200, |step, survival, dir| {
            if step < last {
                return;
            }
            let got = read(dir, "wal").unwrap();
            assert_eq!(got[..600], [1; 600], "{survival:?}");
            assert!(got[600..].iter().all(|b| [0, 2].contains(b)));
            match survival {
                Survival::Synced => assert_eq!(got.len(), 600),
                Survival::All => assert_eq!(got[600..], [2; 1000]),
                Survival::Random(_) => {
                    lengths.insert(got.len());
                    torn |= got.len() == 1024 && got[1023] == 2;
                    mixed |= got.len() == 1600 && got[700] == 0 && got[1599] == 2;
                }
            }
        });
        assert!(torn && mixed, "lengths {lengths:?}");
    }

    #[test]
    fn renames_and_removals_wait_for_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("old"), b"old").unwrap();
        fs::write(dir.path().join("m"), b"0").unwrap();
        let recorder = Recorder::start(dir.path(), Duration::ZERO).unwrap();
        let sub = dir.path().join("sub");
        fsutil::create_dir_durable(&sub).unwrap();
        let io = crate::io::default_io();
        fsutil::atomic_write(&dir.path().join("m"), b"1", "t").unwrap();
        let (tmp, x) = (sub.join("x.tmp"), sub.join("x"));
        let f = io.create_new(&tmp).unwrap();
        write_all_at(&*f, b"x", 0).unwrap();
        f.sync(false).unwrap();
        fsutil::rename(&tmp, &x).unwrap();
        fsutil::remove_if_exists(&dir.path().join("old")).unwrap();
        recorder.mark(0);
        fsutil::fsync_dir(&sub).unwrap();
        fsutil::fsync_dir(dir.path()).unwrap();
        fsutil::remove_dir_all(&sub).unwrap();
        assert!(recorder.missed().unwrap().is_empty());
        let log = recorder.stop();
        let unsynced = (0..log.len()).find(|i| log.mark(*i) == Some(0)).unwrap() + 1;
        each_disk(&log, 40, |step, survival, dir| {
            // Replaced as a whole, never absent.
            let m = read(dir, "m").unwrap();
            assert!(m == b"0" || m == b"1", "{survival:?} {step}: {m:?}");
            assert!(step < unsynced || m == b"1", "{survival:?} {step}");
            let x = (read(dir, "sub/x.tmp"), read(dir, "sub/x"));
            assert!(x.0.is_none() || x.1.is_none(), "both names");
        });
        // Not created, not renamed, renamed; each with and without the removal.
        let mut disk = log.start();
        (0..unsynced).for_each(|i| log.advance(&mut disk, i));
        let mut seen = HashSet::new();
        for seed in 0..300 {
            let out = tempfile::tempdir().unwrap();
            let out = out.path();
            disk.materialize(Survival::Random(seed), out).unwrap();
            let there = |name: &str| out.join(name).exists();
            seen.insert((there("sub/x.tmp"), there("sub/x"), there("old")));
        }
        assert_eq!(seen.len(), 6, "{seen:?}");
    }

    /// A second name is a change like any other, and both name one file, also
    /// on the disk that is left.
    #[test]
    fn a_second_name_waits_for_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        fs::create_dir(&first).unwrap();
        let recorder = Recorder::start(&first, Duration::ZERO).unwrap();
        let (a, b) = (first.join("a"), first.join("b"));
        let f = fsutil::create_new_file(&a).unwrap();
        fsutil::append(&f, &a, b"one").unwrap();
        fsutil::sync_file(&f, &a, true).unwrap();
        fsutil::fsync_dir(&first).unwrap();
        fsutil::hard_link(&a, &b).unwrap();
        recorder.mark(0);
        fsutil::append(&f, &a, b" two").unwrap();
        assert!(recorder.missed().unwrap().is_empty());
        let log = recorder.stop();
        let linked = (0..log.len()).find(|i| log.mark(*i).is_some()).unwrap() + 1;
        let mut alone = 0;
        each_disk(&log, 40, |step, survival, dir| {
            if step < linked {
                return;
            }
            let (a, b) = (read(dir, "a").unwrap(), read(dir, "b"));
            assert!(a.starts_with(b"one"), "{survival:?}: {a:?}");
            assert!(b.is_none() || b.as_ref() == Some(&a), "{survival:?}");
            assert!(survival != Survival::Synced || b.is_none());
            alone += usize::from(b.is_none());
        });
        assert!(alone > 2);
        let mut disk = log.start();
        (0..log.len()).for_each(|i| log.advance(&mut disk, i));
        let second = dir.path().join("second");
        let recorder = disk.resume(&second, Duration::ZERO).unwrap();
        let (a, b) = (second.join("a"), second.join("b"));
        let f = File::options().append(true).open(&a).unwrap();
        fsutil::append(&f, &a, b" three").unwrap();
        assert_eq!(fs::read(&b).unwrap(), b"one two three");
        assert!(recorder.missed().unwrap().is_empty());
    }

    #[test]
    fn a_killed_process_leaves_its_writes_unsynced() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        fs::create_dir(&first).unwrap();
        let recorder = Recorder::start(&first, Duration::ZERO).unwrap();
        let f = fsutil::create_new_file(&first.join("a")).unwrap();
        fsutil::write_at(&f, &first.join("a"), b"one", 0).unwrap();
        // Killed before it wrote anything to this one.
        fsutil::create_new_file(&first.join("empty")).unwrap();
        let log = recorder.stop();
        let mut disk = log.start();
        (0..log.len()).for_each(|i| log.advance(&mut disk, i));

        let second = dir.path().join("second");
        let recorder = disk.resume(&second, Duration::ZERO).unwrap();
        assert_eq!(read(&second, "a").unwrap(), b"one");
        let f = File::options().write(true).open(second.join("a")).unwrap();
        fsutil::write_at(&f, &second.join("a"), b"two", 3).unwrap();
        fsutil::sync_file(&f, &second.join("a"), true).unwrap();
        let new = fsutil::create_new_file(&second.join("new")).unwrap();
        fsutil::write_at(&new, &second.join("new"), b"new", 0).unwrap();
        fsutil::fsync_dir(&second).unwrap();
        assert!(recorder.missed().unwrap().is_empty());
        // Changes made past `fsutil` are noticed.
        fs::write(second.join("b"), b"?").unwrap();
        assert_eq!(recorder.missed().unwrap().len(), 1);
        let log = recorder.stop();
        each_disk(&log, 0, |step, survival, dir| {
            let got = read(dir, "a");
            if survival == Survival::Synced {
                let expected = (step == log.len()).then(|| b"onetwo".to_vec());
                assert_eq!(got, expected);
            }
        });
    }
}
