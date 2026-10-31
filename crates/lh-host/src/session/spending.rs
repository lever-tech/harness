//! Bounded, read-only descendant accounting. Keep one total and one append
//! cursor per log, not its history; a finished turn adds nothing a second time.
use super::{HISTORY_LIMIT, Tail};
use crate::{
    cancel::{self, Flag},
    file::Directory,
};
use lh_core::error::{Error, Result};
use lh_core::record::Record;
use lh_core::{conversation, text, usage::UsageTotal};
use std::{
    collections::HashSet,
    fs::{self, File, Metadata},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
};

// Includes the root. Reaching any discovery bound makes the total a floor.
const NODE_LIMIT: usize = 256;
const DEPTH_LIMIT: usize = 16;
const DIRECTORY_LIMIT: usize = 1024;
const CHECKPOINT_BYTES: usize = 64;

/// One descendant, including idle sessions, named relative to the root:
/// `worker`, `worker/reviewer`, and so on. Aliases of a known log appear once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    pub name: String,
    pub path: PathBuf,
    pub busy: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    /// Descendants, including their warming; add the root's own inference
    /// and warming spending once.
    pub total: UsageTotal,
    pub agents: Vec<Agent>,
}

/// Retain this while viewing a root; call `update` even while it is idle.
/// Discover historical directories once per node, then follow recorded child
/// names. At most 256 nodes and 16 descendant levels are retained. Missing or
/// unreadable logs and discovery bounds make accounting incomplete/unpriced.
/// Previously observed usage survives a read failure as a known lower bound.
pub struct Spending {
    nodes: Vec<Node>,
    limited: bool,
}
impl Spending {
    pub fn new(root: &Path) -> Self {
        Self {
            nodes: vec![Node::new(String::new(), root.to_owned(), 0)],
            limited: false,
        }
    }

    /// The current cumulative fold, not a delta. Rebuild combined spending
    /// from the root's own usage; never add successive snapshots together.
    pub fn update(&mut self, flag: &Flag) -> Snapshot {
        let mut snapshot = Snapshot {
            total: UsageTotal::default(),
            agents: Vec::new(),
        };
        let mut files = HashSet::new();
        let mut unavailable = Vec::new();
        let mut counted = HashSet::new();
        let mut index = 0;
        // Newly discovered nodes are read on this update, within the same cap.
        while index < self.nodes.len() {
            if cancel::check(flag).is_err() {
                unknown(&mut snapshot.total);
                break;
            }
            let node = &mut self.nodes[index];
            let mut names = Vec::new();
            let mut directory = false;
            match super::reader(&node.path).and_then(|log| Ok((log.metadata()?, log))) {
                Ok((metadata, log)) => {
                    let stamp = Stamp::of(&metadata);
                    if index == 0 {
                        counted.insert((stamp.device, stamp.inode));
                    }
                    if !files.insert((stamp.device, stamp.inode)) {
                        index += 1;
                        continue;
                    }
                    match node.read(&log, stamp, flag) {
                        Ok(found) => names = found,
                        Err(error) if error.name() == Error::CANCELLED => node.seen = None,
                        Err(_) => {}
                    }
                }
                Err(_) => node.available = false,
            }
            if !node.walked && Directory::open(&node.path).is_ok() {
                node.walked = true;
                directory = true;
            }
            if !node.available {
                unknown(&mut snapshot.total);
            }
            if let Some(cache) = &node.cache {
                let identity = (cache.stamp.device, cache.stamp.inode);
                if index == 0 {
                    // An alias of the root is still not descendant usage.
                    counted.insert(identity);
                } else if !node.available {
                    // Prefer any readable alias over this stale lower bound.
                    unavailable.push((identity, cache.usage.clone()));
                } else if counted.insert(identity) {
                    merge(&mut snapshot.total, &cache.usage);
                }
            }
            if index != 0 {
                snapshot.agents.push(Agent {
                    name: node.name.clone(),
                    path: node.path.clone(),
                    busy: super::locked(&node.path),
                });
            }
            // Release the node borrow before discovery extends the roster.
            for name in names {
                self.child(index, &name);
            }
            if directory {
                self.walk(index);
            }
            index += 1;
        }
        for (identity, usage) in unavailable {
            if counted.insert(identity) {
                merge(&mut snapshot.total, &usage);
            }
        }
        if self.limited {
            unknown(&mut snapshot.total);
        }
        snapshot.agents.sort_by(|a, b| a.name.cmp(&b.name));
        snapshot
    }

