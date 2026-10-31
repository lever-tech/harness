//! Frozen complete-line cutoffs, physical deduplication, and revalidation.
use crate::{
    BATCH_BYTES, DEPTH, Error, FILE_BYTES, LOGS, MANIFEST_BYTES, RECORD_BYTES, RECORDS,
    REPORT_BYTES, ROOTS, ROWS, Result, analyze, fs, hash, recipe,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use lh_host::session::LOG;
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Options {
    pub large_output_bytes: u64,
    pub repeat_count: usize,
    pub file_bytes: usize,
    pub batch_bytes: usize,
    pub record_bytes: usize,
    pub records: usize,
    pub logs: usize,
    pub roots: usize,
    pub depth: usize,
    pub directory_entries: usize,
    pub report_rows: usize,
    pub manifest_bytes: usize,
    pub report_bytes: usize,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            large_output_bytes: 1024 * 1024,
            repeat_count: 2,
            file_bytes: FILE_BYTES,
            batch_bytes: BATCH_BYTES,
            record_bytes: RECORD_BYTES,
            records: RECORDS,
            logs: LOGS,
            roots: ROOTS,
            depth: DEPTH,
            directory_entries: crate::ENTRIES,
            report_rows: ROWS,
            manifest_bytes: MANIFEST_BYTES,
            report_bytes: REPORT_BYTES,
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub path: PathBuf,
    pub device: u64,
    pub inode: u64,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Frozen {
    pub id: usize,
    pub sources: Vec<Source>,
    pub version: u64,
    pub cutoff_bytes: usize,
    pub cutoff_lines: usize,
    pub prefix_sha256: String,
    pub observed_bytes: usize,
    pub observed_complete_lines: usize,
    pub partial_tail_bytes: usize,
    pub explicit_boundary: bool,
    pub collected_at_ms: u64,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub id: usize,
    pub log: usize,
    pub logs: Vec<usize>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    pub root: usize,
    pub parent: usize,
    pub child: usize,
    /// Private collection evidence, independent of relocatable locators.
    pub name: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Discovery {
    pub root: usize,
    pub parent: usize,
    pub code: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: u32,
    pub recipe_sha256: String,
    pub options: Options,
    pub collection_started_ms: u64,
    pub collection_finished_ms: u64,
    pub logs: Vec<Frozen>,
    pub selections: Vec<Selection>,
    pub edges: Vec<Edge>,
    pub incomplete_discovery: Vec<Discovery>,
}
fn clock() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|t| u64::try_from(t.as_millis()).ok())
        .ok_or(Error::new("CollectionClock"))
}
fn identity(file: &File) -> Result<(u64, u64)> {
    let m = file.metadata().map_err(|_| Error::new("FileMetadata"))?;
    if !m.is_file() {
        return Err(Error::new("NotRegularFile"));
    }
    Ok((m.dev(), m.ino()))
}
fn read_n(file: &mut File, n: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(n as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::new("FileRead"))?;
    if bytes.len() != n {
        return Err(Error::new("PrefixChanged"));
    }
    Ok(bytes)
}
fn capture(file: &mut File, path: PathBuf, boundary: Option<usize>, id: usize) -> Result<Frozen> {
    let (device, inode) = identity(file)?;
    let size = file
        .metadata()
        .map_err(|_| Error::new("FileMetadata"))?
        .len();
    if size > FILE_BYTES as u64 {
        return Err(Error::new("FileLimit"));
    }
    let bytes = read_n(file, size as usize)?;
    let complete = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let mut cutoffs = Vec::new();
    let mut start = 0;
    for (i, b) in bytes.iter().enumerate() {
        if i + 1 - start > RECORD_BYTES {
            return Err(Error::new("RecordLimit"));
        }
        if *b == b'\n' {
            cutoffs.push(i + 1);
            if cutoffs.len() > RECORDS {
                return Err(Error::new("RecordCountLimit"));
            }
            start = i + 1;
        }
    }
    let lines = boundary.unwrap_or(cutoffs.len());
    if lines == 0 || lines > cutoffs.len() {
        return Err(Error::new("IncompleteBoundary"));
    }
    let cutoff = cutoffs[lines - 1];
    let first = bytes[..cutoff]
        .split(|b| *b == b'\n')
        .next()
        .unwrap_or_default();
    let version = analyze::header(first).map_err(|e| e.at(id, 1))?;
    Ok(Frozen {
        id,
        sources: vec![Source {
            path,
            device,
            inode,
        }],
        version,
        cutoff_bytes: cutoff,
        cutoff_lines: lines,
        prefix_sha256: hash(&bytes[..cutoff]),
        observed_bytes: bytes.len(),
        observed_complete_lines: cutoffs.len(),
        partial_tail_bytes: bytes.len() - complete,
        explicit_boundary: boundary.is_some(),
        collected_at_ms: clock()?,
    })
}
struct Collector {
    manifest: Manifest,
    identities: BTreeMap<(u64, u64), usize>,
    boundaries: BTreeMap<(u64, u64), usize>,
    used_boundaries: BTreeSet<(u64, u64)>,
    entries: fs::Lookup,
    bytes: usize,
}
impl Collector {
    fn warning(&mut self, root: usize, parent: usize, code: &str) -> Result<()> {
        if self.manifest.incomplete_discovery.len() == crate::ENTRIES {
            return Err(Error::new("DiscoveryLimit"));
        }
        self.manifest.incomplete_discovery.push(Discovery {
            root,
            parent,
            code: code.to_owned(),
        });
        Ok(())
    }
    fn visit(
        &mut self,
        dir: fs::Dir,
        path: PathBuf,
        root: usize,
        parent: Option<usize>,
        depth: usize,
        seen: &mut BTreeSet<usize>,
    ) -> Result<usize> {
        let mut file = dir
            .file(OsStr::new(LOG))
            .map_err(|_| Error::new("LogOpen"))?;
        let key = identity(&file)?;
        let boundary = self.boundaries.get(&key).copied();
        if boundary.is_some() {
            self.used_boundaries.insert(key);
        }
        let source = path.join(LOG);
        let id = if let Some(id) = self.identities.get(&key).copied() {
            let frozen = &mut self.manifest.logs[id];
            if !frozen.sources.iter().any(|s| s.path == source) {
                frozen.sources.push(Source {
                    path: source,
                    device: key.0,
                    inode: key.1,
                });
            }
            id
        } else {
            let id = self.manifest.logs.len();
            if id == LOGS {
                return Err(Error::new("LogCountLimit"));
            }
            let frozen = capture(&mut file, source, boundary, id)?;
            self.bytes += frozen.observed_bytes;
            if self.bytes > BATCH_BYTES {
                return Err(Error::new("BatchLimit"));
            }
            self.manifest.logs.push(frozen);
            self.identities.insert(key, id);
            id
        };
        if let Some(parent) = parent {
            self.manifest.edges.push(Edge {
                root,
                parent,
                child: id,
                name: path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or(Error::new("InvalidPath"))?
                    .into(),
            });
        }
        if !seen.insert(id) {
            return Ok(id);
        }
        self.manifest.selections[root].logs.push(id);
        let agents = match dir.child(OsStr::new("agents")) {
            Ok(agents) => agents,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(id),
            Err(_) => {
                self.warning(root, id, "agents_unavailable")?;
                return Ok(id);
            }
        };
        let names = self.entries.list(&agents)?.to_vec();
        if depth >= DEPTH && !names.is_empty() {
            self.warning(root, id, "depth_limit")?;
            return Ok(id);
        }
        for name in names {
            let child = match agents.child(&name) {
                Ok(dir) => dir,
                Err(_) => {
                    self.warning(root, id, "child_unavailable")?;
                    continue;
                }
            };
            // Do not follow Child records, artifact names or other references.
            if child.file(OsStr::new(LOG)).is_err() {
                self.warning(root, id, "child_log_unavailable")?;
                continue;
            }
            self.visit(
                child,
                path.join("agents").join(name),
                root,
                Some(id),
                depth + 1,
                seen,
            )?;
        }
        Ok(id)
    }
}
pub fn collect(
    root: Option<PathBuf>,
    inputs: &[String],
    lines: &[(String, usize)],
) -> Result<Manifest> {
    if inputs.is_empty() || inputs.len() > ROOTS || lines.len() > LOGS {
        return Err(Error::new("SelectionLimit"));
    }
    // Explicit paths work without HOME or an existing sessions root.
    let root = match root {
        Some(root) => fs::absolute(&root)?,
        None => lh_host::config::Paths::discover()
            .map(|p| p.sessions)
            .ok()
            .or_else(|| {
                fs::state_root(
                    std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
                    std::env::var_os("HOME").map(PathBuf::from),
                )
                .ok()
            })
            .unwrap_or_default(),
    };
    let mut collector = Collector {
        manifest: Manifest {
            schema: 1,
            recipe_sha256: recipe(),
            options: Options::default(),
            collection_started_ms: clock()?,
            collection_finished_ms: 0,
            logs: Vec::new(),
            selections: Vec::new(),
            edges: Vec::new(),
            incomplete_discovery: Vec::new(),
        },
        identities: BTreeMap::new(),
        boundaries: BTreeMap::new(),
        used_boundaries: BTreeSet::new(),
        entries: fs::budget(),
        bytes: 0,
    };
    for (input, n) in lines {
        if !(1..=RECORDS).contains(n) {
            return Err(Error::new("InvalidBoundary"));
        }
        let path = fs::resolve(&root, input, &mut collector.entries)?;
        let file = fs::Dir::open(&path)?
            .file(OsStr::new(LOG))
            .map_err(|_| Error::new("LogOpen"))?;
        let key = identity(&file)?;
        if collector
            .boundaries
            .insert(key, *n)
            .is_some_and(|old| old != *n)
        {
            return Err(Error::new("ConflictingBoundary"));
        }
    }
    for (id, input) in inputs.iter().enumerate() {
        let path = fs::resolve(&root, input, &mut collector.entries)?;
        let dir = fs::Dir::open(&path)?;
        collector.manifest.selections.push(Selection {
            id,
            log: 0,
            logs: Vec::new(),
        });
        let log = collector.visit(dir, path, id, None, 0, &mut BTreeSet::new())?;
        collector.manifest.selections[id].log = log;
        collector.manifest.selections[id].logs.sort_unstable();
    }
    if collector.used_boundaries.len() != collector.boundaries.len() {
        return Err(Error::new("UnusedBoundary"));
    }
    // A replacement during collection is not silently accepted, even if its
    // prefix happens to match. Append-only growth after a cutoff is allowed.
    let mut verification = VerifyPass::default();
    for frozen in &collector.manifest.logs {
        verification.verify(frozen, true)?;
    }
    collector.manifest.collection_finished_ms = clock()?;
    Ok(collector.manifest)
}
fn check_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn validate(m: &Manifest) -> Result<()> {
    if m.schema != 1 || m.recipe_sha256 != recipe() || m.options != Options::default() {
        return Err(Error::new("RecipeOrOptionsMismatch"));
    }
    if m.logs.is_empty()
        || m.logs.len() > LOGS
        || m.selections.is_empty()
        || m.selections.len() > ROOTS
        || m.edges.len() > ROWS
        || m.incomplete_discovery.len() > crate::ENTRIES
    {
        return Err(Error::new("ManifestLimit"));
    }
    let mut bytes = 0;
    let mut paths = BTreeSet::new();
    for (id, log) in m.logs.iter().enumerate() {
        if id != log.id
            || log.version != lh_host::session::VERSION
            || log.sources.is_empty()
            || log.sources.len() > crate::ENTRIES
            || log.cutoff_bytes == 0
            || log.cutoff_bytes > log.observed_bytes
            || log.observed_bytes > FILE_BYTES
            || log.cutoff_lines == 0
            || log.cutoff_lines > log.observed_complete_lines
            || log.observed_complete_lines > RECORDS
            || !check_digest(&log.prefix_sha256)
            || log.partial_tail_bytes > RECORD_BYTES
            || log.partial_tail_bytes > log.observed_bytes
        {
            return Err(Error::new("InvalidManifest"));
        }
        bytes += log.observed_bytes;
        if bytes > BATCH_BYTES {
            return Err(Error::new("BatchLimit"));
        }
        for source in &log.sources {
            if !source.path.is_absolute() || !paths.insert(&source.path) {
                return Err(Error::new("InvalidManifest"));
            }
        }
    }
    let valid_log = |id: usize| id < m.logs.len();
    let mut covered = BTreeSet::new();
    for (id, root) in m.selections.iter().enumerate() {
        let unique: BTreeSet<_> = root.logs.iter().copied().collect();
        if root.id != id
            || !valid_log(root.log)
            || !unique.contains(&root.log)
            || unique.len() != root.logs.len()
            || unique.iter().any(|i| !valid_log(*i))
        {
            return Err(Error::new("InvalidManifest"));
        }
        covered.extend(unique);
    }
    if covered.len() != m.logs.len() {
        return Err(Error::new("InvalidManifest"));
    }
    for edge in &m.edges {
        if edge.root >= m.selections.len()
            || !valid_log(edge.parent)
            || !valid_log(edge.child)
            || !m.selections[edge.root].logs.contains(&edge.parent)
            || !m.selections[edge.root].logs.contains(&edge.child)
            || edge.name.is_empty()
            || edge.name.len() > 255
            || matches!(edge.name.as_str(), "." | "..")
            || edge.name.contains(['/', '\0'])
        {
            return Err(Error::new("InvalidManifest"));
        }
    }
    for warning in &m.incomplete_discovery {
        if warning.root >= m.selections.len()
            || !valid_log(warning.parent)
            || !matches!(
                warning.code.as_str(),
                "agents_unavailable"
                    | "child_unavailable"
                    | "child_log_unavailable"
                    | "depth_limit"
            )
        {
            return Err(Error::new("InvalidManifest"));
        }
    }
    Ok(())
}
type Identity = (u64, u64);
type PrefixKey = (Identity, usize, String);

/// One verification pass hashes each current physical prefix once. Every
/// locator is still reopened and checked, and copied physical files hash
/// separately. The pass also retains the source-directory bindings.
#[derive(Default)]
pub(super) struct VerifyPass {
    checked: BTreeSet<PrefixKey>,
    directories: BTreeMap<Identity, fs::Dir>,
    pub(super) bytes: usize,
}
struct Verified {
    bytes: Option<Vec<u8>>,
    file: Identity,
    directory: Identity,
}
impl VerifyPass {
    fn prefix(
        &mut self,
        source: &Source,
        frozen: &Frozen,
        enforce_identity: bool,
        keep: bool,
    ) -> Result<Verified> {
        let (dir, mut file) = fs::open_source(&source.path)?;
        let key = identity(&file)?;
        let directory = dir.identity()?;
        if enforce_identity && key != (source.device, source.inode) {
            return Err(Error::new("SourceReplaced"));
        }
        let cache = (key, frozen.cutoff_bytes, frozen.prefix_sha256.clone());
        let bytes = if keep || !self.checked.contains(&cache) {
            self.bytes = self
                .bytes
                .checked_add(frozen.cutoff_bytes)
                .filter(|bytes| *bytes <= BATCH_BYTES)
                .ok_or(Error::new("VerificationByteLimit"))?;
            let bytes = read_n(&mut file, frozen.cutoff_bytes)?;
            if bytes.last() != Some(&b'\n') || hash(&bytes) != frozen.prefix_sha256 {
                return Err(Error::new("PrefixChanged"));
            }
            self.checked.insert(cache);
            keep.then_some(bytes)
        } else {
            None
        };
        // Identity-only reopen catches replacement without hashing aliases
        // again. A fresh final pass still checks same-inode prefix rewrites.
        let (again_dir, again) = fs::open_source(&source.path)?;
        if identity(&again)? != key || again_dir.identity()? != directory {
            return Err(Error::new("SourceReplaced"));
        }
        if !self.directories.contains_key(&directory) && self.directories.len() == LOGS {
            return Err(Error::new("SourceDirectoryLimit"));
        }
        self.directories.entry(directory).or_insert(dir);
        Ok(Verified {
            bytes,
            file: key,
            directory,
        })
    }
    pub(super) fn verify(&mut self, frozen: &Frozen, enforce_identity: bool) -> Result<()> {
        for source in &frozen.sources {
            self.prefix(source, frozen, enforce_identity, false)?;
        }
        Ok(())
    }
    fn restart(&mut self) {
        self.checked.clear();
        self.bytes = 0;
    }
}
#[cfg(test)]
pub(super) fn verify(frozen: &Frozen, enforce_identity: bool) -> Result<()> {
    VerifyPass::default().verify(frozen, enforce_identity)
}
pub fn load(path: &Path) -> Result<Manifest> {
    let bytes = fs::read(&mut fs::open_file(path)?, MANIFEST_BYTES)?;
    let manifest = lh_core::json::parse(&bytes).map_err(|_| Error::new("InvalidManifest"))?;
    validate(&manifest)?;
    Ok(manifest)
}
pub fn report(manifest: &Manifest) -> Result<analyze::Report> {
    validate(manifest)?;
    let mut logs = Vec::new();
    let mut rows = 0;
    let mut identities = Vec::new();
    let mut pass = VerifyPass::default();
    for frozen in &manifest.logs {
        for (index, source) in frozen.sources.iter().enumerate() {
            let verified = pass.prefix(source, frozen, false, index == 0)?;
            identities.push((verified.file, verified.directory));
            if let Some(bytes) = verified.bytes {
                let log = analyze::scan(&bytes, frozen)?;
                rows += log.rows();
                if rows > ROWS {
                    return Err(Error::new("ReportRowLimit"));
                }
                logs.push(log);
            }
        }
    }
    // Retain held directories, but hash afresh to detect same-inode writes
    // during analysis. Copies may differ from collection identities, not
    // from this run's opening file AND directory bindings.
    pass.restart();
    for ((frozen, source), expected) in manifest
        .logs
        .iter()
        .flat_map(|log| log.sources.iter().map(move |source| (log, source)))
        .zip(identities)
    {
        let verified = pass.prefix(source, frozen, false, false)?;
        if (verified.file, verified.directory) != expected {
            return Err(Error::new("SourceReplaced"));
        }
    }
    let mut report = analyze::Report::new(manifest, logs)?;
    report.source_directories = pass.directories.into_values().collect();
    Ok(report)
}
struct Limited {
    bytes: Vec<u8>,
    limit: usize,
}
impl Write for Limited {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
pub fn json<T: Serialize>(value: &T, limit: usize) -> Result<Vec<u8>> {
    let mut out = Limited {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer_pretty(&mut out, value)
        .map_err(|_| Error::new("OutputSizeOrEncoding"))?;
    out.write_all(b"\n")
        .map_err(|_| Error::new("OutputSizeOrEncoding"))?;
    Ok(out.bytes)
}
/// The validated destination keeps the same parent and source directory
/// descriptors through creation, even if their pathnames are replaced.
pub struct Destination<'a> {
    parent: fs::Dir,
    name: std::ffi::OsString,
    sessions: &'a [fs::Dir],
}
pub fn validate_output<'a>(
    manifest: &Manifest,
    report: &'a analyze::Report,
    output: &Path,
) -> Result<Destination<'a>> {
    let absolute = fs::absolute(output)?;
    let parent = fs::Dir::open(absolute.parent().ok_or(Error::new("InvalidOutput"))?)?;
    let output = lh_host::file::absolute(&absolute).map_err(|_| Error::new("InvalidOutput"))?;
    for source in manifest.logs.iter().flat_map(|log| &log.sources) {
        let path = lh_host::file::absolute(&source.path).map_err(|_| Error::new("InvalidPath"))?;
        if output.starts_with(path.parent().ok_or(Error::new("InvalidPath"))?) {
            return Err(Error::new("OutputInsideSession"));
        }
    }
    // Use the directories bound to verified reads, not reopened source
    // pathnames which may now identify unrelated empty replacements.
    let sessions = &report.source_directories;
    parent.outside(sessions)?;
    Ok(Destination {
        parent,
        name: absolute
            .file_name()
            .ok_or(Error::new("InvalidOutput"))?
            .into(),
        sessions,
    })
}
pub fn write(
    destination: Destination<'_>,
    manifest: Option<&Manifest>,
    report: &analyze::Report,
) -> Result<()> {
    let manifest = manifest.map(|m| json(m, MANIFEST_BYTES)).transpose()?;
    let machine = json(report, REPORT_BYTES)?;
    let human = report.text();
    if human.len() > REPORT_BYTES {
        return Err(Error::new("ReportSizeLimit"));
    }
    destination.parent.outside(destination.sessions)?;
    let dir = destination.parent.create_child(&destination.name)?;
    dir.outside(destination.sessions)?;
    if let Some(manifest) = manifest {
        dir.write("manifest.json", &manifest)?;
    }
    dir.write("report.json", &machine)?;
    dir.write("report.txt", human.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovery_observations_are_bounded_before_insertion() {
        let mut collector = Collector {
            manifest: Manifest {
                schema: 1,
                recipe_sha256: recipe(),
                options: Options::default(),
                collection_started_ms: 0,
                collection_finished_ms: 0,
                logs: Vec::new(),
                selections: Vec::new(),
                edges: Vec::new(),
                incomplete_discovery: Vec::new(),
            },
            identities: BTreeMap::new(),
            boundaries: BTreeMap::new(),
            used_boundaries: BTreeSet::new(),
            entries: fs::budget(),
            bytes: 0,
        };
        for _ in 0..crate::ENTRIES {
            collector.warning(0, 0, "child_log_unavailable").unwrap();
        }
        assert_eq!(
            collector
                .warning(0, 0, "child_log_unavailable")
                .unwrap_err()
                .code,
            "DiscoveryLimit"
        );
        assert_eq!(
            collector.manifest.incomplete_discovery.len(),
            crate::ENTRIES
        );
    }
}
