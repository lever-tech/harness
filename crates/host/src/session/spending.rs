//! Bounded descendant presentation from the existing resident owners. This
//! cache retains totals, not journals, a second History, or a transcript fold.
//! Missing owners preserve known lower bounds and make the result incomplete.
use crate::cancel::{self, Flag};
use lh_core::{error::Result, projection::Facts, usage::UsageTotal};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const NODES: usize = 256;
const DEPTH: usize = 16;
const DIRECTORY: usize = 1024;
const QUERIES: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    pub name: String,
    pub path: PathBuf,
    /// Unknown is never represented as idle.
    pub busy: Option<bool>,
    pub status: Option<lh_core::status::Status>,
    pub activity: Option<&'static str>,
    /// When the newest turn began, as its record's wall clock timed it.
    pub started_ms: Option<u64>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    /// Descendants only; the root's own inference/warming are in head.
    pub total: UsageTotal,
    pub agents: Vec<Agent>,
    /// More never-attempted nodes remain in this discovery pass.
    pub more: bool,
}
pub struct Spending {
    nodes: Vec<Node>,
    cursor: usize,
    limited: bool,
}
struct Node {
    parts: Vec<String>,
    path: PathBuf,
    walked: bool,
    directory: Option<(u64, u64, i64, i64, i64, i64)>,
    attempted: bool,
    available: bool,
    cache: Option<Known>,
}
struct Known {
    identity: Identity,
    usage: UsageTotal,
    busy: bool,
    started_ms: Option<u64>,
    status: Option<lh_core::status::Status>,
}
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Identity {
    File(u64, u64),
    Path(PathBuf),
}
impl Node {
    fn new(parts: Vec<String>, path: PathBuf) -> Self {
        Self {
            parts,
            path,
            walked: false,
            directory: None,
            attempted: false,
            available: false,
            cache: None,
        }
    }
}
impl Spending {
    pub fn new(root: &Path) -> Self {
        Self {
            nodes: vec![Node::new(Vec::new(), root.to_owned())],
            cursor: 1,
            limited: false,
        }
    }
    /// At most eight bounded owner queries, 256 retained nodes, 16 levels and
    /// 1,024 directory entries per visited node. Directory stamps avoid repeat
    /// discovery; ordinary status changes refresh owner facts, not log bodies.
    pub fn update(
        &mut self,
        flag: &Flag,
        mut read: impl FnMut(&[String]) -> Result<Facts>,
    ) -> Snapshot {
        let mut visited = BTreeSet::new();
        for query in 0..QUERIES {
            if cancel::check(flag).is_err() || (query > 0 && self.nodes.len() == 1) {
                break;
            }
            let next = if query == 0 {
                0
            } else {
                if self.cursor >= self.nodes.len() {
                    self.cursor = 1;
                }
                let next = self.cursor;
                self.cursor += 1;
                next
            };
            if !visited.insert(next) {
                break;
            }
            let node = &mut self.nodes[next];
            node.attempted = true;
            node.available = false;
            let mut children = Vec::new();
            if let Ok(facts) = read(&node.parts) {
                if facts.children > facts.child_names.len() as u64 {
                    self.limited = true;
                }
                children = facts.child_names;
                let identity = fs::metadata(node.path.join(super::LOG))
                    .map(|m| Identity::File(m.dev(), m.ino()))
                    .unwrap_or_else(|_| Identity::Path(node.path.clone()));
                let mut usage = facts.usage;
                merge(&mut usage, &facts.warming);
                node.cache = Some(Known {
                    identity,
                    usage,
                    busy: facts.run.is_some(),
                    started_ms: facts.started_ms,
                    status: facts.status,
                });
                node.available = true;
            }
            for name in children {
                self.child(next, name);
            }
            self.walk(next);
        }
        let more = self.nodes.iter().any(|node| !node.attempted);
        let mut total = UsageTotal::default();
        if more || self.limited || cancel::check(flag).is_err() {
            unknown(&mut total);
        }
        // Prefer a readable alias over an unavailable stale floor. Exclude the
        // root identity even if a descendant path aliases that exact log.
        let mut known = BTreeMap::new();
        let root = self.nodes[0]
            .cache
            .as_ref()
            .map(|cache| cache.identity.clone());
        let mut agents = Vec::new();
        for node in &self.nodes {
            if !node.available {
                unknown(&mut total);
            }
            if node.parts.is_empty() {
                continue;
            }
            if let Some(cache) = &node.cache
                && Some(&cache.identity) != root.as_ref()
            {
                let entry = known
                    .entry(cache.identity.clone())
                    .or_insert((false, &cache.usage));
                if node.available || !entry.0 {
                    *entry = (node.available, &cache.usage);
                }
            }
            let busy = node
                .cache
                .as_ref()
                .filter(|_| node.available)
                .map(|cache| cache.busy);
            let activity = match busy {
                None => Some("unavailable"),
                Some(false) => None,
                Some(true) => node
                    .cache
                    .as_ref()
                    .and_then(|cache| cache.status.as_ref())
                    .map(|status| status.phase.label()),
            };
            agents.push(Agent {
                name: node.parts.join("/"),
                path: node.path.clone(),
                busy,
                status: node
                    .cache
                    .as_ref()
                    .filter(|_| node.available)
                    .and_then(|cache| cache.status.clone()),
                activity,
                started_ms: node
                    .cache
                    .as_ref()
                    .filter(|_| node.available)
                    .and_then(|c| c.started_ms),
            });
        }
        for (_, usage) in known.values() {
            merge(&mut total, usage);
        }
        agents.sort_by(|a, b| a.name.cmp(&b.name));
        Snapshot {
            total,
            agents,
            more,
        }
    }
    fn child(&mut self, parent: usize, name: String) {
        if !lh_core::conversation::child_named(&name) {
            self.limited = true;
            return;
        }
        let path = self.nodes[parent].path.join("agents").join(&name);
        if self.nodes.iter().any(|node| node.path == path) {
            return;
        }
        if self.nodes.len() == NODES || self.nodes[parent].parts.len() == DEPTH {
            self.limited = true;
            return;
        }
        let mut parts = self.nodes[parent].parts.clone();
        parts.push(name);
        self.nodes.push(Node::new(parts, path));
    }
    fn walk(&mut self, parent: usize) {
        let dir = self.nodes[parent].path.join("agents");
        let stamp = fs::metadata(&dir).ok().map(|m| {
            (
                m.dev(),
                m.ino(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        });
        let node = &mut self.nodes[parent];
        if node.walked && node.directory == stamp {
            return;
        }
        node.walked = true;
        node.directory = stamp;
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => {
                self.limited = true;
                return;
            }
        };
        for (index, entry) in entries.enumerate() {
            if index == DIRECTORY {
                self.limited = true;
                break;
            }
            let Ok(entry) = entry else {
                self.limited = true;
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                self.limited = true;
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                self.limited = true;
                continue;
            };
            if !lh_core::conversation::child_named(&name) {
                self.limited = true;
                continue;
            }
            self.child(parent, name);
        }
    }
}
fn unknown(total: &mut UsageTotal) {
    total.complete = false;
    total.unpriced = true;
}
fn merge(total: &mut UsageTotal, other: &UsageTotal) {
    total.spent(other);
    total.complete &= other.complete;
    for (sum, n) in [
        (&mut total.prompt, other.prompt),
        (&mut total.completion, other.completion),
        (&mut total.cached, other.cached),
        (&mut total.cache_write, other.cache_write),
        (&mut total.cache_write_1h, other.cache_write_1h),
        (&mut total.reasoning, other.reasoning),
    ] {
        match sum.checked_add(n) {
            Some(n) => *sum = n,
            None => total.complete = false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::{error::Error, record::Header};
    fn facts(cost: f64, warm: f64) -> Facts {
        Facts {
            end: 20_000_000,
            durable: 20_000_000,
            revision: [1, 0],
            records: 100,
            messages: 51,
            used_mcp: false,
            used_agent: false,
            prompts: 25,
            header: Some(Header {
                shell: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
                created_ms: 0,
            }),
            settings: None,
            usage: UsageTotal {
                cost_usd: cost,
                priced: true,
                ..UsageTotal::default()
            },
            warming: UsageTotal {
                cost_usd: warm,
                priced: true,
                ..UsageTotal::default()
            },
            warm_requests: 1,
            turns: 25,
            open: false,
            started_ms: None,
            ended: None,
            children: 0,
            child_names: Vec::new(),
            completed: None,
            run: None,
            endpoint: None,
            status: None,
            last_assistant: None,
        }
    }
    fn child(root: &Path, name: &str) {
        let path = root.join("agents").join(name);
        fs::create_dir_all(&path).unwrap();
        // Not JSON. Reading this as a journal must fail: the expected totals
        // come exclusively from independently supplied literal owner facts.
        fs::write(path.join(super::super::LOG), b"not a journal").unwrap();
    }
    #[test]
    fn only_owner_totals_count_and_a_failure_preserves_the_known_floor() {
        let dir = lh_testkit::tempdir();
        child(dir.path(), "a");
        let flag = Flag::new(false);
        let mut cache = Spending::new(dir.path());
        let snapshot = cache.update(&flag, |parts| {
            Ok(if parts.is_empty() {
                facts(100., 50.)
            } else {
                facts(2., 3.)
            })
        });
        assert_eq!(
            snapshot.total.cost_usd, 5.,
            "root excluded; warming counted once"
        );
        assert!(snapshot.total.complete && !snapshot.total.unpriced && !snapshot.more);
        let snapshot = cache.update(&flag, |parts| {
            if parts.is_empty() {
                Ok(facts(200., 80.))
            } else {
                Err(Error::new("ProjectionUnavailable"))
            }
        });
        assert_eq!(snapshot.total.cost_usd, 5.);
        assert!(!snapshot.total.complete && snapshot.total.unpriced);
        assert_eq!(snapshot.agents[0].busy, None, "missing is not idle");
        let snapshot = cache.update(&flag, |_| Ok(facts(4., 6.)));
        assert_eq!(
            snapshot.total.cost_usd, 10.,
            "replace snapshots, never add them"
        );
    }
    #[test]
    fn progressive_discovery_has_a_literal_per_step_query_bound() {
        let dir = lh_testkit::tempdir();
        for n in 0..20 {
            child(dir.path(), &format!("c{n}"));
        }
        let mut cache = Spending::new(dir.path());
        let mut complete = false;
        for _ in 0..4 {
            let mut queried = 0;
            let snapshot = cache.update(&Flag::new(false), |_| {
                queried += 1;
                Ok(facts(1., 0.))
            });
            assert!(queried <= 8);
            if !snapshot.more {
                complete = true;
                assert_eq!(snapshot.total.cost_usd, 20.);
                break;
            }
            assert!(snapshot.total.unpriced);
        }
        assert!(complete);
        child(dir.path(), "later");
        let snapshot = cache.update(&Flag::new(false), |_| Ok(facts(1., 0.)));
        assert_eq!(
            snapshot.agents.len(),
            21,
            "directory-only creation is discovered"
        );
    }
    #[test]
    fn owner_roster_children_are_not_silently_lost_before_directory_discovery() {
        let dir = lh_testkit::tempdir();
        let mut cache = Spending::new(dir.path());
        let snapshot = cache.update(&Flag::new(false), |parts| {
            if !parts.is_empty() {
                return Err(Error::new("ProjectionUnavailable"));
            }
            let mut root = facts(1., 0.);
            root.children = 1;
            root.child_names.push("not-on-disk-yet".into());
            Ok(root)
        });
        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].busy, None);
        assert!(!snapshot.total.complete && snapshot.total.unpriced);
    }
    #[test]
    fn aliases_are_counted_once_and_root_alias_is_not_child_spend() {
        let dir = lh_testkit::tempdir();
        fs::write(dir.path().join(super::super::LOG), b"root").unwrap();
        child(dir.path(), "a");
        child(dir.path(), "b");
        child(dir.path(), "root_alias");
        let a = dir.path().join("agents/a").join(super::super::LOG);
        let b = dir.path().join("agents/b").join(super::super::LOG);
        fs::remove_file(&b).unwrap();
        fs::hard_link(&a, &b).unwrap();
        let alias = dir.path().join("agents/root_alias").join(super::super::LOG);
        fs::remove_file(&alias).unwrap();
        fs::hard_link(dir.path().join(super::super::LOG), alias).unwrap();
        let mut cache = Spending::new(dir.path());
        let snapshot = cache.update(&Flag::new(false), |_| Ok(facts(2., 3.)));
        assert_eq!(snapshot.total.cost_usd, 5.);
    }
}