    fn child(&mut self, parent: usize, name: &str) {
        if !conversation::child_named(name) {
            self.limited = true;
            return;
        }
        let node = &self.nodes[parent];
        let path = node.path.join("agents").join(name);
        if self.nodes.iter().any(|node| node.path == path) {
            return;
        }
        if self.nodes.len() == NODE_LIMIT || node.depth == DEPTH_LIMIT {
            self.limited = true;
            return;
        }
        let label = if node.name.is_empty() {
            name.to_owned()
        } else {
            format!("{}/{name}", node.name)
        };
        let depth = node.depth + 1;
        self.nodes.push(Node::new(label, path, depth));
    }

    fn walk(&mut self, parent: usize) {
        let path = self.nodes[parent].path.join("agents");
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => {
                self.limited = true;
                return;
            }
        };
        let mut names = Vec::new();
        for (index, entry) in entries.enumerate() {
            if index == DIRECTORY_LIMIT {
                self.limited = true;
                break;
            }
            let Ok(entry) = entry else {
                self.limited = true;
                continue;
            };
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => match entry.file_name().into_string() {
                    Ok(name) => names.push(name),
                    Err(_) => self.limited = true,
                },
                Err(_) => self.limited = true,
                _ => {}
            }
        }
        names.sort();
        for name in names {
            self.child(parent, &name);
        }
    }
}

struct Node {
    name: String,
    path: PathBuf,
    depth: usize,
    walked: bool,
    available: bool,
    /// Also remember failed reads, so an unchanged invalid log is not replayed.
    seen: Option<Stamp>,
    cache: Option<Cache>,
    #[cfg(test)]
    scans: usize,
    #[cfg(test)]
    tails: usize,
}
impl Node {
    fn new(name: String, path: PathBuf, depth: usize) -> Self {
        Self {
            name,
            path,
            depth,
            walked: false,
            available: false,
            seen: None,
            cache: None,
            #[cfg(test)]
            scans: 0,
            #[cfg(test)]
            tails: 0,
        }
    }

    fn read(&mut self, log: &File, stamp: Stamp, flag: &Flag) -> Result<Vec<String>> {
        self.available = false;
        if self.seen == Some(stamp) {
            self.available = self
                .cache
                .as_ref()
                .is_some_and(|cache| cache.stamp == stamp);
            return Ok(Vec::new());
        }
        let previous = self.seen;
        self.seen = Some(stamp);
        if stamp.len > HISTORY_LIMIT as u64 {
            return Err(Error::new("HistoryLimit"));
        }
        let append = match &self.cache {
            Some(cache) => {
                previous == Some(cache.stamp)
                    && cache.stamp.device == stamp.device
                    && cache.stamp.inode == stamp.inode
                    && stamp.len > cache.stamp.len
                    && checkpoint(log, cache.tail.bytes())? == cache.checkpoint
            }
            None => false,
        };
        let mut names = Vec::new();
        if append {
            #[cfg(test)]
            {
                self.tails += 1;
            }
            let cache = self.cache.as_mut().unwrap();
            if let Some(appended) = cache.tail.read()? {
                // Commit the fold only after the whole batch is usable.
                let mut usage = cache.usage.clone();
                let (mut open, mut framed) = (cache.open, cache.framed);
                for (_, record) in appended.records {
                    cancel::check(flag)?;
                    match record {
                        Record::Frame(_) => framed = true,
                        _ if !framed => return Err(Error::new("InvalidRecord")),
                        Record::Started { .. } => open = true,
                        Record::Done { .. } => open = false,
                        Record::Attempt(attempt) => {
                            if !open || !attempt.valid() {
                                return Err(Error::new("InvalidRecord"));
                            }
                            attempt.count(&mut usage);
                        }
                        Record::Warm(warm) => {
                            if !warm.valid() {
                                return Err(Error::new("InvalidRecord"));
                            }
                            warm.count(&mut usage);
                        }
                        Record::Child { name, profile } => {
                            if !conversation::child_named(&name) || !text::valid_label(&profile) {
                                return Err(Error::new("InvalidRecord"));
                            }
                            if names.len() <= NODE_LIMIT && !names.contains(&name) {
                                names.push(name);
                            }
                        }
                        _ => {}
                    }
                }
                unchanged(&self.path, stamp, cache.tail.bytes())?;
                cache.checkpoint = checkpoint(log, cache.tail.bytes())?;
                cache.usage = usage;
                cache.open = open;
                cache.framed = framed;
                cache.stamp = stamp;
                self.available = true;
                return Ok(names);
            }
        }
        // Initial scan, replacement, truncation, changed same-length file,
        // or a checkpoint/tail gap: replace the fold, never add it again.
        #[cfg(test)]
        {
            self.scans += 1;
        }
        let (history, tail) = super::follow(&self.path, flag)?;
        names.extend(history.children.keys().take(NODE_LIMIT + 1).cloned());
        unchanged(&self.path, stamp, tail.bytes())?;
        let checkpoint = checkpoint(log, tail.bytes())?;
        let mut usage = history.usage;
        merge(&mut usage, &history.warming);
        self.cache = Some(Cache {
            stamp,
            usage,
            tail,
            checkpoint,
            open: history.open,
            framed: history.frame.is_some(),
        });
        self.available = true;
        Ok(names)
    }
}

struct Cache {
    stamp: Stamp,
    usage: UsageTotal,
    tail: Tail,
    checkpoint: Vec<u8>,
    open: bool,
    framed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
impl Stamp {
    fn of(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            len: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

fn unchanged(path: &Path, stamp: Stamp, bytes: u64) -> Result<()> {
    let current = super::reader(path)?.metadata()?;
    if current.dev() != stamp.device || current.ino() != stamp.inode || current.len() < bytes {
        // A replacement or truncation raced this read. Retry the new stamp.
        return Err(Error::new("SessionChanged"));
    }
    Ok(())
}

fn checkpoint(log: &File, bytes: u64) -> Result<Vec<u8>> {
    let length = bytes.min(CHECKPOINT_BYTES as u64) as usize;
    let mut checkpoint = vec![0; length];
    log.read_exact_at(&mut checkpoint, bytes - length as u64)?;
    Ok(checkpoint)
}

fn unknown(total: &mut UsageTotal) {
    total.complete = false;
    total.unpriced = true;
}

fn merge(total: &mut UsageTotal, other: &UsageTotal) {
    total.spent(other);
    total.complete &= other.complete;
    for (sum, value) in [
        (&mut total.prompt, other.prompt),
        (&mut total.completion, other.completion),
        (&mut total.cached, other.cached),
        (&mut total.cache_write, other.cache_write),
        (&mut total.cache_write_1h, other.cache_write_1h),
        (&mut total.reasoning, other.reasoning),
    ] {
        match sum.checked_add(value) {
            Some(value) => *sum = value,
            None => total.complete = false,
        }
    }
    total.encode.add(other.encode);
    total.decode.add(other.decode);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        file,
        session::{LOG, Session},
    };
    use lh_core::usage::Usage;
    use lh_core::{record::Attempt, record::Frame, record::Header, record::Outcome, wire::Wire};
    use std::{
        io::Write,
        os::unix::fs::{PermissionsExt, symlink},
        time::{Duration, UNIX_EPOCH},
    };

    fn start(path: &Path) -> Session {
        file::create_dir(path.parent().unwrap()).unwrap();
        let (mut session, created) = Session::open(path).unwrap();
        assert!(created);
        session
            .start(
                Header {
                    environment: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
                    created_ms: 0,
                },
                Frame {
                    endpoint: "http://127.0.0.1:1/model".into(),
                    wire: Wire::ChatCompletions,
                    model: "fixture".into(),
                    effort: None,
                    max_tokens: None,
                    instructions: "fixture instructions\n".into(),
                    tools: vec![],
                    extra_body: None,
                    cache_ttl: None,
                },
            )
            .unwrap();
        session
    }

    fn attempt(prompt: u64, price: Option<f64>, estimate: Option<f64>) -> Record {
        Record::Attempt(Attempt {
            attempt: 1,
            http_status: 200,
            usage: Some(Usage {
                prompt_tokens: prompt,
                completion_tokens: 2,
                cached_tokens: Some(prompt / 2),
                cache_write_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: Some(1),
                cost_usd: price,
            }),
            cost_usd_estimate: estimate,
            body_sha256: "0123456789abcdef".into(),
            ..Attempt::default()
        })
    }

    fn live(path: &Path, prompt: u64, price: Option<f64>, estimate: Option<f64>) -> Session {
        let mut session = start(path);
        session.append(Record::Started { at_ms: 1 }).unwrap();
        session.append(attempt(prompt, price, estimate)).unwrap();
        session
    }

    fn child(session: &mut Session, name: &str) -> PathBuf {
        session
            .append(Record::Child {
                name: name.into(),
                profile: "fixture".into(),
            })
            .unwrap();
        session.journal.dir.path().join("agents").join(name)
    }

    fn done(session: &mut Session) {
        session
            .append(Record::done(&Ok(Outcome::Completed), 0))
            .unwrap();
    }

    fn append(path: &Path, bytes: &[u8]) {
        fs::OpenOptions::new()
            .append(true)
            .open(path.join(LOG))
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    fn line(record: Record) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(&record).unwrap();
        bytes.push(b'\n');
        bytes
    }

    fn node<'a>(spending: &'a Spending, name: &str) -> &'a Node {
        spending
            .nodes
            .iter()
            .find(|node| node.name == name)
            .unwrap()
    }

    #[test]
    fn live_usage_precedes_done_and_busy_is_the_actual_lock() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = live(&root, 900, Some(90.0), None);
        let path = child(&mut parent, "worker");
        let mut worker = live(&path, 10, Some(0.25), None);
        let mut spending = Spending::new(&root);
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!((snapshot.total.prompt, snapshot.total.completion), (10, 2));
        assert_eq!(snapshot.total.cached, 5);
        assert_eq!(snapshot.total.reasoning, 1);
        assert_eq!(snapshot.total.cost_usd, 0.25);
        assert!(snapshot.total.complete);
        assert_eq!(
            snapshot.agents,
            vec![Agent {
                name: "worker".into(),
                path: path.clone(),
                busy: true,
            }]
        );
        done(&mut worker);
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.prompt, 10, "Done must not fold usage again");
        assert_eq!(snapshot.total.cost_usd, 0.25);
        assert!(
            snapshot.agents[0].busy,
            "Done does not release a held session"
        );
        drop(worker);
        let snapshot = spending.update(&Flag::new(false));
        assert!(!snapshot.agents[0].busy);
        assert_eq!(
            (
                node(&spending, "worker").scans,
                node(&spending, "worker").tails
            ),
            (1, 1)
        );
        assert_eq!(node(&spending, "").scans, 1);
    }

    #[test]
    fn nested_totals_count_each_attempt_once_and_keep_estimates_and_missing_rates() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = start(&root);
        let path = child(&mut parent, "a");
        let mut a = live(&path, 10, Some(0.25), None);
        let deep_path = child(&mut a, "deep");
        let mut deep = live(&deep_path, 30, None, Some(0.5));
        let path = child(&mut parent, "b");
        let mut b = live(&path, 20, None, None);
        let mut spending = Spending::new(&root);
        for finish in [false, true] {
            if finish {
                done(&mut a);
                done(&mut b);
                done(&mut deep);
            }
            let snapshot = spending.update(&Flag::new(false));
            assert_eq!(snapshot.total.prompt, 60);
            assert_eq!(snapshot.total.completion, 6);
            assert_eq!(snapshot.total.cost_usd, 0.75);
            assert!(
                snapshot.total.complete,
                "a missing price is not missing usage"
            );
            assert!(snapshot.total.estimated && snapshot.total.unpriced);
            assert_eq!(snapshot.total.cost().as_deref(), Some("≥ $0.75"));
            assert_eq!(
                snapshot
                    .agents
                    .iter()
                    .map(|agent| agent.name.as_str())
                    .collect::<Vec<_>>(),
                ["a", "a/deep", "b"]
            );
        }
        assert_eq!(spending.nodes.len(), 4);
        assert_eq!(node(&spending, "a/deep").scans, 1);
    }

    #[test]
    fn descendant_warming_is_counted_once_on_initial_and_incremental_reads() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = start(&root);
        let path = child(&mut parent, "worker");
        let mut worker = live(&path, 10, Some(0.25), None);
        done(&mut worker);
        let warm = |source| {
            let Record::Attempt(mut exchange) = attempt(20, None, Some(0.125)) else {
                unreachable!();
            };
            exchange.error = Some("IncompleteResponse".into());
            Record::Warm(lh_core::record::Warm {
                at_ms: 2,
                phase: lh_core::warming::Phase::Idle,
                source,
                exchange,
            })
        };
        parent.append(warm(parent.bytes())).unwrap();
        worker.append(warm(worker.bytes())).unwrap();
        let mut spending = Spending::new(&root);
        let first = spending.update(&Flag::new(false));
        assert_eq!(first.total.prompt, 30);
        assert_eq!(first.total.cost_usd, 0.375);
        assert!(!first.total.complete && first.total.unpriced && first.total.estimated);
        worker.append(warm(worker.bytes())).unwrap();
        for _ in 0..2 {
            let snapshot = spending.update(&Flag::new(false));
            assert_eq!(snapshot.total.prompt, 50);
            assert_eq!(snapshot.total.cost_usd, 0.5);
            assert_eq!(
                crate::session::spent(&root, &Flag::new(false)).cost_usd,
                0.5
            );
        }
        assert_eq!(node(&spending, "worker").scans, 1);
        assert_eq!(node(&spending, "worker").tails, 1);
        let history = crate::session::history(&path, &Flag::new(false)).unwrap();
        assert_eq!(history.usage.prompt, 10);
        assert_eq!(history.warming.prompt, 40);
        assert_eq!(history.warm_requests, 2);
    }

    #[test]
    fn a_failed_attempt_with_output_preserves_partial_usage_semantics() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = start(&root);
        let path = child(&mut parent, "worker");
        let mut worker = live(&path, 10, Some(0.5), None);
        let mut spending = Spending::new(&root);
        assert!(spending.update(&Flag::new(false)).total.complete);
        worker
            .append(Record::Attempt(Attempt {
                attempt: 2,
                error: Some("Interrupted".into()),
                output_ms: Some([0, 1]),
                body_sha256: "0123456789abcdef".into(),
                ..Attempt::default()
            }))
            .unwrap();
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.prompt, 10);
        assert_eq!(snapshot.total.cost_usd, 0.5);
        assert!(!snapshot.total.complete);
        assert!(snapshot.total.unpriced);
    }

    #[test]
    fn a_missing_root_and_recorded_children_can_appear_later() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut spending = Spending::new(&root);
        let snapshot = spending.update(&Flag::new(false));
        assert!(snapshot.agents.is_empty());
        assert!(!snapshot.total.complete);
        let mut parent = start(&root);
        assert!(spending.update(&Flag::new(false)).total.complete);
        let path = child(&mut parent, "late");
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.agents.len(), 1);
        assert!(!snapshot.agents[0].busy);
        assert!(!snapshot.total.complete && snapshot.total.unpriced);
        let mut worker = live(&path, 10, None, Some(0.5));
        let deep = child(&mut worker, "nested");
        let _nested = live(&deep, 20, Some(0.25), None);
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.prompt, 30);
        assert_eq!(snapshot.total.cost().as_deref(), Some("$0.75"));
        assert!(snapshot.total.complete);
        assert_eq!(snapshot.agents.len(), 2);
        assert!(snapshot.agents.iter().all(|agent| agent.busy));
        assert_eq!(node(&spending, "").scans, 1);
        assert_eq!(node(&spending, "").tails, 1);
    }

    #[test]
    fn historical_directories_are_walked_once_then_root_records_discover_new_children() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = start(&root);
        let _old = live(&root.join("agents/old"), 10, Some(0.25), None);
        let mut spending = Spending::new(&root);
        assert_eq!(spending.update(&Flag::new(false)).total.prompt, 10);
        let _new = live(&root.join("agents/new"), 20, Some(0.5), None);
        assert_eq!(
            spending.update(&Flag::new(false)).agents.len(),
            1,
            "an unrecorded directory created after the initial walk is not polled"
        );
        child(&mut parent, "new");
        child(&mut parent, "new");
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.prompt, 30);
        assert_eq!(snapshot.agents.len(), 2);
        assert_eq!(node(&spending, "old").scans, 1);
        assert_eq!(node(&spending, "old").tails, 0);
        assert_eq!(node(&spending, "").scans, 1);
    }

    #[test]
    fn scripted_appends_and_initial_and_later_torn_tails_are_incremental() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = start(&root);
        let path = child(&mut parent, "worker");
        drop(live(&path, 10, Some(0.25), None));
        let bytes = line(attempt(20, Some(0.5), None));
        append(&path, &bytes[..bytes.len() / 2]);
        let mut spending = Spending::new(&root);
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.prompt, 10);
        assert!(
            !snapshot.agents[0].busy,
            "an unfinished historical turn is idle"
        );
        assert_eq!(spending.update(&Flag::new(false)).total.prompt, 10);
        append(&path, &bytes[bytes.len() / 2..]);
        assert_eq!(spending.update(&Flag::new(false)).total.prompt, 30);
        let complete = fs::metadata(path.join(LOG)).unwrap().len();
        append(&path, &bytes[..20]);
        assert_eq!(spending.update(&Flag::new(false)).total.prompt, 30);
        assert_eq!(node(&spending, "worker").scans, 1);
        assert_eq!(node(&spending, "worker").tails, 2);
        fs::OpenOptions::new()
            .write(true)
            .open(path.join(LOG))
            .unwrap()
            .set_len(complete)
            .unwrap();
        assert_eq!(spending.update(&Flag::new(false)).total.prompt, 30);
        assert_eq!(node(&spending, "worker").scans, 2);
    }

    #[test]
    fn missing_and_unreadable_logs_preserve_known_usage_as_a_floor_then_recover() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = start(&root);
        let path = child(&mut parent, "worker");
        drop(live(&path, 10, Some(0.5), None));
        let mut spending = Spending::new(&root);
        assert_eq!(spending.update(&Flag::new(false)).total.cost_usd, 0.5);
        let bytes = fs::read(path.join(LOG)).unwrap();
        fs::remove_file(path.join(LOG)).unwrap();
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.cost().as_deref(), Some("≥ $0.50"));
        assert!(!snapshot.total.complete);
        file::create_file(&path.join(LOG), &bytes).unwrap();
        assert!(spending.update(&Flag::new(false)).total.complete);
        fs::set_permissions(path.join(LOG), fs::Permissions::from_mode(0o644)).unwrap();
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.prompt, 10);
        assert_eq!(snapshot.total.cost().as_deref(), Some("≥ $0.50"));
        assert!(!snapshot.total.complete);
        fs::set_permissions(path.join(LOG), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(spending.update(&Flag::new(false)).total.complete);
    }

    #[test]
    fn a_missing_parent_log_does_not_hide_readable_historical_grandchildren() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = start(&root);
        let path = child(&mut parent, "missing");
        let _deep = live(&path.join("agents/deep"), 10, Some(0.5), None);
        let mut spending = Spending::new(&root);
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.prompt, 10);
        assert_eq!(snapshot.total.cost().as_deref(), Some("≥ $0.50"));
        assert!(!snapshot.total.complete);
        assert_eq!(snapshot.agents.len(), 2);
        assert!(!snapshot.agents[0].busy);
        assert!(snapshot.agents[1].busy);
    }

    #[test]
    fn replacement_and_truncation_replace_the_fold_instead_of_adding_it() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = start(&root);
        let path = child(&mut parent, "worker");
        drop(live(&path, 10, Some(0.25), None));
        let original = fs::read(path.join(LOG)).unwrap();
        let prefix = original
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|last| {
                original[..last]
                    .iter()
                    .rposition(|byte| *byte == b'\n')
                    .unwrap()
                    + 1
            })
            .unwrap();
        let mut spending = Spending::new(&root);
        assert_eq!(spending.update(&Flag::new(false)).total.prompt, 10);
        fs::write(path.join(LOG), &original[..prefix]).unwrap();
        assert_eq!(spending.update(&Flag::new(false)).total.prompt, 0);
        append(&path, &line(attempt(20, Some(0.5), None)));
        assert_eq!(spending.update(&Flag::new(false)).total.prompt, 20);
        let replacement = tmp.path().join("replacement");
        drop(live(&replacement, 30, Some(0.75), None));
        fs::rename(replacement.join(LOG), path.join(LOG)).unwrap();
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.prompt, 30);
        assert_eq!(snapshot.total.cost_usd, 0.75);
        assert_eq!(node(&spending, "worker").scans, 3);
    }

    #[test]
    fn same_length_edits_and_a_regrown_checkpoint_gap_force_a_rescan() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = start(&root);
        let path = child(&mut parent, "worker");
        drop(live(&path, 10, Some(0.25), None));
        let original = fs::read_to_string(path.join(LOG)).unwrap();
        let mut spending = Spending::new(&root);
        assert_eq!(spending.update(&Flag::new(false)).total.prompt, 10);
        let edited = original.replace("\"prompt_tokens\":10", "\"prompt_tokens\":20");
        assert_eq!(edited.len(), original.len());
        fs::write(path.join(LOG), &edited).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(path.join(LOG))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        assert_eq!(spending.update(&Flag::new(false)).total.prompt, 20);
        let regrown = edited.replace("\"prompt_tokens\":20", "\"prompt_tokens\":300");
        assert_ne!(
            &edited.as_bytes()[edited.len() - CHECKPOINT_BYTES..],
            &regrown.as_bytes()[edited.len() - CHECKPOINT_BYTES..edited.len()]
        );
        fs::write(path.join(LOG), regrown).unwrap();
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.prompt, 300);
        assert_eq!(snapshot.total.cost_usd, 0.25);
        assert_eq!(node(&spending, "worker").scans, 3);
        assert_eq!(node(&spending, "worker").tails, 0);
    }

    #[test]
    fn an_invalid_tail_batch_cannot_advance_past_unfolded_usage() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = start(&root);
        let path = child(&mut parent, "worker");
        drop(live(&path, 10, Some(0.25), None));
        let original = fs::read(path.join(LOG)).unwrap();
        let mut spending = Spending::new(&root);
        assert_eq!(spending.update(&Flag::new(false)).total.prompt, 10);
        let Record::Attempt(mut invalid) = attempt(20, Some(0.5), None) else {
            unreachable!()
        };
        invalid.attempt = 0;
        append(&path, &line(Record::Attempt(invalid)));
        let snapshot = spending.update(&Flag::new(false));
        assert!(!snapshot.total.complete && snapshot.total.unpriced);
        assert_eq!(snapshot.total.prompt, 10);
        assert!(!spending.update(&Flag::new(false)).total.complete);
        append(&path, &line(attempt(30, Some(0.75), None)));
        let snapshot = spending.update(&Flag::new(false));
        assert!(!snapshot.total.complete, "the bad line must still be found");
        assert_eq!(snapshot.total.prompt, 10);
        assert_eq!(node(&spending, "worker").scans, 2);
        let repaired = [original, line(attempt(30, Some(0.75), None))].concat();
        fs::write(path.join(LOG), repaired).unwrap();
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.prompt, 40);
        assert!(snapshot.total.complete);
    }

    #[test]
    fn directory_aliases_and_cycles_never_count_a_log_twice() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = live(&root, 900, Some(90.0), None);
        let mut container = start(&tmp.path().join("container"));
        let _worker = live(&tmp.path().join("worker"), 10, Some(0.25), None);
        symlink(tmp.path(), root.join("agents")).unwrap();
        symlink(tmp.path(), container.journal.dir.path().join("agents")).unwrap();
        child(&mut parent, "root");
        child(&mut parent, "worker");
        child(&mut parent, "container");
        child(&mut container, "worker");
        let mut spending = Spending::new(&root);
        for _ in 0..2 {
            let snapshot = spending.update(&Flag::new(false));
            assert_eq!(snapshot.total.prompt, 10);
            assert_eq!(snapshot.total.cost_usd, 0.25);
            assert!(snapshot.total.complete);
            assert_eq!(
                snapshot
                    .agents
                    .iter()
                    .map(|agent| agent.name.as_str())
                    .collect::<Vec<_>>(),
                ["container", "worker"]
            );
        }
        assert!(spending.nodes.len() < NODE_LIMIT);
        // The first path disappears, but a recorded alias still reaches the
        // same log. Its live usage must replace, not add to, the stale floor.
        let saved = tmp.path().join("saved");
        file::create_dir(&saved).unwrap();
        fs::rename(tmp.path().join("worker"), saved.join("worker")).unwrap();
        fs::remove_file(container.journal.dir.path().join("agents")).unwrap();
        symlink(&saved, container.journal.dir.path().join("agents")).unwrap();
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.prompt, 10);
        assert_eq!(snapshot.total.cost_usd, 0.25);
        assert!(!snapshot.total.complete && snapshot.total.unpriced);
    }

    #[test]
    fn node_depth_and_directory_entry_bounds_are_explicit_and_incomplete() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("wide");
        let mut parent = start(&root);
        for index in 0..NODE_LIMIT {
            child(&mut parent, &format!("n{index:03}"));
        }
        let mut spending = Spending::new(&root);
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(spending.nodes.len(), NODE_LIMIT);
        assert_eq!(snapshot.agents.len(), NODE_LIMIT - 1);
        assert!(spending.limited);
        assert!(!snapshot.total.complete && snapshot.total.unpriced);

        let root = tmp.path().join("deep");
        let mut parent = start(&root);
        for _ in 0..=DEPTH_LIMIT {
            let path = child(&mut parent, "next");
            parent = live(&path, 1, Some(0.25), None);
        }
        let mut spending = Spending::new(&root);
        let snapshot = spending.update(&Flag::new(false));
        assert_eq!(snapshot.total.prompt, DEPTH_LIMIT as u64);
        assert_eq!(snapshot.agents.len(), DEPTH_LIMIT);
        assert!(spending.limited);
        assert!(!snapshot.total.complete && snapshot.total.unpriced);

        let root = tmp.path().join("directory");
        let _parent = start(&root);
        file::create_dir(&root.join("agents")).unwrap();
        for index in 0..=DIRECTORY_LIMIT {
            file::create_file(&root.join("agents").join(format!("file-{index}")), b"").unwrap();
        }
        let mut spending = Spending::new(&root);
        let snapshot = spending.update(&Flag::new(false));
        assert!(snapshot.agents.is_empty());
        assert!(spending.limited);
        assert!(!snapshot.total.complete && snapshot.total.unpriced);
    }

    #[test]
    fn overlong_logs_are_not_read_and_aggregate_overflow_is_not_complete() {
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        let mut parent = start(&root);
        let path = child(&mut parent, "worker");
        drop(live(&path, 10, Some(0.25), None));
        fs::OpenOptions::new()
            .write(true)
            .open(path.join(LOG))
            .unwrap()
            .set_len(HISTORY_LIMIT as u64 + 1)
            .unwrap();
        let mut spending = Spending::new(&root);
        let snapshot = spending.update(&Flag::new(false));
        assert!(!snapshot.total.complete && snapshot.total.unpriced);
        assert_eq!(node(&spending, "worker").scans, 0);
        let mut total = UsageTotal {
            prompt: u64::MAX,
            ..UsageTotal::default()
        };
        merge(
            &mut total,
            &UsageTotal {
                prompt: 1,
                ..UsageTotal::default()
            },
        );
        assert!(!total.complete);
    }
}
