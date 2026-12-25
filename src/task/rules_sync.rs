//! Keeps the Golden Rules in every known folder's session file current.
//!
//! A running session reads its Golden Rules from its folder's
//! `.NeuroStrata/active_session.json` on every hook, but the daemon only
//! rewrites that file when the session itself snapshots, claims or updates. A
//! rule corrected elsewhere therefore never reached a session that was already
//! running. One sweep compares the current rules with each known folder's file
//! and rewrites `golden_rules` where they differ; nothing else in the file
//! changes.

use super::session_events::active_session_path;
use super::{
    gate, harness_plugins, registry_project_root, resolve_session_root_dir, session_home_dirs,
    session_root_authorized, session_root_denied, session_start_sections, session_state_is_safe,
    SessionFileLock, Status, SESSION_FILE_LOCK,
};
use crate::traits::{SearchResult, VectorStore};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// How often the daemon checks the session files' Golden Rules.
pub(crate) const RULES_SYNC_INTERVAL: Duration = Duration::from_secs(10);

/// How long one sweep waits for each of a folder's two locks. A busy folder
/// is left for the next sweep rather than holding up the others.
#[cfg(not(test))]
const LOCK_ATTEMPT: Duration = Duration::from_millis(200);
/// Tests share the process-wide session-file lock with every other test, so
/// they wait longer for it than the daemon would. Nothing is held while
/// waiting for it.
#[cfg(test)]
const LOCK_ATTEMPT: Duration = Duration::from_secs(2);
/// The wait for a folder's cross-process lock, which runs while the
/// process-wide lock is held: the daemon's 200 ms in tests too, so a busy
/// folder never holds up other tests' session-file writers for longer.
const FILE_LOCK_ATTEMPT: Duration = Duration::from_millis(200);

/// A slow or hung `git` must not stall the sweep.
const WORKTREE_LIST_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the git commands behind one folder's checks may take in all; a
/// command still running then is killed and the folder is checked again at
/// the next sweep.
const GIT_CHECK_LIMIT: Duration = Duration::from_secs(2);

/// Worktree lists and folder verdicts are kept this long, so a sweep every few
/// seconds does not run `git` for every folder each time. A new worktree is
/// therefore found within this window.
const DISCOVERY_TTL: Duration = Duration::from_secs(60);

/// The plugins refuse a session file larger than this
/// (`WORKING_SET_MAX_ACTIVE_SESSION_BYTES` in plugins/core/index.ts), so the
/// sweep neither reads past it nor writes a file that would cross it.
const SESSION_FILE_MAX_BYTES: usize = 1_048_576;

/// What one sweep did, counted per folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SyncReport {
    pub written: usize,
    pub unchanged: usize,
    pub skipped: usize,
    pub failed: usize,
    /// Of `skipped`, the folders whose lock was busy.
    pub busy: usize,
    pub elapsed: Duration,
}

impl SyncReport {
    fn add(&mut self, other: &SyncReport) {
        self.written += other.written;
        self.unchanged += other.unchanged;
        self.skipped += other.skipped;
        self.failed += other.failed;
        self.busy += other.busy;
    }
}

/// A process-wide map behind a lock.
type Shared<K, V> = LazyLock<Mutex<HashMap<K, V>>>;

/// Folders the daemon wrote a session file to since it started, by namespace
/// exactly as the store spells it: two namespaces that differ only in case
/// are two namespaces, and neither may write the other's rules. An
/// independent checkout with no registry row and no in-progress task is only
/// known this way.
static RECORDED_FOLDERS: Shared<String, BTreeSet<PathBuf>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Remember that `namespace`'s session file lives in `root`, so later sweeps
/// keep its rules current. In memory only; de-duplicated by canonical path.
pub(crate) fn record_session_folder(namespace: &str, root: &Path) {
    let canonical = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut recorded = RECORDED_FOLDERS.lock().unwrap_or_else(|p| p.into_inner());
    recorded
        .entry(namespace.to_string())
        .or_default()
        .insert(canonical);
}

fn recorded_folders(namespace: &str) -> Vec<PathBuf> {
    RECORDED_FOLDERS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(namespace)
        .map(|folders| folders.iter().cloned().collect())
        .unwrap_or_default()
}

fn recorded_namespaces() -> Vec<String> {
    RECORDED_FOLDERS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .keys()
        .cloned()
        .collect()
}

/// Each checkout's last `git worktree list`, with when it was read. One entry
/// per registry root the daemon has seen, kept as the fallback when git fails.
static WORKTREE_LISTS: Shared<PathBuf, (Instant, Vec<PathBuf>)> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The spellings in each store's latest namespace list, grouped by the
/// lowercase name. Each successful listing replaces its store's entry whole,
/// so a spelling whose last row is gone stops counting. Keyed by store, as
/// tests run several stores in one process.
type Spellings = HashMap<String, std::collections::BTreeSet<String>>;
static STORE_SPELLINGS: LazyLock<Mutex<HashMap<usize, Spellings>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn store_key(store: &Arc<dyn VectorStore>) -> usize {
    Arc::as_ptr(store) as *const () as usize
}

fn learn_store_spellings(store: &Arc<dyn VectorStore>, namespaces: &[String]) {
    let mut spellings = Spellings::new();
    for namespace in namespaces {
        spellings
            .entry(namespace.to_lowercase())
            .or_default()
            .insert(namespace.clone());
    }
    STORE_SPELLINGS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(store_key(store), spellings);
}

/// Whether a case variant of `namespace` may stand for it: the store's latest
/// listing holds no other spelling of that name. Snapshot and claim resolve a
/// name the same way, so two store namespaces that differ only in case never
/// write each other's folders.
fn case_variants_allowed(store: &Arc<dyn VectorStore>, namespace: &str) -> bool {
    STORE_SPELLINGS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&store_key(store))
        .and_then(|spellings| spellings.get(&namespace.to_lowercase()))
        .is_some_and(|known| known.iter().all(|k| k == namespace))
}

/// Whether a marker or session file that names `spelled` belongs to the store
/// namespace `namespace`: the exact name, or a case variant when
/// [`case_variants_allowed`] said so before the write.
fn names_this_namespace(spelled: &str, namespace: &str, variants_allowed: bool) -> bool {
    spelled == namespace || (variants_allowed && spelled.eq_ignore_ascii_case(namespace))
}

/// The last registry error reported per namespace.
static REGISTRY_TROUBLE: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Key: namespace, candidate folder as found, registry root.
type VerdictKey = (String, PathBuf, Option<PathBuf>);

/// A folder that may receive a namespace's session-file rules, and how that
/// was proved.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Folder {
    path: PathBuf,
    /// Only the folder's project marker proved it (not the registry's
    /// checkout): a write needs that marker still there.
    marker_only: bool,
    /// The folder's common git directory when the registry's checkout proved
    /// it: a write needs the folder to still belong to that repository, so a
    /// worktree path reused by another checkout is not written.
    common_git_dir: Option<String>,
    /// The registry root that proved it, as the registry names it. The name
    /// can be a link that now points at another checkout, so a write checks
    /// that the root still shares the folder's repository.
    registry_root: Option<PathBuf>,
}

/// Each candidate folder's resolved, authorized form (`None`: not to be
/// written), with when it was decided. The checks behind it call `git`.
static FOLDER_VERDICTS: Shared<VerdictKey, (Instant, Option<Folder>)> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// One sweep over every known namespace, ungated: what the timer runs when
/// the gate does not leave a sweep out. Tests and the benchmarks call it.
#[cfg(test)]
pub(crate) async fn sync_golden_rules_once(store: &Arc<dyn VectorStore>) -> SyncReport {
    sweep(store, None).await
}

/// Run a sweep every `interval` until the task is aborted. A slow sweep
/// pushes the next one back, so sweeps never overlap. A sweep is left out
/// when nothing it reads can have changed (see [`SweepGate`]).
pub(crate) fn spawn_rules_sync(
    store: Arc<dyn VectorStore>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(crate::store::ladybug::in_background(
        "rules_sync",
        async move {
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut gate = SweepGate {
                slack: interval / 2,
                ..SweepGate::default()
            };
            loop {
                ticks.tick().await;
                let Some(only) = sweep_scope(&store) else {
                    continue;
                };
                let only: Option<Vec<&str>> = only
                    .as_ref()
                    .map(|o| o.iter().map(String::as_str).collect());
                gate.tick(&store, only.as_deref()).await;
            }
        },
    ))
}

/// The running timer. Dropping it aborts the timer, so every way out of the
/// daemon, a failed bind included, stops the sweeps.
pub(crate) struct RulesSyncTask(tokio::task::JoinHandle<()>);

impl RulesSyncTask {
    pub(crate) fn start(store: Arc<dyn VectorStore>, interval: Duration) -> Self {
        Self(spawn_rules_sync(store, interval))
    }
}

impl Drop for RulesSyncTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Which namespaces the timer sweeps: all of them (`Some(None)`).
#[cfg(not(test))]
fn sweep_scope(_store: &Arc<dyn VectorStore>) -> Option<Option<Vec<String>>> {
    Some(None)
}

/// In tests every in-process daemon starts a timer, but the folder record is
/// shared by the whole test process: a timer sweeps only what a test scoped
/// for its own store, and nothing otherwise.
#[cfg(test)]
fn sweep_scope(store: &Arc<dyn VectorStore>) -> Option<Option<Vec<String>>> {
    let key = Arc::as_ptr(store) as *const () as usize;
    TEST_SCOPES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, namespaces)| Some(namespaces.clone()))
}

#[cfg(test)]
static TEST_SCOPES: Mutex<Vec<(usize, Vec<String>)>> = Mutex::new(Vec::new());

/// Let the timers running on `store` sweep `namespaces` until the guard drops.
#[cfg(test)]
pub(crate) fn scope_rules_sync_for_test(
    store: &Arc<dyn VectorStore>,
    namespaces: &[&str],
) -> impl Drop {
    struct Unscope(usize);
    impl Drop for Unscope {
        fn drop(&mut self) {
            TEST_SCOPES
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retain(|(k, _)| *k != self.0);
        }
    }
    let key = Arc::as_ptr(store) as *const () as usize;
    TEST_SCOPES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push((key, namespaces.iter().map(|n| n.to_string()).collect()));
    Unscope(key)
}

/// What a session file looked like on disk: modification time, size and a
/// hash of its bytes. The hash catches a rewrite of equal size inside the
/// filesystem's time resolution, which time and size alone would miss.
type FileStamp = Option<(std::time::SystemTime, u64, u64)>;

fn stamp_of(folder: &Path) -> FileStamp {
    use std::hash::{Hash, Hasher};
    let path = active_session_path(folder);
    // Not followed: a link or a pipe in the file's place is never written by
    // the sweep, and opening a pipe would wait for a writer that never comes.
    let meta = std::fs::symlink_metadata(&path).ok()?;
    let modified = meta.modified().ok()?;
    // A file past the plugins' limit is never written by the sweep either;
    // time and size are enough to notice that such a file changed.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    if meta.is_file() {
        if let Ok(Some(text)) = read_bounded(&path) {
            text.hash(&mut hasher);
        }
    }
    Some((modified, meta.len(), hasher.finish()))
}

/// However quiet things look, a full sweep runs at least this often: it is
/// what finds worktrees, claims and registry changes the gate cannot see.
const FULL_SWEEP_EVERY: Duration = Duration::from_secs(60);

/// What the last full sweep read, kept while no store write ends after it.
struct Known {
    /// The store's finished-writes count read before that sweep started.
    finished: u64,
    namespaces: Vec<KnownNamespace>,
}

impl Known {
    /// Whether every recorded folder (of `only`'s namespaces) was already
    /// known to that sweep: a newly recorded one needs discovery.
    fn covers_recorded(&self, only: Option<&[&str]>) -> bool {
        let mut namespaces = recorded_namespaces();
        if let Some(only) = only {
            namespaces.retain(|n| only.contains(&n.as_str()));
        }
        namespaces.iter().all(|ns| {
            self.namespaces
                .iter()
                .find(|k| &k.namespace == ns)
                .is_some_and(|k| recorded_folders(ns).iter().all(|f| k.recorded.contains(f)))
        })
    }
}

/// Leaves out store reads that could only find what the last full sweep
/// found. While no store write has ended since that sweep (it left nothing
/// unread), its folders and rule rows still hold:
/// - when no known session file changed either and the last check had no
///   failed or busy folder, the tick does nothing;
/// - when only files changed, or a folder was busy or failed, the files are
///   checked again against the kept rows, with no store read.
///
/// Deciding costs no store read: a counter and one stat per folder. A full
/// sweep runs at least every [`FULL_SWEEP_EVERY`].
struct SweepGate {
    known: Option<Known>,
    /// Each known session file as the last check saw it, when that check had
    /// no failed or busy folder.
    quiet: Option<std::collections::BTreeMap<PathBuf, FileStamp>>,
    last_sweep: Option<Instant>,
    full_sweep_every: Duration,
    /// How early a full sweep may count as due. Timer ticks land a little
    /// early or late; half a tick keeps a sweep that is due by a hair from
    /// waiting a whole extra tick.
    slack: Duration,
}

impl Default for SweepGate {
    fn default() -> Self {
        Self {
            known: None,
            quiet: None,
            last_sweep: None,
            full_sweep_every: FULL_SWEEP_EVERY,
            slack: Duration::ZERO,
        }
    }
}

impl SweepGate {
    /// One timer tick: `None` when nothing was checked.
    async fn tick(
        &mut self,
        store: &Arc<dyn VectorStore>,
        only: Option<&[&str]>,
    ) -> Option<SyncReport> {
        // Read before the sweep's first read: a write that ends during the
        // sweep, or is still running when it reads, moves the count after
        // this, so the next tick reads the store again.
        let finished = store.writes_finished();
        let due = self
            .last_sweep
            .is_none_or(|at| at.elapsed() + self.slack >= self.full_sweep_every);
        // Recorded folders a check does not reach are stamped before it, so
        // a change during the check costs at most one more check.
        let recorded_stamps = || -> std::collections::BTreeMap<PathBuf, FileStamp> {
            recorded_all(only)
                .into_iter()
                .map(|folder| {
                    let stamp = stamp_of(&folder);
                    (folder, stamp)
                })
                .collect()
        };
        let usable = self.known.as_ref().is_some_and(|known| {
            !due && finished == Some(known.finished) && known.covers_recorded(only)
        });
        if usable {
            let mut known = self.known.take().expect("checked just above");
            // Namespaces whose discovery or rules read failed are read again
            // on their own; the others keep gating on what was read.
            let retry: Vec<String> = known
                .namespaces
                .iter()
                .filter(|k| k.retry)
                .map(|k| k.namespace.clone())
                .collect();
            if retry.is_empty()
                && self
                    .quiet
                    .as_ref()
                    .is_some_and(|files| files_unchanged(files, only))
            {
                self.known = Some(known);
                tracing::trace!(operation = "rules_sync", "nothing changed; sweep left out");
                return None;
            }
            let mut files = recorded_stamps();
            let (mut report, mut checked) = recheck(store, &known.namespaces).await;
            if !retry.is_empty() {
                let (retried, retried_checked, fresh) = sweep_namespaces(store, &retry).await;
                report.add(&retried);
                checked.extend(retried_checked);
                for entry in fresh {
                    if let Some(slot) = known
                        .namespaces
                        .iter_mut()
                        .find(|k| k.namespace == entry.namespace)
                    {
                        *slot = entry;
                    }
                }
            }
            let pending = known.namespaces.iter().any(|k| k.retry);
            self.quiet = (report.failed == 0 && report.busy == 0 && !pending).then(|| {
                files.extend(checked);
                files
            });
            self.known = Some(known);
            return Some(report);
        }
        let mut files = recorded_stamps();
        // The next full sweep is due a full period after this one starts, not
        // after it ends, so a slow sweep does not push it a tick later.
        let started = Instant::now();
        let pass = sweep_folders(store, only).await;
        self.last_sweep = Some(started);
        let clean = pass.complete
            && pass.report.failed == 0
            && pass.report.busy == 0
            && !pass.known.iter().any(|k| k.retry);
        // Each checked file as it was under its locks, when it was compared
        // or written: a stale write that lands after that differs from it.
        self.quiet = (finished.is_some() && clean).then(|| {
            files.extend(pass.checked);
            files
        });
        self.known = match finished {
            Some(finished) if pass.complete => Some(Known {
                finished,
                namespaces: pass.known,
            }),
            _ => None,
        };
        Some(pass.report)
    }
}

/// Bring the known folders up to date against the rule rows the last full
/// sweep read: no store read at all.
async fn recheck(
    store: &Arc<dyn VectorStore>,
    known: &[KnownNamespace],
) -> (SyncReport, Vec<(PathBuf, FileStamp)>) {
    let started = Instant::now();
    let now = chrono::Utc::now().timestamp();
    let mut report = SyncReport::default();
    let mut checked = Vec::new();
    for namespace in known {
        let Some(rows) = &namespace.rows else {
            continue;
        };
        let rules = Arc::new(rules_from(&namespace.namespace, rows, now));
        let (namespace_report, stamps) =
            sync_with_rules(store, &namespace.namespace, &namespace.folders, &rules).await;
        report.add(&namespace_report);
        checked.extend(stamps);
    }
    report.elapsed = started.elapsed();
    log_summary("recheck", known.len(), checked.len(), &report);
    (report, checked)
}

/// Every recorded folder (of `only`'s namespaces, when given).
fn recorded_all(only: Option<&[&str]>) -> Vec<PathBuf> {
    match only {
        Some(only) => only.iter().flat_map(|ns| recorded_folders(ns)).collect(),
        None => RECORDED_FOLDERS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .flat_map(|folders| folders.iter().cloned())
            .collect(),
    }
}

/// Whether every file in `files` still has its stamp and no folder has been
/// recorded since.
fn files_unchanged(
    files: &std::collections::BTreeMap<PathBuf, FileStamp>,
    only: Option<&[&str]>,
) -> bool {
    recorded_all(only).iter().all(|f| files.contains_key(f))
        && files
            .iter()
            .all(|(folder, stamp)| stamp_of(folder) == *stamp)
}

/// The sweep, limited to `only` when given. Tests share one process-wide
/// folder record, so each limits the sweep to its own namespaces.
#[cfg(test)]
async fn sweep(store: &Arc<dyn VectorStore>, only: Option<&[&str]>) -> SyncReport {
    sweep_folders(store, only).await.report
}

/// One namespace as a full sweep found it.
struct KnownNamespace {
    namespace: String,
    /// The recorded folders discovery saw.
    recorded: Vec<PathBuf>,
    folders: Vec<Folder>,
    /// The rows its rules came from; `None` when it had no folder to check.
    rows: Option<RuleRows>,
    /// A read it needed failed (registry, tasks or rules): the next tick
    /// reads this namespace again.
    retry: bool,
}

/// What a full sweep did and learned.
struct SweepPass {
    report: SyncReport,
    /// Every folder it checked, with its file's stamp.
    checked: Vec<(PathBuf, FileStamp)>,
    known: Vec<KnownNamespace>,
    /// False when the namespace list could not be read: what it learned is
    /// then not kept. A failed read within one namespace marks only that
    /// namespace for a retry.
    complete: bool,
}

/// One full sweep: discovery and rule reads from the store, then the files.
async fn sweep_folders(store: &Arc<dyn VectorStore>, only: Option<&[&str]>) -> SweepPass {
    let started = Instant::now();
    let mut complete = true;
    let mut namespaces: Vec<String> = match store.list_namespaces().await {
        Ok(found) => {
            learn_store_spellings(store, &found);
            found
        }
        Err(err) => {
            tracing::warn!(
                operation = "rules_sync",
                error = %err,
                "could not list namespaces; checking only recorded folders"
            );
            complete = false;
            Vec::new()
        }
    };
    for spelled in recorded_namespaces() {
        if !namespaces.contains(&spelled) {
            namespaces.push(spelled);
        }
    }
    if let Some(only) = only {
        // In the order given, so tests can choose which namespace goes first.
        namespaces.retain(|n| only.contains(&n.as_str()));
        namespaces.sort_by_key(|n| only.iter().position(|o| o == n));
    }
    let (mut report, checked, known) = sweep_namespaces(store, &namespaces).await;
    report.elapsed = started.elapsed();
    log_summary("sweep", namespaces.len(), checked.len(), &report);
    SweepPass {
        report,
        checked,
        known,
        complete,
    }
}

/// Discovery, rule reads and the files, for `namespaces`.
async fn sweep_namespaces(
    store: &Arc<dyn VectorStore>,
    namespaces: &[String],
) -> (SyncReport, Vec<(PathBuf, FileStamp)>, Vec<KnownNamespace>) {
    let now = chrono::Utc::now().timestamp();
    let mut report = SyncReport::default();
    let mut checked: Vec<(PathBuf, FileStamp)> = Vec::new();
    let mut known = Vec::new();
    let mut global = None;
    for namespace in namespaces {
        let found = namespace_folders(store, namespace).await;
        let mut entry = KnownNamespace {
            namespace: namespace.clone(),
            recorded: found.recorded,
            folders: found.folders,
            rows: None,
            retry: !found.complete,
        };
        if !entry.folders.is_empty() {
            match read_rule_rows(store, namespace, &mut global).await {
                Ok(rows) => {
                    let rules = Arc::new(rules_from(namespace, &rows, now));
                    let (namespace_report, stamps) =
                        sync_with_rules(store, namespace, &entry.folders, &rules).await;
                    report.add(&namespace_report);
                    checked.extend(stamps);
                    entry.rows = Some(rows);
                }
                Err(err) => {
                    tracing::warn!(
                        operation = "rules_sync",
                        namespace = %namespace,
                        error = %err,
                        "could not read Golden Rules; leaving this namespace's session files as they are"
                    );
                    report.failed += entry.folders.len();
                    entry.retry = true;
                }
            }
        }
        known.push(entry);
    }
    (report, checked, known)
}

fn log_summary(kind: &str, namespaces: usize, folders: usize, report: &SyncReport) {
    if report.written > 0 || report.failed > 0 {
        tracing::info!(
            operation = "rules_sync",
            kind = %kind,
            namespaces,
            folders,
            written = report.written,
            unchanged = report.unchanged,
            skipped = report.skipped,
            failed = report.failed,
            elapsed_ms = report.elapsed.as_millis() as u64,
            "brought session-file Golden Rules up to date"
        );
    } else {
        tracing::debug!(
            operation = "rules_sync",
            kind = %kind,
            namespaces,
            folders,
            unchanged = report.unchanged,
            skipped = report.skipped,
            elapsed_ms = report.elapsed.as_millis() as u64,
            "session-file Golden Rules already up to date"
        );
    }
}

/// What discovery found for one namespace.
struct Discovery {
    recorded: Vec<PathBuf>,
    folders: Vec<Folder>,
    /// False when the registry or task read failed.
    complete: bool,
}

/// The folders whose session file may receive `namespace`'s rules: the
/// registry root and its checkout's worktrees, the recorded folders, and the
/// worktrees of in-progress tasks, each with positive proof that it belongs to
/// the namespace. A registry read that fails or is ambiguous gives none, as
/// for the handover sweep; any other source that fails is logged and the rest
/// are still used.
async fn namespace_folders(store: &Arc<dyn VectorStore>, namespace: &str) -> Discovery {
    let recorded = recorded_folders(namespace);
    let registry_root = match registry_project_root(store, namespace).await {
        Ok(root) => root,
        Err(err) => {
            let msg = crate::registry::registry_error_message(namespace, &err);
            // Said once per namespace and cause: the next sweeps would only
            // repeat it every few seconds.
            let first = REGISTRY_TROUBLE
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(namespace.to_string(), msg.clone())
                .as_deref()
                != Some(msg.as_str());
            if first {
                tracing::warn!(
                    operation = "rules_sync",
                    namespace = %namespace,
                    error = %msg,
                    "registry root ambiguous or unreadable; skipping this namespace"
                );
            } else {
                tracing::debug!(
                    operation = "rules_sync",
                    namespace = %namespace,
                    error = %msg,
                    "registry root still ambiguous or unreadable; skipping this namespace"
                );
            }
            // An ambiguous registry is an answer, not a failure: the namespace
            // has no folder to write until someone resolves it, and reading it
            // again every tick would only keep the gate open. An unreadable
            // registry may be transient, so that namespace is read again.
            return Discovery {
                recorded,
                folders: Vec::new(),
                complete: crate::registry::is_ambiguous_registry_error(&err),
            };
        }
    };
    REGISTRY_TROUBLE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(namespace);
    // (candidate, whether it is a stored claim field that needs resolving)
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    let mut listed = true;
    if let Some(root) = &registry_root {
        candidates.push((root.clone(), false));
        let (worktrees, answered) = checkout_worktrees(root).await;
        listed = answered;
        for worktree in worktrees {
            candidates.push((worktree, false));
        }
    }
    for folder in &recorded {
        candidates.push((folder.clone(), false));
    }
    let mut complete = listed;
    match in_progress_worktrees(store, namespace).await {
        Some(worktrees) => {
            for worktree in worktrees {
                candidates.push((PathBuf::from(worktree), true));
            }
        }
        None => complete = false,
    }
    if candidates.is_empty() {
        return Discovery {
            recorded,
            folders: Vec::new(),
            complete,
        };
    }
    let namespace = namespace.to_string();
    let folders = match tokio::task::spawn_blocking(move || {
        authorized_folders(&namespace, registry_root.as_deref(), candidates)
    })
    .await
    {
        Ok((folders, timed_out)) => {
            complete &= !timed_out;
            folders
        }
        Err(err) => {
            tracing::warn!(
                operation = "rules_sync",
                error = %err,
                "the blocking folder check failed"
            );
            complete = false;
            Vec::new()
        }
    };
    Discovery {
        recorded,
        folders,
        complete,
    }
}

/// The candidates that resolve to a folder of `namespace`, de-duplicated by
/// canonical path, through the verdict cache.
fn authorized_folders(
    namespace: &str,
    registry_root: Option<&Path>,
    candidates: Vec<(PathBuf, bool)>,
) -> (Vec<Folder>, bool) {
    let homes = session_home_dirs();
    let now = Instant::now();
    let ns_key = namespace.to_string();
    let mut out: Vec<Folder> = Vec::new();
    let mut any_timed_out = false;
    for (candidate, stored) in candidates {
        let key: VerdictKey = (
            ns_key.clone(),
            candidate.clone(),
            registry_root.map(Path::to_path_buf),
        );
        let cached = FOLDER_VERDICTS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .filter(|(at, _)| now.duration_since(*at) < DISCOVERY_TTL)
            .map(|(_, verdict)| verdict.clone());
        let verdict = match cached {
            Some(verdict) => verdict,
            None => {
                let (verdict, timed_out) =
                    crate::paths::with_git_deadline(Instant::now() + GIT_CHECK_LIMIT, || {
                        check_folder(&candidate, stored, namespace, registry_root, &homes)
                    });
                if timed_out {
                    // A verdict built on a killed git is not kept or used:
                    // the next sweep checks this folder again.
                    tracing::warn!(
                        operation = "rules_sync",
                        folder = %candidate.display(),
                        namespace = %namespace,
                        "git did not answer in time; checking this folder again next sweep"
                    );
                    any_timed_out = true;
                    continue;
                }
                let mut verdicts = FOLDER_VERDICTS.lock().unwrap_or_else(|p| p.into_inner());
                verdicts.retain(|_, (at, _)| now.duration_since(*at) < DISCOVERY_TTL);
                verdicts.insert(key, (now, verdict.clone()));
                verdict
            }
        };
        if let Some(folder) = verdict {
            if !out.iter().any(|f| f.path == folder.path) {
                out.push(folder);
            }
        }
    }
    (out, any_timed_out)
}

/// `candidate` resolved and canonical when it may receive `namespace`'s
/// session file: the negative guards pass and there is positive proof (a
/// marker for this namespace, or the registry's checkout), as the handover
/// sweep requires for folders it did not get from the caller.
fn check_folder(
    candidate: &Path,
    stored: bool,
    namespace: &str,
    registry_root: Option<&Path>,
    homes: &[PathBuf],
) -> Option<Folder> {
    // A claim's worktree is stored data, not a checked path: resolve it the
    // way the handover sweep does before trusting it.
    let resolved = if stored {
        resolve_session_root_dir(candidate)
    } else {
        candidate.to_path_buf()
    };
    let folder = dunce::canonicalize(&resolved).ok()?;
    if !folder.is_dir() {
        return None;
    }
    #[cfg(test)]
    check_folder_hook_for_test(namespace);
    // The guards below read the session file whole; a file past the plugins'
    // limit is skipped before that, as the rewrite would skip it anyway.
    if std::fs::metadata(active_session_path(&folder))
        .is_ok_and(|m| m.len() > SESSION_FILE_MAX_BYTES as u64)
    {
        tracing::debug!(
            operation = "rules_sync",
            folder = %folder.display(),
            "session file past the plugins' size limit; not checking this folder"
        );
        return None;
    }
    if let Some(reason) = session_root_denied(&folder, namespace, registry_root, homes) {
        tracing::debug!(
            operation = "rules_sync",
            folder = %folder.display(),
            namespace = %namespace,
            reason = %reason,
            "not writing session-file rules into a folder that is not this namespace's"
        );
        return None;
    }
    if !session_root_authorized(&folder, namespace, registry_root, false) {
        tracing::debug!(
            operation = "rules_sync",
            folder = %folder.display(),
            namespace = %namespace,
            "not writing session-file rules into a folder with no proof it is this namespace's"
        );
        return None;
    }
    let marker_only = !registry_root.is_some_and(|reg| super::same_checkout(&folder, reg));
    let common_git_dir = if marker_only {
        None
    } else {
        crate::paths::common_git_dir(&folder.to_string_lossy())
    };
    Some(Folder {
        path: folder,
        marker_only,
        common_git_dir,
        registry_root: (!marker_only)
            .then(|| registry_root.map(Path::to_path_buf))
            .flatten(),
    })
}

/// The worktrees `git worktree list` reports for the checkout at `root`,
/// cached for [`DISCOVERY_TTL`], and whether that is a real answer. A folder
/// that is not a git checkout (judged from its files, no git run) has none,
/// so a plain folder costs no `git` run and no retry. For a checkout, any git
/// failure (it could not run, took too long or exited non-zero) is not an
/// answer: the last list git gave is used, nothing is cached, and the caller
/// reads this namespace again next tick. Each checkout keeps its own last
/// list however old, so one checkout's refresh never drops another's.
async fn checkout_worktrees(root: &Path) -> (Vec<PathBuf>, bool) {
    let now = Instant::now();
    let last = WORKTREE_LISTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(root)
        .cloned();
    if let Some((at, list)) = &last {
        if now.duration_since(*at) < DISCOVERY_TTL {
            return (list.clone(), true);
        }
    }
    let last_list = || {
        last.as_ref()
            .map(|(_, list)| list.clone())
            .unwrap_or_default()
    };
    #[cfg(test)]
    if failing_list_for_test(root) {
        return (last_list(), false);
    }
    if crate::paths::common_git_dir(&root.to_string_lossy()).is_none() {
        return (Vec::new(), true);
    }
    let run = tokio::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["worktree", "list", "--porcelain"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let list: Vec<PathBuf> = match tokio::time::timeout(WORKTREE_LIST_TIMEOUT, run).await {
        Ok(Ok(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(|path| PathBuf::from(path.trim()))
            .collect(),
        Ok(Ok(out)) => {
            tracing::debug!(
                operation = "rules_sync",
                root = %root.display(),
                status = %out.status,
                "git worktree list failed; using the last list it gave"
            );
            return (last_list(), false);
        }
        Ok(Err(err)) => {
            tracing::debug!(
                operation = "rules_sync",
                root = %root.display(),
                error = %err,
                "could not run git worktree list; using the last list it gave"
            );
            return (last_list(), false);
        }
        Err(_) => {
            tracing::warn!(
                operation = "rules_sync",
                root = %root.display(),
                "git worktree list took longer than 2 s; using the last list it gave"
            );
            return (last_list(), false);
        }
    };
    WORKTREE_LISTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(root.to_path_buf(), (now, list.clone()));
    (list, true)
}

/// Each namespace's in-progress task worktrees, with when they were read.
static TASK_WORKTREES: Shared<String, (Instant, Vec<String>)> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The worktrees the namespace's in-progress tasks recorded, kept for
/// [`DISCOVERY_TTL`]: listing every task of every namespace is the largest
/// store cost of a sweep, and a claim's own session-file write already records
/// its folder, so this source matters mainly after a daemon restart. A failed
/// listing gives `None` and is not kept, so the next sweep tries again.
async fn in_progress_worktrees(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> Option<Vec<String>> {
    let now = Instant::now();
    let key = namespace.to_string();
    if let Some((at, list)) = TASK_WORKTREES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&key)
    {
        if now.duration_since(*at) < DISCOVERY_TTL {
            return Some(list.clone());
        }
    }
    let rows = match store.list(namespace, None, Some("task")).await {
        Ok(rows) => rows,
        Err(err) => {
            tracing::debug!(
                operation = "rules_sync",
                namespace = %namespace,
                error = %err,
                "could not list the namespace's tasks; using the other folder sources"
            );
            return None;
        }
    };
    let now_ts = chrono::Utc::now().timestamp();
    let list: Vec<String> = rows
        .iter()
        .filter(|row| {
            gate::is_task(row)
                && !gate::is_retired(&row.payload.metadata, now_ts)
                && gate::task_status(row) == Status::InProgress
        })
        .filter_map(gate::task_worktree)
        .collect();
    let mut cached = TASK_WORKTREES.lock().unwrap_or_else(|p| p.into_inner());
    cached.retain(|_, (at, _)| now.duration_since(*at) < DISCOVERY_TTL);
    cached.insert(key, (now, list.clone()));
    Some(list)
}

/// The `global` rows a sweep has read, shared by every namespace it checks.
type GlobalRows = Option<Result<Arc<Vec<SearchResult>>, String>>;

/// The rows one namespace's Golden Rules come from: the `global` listing and
/// the namespace's pinned rows, as read.
#[derive(Clone)]
struct RuleRows {
    global: Arc<Vec<SearchResult>>,
    project: Arc<Vec<SearchResult>>,
}

/// `namespace`'s rule rows; the `global` listing every namespace shares is
/// read at most once per sweep. A failed read is an error, never "no rules".
async fn read_rule_rows(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    global: &mut GlobalRows,
) -> anyhow::Result<RuleRows> {
    if global.is_none() {
        *global = Some(
            store
                .list("global", None, None)
                .await
                .map(Arc::new)
                .map_err(|e| e.to_string()),
        );
    }
    let global_rows = match global {
        Some(Ok(rows)) => Arc::clone(rows),
        Some(Err(err)) => anyhow::bail!("{err}"),
        None => Arc::new(Vec::new()),
    };
    let project = if namespace == "global" {
        Vec::new()
    } else {
        store.list_pinned(namespace).await?
    };
    Ok(RuleRows {
        global: global_rows,
        project: Arc::new(project),
    })
}

/// The public Golden Rules a snapshot writes into `namespace`'s session file,
/// from `rows`. The snapshot hands the rule collector its namespace rows only
/// after dropping mesh-conflicting, retired and tombstoned ones (the `global`
/// rows go in as listed, unless the namespace is `global` itself); the sweep
/// must keep exactly those rows, or it and the snapshot would undo each
/// other's writes.
fn rules_from(namespace: &str, rows: &RuleRows, now: i64) -> Vec<SearchResult> {
    let mut project = rows.project.as_ref().clone();
    crate::server::snapshot_rule_rows(&mut project, now);
    if namespace == "global" {
        let mut global = rows.global.as_ref().clone();
        crate::server::snapshot_rule_rows(&mut global, now);
        return super::golden_rules_among_public(global, Vec::new());
    }
    super::golden_rules_among_public(rows.global.as_ref().clone(), project)
}

/// Bring each folder's file up to date with `rules`, which were read before
/// any lock (no store read may run under the session-file lock).
async fn sync_with_rules(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    folders: &[Folder],
    rules: &Arc<Vec<SearchResult>>,
) -> (SyncReport, Vec<(PathBuf, FileStamp)>) {
    let mut report = SyncReport::default();
    let mut stamps = Vec::with_capacity(folders.len());
    let variants_allowed = case_variants_allowed(store, namespace);
    for entry in folders {
        let folder = &entry.path;
        let (outcome, stamp) = sync_folder(namespace, variants_allowed, entry, rules).await;
        stamps.push((folder.clone(), stamp));
        #[cfg(test)]
        after_folder_for_test(namespace, folder);
        match outcome {
            FolderOutcome::Written => report.written += 1,
            FolderOutcome::Unchanged => report.unchanged += 1,
            FolderOutcome::Busy(reason) => {
                tracing::debug!(
                    operation = "rules_sync",
                    folder = %folder.display(),
                    namespace = %namespace,
                    reason = %reason,
                    "session file busy; the next sweep tries again"
                );
                report.skipped += 1;
                report.busy += 1;
            }
            FolderOutcome::Skipped(reason) => {
                tracing::debug!(
                    operation = "rules_sync",
                    folder = %folder.display(),
                    namespace = %namespace,
                    reason = %reason,
                    "skipped a session file"
                );
                report.skipped += 1;
            }
            FolderOutcome::Failed(cause) => {
                tracing::warn!(
                    operation = "rules_sync",
                    folder = %folder.display(),
                    namespace = %namespace,
                    error = %cause,
                    "could not bring the session file's Golden Rules up to date"
                );
                report.failed += 1;
            }
        }
    }
    (report, stamps)
}

#[cfg(test)]
type AfterFolder = Arc<dyn Fn(&Path) + Send + Sync>;

/// Tests run code between two folders of one sweep, keyed by namespace.
#[cfg(test)]
static AFTER_FOLDER: Mutex<Vec<(String, AfterFolder)>> = Mutex::new(Vec::new());

#[cfg(test)]
fn after_folder_for_test(namespace: &str, folder: &Path) {
    let hook = AFTER_FOLDER
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .find(|(ns, _)| ns == namespace)
        .map(|(_, hook)| Arc::clone(hook));
    if let Some(hook) = hook {
        hook(folder);
    }
}

/// Namespaces whose folder checks run a command that hangs, in tests.
#[cfg(test)]
static HANGING_CHECKS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Checkouts whose `git worktree list` stands in for one that could not run.
#[cfg(test)]
static FAILING_LISTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[cfg(test)]
fn failing_list_for_test(root: &Path) -> bool {
    let root = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    FAILING_LISTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .any(|failing| dunce::canonicalize(failing).is_ok_and(|f| f == root))
}

/// Stands in for a git command that never answers, under the same deadline
/// the folder checks run with.
#[cfg(test)]
fn check_folder_hook_for_test(namespace: &str) {
    let hangs = HANGING_CHECKS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .any(|ns| ns == namespace);
    if hangs {
        let _ = crate::paths::git_output(std::process::Command::new("sleep").arg("30"));
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FolderOutcome {
    Written,
    Unchanged,
    Busy(String),
    Skipped(String),
    Failed(String),
}

/// One folder, under both session-file locks in the documented order. Either
/// lock that is busy past [`LOCK_ATTEMPT`] skips the folder until the next
/// sweep.
async fn sync_folder(
    namespace: &str,
    variants_allowed: bool,
    folder: &Folder,
    rules: &Arc<Vec<SearchResult>>,
) -> (FolderOutcome, FileStamp) {
    let Ok(session_guard) = tokio::time::timeout(LOCK_ATTEMPT, SESSION_FILE_LOCK.lock()).await
    else {
        return (
            FolderOutcome::Busy("the session-file lock is busy".to_string()),
            None,
        );
    };
    let namespace = namespace.to_string();
    let marker_only = folder.marker_only;
    let common_git_dir = folder.common_git_dir.clone();
    let registry_root = folder.registry_root.clone();
    let folder = folder.path.clone();
    let rules = Arc::clone(rules);
    // The guard moves into the blocking task, so a sweep dropped mid-write
    // (at shutdown) cannot release the lock while the rewrite still runs.
    match tokio::task::spawn_blocking(move || {
        let _session_guard = session_guard;
        let mut stamp = None;
        let outcome = rewrite_rules(
            &namespace,
            variants_allowed,
            &folder,
            marker_only,
            common_git_dir.as_deref(),
            registry_root.as_deref(),
            &rules,
            &mut stamp,
        );
        (outcome, stamp)
    })
    .await
    {
        Ok(done) => done,
        Err(err) => (
            FolderOutcome::Failed(format!("the blocking session-file task failed: {err}")),
            None,
        ),
    }
}

/// Replace only `golden_rules` in the session file at `folder` when the
/// current rules, packed against the file's own handoff note, differ from it.
/// `stamp` ends as the file was when it was last read or written under the
/// file lock (or before the lock, for a file skipped before it).
/// Caller holds [`SESSION_FILE_LOCK`].
fn rewrite_rules(
    namespace: &str,
    variants_allowed: bool,
    folder: &Path,
    marker_only: bool,
    common_git_dir: Option<&str>,
    registry_root: Option<&Path>,
    rules: &[SearchResult],
    stamp: &mut FileStamp,
) -> FolderOutcome {
    let ns_dir = folder.join(".NeuroStrata");
    let path = active_session_path(folder);
    *stamp = stamp_of(folder);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return FolderOutcome::Skipped("not a regular session file".to_string());
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return FolderOutcome::Skipped("no session file".to_string());
        }
        Err(err) => {
            return FolderOutcome::Failed(format!("could not stat the session file: {err}"))
        }
    }
    if let Err(err) = session_state_is_safe(&ns_dir, &path) {
        return FolderOutcome::Skipped(format!("an unsafe session path ({err})"));
    }
    // The folder verdict is cached; a marker that changed since must still
    // keep another namespace's folder out, and a folder only its marker
    // proved needs that marker still there.
    match crate::root_marker::find_root_marker(folder) {
        Ok(Some(found))
            if !names_this_namespace(&found.config.namespace, namespace, variants_allowed) =>
        {
            return FolderOutcome::Skipped(format!(
                "a root marker for namespace '{}'",
                found.config.namespace
            ));
        }
        Ok(Some(_)) => {}
        Err((path, reason)) => {
            return FolderOutcome::Skipped(format!(
                "an unreadable root marker {} ({reason})",
                path.display()
            ));
        }
        Ok(None) if marker_only => {
            return FolderOutcome::Skipped(
                "the project marker that proved this folder is gone".to_string(),
            );
        }
        Ok(None) => {}
    }
    // Checked from the files alone, no git: a cached checkout verdict must
    // not let a write reach a different repository at the same path, nor one
    // the registry root no longer points into.
    let current = |path: &Path| crate::paths::common_git_dir(&path.to_string_lossy());
    // A root that is not a git checkout proved only itself: it still does
    // while it names this same folder and has not become a checkout since.
    let root_still_points_here = || match (registry_root.and_then(current), common_git_dir) {
        (Some(now), Some(then)) => crate::paths::same_location(&now, then),
        (None, None) => registry_root.is_some_and(|root| {
            crate::paths::same_location(&root.to_string_lossy(), &folder.to_string_lossy())
        }),
        _ => false,
    };
    if !marker_only && (current(folder).as_deref() != common_git_dir || !root_still_points_here()) {
        return FolderOutcome::Skipped(
            "the folder is no longer the checkout that proved it".to_string(),
        );
    }
    let _file_lock = match SessionFileLock::acquire_blocking_within(&path, FILE_LOCK_ATTEMPT) {
        Ok(lock) => lock,
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
            return FolderOutcome::Busy("the session file is locked by another writer".to_string());
        }
        Err(err) => {
            return FolderOutcome::Failed(format!("could not lock the session file: {err}"))
        }
    };
    // Under the file lock, so it is the file the read below sees.
    *stamp = stamp_of(folder);
    let text = match read_bounded(&path) {
        Ok(Some(text)) => text,
        Ok(None) => {
            return FolderOutcome::Skipped(
                "the session file is past the plugins' size limit".to_string(),
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return FolderOutcome::Skipped("no session file".to_string());
        }
        Err(err) => {
            return FolderOutcome::Failed(format!("could not read the session file: {err}"))
        }
    };
    let Some(mut active) = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        })
    else {
        return FolderOutcome::Skipped("not a JSON object".to_string());
    };
    // An absent namespace comes from older writers; the folder already has
    // positive proof that it is this namespace's.
    match active.get("namespace") {
        None => {}
        Some(Value::String(existing))
            if existing.trim().is_empty()
                || names_this_namespace(existing.trim(), namespace, variants_allowed) => {}
        Some(other) => {
            return FolderOutcome::Skipped(format!("the file names namespace {other}"));
        }
    }
    let handoff = match active.get("handoff_note") {
        None => None,
        Some(Value::String(note)) => Some(note.clone()),
        Some(_) => {
            return FolderOutcome::Skipped("a handoff note that is not a string".to_string())
        }
    };
    let (_, lines) = session_start_sections(handoff.as_deref(), rules);
    if rules_match(&active, &lines) {
        return FolderOutcome::Unchanged;
    }
    active.insert("golden_rules".to_string(), json!(lines));
    let serialized = match serde_json::to_string_pretty(&Value::Object(active)) {
        Ok(text) => text,
        Err(err) => {
            return FolderOutcome::Failed(format!("could not encode the session file: {err}"))
        }
    };
    if serialized.len() > SESSION_FILE_MAX_BYTES {
        return FolderOutcome::Skipped(
            "the rewritten file would pass the plugins' size limit".to_string(),
        );
    }
    #[cfg(test)]
    if !write_allowed_for_test(folder) {
        return FolderOutcome::Skipped("outside the folders this test may write".to_string());
    }
    match harness_plugins::write_atomically(&path, &serialized) {
        Ok(()) => {
            *stamp = stamp_of(folder);
            FolderOutcome::Written
        }
        Err(err) => FolderOutcome::Failed(format!("could not write the session file: {err}")),
    }
}

/// Whether the file already carries exactly these rule lines. A file with no
/// `golden_rules` at all already says "no rules".
fn rules_match(active: &Map<String, Value>, lines: &[String]) -> bool {
    match active.get("golden_rules") {
        None => lines.is_empty(),
        Some(Value::Array(current)) => {
            current.len() == lines.len()
                && current
                    .iter()
                    .zip(lines)
                    .all(|(have, want)| have.as_str() == Some(want.as_str()))
        }
        Some(_) => false,
    }
}

/// The file's text, or `None` when it is larger than the plugins accept.
fn read_bounded(path: &Path) -> std::io::Result<Option<String>> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // Something swapped into the file's place after the caller's check must
    // not hold the sweep: a pipe opened without blocking returns at once and
    // a link is refused.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(SESSION_FILE_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > SESSION_FILE_MAX_BYTES {
        return Ok(None);
    }
    // Not UTF-8 cannot be a JSON object; the caller skips it as such.
    Ok(Some(String::from_utf8(bytes).unwrap_or_default()))
}

/// When set, sweeps write only under these folders. The store-copy
/// benchmarks set it: a copied store names real checkouts, whose session
/// files they must never rewrite.
#[cfg(test)]
static WRITE_ONLY_UNDER: Mutex<Option<Vec<PathBuf>>> = Mutex::new(None);

#[cfg(test)]
fn write_allowed_for_test(folder: &Path) -> bool {
    match WRITE_ONLY_UNDER
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        None => true,
        Some(roots) => roots.iter().any(|root| folder.starts_with(root)),
    }
}

/// Sweeps write only under `roots` (none at all when empty) until the guard
/// drops.
#[cfg(test)]
fn write_only_under_for_test(roots: &[&Path]) -> impl Drop {
    struct Lift;
    impl Drop for Lift {
        fn drop(&mut self) {
            *WRITE_ONLY_UNDER.lock().unwrap_or_else(|p| p.into_inner()) = None;
        }
    }
    *WRITE_ONLY_UNDER.lock().unwrap_or_else(|p| p.into_inner()) = Some(
        roots
            .iter()
            .map(|r| dunce::canonicalize(r).unwrap_or_else(|_| r.to_path_buf()))
            .collect(),
    );
    Lift
}

#[cfg(test)]
fn forget_recorded_folders(namespace: &str) {
    RECORDED_FOLDERS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(namespace);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::task::try_collect_golden_rules_public;
    use crate::traits::{Embedder, MemoryPayload};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Runs an async test body with the process-wide environment lock held.
    /// The lock is a std guard, so it is held here, around the runtime,
    /// rather than inside the async body across its awaits.
    fn locked<F: std::future::Future<Output = ()>>(body: F) {
        let _env = crate::daemon::project_root_env_test_lock();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime")
            .block_on(body);
    }

    /// [`locked`] on a multi-threaded runtime.
    fn locked_multi_thread<F: std::future::Future<Output = ()>>(body: F) {
        let _env = crate::daemon::project_root_env_test_lock();
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("a test runtime")
            .block_on(body);
    }

    /// A fresh store in its own temp folder. Bind it as `let (_db, store)` so
    /// the store is dropped before its folder is removed.
    async fn temp_store() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
        let dir = tempfile::tempdir().expect("a temp folder for the database");
        let store: Arc<dyn VectorStore> = Arc::new(
            crate::store::ladybug::LadybugStore::for_testing(dir.path().join("db"), 4)
                .expect("open temp database"),
        );
        store.init("global").await.expect("create the schema");
        (dir, store)
    }

    fn emb() -> Arc<dyn Embedder> {
        Arc::new(crate::guard::testkit::StubEmbedder)
    }

    fn unique_ns() -> String {
        format!("Rs{}", &uuid::Uuid::new_v4().simple().to_string()[..10])
    }

    pub(crate) fn new_id() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    async fn put(
        store: &Arc<dyn VectorStore>,
        ns: &str,
        id: &str,
        kind: &str,
        content: &str,
        metadata: Value,
    ) {
        let vector = emb().embed(content).await.unwrap();
        store
            .upsert(
                ns,
                id,
                vector,
                MemoryPayload {
                    content: content.to_string(),
                    user_id: "tester".to_string(),
                    memory_type: kind.to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .expect("seed a row");
    }

    async fn payload(store: &Arc<dyn VectorStore>, ns: &str, id: &str) -> MemoryPayload {
        store.get(ns, id).await.unwrap().expect("row exists").1
    }

    /// Rewrite row `id` with `edit` applied to its metadata.
    async fn edit_meta(
        store: &Arc<dyn VectorStore>,
        ns: &str,
        id: &str,
        edit: impl FnOnce(&mut Map<String, Value>),
    ) {
        let mut row = payload(store, ns, id).await;
        edit(row.metadata.as_object_mut().expect("object metadata"));
        let vector = emb().embed(&row.content).await.unwrap();
        store
            .upsert(ns, id, vector, row)
            .await
            .expect("rewrite the row");
    }

    /// Replace pinned rule `old_id` by a new pinned row, as a supersession does.
    pub(crate) async fn correct_rule(
        store: &Arc<dyn VectorStore>,
        ns: &str,
        old_id: &str,
        new_text: &str,
    ) {
        correct_rule_id(store, ns, old_id, new_text).await;
    }

    /// [`correct_rule`], answering the new row's id.
    async fn correct_rule_id(
        store: &Arc<dyn VectorStore>,
        ns: &str,
        old_id: &str,
        new_text: &str,
    ) -> String {
        let new_id = new_id();
        let answer = new_id.clone();
        put(
            store,
            ns,
            &new_id,
            "rule",
            new_text,
            json!({ "pinned": true, "supersedes": [old_id] }),
        )
        .await;
        let now = chrono::Utc::now().timestamp();
        edit_meta(store, ns, old_id, move |m| {
            m.insert("superseded_by".into(), json!(new_id));
            m.insert("valid_to".into(), json!(now));
        })
        .await;
        answer
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.email=test@example.com", "-c", "user.name=test"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} in {}", dir.display());
    }

    fn git_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "init"]);
        dir
    }

    fn mark_root(root: &Path, ns: &str) {
        crate::root_marker::write_new_marker(root, &crate::root_marker::RootConfig::new(ns))
            .expect("write the root marker");
    }

    fn write_session(root: &Path, body: &str) {
        std::fs::create_dir_all(root.join(".NeuroStrata")).unwrap();
        std::fs::write(active_session_path(root), body).unwrap();
    }

    /// A marked folder (no git), holding `body` as its session file if given.
    fn marked_folder(ns: &str, body: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        mark_root(dir.path(), ns);
        if let Some(body) = body {
            write_session(dir.path(), body);
        }
        dir
    }

    fn session_bytes(root: &Path) -> Vec<u8> {
        std::fs::read(active_session_path(root)).unwrap_or_default()
    }

    pub(crate) fn session(root: &Path) -> Value {
        serde_json::from_slice(&session_bytes(root)).unwrap_or_else(|_| json!({}))
    }

    pub(crate) fn has_rule(root: &Path, text: &str) -> bool {
        session(root)["golden_rules"].as_array().is_some_and(|a| {
            a.iter()
                .any(|v| v.as_str().is_some_and(|l| l.contains(text)))
        })
    }

    async fn create_task(store: &Arc<dyn VectorStore>, ns: &str, title: &str) -> String {
        let reply = super::super::handle_task_create(
            json!({ "namespace": ns, "title": title, "priority": 2 }),
            emb(),
            store.clone(),
        )
        .await;
        let parsed: Value = serde_json::from_str(&reply)
            .unwrap_or_else(|e| panic!("create failed: {reply} -- {e}"));
        parsed["id"].as_str().expect("id").to_string()
    }

    /// Claim a new task from `folder` through the real claim path, which
    /// writes that folder's session file when the folder may have it.
    async fn claim_in(
        store: &Arc<dyn VectorStore>,
        ns: &str,
        folder: &Path,
        session_id: &str,
    ) -> String {
        let id = create_task(store, ns, &format!("work in {session_id}")).await;
        let reply = super::super::handle_task_claim(
            json!({
                "namespace": ns, "id": id, "assignee": "agent",
                "session_id": session_id, "worktree": folder.to_string_lossy()
            }),
            store.clone(),
        )
        .await;
        assert!(
            !reply.starts_with("ERROR") && !reply.starts_with("BLOCKED"),
            "{reply}"
        );
        id
    }

    async fn sweep_only(store: &Arc<dyn VectorStore>, namespaces: &[&str]) -> SyncReport {
        sweep(store, Some(namespaces)).await
    }

    /// A git project for a fresh namespace: a marked registry checkout and a
    /// linked worktree beside it, each with a session file a real claim wrote.
    pub(crate) struct Project {
        pub(crate) store: Arc<dyn VectorStore>,
        pub(crate) ns: String,
        pub(crate) repo: tempfile::TempDir,
        _worktree_parent: tempfile::TempDir,
        worktree: PathBuf,
        /// The store's own temp folder, when the project made the store; a
        /// later field, so it is removed after the store is dropped.
        _db: Option<tempfile::TempDir>,
    }

    impl Project {
        pub(crate) fn folders(&self) -> [&Path; 2] {
            [self.repo.path(), self.worktree.as_path()]
        }
    }

    pub(crate) type Row = (String, &'static str, String, Value);

    pub(crate) fn pinned_rule(id: &str, text: &str) -> Row {
        (
            id.to_string(),
            "rule",
            text.to_string(),
            json!({ "pinned": true }),
        )
    }

    /// `rows` are seeded in the project namespace before the claims write
    /// the files.
    async fn project_on(store: Arc<dyn VectorStore>, rows: &[Row]) -> Project {
        let ns = unique_ns();
        store.init(&ns).await.unwrap();
        put(
            &store,
            &ns,
            &new_id(),
            "fact",
            "the namespace exists",
            json!({}),
        )
        .await;
        for (id, kind, content, meta) in rows {
            put(&store, &ns, id, kind, content, meta.clone()).await;
        }
        let repo = git_repo();
        mark_root(repo.path(), &ns);
        crate::registry::cache_project_root(
            &store,
            Some(&emb()),
            &ns,
            repo.path().to_str().unwrap(),
        )
        .await;
        let parent = tempfile::tempdir().unwrap();
        let worktree = parent.path().join("wt");
        git(
            repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "side",
                worktree.to_str().unwrap(),
            ],
        );
        let worktree = dunce::canonicalize(&worktree).unwrap();
        claim_in(&store, &ns, repo.path(), "ses_main").await;
        claim_in(&store, &ns, &worktree, "ses_wt").await;
        let project = Project {
            store,
            ns,
            repo,
            _worktree_parent: parent,
            worktree,
            _db: None,
        };
        for folder in project.folders() {
            assert!(
                active_session_path(folder).is_file(),
                "the claim wrote {}",
                folder.display()
            );
        }
        project
    }

    pub(crate) async fn project(rows: &[Row]) -> Project {
        let (db, store) = temp_store().await;
        let mut project = project_on(store, rows).await;
        project._db = Some(db);
        project
    }

    #[test]
    fn correcting_a_rule_rewrites_both_folders() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "Project Rule: podman-old-text")]).await;
            for folder in p.folders() {
                assert!(has_rule(folder, "podman-old-text"), "{}", session(folder));
            }
            correct_rule(&p.store, &p.ns, &rule, "Project Rule: podman-new-text").await;

            let report = sweep_only(&p.store, &[&p.ns]).await;
            assert_eq!(report.written, 2, "{report:?}");
            for folder in p.folders() {
                assert!(has_rule(folder, "podman-new-text"), "{}", session(folder));
                assert!(!has_rule(folder, "podman-old-text"), "{}", session(folder));
            }
        })
    }

    #[test]
    fn archive_delete_move_remove_the_rule() {
        locked(async {
            let (a, b, c) = (new_id(), new_id(), new_id());
            let texts = ["rule-to-archive", "rule-to-delete", "rule-to-move"];
            let p = project(&[
                pinned_rule(&a, texts[0]),
                pinned_rule(&b, texts[1]),
                pinned_rule(&c, texts[2]),
            ])
            .await;
            for folder in p.folders() {
                for text in texts {
                    assert!(has_rule(folder, text), "{text}: {}", session(folder));
                }
            }
            edit_meta(&p.store, &p.ns, &a, |m| {
                m.insert("archived".into(), json!(true));
            })
            .await;
            p.store.delete(&p.ns, &b).await.unwrap();
            let elsewhere = unique_ns();
            p.store.init(&elsewhere).await.unwrap();
            p.store.relocate(&c, &p.ns, &elsewhere).await.unwrap();

            let report = sweep_only(&p.store, &[&p.ns]).await;
            assert_eq!(report.written, 2, "{report:?}");
            for folder in p.folders() {
                for text in texts {
                    assert!(!has_rule(folder, text), "{text}: {}", session(folder));
                }
            }
        })
    }

    #[test]
    fn adding_and_pinning_add_it() {
        locked(async {
            let plain = new_id();
            let p = project(&[(plain.clone(), "fact", "fact-to-pin".into(), json!({}))]).await;
            for folder in p.folders() {
                assert!(!has_rule(folder, "fact-to-pin"), "{}", session(folder));
            }
            put(
                &p.store,
                &p.ns,
                &new_id(),
                "rule",
                "rule-just-added",
                json!({ "pinned": true }),
            )
            .await;
            edit_meta(&p.store, &p.ns, &plain, |m| {
                m.insert("pinned".into(), json!(true));
            })
            .await;

            let report = sweep_only(&p.store, &[&p.ns]).await;
            assert_eq!(report.written, 2, "{report:?}");
            for folder in p.folders() {
                assert!(has_rule(folder, "rule-just-added"), "{}", session(folder));
                assert!(has_rule(folder, "fact-to-pin"), "{}", session(folder));
            }
        })
    }

    #[test]
    fn unpin_removes_only_pin_only_rules() {
        locked(async {
            let (_db, store) = temp_store().await;
            let global_rule = new_id();
            let global_text = format!("global-rule-also-pinned-{global_rule}");
            put(
                &store,
                "global",
                &global_rule,
                "rule",
                &global_text,
                json!({ "pinned": true }),
            )
            .await;
            let pinned_fact = new_id();
            let p = project_on(
                store,
                &[(
                    pinned_fact.clone(),
                    "fact",
                    "project-fact-pinned-only".into(),
                    json!({ "pinned": true }),
                )],
            )
            .await;
            for folder in p.folders() {
                assert!(has_rule(folder, &global_text), "{}", session(folder));
                assert!(
                    has_rule(folder, "project-fact-pinned-only"),
                    "{}",
                    session(folder)
                );
            }
            edit_meta(&p.store, &p.ns, &pinned_fact, |m| {
                m.insert("pinned".into(), json!(false));
            })
            .await;
            edit_meta(&p.store, "global", &global_rule, |m| {
                m.insert("pinned".into(), json!(false));
            })
            .await;

            sweep_only(&p.store, &[&p.ns]).await;
            for folder in p.folders() {
                assert!(
                    !has_rule(folder, "project-fact-pinned-only"),
                    "{}",
                    session(folder)
                );
                assert!(has_rule(folder, &global_text), "{}", session(folder));
            }
        })
    }

    #[test]
    fn global_change_reaches_two_namespaces() {
        locked(async {
            let p = project(&[]).await;
            let other = unique_ns();
            p.store.init(&other).await.unwrap();
            let body = json!({ "namespace": other, "golden_rules": [] }).to_string();
            let only_recorded = marked_folder(&other, Some(&body));
            record_session_folder(&other, only_recorded.path());

            let text = format!("RULE: global-rule-for-everyone-{}", new_id());
            put(&p.store, "global", &new_id(), "rule", &text, json!({})).await;
            let report = sweep_only(&p.store, &[&p.ns, &other]).await;
            assert_eq!(report.written, 3, "{report:?}");
            for folder in p.folders().into_iter().chain([only_recorded.path()]) {
                assert!(has_rule(folder, &text), "{}", session(folder));
            }
        })
    }

    #[test]
    fn unchanged_rules_write_nothing() {
        locked(async {
            let p = project(&[pinned_rule(&new_id(), "steady-rule")]).await;
            sweep_only(&p.store, &[&p.ns]).await;
            let stamp = |f: &Path| {
                let path = active_session_path(f);
                (
                    std::fs::read(&path).unwrap(),
                    std::fs::metadata(&path).unwrap().modified().unwrap(),
                )
            };
            let before: Vec<_> = p.folders().iter().map(|f| stamp(f)).collect();
            std::thread::sleep(Duration::from_millis(20));

            let report = sweep_only(&p.store, &[&p.ns]).await;
            assert_eq!(
                (report.written, report.unchanged, report.failed),
                (0, 2, 0),
                "{report:?}"
            );
            for (folder, was) in p.folders().iter().zip(before) {
                assert_eq!(stamp(folder), was, "{}", folder.display());
            }
        })
    }

    #[test]
    fn stale_snapshot_is_fixed_by_next_sweep() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "snapshot-old-rule")]).await;
            let old_rules = try_collect_golden_rules_public(&p.store, &p.ns)
                .await
                .unwrap();
            correct_rule(&p.store, &p.ns, &rule, "snapshot-new-rule").await;
            // A slower snapshot that collected the rules before the correction
            // writes them after it, through the real refresh path. The refresh
            // re-checks each rule and drops the replaced one, but it cannot add
            // the correction it never collected: the file is still stale.
            super::super::refresh_active_session_file(
                &p.store,
                p.repo.path(),
                &p.ns,
                &old_rules,
                None,
                None,
            )
            .await;
            assert!(
                !has_rule(p.repo.path(), "snapshot-new-rule"),
                "{}",
                session(p.repo.path())
            );

            sweep_only(&p.store, &[&p.ns]).await;
            for folder in p.folders() {
                assert!(has_rule(folder, "snapshot-new-rule"), "{}", session(folder));
                assert!(
                    !has_rule(folder, "snapshot-old-rule"),
                    "{}",
                    session(folder)
                );
            }
        })
    }

    #[test]
    fn failed_rules_read_leaves_files_as_is() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "kept-on-failure")]).await;
            correct_rule(&p.store, &p.ns, &rule, "never-written-on-failure").await;
            let before: Vec<Vec<u8>> = p.folders().iter().map(|f| session_bytes(f)).collect();
            let probe = ProbeStore::new(p.store.clone());
            probe.fail_global.store(true, Ordering::SeqCst);
            probe.fail_pinned.store(true, Ordering::SeqCst);
            let failing: Arc<dyn VectorStore> = Arc::new(probe);

            let report = sweep_only(&failing, &[&p.ns]).await;
            assert_eq!((report.written, report.failed), (0, 2), "{report:?}");
            for (folder, bytes) in p.folders().iter().zip(before) {
                assert_eq!(session_bytes(folder), bytes, "{}", folder.display());
            }
        })
    }

    /// The `global` rows read fine but the project's pinned rows do not: still
    /// a failed read, never "no project rules".
    #[test]
    fn failed_pinned_read_leaves_files_as_is() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "kept-on-pinned-failure")]).await;
            correct_rule(&p.store, &p.ns, &rule, "never-written-on-pinned-failure").await;
            let before: Vec<Vec<u8>> = p.folders().iter().map(|f| session_bytes(f)).collect();
            let probe = ProbeStore::new(p.store.clone());
            probe.fail_pinned.store(true, Ordering::SeqCst);
            let failing: Arc<dyn VectorStore> = Arc::new(probe);

            let report = sweep_only(&failing, &[&p.ns]).await;
            assert_eq!((report.written, report.failed), (0, 2), "{report:?}");
            for (folder, bytes) in p.folders().iter().zip(before) {
                assert_eq!(session_bytes(folder), bytes, "{}", folder.display());
            }
        })
    }

    /// Tick `gate` until it leaves a sweep out: the claims that built the
    /// project may still be settling into the files.
    async fn settle(gate: &mut SweepGate, store: &Arc<dyn VectorStore>, ns: &str) {
        settle_all(gate, store, &[ns]).await;
    }

    async fn settle_all(gate: &mut SweepGate, store: &Arc<dyn VectorStore>, only: &[&str]) {
        for _ in 0..20 {
            if gate.tick(store, Some(only)).await.is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the gate never left a sweep out on an idle store");
    }

    #[test]
    fn idle_tick_does_no_store_read() {
        locked(async {
            let p = project(&[pinned_rule(&new_id(), "idle-rule")]).await;
            let probe = Arc::new(ProbeStore::new(p.store.clone()));
            let store: Arc<dyn VectorStore> = probe.clone();
            assert!(store.writes_finished().is_some());
            let mut gate = SweepGate::default();
            settle(&mut gate, &store, &p.ns).await;

            probe.reset();
            assert!(gate.tick(&store, Some(&[&p.ns])).await.is_none());
            assert_eq!(
                probe.reads.load(Ordering::SeqCst),
                0,
                "{}",
                probe.breakdown()
            );
        })
    }

    #[test]
    fn store_write_makes_next_tick_sweep() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "gate-old-rule")]).await;
            let mut gate = SweepGate::default();
            settle(&mut gate, &p.store, &p.ns).await;

            correct_rule(&p.store, &p.ns, &rule, "gate-new-rule").await;
            let report = gate.tick(&p.store, Some(&[&p.ns])).await.expect("a sweep");
            assert_eq!(report.written, 2, "{report:?}");
            for folder in p.folders() {
                assert!(has_rule(folder, "gate-new-rule"), "{}", session(folder));
            }
        })
    }

    #[test]
    fn stale_file_without_store_write_makes_next_tick_sweep() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "file-old")]).await;
            let old_bytes = session_bytes(p.repo.path());
            correct_rule(&p.store, &p.ns, &rule, "file-new-and-longer-rule-text").await;
            let mut gate = SweepGate::default();
            settle(&mut gate, &p.store, &p.ns).await;
            assert!(has_rule(p.repo.path(), "file-new-and-longer-rule-text"));

            // A snapshot that read the rules before the correction writes them
            // now: the store sees no write at all.
            let finished = p.store.writes_finished();
            std::fs::write(active_session_path(p.repo.path()), &old_bytes).unwrap();
            assert_eq!(p.store.writes_finished(), finished);

            let report = gate.tick(&p.store, Some(&[&p.ns])).await.expect("a sweep");
            assert_eq!(report.written, 1, "{report:?}");
            assert!(has_rule(p.repo.path(), "file-new-and-longer-rule-text"));
            assert!(!has_rule(p.repo.path(), "file-old"));
        })
    }

    #[test]
    fn failed_or_busy_folder_makes_next_tick_sweep() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "retry-old")]).await;
            let probe = Arc::new(ProbeStore::new(p.store.clone()));
            let store: Arc<dyn VectorStore> = probe.clone();
            let mut gate = SweepGate::default();
            settle(&mut gate, &store, &p.ns).await;

            // A failed rules read: the next tick sweeps again with no write.
            correct_rule(&p.store, &p.ns, &rule, "retry-new").await;
            probe.fail_pinned.store(true, Ordering::SeqCst);
            let report = gate.tick(&store, Some(&[&p.ns])).await.expect("a sweep");
            assert_eq!(report.failed, 2, "{report:?}");
            probe.fail_pinned.store(false, Ordering::SeqCst);
            let held = SessionFileLock::acquire_blocking(&active_session_path(p.repo.path()))
                .expect("hold the cross-process lock");
            let report = gate
                .tick(&store, Some(&[&p.ns]))
                .await
                .expect("a sweep after a failure");
            assert_eq!((report.written, report.busy), (1, 1), "{report:?}");

            // A busy folder: the next tick sweeps again although nothing changed.
            drop(held);
            let report = gate
                .tick(&store, Some(&[&p.ns]))
                .await
                .expect("a sweep after a busy folder");
            assert_eq!(report.written, 1, "{report:?}");
            assert!(
                has_rule(p.repo.path(), "retry-new"),
                "{}",
                session(p.repo.path())
            );
            assert!(gate.tick(&store, Some(&[&p.ns])).await.is_none());
        })
    }

    /// A store write that holds its turn while a tick runs makes the tick
    /// after it reads the store again: the gate's counter moves when the
    /// turn ends, not when it starts. With a counter that moved at the start,
    /// the tick during the write would record the moved value and every tick
    /// after it would be left out.
    #[test]
    fn write_running_across_a_tick_is_swept_after_it_ends() {
        locked_multi_thread(async {
            let p = project(&[pinned_rule(&new_id(), "inflight-rule")]).await;
            let store = p.store.clone();
            let mut gate = SweepGate::default();
            settle(&mut gate, &store, &p.ns).await;

            let entered = Arc::new(AtomicBool::new(false));
            let release = Arc::new(AtomicBool::new(false));
            let writer = {
                let (store, entered, release) = (store.clone(), entered.clone(), release.clone());
                tokio::spawn(async move {
                    let ladybug = crate::traits::AsAny::as_any(store.as_ref())
                        .downcast_ref::<crate::store::LadybugStore>()
                        .expect("the test store is a LadybugStore");
                    ladybug.hold_write_turn_for_test(entered, release).await
                })
            };
            assert!(wait_for(Duration::from_secs(5), || entered.load(Ordering::SeqCst)).await);
            // The tick runs while the write holds its turn; the write ends 200 ms
            // later.
            let releaser = {
                let release = release.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    release.store(true, Ordering::SeqCst);
                }
            };
            let only = [p.ns.as_str()];
            let (_during, ()) = tokio::join!(gate.tick(&store, Some(&only)), releaser);
            writer.await.unwrap().expect("the held write ends");

            assert!(
                gate.tick(&store, Some(&[&p.ns])).await.is_some(),
                "the tick after the write ended reads the store again"
            );
        })
    }

    /// A stale write that lands in a folder after the sweep checked it, while
    /// the sweep goes on to the next folder, is seen by the next tick.
    #[test]
    fn stale_write_mid_sweep_makes_next_tick_sweep() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "midsweep-old")]).await;
            let old_bytes = session_bytes(p.repo.path());
            let mut gate = SweepGate::default();
            settle(&mut gate, &p.store, &p.ns).await;
            correct_rule(&p.store, &p.ns, &rule, "midsweep-new-and-longer").await;

            let repo = dunce::canonicalize(p.repo.path()).unwrap();
            let fired = Arc::new(AtomicBool::new(false));
            let hook: AfterFolder = {
                let (repo, fired) = (repo.clone(), Arc::clone(&fired));
                Arc::new(move |folder: &Path| {
                    if folder == repo && !fired.swap(true, Ordering::SeqCst) {
                        std::fs::write(active_session_path(folder), &old_bytes).unwrap();
                    }
                })
            };
            AFTER_FOLDER.lock().unwrap().push((p.ns.clone(), hook));
            let report = gate.tick(&p.store, Some(&[&p.ns])).await.expect("a sweep");
            AFTER_FOLDER.lock().unwrap().retain(|(ns, _)| ns != &p.ns);
            assert!(fired.load(Ordering::SeqCst));
            assert_eq!(report.written, 2, "{report:?}");
            assert!(
                has_rule(p.repo.path(), "midsweep-old"),
                "the stale write landed"
            );

            let report = gate
                .tick(&p.store, Some(&[&p.ns]))
                .await
                .expect("the next tick sweeps");
            assert_eq!(report.written, 1, "{report:?}");
            assert!(has_rule(p.repo.path(), "midsweep-new-and-longer"));
        })
    }

    #[test]
    fn full_sweep_runs_at_least_every_period() {
        locked(async {
            let p = project(&[pinned_rule(&new_id(), "period-rule")]).await;
            let mut gate = SweepGate {
                full_sweep_every: Duration::from_millis(400),
                ..SweepGate::default()
            };
            settle(&mut gate, &p.store, &p.ns).await;
            assert!(gate.tick(&p.store, Some(&[&p.ns])).await.is_none());
            tokio::time::sleep(Duration::from_millis(450)).await;
            assert!(
                gate.tick(&p.store, Some(&[&p.ns])).await.is_some(),
                "a full sweep is due although nothing changed"
            );
            assert!(gate.tick(&p.store, Some(&[&p.ns])).await.is_none());
            assert_eq!(FULL_SWEEP_EVERY, Duration::from_secs(60));
        })
    }

    #[test]
    fn dropping_the_task_guard_stops_the_timer() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "guard-old")]).await;
            let _scope = scope_rules_sync_for_test(&p.store, &[&p.ns]);
            let task = RulesSyncTask::start(p.store.clone(), Duration::from_millis(50));
            tokio::time::sleep(Duration::from_millis(150)).await;
            drop(task);
            tokio::time::sleep(Duration::from_millis(50)).await;

            correct_rule(&p.store, &p.ns, &rule, "guard-new").await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            for folder in p.folders() {
                assert!(!has_rule(folder, "guard-new"), "{}", session(folder));
            }
        })
    }

    #[test]
    fn timer_runs_sweeps_until_dropped() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "timer-old")]).await;
            let _scope = scope_rules_sync_for_test(&p.store, &[&p.ns]);
            let timer = spawn_rules_sync(p.store.clone(), Duration::from_millis(50));

            let newer = correct_rule_id(&p.store, &p.ns, &rule, "timer-new").await;
            let reached = wait_for(Duration::from_secs(1), || {
                p.folders().iter().all(|f| has_rule(f, "timer-new"))
            })
            .await;
            assert!(
                reached,
                "{} / {}",
                session(p.repo.path()),
                session(&p.worktree)
            );

            timer.abort();
            assert!(timer.await.unwrap_err().is_cancelled());
            correct_rule(&p.store, &p.ns, &newer, "timer-after-stop").await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            for folder in p.folders() {
                assert!(!has_rule(folder, "timer-after-stop"), "{}", session(folder));
            }
        })
    }

    /// Poll `done` every 25 ms until it holds or `limit` passes.
    pub(crate) async fn wait_for(limit: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        done()
    }

    #[test]
    fn empty_rules_result_clears_rules() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "the-last-rule")]).await;
            for folder in p.folders() {
                assert!(has_rule(folder, "the-last-rule"), "{}", session(folder));
            }
            p.store.delete(&p.ns, &rule).await.unwrap();

            let report = sweep_only(&p.store, &[&p.ns]).await;
            assert_eq!(report.written, 2, "{report:?}");
            for folder in p.folders() {
                assert_eq!(
                    session(folder)["golden_rules"],
                    json!([]),
                    "{}",
                    session(folder)
                );
            }
        })
    }

    #[test]
    fn other_fields_keep_their_values() {
        locked(async {
            let p = project(&[pinned_rule(&new_id(), "fresh-rule-text")]).await;
            // Compact, oddly ordered and spaced: the rewrite may re-serialize it,
            // but every value other than the rules must survive.
            let body = format!(
                concat!(
                    "{{\"zeta\":{{\"nested\":[1,2.5,{{\"y\":null}}],\"flag\":true}},  ",
                    "\"golden_rules\":[\"[rule] gone: stale\"],\"namespace\":\"{ns}\",",
                    "\"handoff_note\":\"pick up where we left off\",\"task_id\":\"t-1\",",
                    "\"session_id\":\"ses_a\",\"updated_at\":1700000000123,\"sessions\":{{",
                    "\"ses_a\":{{\"task_id\":\"t-1\",\"task_ids\":[\"t-1\",\"t-2\"],",
                    "\"status\":\"in_progress\",\"updated_at\":5}},",
                    "\"ses_b\":{{\"task_id\":\"t-3\",\"status\":\"in_progress\",",
                    "\"attestation\":\"opaque\"}}}}}}"
                ),
                ns = p.ns
            );
            write_session(p.repo.path(), &body);
            let before: Value = serde_json::from_str(&body).unwrap();

            sweep_only(&p.store, &[&p.ns]).await;
            let after = session(p.repo.path());
            let (before, after) = (before.as_object().unwrap(), after.as_object().unwrap());
            let keys = |m: &Map<String, Value>| m.keys().cloned().collect::<BTreeSet<_>>();
            assert_eq!(keys(before), keys(after));
            for (key, value) in before {
                if key != "golden_rules" {
                    assert_eq!(&after[key], value, "{key}");
                }
            }
            assert!(has_rule(p.repo.path(), "fresh-rule-text"), "{after:?}");
            assert!(!has_rule(p.repo.path(), "stale"), "{after:?}");
        })
    }

    #[test]
    fn skips_missing_nonobject_foreign_and_bad_handoff() {
        locked(async {
            let (_db, store) = temp_store().await;
            let ns = unique_ns();
            store.init(&ns).await.unwrap();
            put(
                &store,
                &ns,
                &new_id(),
                "rule",
                "skip-test-rule",
                json!({ "pinned": true }),
            )
            .await;
            let stale = |extra: Value| {
                let mut body = json!({ "golden_rules": ["[rule] old: stale"] });
                body.as_object_mut()
                    .unwrap()
                    .extend(extra.as_object().unwrap().clone());
                body.to_string()
            };
            let missing = marked_folder(&ns, None);
            let non_object = marked_folder(&ns, Some("[]"));
            let foreign = marked_folder(&ns, Some(&stale(json!({ "namespace": "SomeoneElse" }))));
            let bad_handoff = marked_folder(
                &ns,
                Some(&stale(json!({ "namespace": ns, "handoff_note": 5 }))),
            );
            let no_handoff = marked_folder(&ns, Some(&stale(json!({ "namespace": ns }))));
            let no_namespace = marked_folder(&ns, Some(&stale(json!({}))));
            let kept = [&non_object, &foreign, &bad_handoff];
            for dir in [&missing, &no_handoff, &no_namespace]
                .iter()
                .chain(kept.iter())
            {
                record_session_folder(&ns, dir.path());
            }
            let before: Vec<Vec<u8>> = kept.iter().map(|d| session_bytes(d.path())).collect();

            let report = sweep_only(&store, &[&ns]).await;
            assert_eq!((report.written, report.failed), (2, 0), "{report:?}");
            assert!(
                !active_session_path(missing.path()).exists(),
                "a missing file is not created"
            );
            for (dir, bytes) in kept.iter().zip(before) {
                assert_eq!(session_bytes(dir.path()), bytes, "{}", dir.path().display());
            }
            for dir in [&no_handoff, &no_namespace] {
                assert!(
                    has_rule(dir.path(), "skip-test-rule"),
                    "{}",
                    session(dir.path())
                );
                assert!(!has_rule(dir.path(), "stale"), "{}", session(dir.path()));
            }
            assert_eq!(
                session(no_namespace.path()).get("namespace"),
                None,
                "no field is added"
            );
        })
    }

    #[test]
    fn oversize_result_is_skipped() {
        locked(async {
            let (_db, store) = temp_store().await;
            let ns = unique_ns();
            store.init(&ns).await.unwrap();
            put(
                &store,
                &ns,
                &new_id(),
                "rule",
                "a rule long enough to push the file over its limit",
                json!({ "pinned": true }),
            )
            .await;
            // Just under the limit until the rule line is added.
            let base = json!({ "namespace": ns, "golden_rules": [], "pad": "" });
            let base_len = serde_json::to_string_pretty(&base).unwrap().len();
            let mut near = base.clone();
            near["pad"] = json!("x".repeat(SESSION_FILE_MAX_BYTES - base_len - 8));
            let near_body = serde_json::to_string_pretty(&near).unwrap();
            assert!(near_body.len() <= SESSION_FILE_MAX_BYTES);
            let mut over = base;
            over["pad"] = json!("x".repeat(SESSION_FILE_MAX_BYTES));
            let over_body = serde_json::to_string_pretty(&over).unwrap();
            let near_dir = marked_folder(&ns, Some(&near_body));
            let over_dir = marked_folder(&ns, Some(&over_body));
            record_session_folder(&ns, near_dir.path());
            record_session_folder(&ns, over_dir.path());

            let report = sweep_only(&store, &[&ns]).await;
            assert_eq!(
                (report.written, report.skipped, report.failed),
                (0, 1, 0),
                "the over-limit file is left out before any guard reads it: {report:?}"
            );
            assert_eq!(session_bytes(near_dir.path()), near_body.as_bytes());
            assert_eq!(session_bytes(over_dir.path()), over_body.as_bytes());
        })
    }

    #[test]
    fn unauthorized_folder_is_not_written() {
        locked(async {
            let p = project(&[pinned_rule(&new_id(), "authorized-only-rule")]).await;
            let stale =
                json!({ "namespace": p.ns, "golden_rules": ["[rule] old: stale"] }).to_string();
            // From the record: a markerless folder outside the registry checkout.
            let recorded = tempfile::tempdir().unwrap();
            write_session(recorded.path(), &stale);
            record_session_folder(&p.ns, recorded.path());
            // An older writer's file without a namespace proves nothing either.
            let unnamed = tempfile::tempdir().unwrap();
            let unnamed_body = json!({ "golden_rules": ["[rule] old: stale"] }).to_string();
            write_session(unnamed.path(), &unnamed_body);
            record_session_folder(&p.ns, unnamed.path());
            // From a claim: another git checkout with no marker. The claim itself
            // refuses to write there, so the file is put in place by hand.
            let foreign_repo = git_repo();
            let foreign_task = claim_in(&p.store, &p.ns, foreign_repo.path(), "ses_foreign").await;
            let row = SearchResult {
                id: foreign_task.clone(),
                score: 0.0,
                payload: payload(&p.store, &p.ns, &foreign_task).await,
                evidence: None,
            };
            let claimed_in = gate::task_worktree(&row).expect("the claim records its worktree");
            assert!(
                crate::paths::same_location(&claimed_in, &foreign_repo.path().to_string_lossy()),
                "{claimed_in}"
            );
            write_session(foreign_repo.path(), &stale);

            sweep_only(&p.store, &[&p.ns]).await;
            assert_eq!(session_bytes(recorded.path()), stale.as_bytes());
            assert_eq!(session_bytes(unnamed.path()), unnamed_body.as_bytes());
            assert_eq!(session_bytes(foreign_repo.path()), stale.as_bytes());
            assert!(has_rule(p.repo.path(), "authorized-only-rule"));
        })
    }

    #[test]
    fn busy_folder_does_not_stop_others() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "busy-old-rule")]).await;
            correct_rule(&p.store, &p.ns, &rule, "busy-new-rule").await;
            let held = SessionFileLock::acquire_blocking(&active_session_path(p.repo.path()))
                .expect("hold the cross-process lock");

            let report = sweep_only(&p.store, &[&p.ns]).await;
            assert_eq!((report.written, report.skipped), (1, 1), "{report:?}");
            assert!(
                has_rule(&p.worktree, "busy-new-rule"),
                "{}",
                session(&p.worktree)
            );
            assert!(
                has_rule(p.repo.path(), "busy-old-rule"),
                "{}",
                session(p.repo.path())
            );

            drop(held);
            let report = sweep_only(&p.store, &[&p.ns]).await;
            assert_eq!(report.written, 1, "{report:?}");
            assert!(
                has_rule(p.repo.path(), "busy-new-rule"),
                "{}",
                session(p.repo.path())
            );
        })
    }

    #[test]
    fn claim_worktree_without_registry_row_is_checked() {
        locked(async {
            let (_db, store) = temp_store().await;
            let ns = unique_ns();
            store.init(&ns).await.unwrap();
            let rule = new_id();
            put(
                &store,
                &ns,
                &rule,
                "rule",
                "no-registry-old",
                json!({ "pinned": true }),
            )
            .await;
            let repo = git_repo();
            mark_root(repo.path(), &ns);
            claim_in(&store, &ns, repo.path(), "ses_noreg").await;
            assert!(registry_project_root(&store, &ns).await.unwrap().is_none());
            assert!(
                has_rule(repo.path(), "no-registry-old"),
                "{}",
                session(repo.path())
            );
            // Only the claim's worktree can lead the sweep here.
            forget_recorded_folders(&ns);
            correct_rule(&store, &ns, &rule, "no-registry-new").await;

            let report = sweep_only(&store, &[&ns]).await;
            assert_eq!(report.written, 1, "{report:?}");
            assert!(
                has_rule(repo.path(), "no-registry-new"),
                "{}",
                session(repo.path())
            );
        })
    }

    /// The sweep shares one `global` read across namespaces; each namespace
    /// still gets exactly the rules the claim and snapshot paths read.
    #[tokio::test]
    async fn shared_global_read_matches_the_rules_read() {
        let (_db, store) = temp_store().await;
        put(
            &store,
            "global",
            &new_id(),
            "rule",
            "a global rule",
            json!({}),
        )
        .await;
        let (a, b) = (unique_ns(), unique_ns());
        for (ns, text) in [(&a, "rule of a"), (&b, "rule of b")] {
            store.init(ns).await.unwrap();
            put(
                &store,
                ns,
                &new_id(),
                "fact",
                text,
                json!({ "pinned": true }),
            )
            .await;
        }
        let ids = |rows: Vec<SearchResult>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
        let mut global = None;
        for ns in [&a, &b] {
            let shared = public_golden_rules(&store, ns, &mut global).await.unwrap();
            // With no retired or conflicting row, the claim path and the
            // snapshot path agree.
            let direct = try_collect_golden_rules_public(&store, ns).await.unwrap();
            assert_eq!(shared.len(), 2, "{ns}");
            assert_eq!(ids(shared), ids(direct), "{ns}");
        }
    }

    /// The rules the sweep would write for `namespace`, through its own read.
    async fn public_golden_rules(
        store: &Arc<dyn VectorStore>,
        namespace: &str,
        global: &mut GlobalRows,
    ) -> anyhow::Result<Vec<SearchResult>> {
        let rows = read_rule_rows(store, namespace, global).await?;
        Ok(rules_from(namespace, &rows, chrono::Utc::now().timestamp()))
    }

    /// A pinned row that the snapshot leaves out of the session file (retired,
    /// tombstoned, mesh-conflicting) is left out by the sweep too, and the
    /// sweep leaves a file the real snapshot wrote exactly as it is.
    #[test]
    fn sweep_keeps_the_rows_the_snapshot_keeps() {
        locked(async {
            let p = project(&[pinned_rule(&new_id(), "kept-live-rule")]).await;
            for (text, meta) in [
                (
                    "retired-pinned-row",
                    json!({ "pinned": true, "retired": true }),
                ),
                (
                    "tombstoned-pinned-row",
                    json!({ "pinned": true, "lifecycle_state": "tombstoned" }),
                ),
                (
                    "string-valid-to-pinned-row",
                    json!({ "pinned": true, "valid_to": "2001-01-01T00:00:00Z" }),
                ),
                (
                    "conflicting-pinned-row",
                    json!({ "pinned": true, "mesh": { "conflict": true } }),
                ),
            ] {
                put(&p.store, &p.ns, &new_id(), "rule", text, meta).await;
            }
            let excluded = [
                "retired-pinned-row",
                "tombstoned-pinned-row",
                "string-valid-to-pinned-row",
                "conflicting-pinned-row",
            ];
            crate::server::get_snapshot_for_test(
                json!({ "namespace": p.ns, "project_root": p.repo.path().to_string_lossy() }),
                p.store.clone(),
            )
            .await
            .expect("snapshot");
            assert!(
                has_rule(p.repo.path(), "kept-live-rule"),
                "{}",
                session(p.repo.path())
            );
            let snapshot_bytes = session_bytes(p.repo.path());
            let stale =
                json!({ "namespace": p.ns, "golden_rules": ["[rule] old: stale"] }).to_string();
            write_session(&p.worktree, &stale);

            let report = sweep_only(&p.store, &[&p.ns]).await;
            assert_eq!((report.written, report.unchanged), (1, 1), "{report:?}");
            assert_eq!(
                session_bytes(p.repo.path()),
                snapshot_bytes,
                "the snapshot's file is left as it is"
            );
            for folder in p.folders() {
                assert!(has_rule(folder, "kept-live-rule"), "{}", session(folder));
                for text in excluded {
                    assert!(!has_rule(folder, text), "{text}: {}", session(folder));
                }
            }
        })
    }

    /// While no store write ends, a tick that finds only a changed file
    /// checks it against the kept rule rows and reads nothing from the store.
    #[test]
    fn file_only_change_is_fixed_without_a_store_read() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "cached-old")]).await;
            let old_bytes = session_bytes(p.repo.path());
            correct_rule(&p.store, &p.ns, &rule, "cached-new-and-longer").await;
            let probe = Arc::new(ProbeStore::new(p.store.clone()));
            let store: Arc<dyn VectorStore> = probe.clone();
            let mut gate = SweepGate::default();
            settle(&mut gate, &store, &p.ns).await;

            std::fs::write(active_session_path(p.repo.path()), &old_bytes).unwrap();
            probe.reset();
            let report = gate.tick(&store, Some(&[&p.ns])).await.expect("a check");
            assert_eq!(report.written, 1, "{report:?}");
            assert_eq!(
                probe.reads.load(Ordering::SeqCst),
                0,
                "{}",
                probe.breakdown()
            );
            assert!(has_rule(p.repo.path(), "cached-new-and-longer"));
            assert!(gate.tick(&store, Some(&[&p.ns])).await.is_none());
        })
    }

    /// A failed task listing is a failed read: that namespace is marked for a
    /// retry, and the next tick reads it again instead of waiting for the
    /// full sweep.
    #[test]
    fn failed_discovery_read_makes_next_tick_read_again() {
        locked(async {
            let p = project(&[pinned_rule(&new_id(), "discovery-rule")]).await;
            let probe = Arc::new(ProbeStore::new(p.store.clone()));
            let store: Arc<dyn VectorStore> = probe.clone();
            let mut gate = SweepGate::default();
            probe.fail_tasks.store(true, Ordering::SeqCst);
            TASK_WORKTREES.lock().unwrap().remove(&p.ns);
            let retrying = |gate: &SweepGate| {
                gate.known
                    .as_ref()
                    .is_some_and(|k| k.namespaces.iter().any(|n| n.namespace == p.ns && n.retry))
            };
            assert!(gate.tick(&store, Some(&[&p.ns])).await.is_some());
            assert!(retrying(&gate), "the namespace is marked for a retry");
            probe.fail_tasks.store(false, Ordering::SeqCst);
            probe.reset();
            assert!(gate.tick(&store, Some(&[&p.ns])).await.is_some());
            assert!(probe.reads.load(Ordering::SeqCst) > 0);
            assert!(!retrying(&gate));
            assert!(gate.tick(&store, Some(&[&p.ns])).await.is_none());
        })
    }

    /// An ambiguous registry is an answer: it does not keep the gate open for
    /// the other namespaces, and an idle tick still reads nothing.
    #[test]
    fn ambiguous_registry_keeps_the_gate_closed() {
        locked(async {
            let p = project(&[pinned_rule(&new_id(), "next-to-ambiguous")]).await;
            let ambiguous = unique_ns();
            p.store.init(&ambiguous).await.unwrap();
            for _ in 0..2 {
                put(
                    &p.store,
                    &ambiguous,
                    &new_id(),
                    "fact",
                    "a relocated registry row",
                    json!({ "domain_registry": { "version": 2, "domains": ["a"] } }),
                )
                .await;
            }
            let err = registry_project_root(&p.store, &ambiguous)
                .await
                .expect_err("two marked registry rows");
            assert!(crate::registry::is_ambiguous_registry_error(&err), "{err}");
            let probe = Arc::new(ProbeStore::new(p.store.clone()));
            let store: Arc<dyn VectorStore> = probe.clone();
            let mut gate = SweepGate::default();
            settle_all(&mut gate, &store, &[&p.ns, &ambiguous]).await;

            probe.reset();
            assert!(gate
                .tick(&store, Some(&[&p.ns, &ambiguous]))
                .await
                .is_none());
            assert_eq!(
                probe.reads.load(Ordering::SeqCst),
                0,
                "{}",
                probe.breakdown()
            );
        })
    }

    /// A registry read that fails in one namespace is retried for that
    /// namespace alone; the others keep the rows already read.
    #[test]
    fn transient_registry_failure_rereads_only_that_namespace() {
        locked(async {
            let (_db, store) = temp_store().await;
            let a = project_on(store.clone(), &[pinned_rule(&new_id(), "steady-a")]).await;
            let b = project_on(store.clone(), &[pinned_rule(&new_id(), "flaky-b")]).await;
            let probe = Arc::new(ProbeStore::new(store.clone()));
            let counted: Arc<dyn VectorStore> = probe.clone();
            let only = [a.ns.as_str(), b.ns.as_str()];
            let mut gate = SweepGate::default();
            *probe.fail_reads_in.lock().unwrap() = Some(b.ns.clone());
            assert!(gate.tick(&counted, Some(&only)).await.is_some());
            assert!(gate
                .known
                .as_ref()
                .is_some_and(|k| k.namespaces.iter().any(|n| n.namespace == b.ns && n.retry)));

            *probe.fail_reads_in.lock().unwrap() = None;
            probe.reset();
            assert!(gate.tick(&counted, Some(&only)).await.is_some());
            assert_eq!(
                *probe.read_namespaces.lock().unwrap(),
                BTreeSet::from([b.ns.clone()]),
                "{}",
                probe.breakdown()
            );
            assert!(gate.tick(&counted, Some(&only)).await.is_none());
        })
    }

    /// A folder that only its project marker proved is not written once the
    /// marker is gone, even while the folder's verdict is still kept.
    #[test]
    fn a_folder_whose_marker_is_removed_is_not_written() {
        locked(async {
            let (_db, store) = temp_store().await;
            let ns = unique_ns();
            store.init(&ns).await.unwrap();
            let rule = new_id();
            put(
                &store,
                &ns,
                &rule,
                "rule",
                "marker-old",
                json!({ "pinned": true }),
            )
            .await;
            let body =
                json!({ "namespace": ns, "golden_rules": ["[rule] old: stale"] }).to_string();
            let dir = marked_folder(&ns, Some(&body));
            record_session_folder(&ns, dir.path());
            let report = sweep_only(&store, &[&ns]).await;
            assert_eq!(report.written, 1, "{report:?}");
            assert!(
                has_rule(dir.path(), "marker-old"),
                "{}",
                session(dir.path())
            );

            std::fs::remove_file(dir.path().join(crate::root_marker::ROOT_CONFIG_REL)).unwrap();
            correct_rule(&store, &ns, &rule, "marker-new").await;
            let report = sweep_only(&store, &[&ns]).await;
            assert_eq!(report.written, 0, "{report:?}");
            assert!(
                has_rule(dir.path(), "marker-old"),
                "{}",
                session(dir.path())
            );
            assert!(
                !has_rule(dir.path(), "marker-new"),
                "{}",
                session(dir.path())
            );
        })
    }

    /// Two namespaces that differ only in case are two namespaces: neither
    /// writes the other's rules, whichever is swept first, and a file-only
    /// recheck keeps them apart too.
    #[test]
    fn case_distinct_namespaces_keep_their_own_rules() {
        locked(async {
            let (_db, store) = temp_store().await;
            let upper =
                format!("Rs{}", &uuid::Uuid::new_v4().simple().to_string()[..10]).replace('a', "A");
            let lower = upper.to_lowercase();
            assert_ne!(upper, lower);
            for (ns, text) in [(&upper, "upper-only-rule"), (&lower, "lower-only-rule")] {
                store.init(ns).await.unwrap();
                put(
                    &store,
                    ns,
                    &new_id(),
                    "rule",
                    text,
                    json!({ "pinned": true }),
                )
                .await;
            }
            let stale = |ns: &str| {
                json!({ "namespace": ns, "golden_rules": ["[rule] old: stale"] }).to_string()
            };
            let dir_upper = marked_folder(&upper, Some(&stale(&upper)));
            let dir_lower = marked_folder(&lower, Some(&stale(&lower)));
            record_session_folder(&upper, dir_upper.path());
            record_session_folder(&lower, dir_lower.path());
            // As if the other spelling had found it too: the write guard must
            // still keep it out.
            record_session_folder(&lower, dir_upper.path());
            let check = || {
                assert!(
                    has_rule(dir_upper.path(), "upper-only-rule"),
                    "{}",
                    session(dir_upper.path())
                );
                assert!(
                    !has_rule(dir_upper.path(), "lower-only-rule"),
                    "{}",
                    session(dir_upper.path())
                );
                assert!(
                    has_rule(dir_lower.path(), "lower-only-rule"),
                    "{}",
                    session(dir_lower.path())
                );
                assert!(
                    !has_rule(dir_lower.path(), "upper-only-rule"),
                    "{}",
                    session(dir_lower.path())
                );
            };
            for order in [
                [upper.as_str(), lower.as_str()],
                [lower.as_str(), upper.as_str()],
            ] {
                write_session(dir_upper.path(), &stale(&upper));
                write_session(dir_lower.path(), &stale(&lower));
                sweep_only(&store, &order).await;
                check();
            }
            let only = [upper.as_str(), lower.as_str()];
            let mut gate = SweepGate::default();
            settle_all(&mut gate, &store, &only).await;
            write_session(dir_upper.path(), &stale(&upper));
            let report = gate.tick(&store, Some(&only)).await.expect("a recheck");
            assert_eq!(report.written, 1, "{report:?}");
            check();
        })
    }

    /// A folder whose marker and session file spell the namespace in another
    /// case is the namespace's, as snapshot and claim take it, while the store
    /// holds no namespace of that other spelling: the check refreshes it.
    #[test]
    fn a_case_variant_folder_of_one_namespace_is_refreshed() {
        locked(async {
            let (_db, store) = temp_store().await;
            let upper =
                format!("Rs{}", &uuid::Uuid::new_v4().simple().to_string()[..10]).replace('a', "A");
            let lower = upper.to_lowercase();
            store.init(&lower).await.unwrap();
            put(
                &store,
                &lower,
                &new_id(),
                "rule",
                "variant-rule",
                json!({ "pinned": true }),
            )
            .await;
            let body =
                json!({ "namespace": upper, "golden_rules": ["[rule] old: stale"] }).to_string();
            let dir = marked_folder(&upper, Some(&body));
            record_session_folder(&lower, dir.path());

            let report = sweep_only(&store, &[&lower]).await;
            assert_eq!(report.written, 1, "{report:?}");
            assert!(
                has_rule(dir.path(), "variant-rule"),
                "{}",
                session(dir.path())
            );
        })
    }

    /// A linked worktree removed and its path reused by another checkout is
    /// not written, even while the old folder verdict is still kept.
    #[test]
    fn a_replaced_worktree_is_not_written() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "replace-old")]).await;
            let report = sweep_only(&p.store, &[&p.ns]).await;
            assert_eq!(report.failed, 0, "{report:?}");
            git(
                p.repo.path(),
                &[
                    "worktree",
                    "remove",
                    "--force",
                    p.worktree.to_str().unwrap(),
                ],
            );
            std::fs::create_dir_all(&p.worktree).unwrap();
            git(&p.worktree, &["init", "-q"]);
            let legacy = json!({ "golden_rules": ["[rule] old: stale"] }).to_string();
            write_session(&p.worktree, &legacy);
            correct_rule(&p.store, &p.ns, &rule, "replace-new").await;

            sweep_only(&p.store, &[&p.ns]).await;
            assert_eq!(session_bytes(&p.worktree), legacy.as_bytes());
            assert!(
                has_rule(p.repo.path(), "replace-new"),
                "{}",
                session(p.repo.path())
            );
        })
    }

    /// A registry root named through a link that is pointed at another
    /// checkout no longer proves the first one, even while its folder verdict
    /// is still kept.
    #[cfg(unix)]
    #[test]
    fn a_retargeted_registry_link_stops_the_write() {
        locked(async {
            let (_db, store) = temp_store().await;
            let ns = unique_ns();
            store.init(&ns).await.unwrap();
            let rule = new_id();
            put(
                &store,
                &ns,
                &rule,
                "rule",
                "retarget-old",
                json!({ "pinned": true }),
            )
            .await;
            let (first, second) = (git_repo(), git_repo());
            let links = tempfile::tempdir().unwrap();
            let link = links.path().join("root");
            std::os::unix::fs::symlink(first.path(), &link).unwrap();
            crate::registry::cache_project_root(&store, Some(&emb()), &ns, link.to_str().unwrap())
                .await;
            let legacy = json!({ "golden_rules": ["[rule] old: stale"] }).to_string();
            write_session(first.path(), &legacy);
            record_session_folder(&ns, first.path());
            let report = sweep_only(&store, &[&ns]).await;
            assert_eq!(report.written, 1, "{report:?}");
            assert!(has_rule(first.path(), "retarget-old"));

            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(second.path(), &link).unwrap();
            write_session(first.path(), &legacy);
            correct_rule(&store, &ns, &rule, "retarget-new").await;
            sweep_only(&store, &[&ns]).await;
            assert_eq!(session_bytes(first.path()), legacy.as_bytes());
        })
    }

    /// A marker that cannot be read at write time stops the write, also for
    /// a folder the registry's checkout proved.
    #[test]
    fn an_unreadable_marker_stops_the_write() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "marker-read-old")]).await;
            sweep_only(&p.store, &[&p.ns]).await;
            std::fs::write(p.repo.path().join(crate::root_marker::ROOT_CONFIG_REL), "{").unwrap();
            let before = session_bytes(p.repo.path());
            correct_rule(&p.store, &p.ns, &rule, "marker-read-new").await;

            sweep_only(&p.store, &[&p.ns]).await;
            assert_eq!(session_bytes(p.repo.path()), before);
        })
    }

    /// A git command past its deadline is killed and answers `TimedOut`.
    #[test]
    fn git_output_kills_a_command_at_its_deadline() {
        let started = Instant::now();
        let (out, timed_out) =
            crate::paths::with_git_deadline(Instant::now() + Duration::from_millis(200), || {
                crate::paths::git_output(std::process::Command::new("sleep").arg("30"))
            });
        assert!(timed_out);
        assert_eq!(out.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        // Outside a deadline the command runs as before.
        let out = crate::paths::git_output(&mut std::process::Command::new("true"));
        assert!(out.unwrap().status.success());
    }

    /// A command that exits while a process it left behind still holds its
    /// output open is answered at the deadline, not when that process ends.
    #[cfg(unix)]
    #[test]
    fn git_output_does_not_wait_on_a_left_behind_process() {
        let started = Instant::now();
        let (out, timed_out) =
            crate::paths::with_git_deadline(Instant::now() + Duration::from_millis(300), || {
                crate::paths::git_output(
                    std::process::Command::new("sh").args(["-c", "sleep 30 & exit 0"]),
                )
            });
        assert!(timed_out);
        assert_eq!(out.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    /// A worktree list that could not be read is not kept as an empty list:
    /// the last list stays in use, nothing new is cached, and the namespace
    /// is read again next tick.
    #[test]
    fn a_failed_worktree_list_is_not_cached() {
        locked(async {
            let p = project(&[pinned_rule(&new_id(), "list-rule")]).await;
            let pass = sweep_folders(&p.store, Some(&[&p.ns])).await;
            assert!(pass.known.iter().all(|k| !k.retry));
            let root = dunce::canonicalize(p.repo.path()).unwrap();
            let expire = |lists: &mut HashMap<PathBuf, (Instant, Vec<PathBuf>)>| {
                for (key, (at, _)) in lists.iter_mut() {
                    if dunce::canonicalize(key).is_ok_and(|k| k == root) {
                        *at = Instant::now() - DISCOVERY_TTL * 2;
                    }
                }
            };
            expire(&mut WORKTREE_LISTS.lock().unwrap());
            let kept = |lists: &HashMap<PathBuf, (Instant, Vec<PathBuf>)>| {
                lists
                    .iter()
                    .filter(|(key, _)| dunce::canonicalize(key).is_ok_and(|k| k == root))
                    .map(|(_, (at, list))| (*at, list.clone()))
                    .collect::<Vec<_>>()
            };
            let before = kept(&WORKTREE_LISTS.lock().unwrap());
            assert!(!before.is_empty() && before.iter().all(|(_, l)| !l.is_empty()));

            FAILING_LISTS.lock().unwrap().push(root.clone());
            let pass = sweep_folders(&p.store, Some(&[&p.ns])).await;
            FAILING_LISTS.lock().unwrap().retain(|f| f != &root);
            assert!(pass.known.iter().any(|k| k.namespace == p.ns && k.retry));
            assert_eq!(kept(&WORKTREE_LISTS.lock().unwrap()), before);
            let worktree = dunce::canonicalize(&p.worktree).unwrap();
            assert!(pass
                .known
                .iter()
                .flat_map(|k| k.folders.iter())
                .any(|f| f.path == worktree));
        })
    }

    /// Moves every cached worktree list for `root` past the discovery TTL.
    fn expire_worktree_list(root: &Path) {
        let root = dunce::canonicalize(root).unwrap();
        for (key, (at, _)) in WORKTREE_LISTS.lock().unwrap().iter_mut() {
            if dunce::canonicalize(key).is_ok_and(|k| k == root) {
                *at = Instant::now() - DISCOVERY_TTL * 2;
            }
        }
    }

    fn cached_worktree_list(root: &Path) -> Option<Vec<PathBuf>> {
        let root = dunce::canonicalize(root).unwrap();
        WORKTREE_LISTS
            .lock()
            .unwrap()
            .iter()
            .find(|(key, _)| dunce::canonicalize(key).is_ok_and(|k| k == root))
            .map(|(_, (_, list))| list.clone())
    }

    /// A registered project folder that is not a git checkout is brought up
    /// to date on every sweep, and its discovery is a complete answer.
    #[test]
    fn a_registered_folder_without_git_is_refreshed() {
        locked(async {
            let (_db, store) = temp_store().await;
            let ns = unique_ns();
            store.init(&ns).await.unwrap();
            let rule = new_id();
            put(
                &store,
                &ns,
                &rule,
                "rule",
                "plain-old",
                json!({ "pinned": true }),
            )
            .await;
            let dir = marked_folder(
                &ns,
                Some(&json!({ "namespace": ns, "golden_rules": [] }).to_string()),
            );
            crate::registry::cache_project_root(
                &store,
                Some(&emb()),
                &ns,
                dir.path().to_str().unwrap(),
            )
            .await;
            let pass = sweep_folders(&store, Some(&[&ns])).await;
            assert_eq!(pass.report.written, 1, "{:?}", pass.report);
            assert!(pass.known.iter().all(|k| !k.retry));
            assert!(has_rule(dir.path(), "plain-old"), "{}", session(dir.path()));

            correct_rule(&store, &ns, &rule, "plain-new").await;
            let report = sweep_only(&store, &[&ns]).await;
            assert_eq!(report.written, 1, "{report:?}");
            assert!(has_rule(dir.path(), "plain-new"), "{}", session(dir.path()));
        })
    }

    /// A checkout whose `git worktree list` exits non-zero keeps its last
    /// list and is read again next tick, rather than being cached as empty.
    #[test]
    fn a_failing_git_keeps_the_last_worktree_list() {
        locked(async {
            let p = project(&[pinned_rule(&new_id(), "exit-rule")]).await;
            let pass = sweep_folders(&p.store, Some(&[&p.ns])).await;
            assert!(pass.known.iter().all(|k| !k.retry));
            let before = cached_worktree_list(p.repo.path()).expect("a list");
            assert!(before.len() >= 2, "{before:?}");
            expire_worktree_list(p.repo.path());
            // A config git cannot parse: every git command in the checkout
            // exits non-zero.
            std::fs::write(p.repo.path().join(".git").join("config"), "[core\n").unwrap();

            let pass = sweep_folders(&p.store, Some(&[&p.ns])).await;
            assert!(pass.known.iter().any(|k| k.namespace == p.ns && k.retry));
            assert_eq!(cached_worktree_list(p.repo.path()), Some(before));
        })
    }

    /// One checkout's refresh does not drop another checkout's last list.
    #[test]
    fn a_refresh_keeps_other_checkouts_last_lists() {
        locked(async {
            let (first, second) = (git_repo(), git_repo());
            for repo in [&first, &second] {
                let (list, answered) = checkout_worktrees(repo.path()).await;
                assert!(answered && !list.is_empty(), "{list:?}");
                expire_worktree_list(repo.path());
            }
            let kept = cached_worktree_list(second.path()).expect("a list");
            assert!(checkout_worktrees(first.path()).await.1);
            let failing = dunce::canonicalize(second.path()).unwrap();
            FAILING_LISTS.lock().unwrap().push(failing.clone());
            let (list, answered) = checkout_worktrees(second.path()).await;
            FAILING_LISTS.lock().unwrap().retain(|f| f != &failing);
            assert!(!answered);
            assert_eq!(list, kept);
        })
    }

    /// A case spelling counts against a variant only while the store still
    /// lists it: once its last row is gone, the variant folder is written.
    #[test]
    fn a_spelling_gone_from_the_store_stops_counting() {
        locked(async {
            let (_db, store) = temp_store().await;
            let upper =
                format!("Rs{}", &uuid::Uuid::new_v4().simple().to_string()[..10]).replace('a', "A");
            let lower = upper.to_lowercase();
            let upper_row = new_id();
            store.init(&upper).await.unwrap();
            store.init(&lower).await.unwrap();
            put(
                &store,
                &upper,
                &upper_row,
                "fact",
                "upper exists",
                json!({}),
            )
            .await;
            put(
                &store,
                &lower,
                &new_id(),
                "rule",
                "lower-rule",
                json!({ "pinned": true }),
            )
            .await;
            let body =
                json!({ "namespace": upper, "golden_rules": ["[rule] old: stale"] }).to_string();
            let dir = marked_folder(&upper, Some(&body));
            record_session_folder(&lower, dir.path());

            sweep_only(&store, &[&lower]).await;
            assert!(
                !has_rule(dir.path(), "lower-rule"),
                "{}",
                session(dir.path())
            );

            store.delete(&upper, &upper_row).await.unwrap();
            assert!(!store.list_namespaces().await.unwrap().contains(&upper));
            let report = sweep_only(&store, &[&lower]).await;
            assert_eq!(report.written, 1, "{report:?}");
            assert!(
                has_rule(dir.path(), "lower-rule"),
                "{}",
                session(dir.path())
            );
        })
    }

    /// At the deadline nothing keeps reading the command's output: a process
    /// git left behind that writes later finds the pipe closed.
    #[cfg(unix)]
    #[test]
    fn git_output_lets_go_of_the_pipe_at_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("late-write-status");
        let (out, timed_out) =
            crate::paths::with_git_deadline(Instant::now() + Duration::from_millis(200), || {
                crate::paths::git_output(std::process::Command::new("sh").args([
                    "-c",
                    "(sleep 1; echo late; echo $? > \"$1\") & exit 0",
                    "sh",
                    mark.to_str().unwrap(),
                ]))
            });
        assert!(timed_out);
        assert_eq!(out.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        std::thread::sleep(Duration::from_millis(2000));
        // Killed by SIGPIPE (no file) or a failed write (non-zero status).
        let status = std::fs::read_to_string(&mark).unwrap_or_default();
        assert_ne!(status.trim(), "0", "the late write found a reader");
    }

    /// A folder check whose git hangs is stopped at its limit; the other
    /// namespaces in the same sweep are still brought up to date.
    #[test]
    fn a_hung_git_check_does_not_stall_other_namespaces() {
        locked(async {
            let (_db, store) = temp_store().await;
            let (healthy, hung) = (unique_ns(), unique_ns());
            let mut dirs = Vec::new();
            for ns in [&healthy, &hung] {
                store.init(ns).await.unwrap();
                put(
                    &store,
                    ns,
                    &new_id(),
                    "rule",
                    &format!("rule-of-{ns}"),
                    json!({ "pinned": true }),
                )
                .await;
                let body =
                    json!({ "namespace": ns, "golden_rules": ["[rule] old: stale"] }).to_string();
                let dir = marked_folder(ns, Some(&body));
                record_session_folder(ns, dir.path());
                dirs.push(dir);
            }
            HANGING_CHECKS.lock().unwrap().push(hung.clone());
            let started = Instant::now();
            let report = sweep_only(&store, &[&hung, &healthy]).await;
            let took = started.elapsed();
            HANGING_CHECKS.lock().unwrap().retain(|ns| ns != &hung);
            assert!(took < GIT_CHECK_LIMIT * 3, "{took:?}");
            assert_eq!(report.written, 1, "{report:?}");
            assert!(has_rule(dirs[0].path(), &format!("rule-of-{healthy}")));
            assert!(!has_rule(dirs[1].path(), &format!("rule-of-{hung}")));
            // The hung folder's verdict was not kept: the next sweep checks it.
            let report = sweep_only(&store, &[&hung]).await;
            assert_eq!(report.written, 1, "{report:?}");
        })
    }

    /// A pipe in a session file's place is skipped without opening it, by the
    /// sweep and by the gate's file check; the healthy namespace beside it is
    /// still brought up to date.
    #[cfg(unix)]
    #[test]
    fn a_pipe_in_place_of_a_session_file_does_not_hold_the_sweep() {
        locked(async {
            let (_db, store) = temp_store().await;
            let (healthy, piped) = (unique_ns(), unique_ns());
            let mut dirs = Vec::new();
            for ns in [&healthy, &piped] {
                store.init(ns).await.unwrap();
                put(
                    &store,
                    ns,
                    &new_id(),
                    "rule",
                    &format!("rule-of-{ns}"),
                    json!({ "pinned": true }),
                )
                .await;
                let body =
                    json!({ "namespace": ns, "golden_rules": ["[rule] old: stale"] }).to_string();
                let dir = marked_folder(ns, Some(&body));
                record_session_folder(ns, dir.path());
                dirs.push(dir);
            }
            let pipe = active_session_path(dirs[1].path());
            std::fs::remove_file(&pipe).unwrap();
            let made = std::process::Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap();
            assert!(made.success());

            let only = [piped.as_str(), healthy.as_str()];
            let mut gate = SweepGate::default();
            let started = Instant::now();
            let report =
                tokio::time::timeout(Duration::from_secs(20), gate.tick(&store, Some(&only)))
                    .await
                    .expect("the sweep finished")
                    .expect("the first tick sweeps");
            assert_eq!(report.written, 1, "{report:?}");
            assert!(has_rule(dirs[0].path(), &format!("rule-of-{healthy}")));
            // The next tick compares file stamps, the pipe's among them.
            tokio::time::timeout(Duration::from_secs(20), gate.tick(&store, Some(&only)))
                .await
                .expect("the gate check finished");
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "{:?}",
                started.elapsed()
            );
            use std::os::unix::fs::FileTypeExt;
            assert!(std::fs::symlink_metadata(&pipe)
                .unwrap()
                .file_type()
                .is_fifo());
        })
    }

    /// The next full sweep is due a full period after the last one started:
    /// a slow sweep does not push it back by its own length.
    #[test]
    fn full_sweep_period_counts_from_the_start() {
        locked(async {
            let p = project(&[pinned_rule(&new_id(), "period-start-rule")]).await;
            let probe = Arc::new(ProbeStore::new(p.store.clone()));
            let store: Arc<dyn VectorStore> = probe.clone();
            let mut gate = SweepGate {
                full_sweep_every: Duration::from_millis(400),
                ..SweepGate::default()
            };
            let hook: AfterFolder =
                Arc::new(|_: &Path| std::thread::sleep(Duration::from_millis(200)));
            AFTER_FOLDER.lock().unwrap().push((p.ns.clone(), hook));
            let started = Instant::now();
            assert!(gate.tick(&store, Some(&[&p.ns])).await.is_some());
            AFTER_FOLDER.lock().unwrap().retain(|(ns, _)| ns != &p.ns);
            assert!(started.elapsed() >= Duration::from_millis(400));
            tokio::time::sleep(Duration::from_millis(50)).await;
            probe.reset();
            assert!(gate.tick(&store, Some(&[&p.ns])).await.is_some());
            assert!(probe.reads.load(Ordering::SeqCst) > 0, "a full sweep ran");
        })
    }

    /// A tick that lands just short of the full-sweep period, within the
    /// slack, still runs the full sweep rather than waiting a tick more.
    #[test]
    fn full_sweep_due_within_the_slack() {
        locked(async {
            let p = project(&[pinned_rule(&new_id(), "slack-rule")]).await;
            let probe = Arc::new(ProbeStore::new(p.store.clone()));
            let store: Arc<dyn VectorStore> = probe.clone();
            let mut gate = SweepGate {
                full_sweep_every: Duration::from_secs(4),
                slack: Duration::from_millis(3500),
                ..SweepGate::default()
            };
            settle(&mut gate, &store, &p.ns).await;
            // Past the period less the slack: due, though short of the period.
            let since = gate.last_sweep.expect("a sweep ran").elapsed();
            tokio::time::sleep(Duration::from_millis(600).saturating_sub(since)).await;
            probe.reset();
            assert!(gate.tick(&store, Some(&[&p.ns])).await.is_some());
            assert!(probe.reads.load(Ordering::SeqCst) > 0, "a full sweep ran");
        })
    }

    /// A stale write of exactly the same size, with the same modification
    /// time, is still seen by the next tick.
    #[test]
    fn equal_size_stale_write_in_the_same_mtime_is_seen() {
        locked(async {
            let rule = new_id();
            let p = project(&[pinned_rule(&rule, "equal-old-aa")]).await;
            let newer = correct_rule_id(&p.store, &p.ns, &rule, "equal-new-bb").await;
            let mut gate = SweepGate::default();
            settle(&mut gate, &p.store, &p.ns).await;
            let path = active_session_path(p.repo.path());
            let current = std::fs::read_to_string(&path).unwrap();
            assert!(current.contains("equal-new-bb"));
            let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
            let stale = current
                .replace(&newer, &rule)
                .replace("equal-new-bb", "equal-old-aa");
            assert_eq!(stale.len(), current.len());
            std::fs::write(&path, &stale).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(mtime)
                .unwrap();

            let report = gate.tick(&p.store, Some(&[&p.ns])).await.expect("a check");
            assert_eq!(report.written, 1, "{report:?}");
            assert!(has_rule(p.repo.path(), "equal-new-bb"));
        })
    }

    #[test]
    fn a_claim_write_records_its_folder() {
        locked(async {
            let p = project(&[]).await;
            let recorded = recorded_folders(&p.ns);
            for folder in p.folders() {
                let canonical = dunce::canonicalize(folder).unwrap();
                assert!(
                    recorded.contains(&canonical),
                    "{} in {recorded:?}",
                    canonical.display()
                );
            }
        })
    }

    /// Claim and snapshot latency on a COPY of a real store, with no rules
    /// check running, with the gated timer and a session that rewrites its
    /// file every 2 s, and with full sweeps back to back. Set
    /// NEUROSTRATA_RULES_SYNC_STORE_COPY (and NEUROSTRATA_RULES_SYNC_DIMS,
    /// default 768); NEUROSTRATA_RULES_SYNC_NAMESPACE defaults to NeuroStrata.
    /// Never point it at a live daemon's database: the claims write to it.
    /// The copy names real checkouts, so the sweeps here write session files
    /// only inside the benchmark's own temp folders, and the claims and
    /// snapshots write only there too.
    #[ignore = "needs a copied store: NEUROSTRATA_RULES_SYNC_STORE_COPY"]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn claim_and_snapshot_latency_on_a_store_copy() {
        let db = std::env::var("NEUROSTRATA_RULES_SYNC_STORE_COPY")
            .expect("set NEUROSTRATA_RULES_SYNC_STORE_COPY to a copied ladybug.db");
        let dims = std::env::var("NEUROSTRATA_RULES_SYNC_DIMS")
            .ok()
            .and_then(|d| d.parse().ok())
            .unwrap_or(768);
        let ns = std::env::var("NEUROSTRATA_RULES_SYNC_NAMESPACE")
            .unwrap_or_else(|_| "NeuroStrata".to_string());
        let store: Arc<dyn VectorStore> =
            Arc::new(crate::store::LadybugStore::new(&db, dims).expect("open store copy"));
        // Two session folders of the namespace, as two running sessions have.
        let folders: Vec<tempfile::TempDir> = (0..2)
            .map(|_| {
                let dir = marked_folder(&ns, None);
                record_session_folder(&ns, dir.path());
                dir
            })
            .collect();
        let roots: Vec<&Path> = folders.iter().map(|d| d.path()).collect();
        let _writes = write_only_under_for_test(&roots);
        let task = store
            .list(&ns, None, Some("task"))
            .await
            .unwrap()
            .into_iter()
            .find(|r| gate::task_status(r) == Status::Open)
            .expect("an open task in the copy")
            .id;
        let claim = |store: Arc<dyn VectorStore>| {
            let (ns, task) = (ns.clone(), task.clone());
            let folder = folders[0].path().to_path_buf();
            async move {
                let started = Instant::now();
                let reply = super::super::handle_task_claim(
                    json!({
                        "namespace": ns, "id": task, "assignee": "latency",
                        "session_id": "ses_latency", "worktree": folder.to_string_lossy()
                    }),
                    store,
                )
                .await;
                assert!(!reply.starts_with("ERROR"), "{reply}");
                started.elapsed()
            }
        };
        let snapshot = |store: Arc<dyn VectorStore>| {
            let ns = ns.clone();
            let folder = folders[1].path().to_path_buf();
            async move {
                let started = Instant::now();
                crate::server::get_snapshot_for_test(
                    json!({ "namespace": ns, "project_root": folder.to_string_lossy() }),
                    store,
                )
                .await
                .expect("snapshot");
                started.elapsed()
            }
        };
        let percentiles = |mut v: Vec<Duration>| {
            v.sort();
            let at = |q: f64| v[((v.len() as f64 - 1.0) * q).round() as usize].as_millis();
            format!("p50={}ms p95={}ms max={}ms", at(0.5), at(0.95), at(1.0))
        };
        async fn measure<F, Fut>(n: usize, f: F) -> Vec<Duration>
        where
            F: Fn() -> Fut,
            Fut: std::future::Future<Output = Duration>,
        {
            let mut out = Vec::with_capacity(n);
            for _ in 0..n {
                out.push(f().await);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            out
        }
        // Warm the store's pages first.
        claim(store.clone()).await;
        snapshot(store.clone()).await;
        let n = 20;
        for mode in [
            "no check",
            "timer + 2 s file rewrites",
            "full sweeps back to back",
        ] {
            let stop = Arc::new(AtomicBool::new(false));
            let mut background = Vec::new();
            match mode {
                "timer + 2 s file rewrites" => {
                    background.push({
                        let (store, stop) = (store.clone(), stop.clone());
                        tokio::spawn(async move {
                            let mut gate = SweepGate::default();
                            while !stop.load(Ordering::SeqCst) {
                                gate.tick(&store, None).await;
                                tokio::time::sleep(RULES_SYNC_INTERVAL).await;
                            }
                        })
                    });
                    background.push({
                        let (stop, file) = (stop.clone(), active_session_path(folders[1].path()));
                        tokio::spawn(async move {
                            let mut i = 0u64;
                            while !stop.load(Ordering::SeqCst) {
                                if let Ok(text) = std::fs::read_to_string(&file) {
                                    if let Ok(Value::Object(mut m)) = serde_json::from_str(&text) {
                                        i += 1;
                                        m.insert("working_set".into(), json!({ "turn": i }));
                                        let _ = harness_plugins::write_atomically(
                                            &file,
                                            &Value::Object(m).to_string(),
                                        );
                                    }
                                }
                                tokio::time::sleep(Duration::from_secs(2)).await;
                            }
                        })
                    });
                }
                "full sweeps back to back" => background.push({
                    let (store, stop) = (store.clone(), stop.clone());
                    tokio::spawn(async move {
                        while !stop.load(Ordering::SeqCst) {
                            sync_golden_rules_once(&store).await;
                        }
                    })
                }),
                _ => {}
            }
            let sweep = Instant::now();
            let one = sync_golden_rules_once(&store).await;
            let one_ms = sweep.elapsed().as_millis();
            let claims = measure(n, || claim(store.clone())).await;
            let snapshots = measure(n, || snapshot(store.clone())).await;
            stop.store(true, Ordering::SeqCst);
            for task in background {
                task.abort();
            }
            println!(
                "latency [{mode}]: claim {} | snapshot {} | one sweep {one_ms}ms (folders written={} unchanged={})",
                percentiles(claims),
                percentiles(snapshots),
                one.written,
                one.unchanged
            );
        }
    }

    /// The cost of one sweep over a COPY of a real store. Set
    /// NEUROSTRATA_RULES_SYNC_STORE_COPY to the copied `ladybug.db` and
    /// NEUROSTRATA_RULES_SYNC_DIMS to its embedding size (default 768). Never
    /// point it at a live daemon's database. The copy names real checkouts,
    /// so this is a dry run: it reads and compares, and writes no session
    /// file.
    #[ignore = "needs a copied store: NEUROSTRATA_RULES_SYNC_STORE_COPY"]
    #[tokio::test(flavor = "multi_thread")]
    async fn sweep_cost_on_a_store_copy() {
        let db = std::env::var("NEUROSTRATA_RULES_SYNC_STORE_COPY")
            .expect("set NEUROSTRATA_RULES_SYNC_STORE_COPY to a copied ladybug.db");
        let dims = std::env::var("NEUROSTRATA_RULES_SYNC_DIMS")
            .ok()
            .and_then(|d| d.parse().ok())
            .unwrap_or(768);
        let inner: Arc<dyn VectorStore> =
            Arc::new(crate::store::LadybugStore::new(&db, dims).expect("open store copy"));
        let probe = Arc::new(ProbeStore::new(inner));
        let store: Arc<dyn VectorStore> = probe.clone();
        // A dry run: the copy names real checkouts, so no session file is
        // written; the sweep still reads and compares everything.
        let _writes = write_only_under_for_test(&[]);
        for round in ["cold", "warm"] {
            probe.reset();
            let report = sync_golden_rules_once(&store).await;
            println!(
                "rules_sync cost ({round}): written={} unchanged={} skipped={} failed={} \
                 store_reads={} rows={} elapsed_ms={}",
                report.written,
                report.unchanged,
                report.skipped,
                report.failed,
                probe.reads.load(Ordering::SeqCst),
                probe.rows.load(Ordering::SeqCst),
                report.elapsed.as_millis()
            );
            println!("  by read: {}", probe.breakdown());
        }
        // The folders a copy names may not exist on this machine, so the sweep
        // above can skip every rules read. This is the store side of a sweep
        // in which every namespace it knows has a folder to check.
        // Which namespaces would have a folder: a registry root or a task in
        // progress. Decided before the counters start.
        let names = store.list_namespaces().await.unwrap();
        let mut known = Vec::new();
        for ns in &names {
            let registry = registry_project_root(&store, ns).await.ok().flatten();
            let tasks = store.list(ns, None, Some("task")).await.unwrap_or_default();
            let working = tasks
                .iter()
                .any(|r| gate::task_status(r) == Status::InProgress);
            if registry.is_some() || working {
                known.push(ns.clone());
            }
        }
        probe.reset();
        let started = Instant::now();
        let mut global = None;
        let mut rules = 0usize;
        for ns in store.list_namespaces().await.unwrap() {
            namespace_folders(&store, &ns).await;
            if known.contains(&ns) {
                rules += public_golden_rules(&store, &ns, &mut global)
                    .await
                    .map(|r| r.len())
                    .unwrap_or(0);
            }
        }
        let known = known.len();
        println!(
            "rules_sync store side: namespaces={} known={known} golden_rules={rules} \
             store_reads={} rows={} elapsed_ms={}",
            names.len(),
            probe.reads.load(Ordering::SeqCst),
            probe.rows.load(Ordering::SeqCst),
            started.elapsed().as_millis()
        );
        println!("  by read: {}", probe.breakdown());
    }

    /// Delegates to a real store, counting reads and rows, and can fail the
    /// two reads behind the Golden Rules.
    struct ProbeStore {
        inner: Arc<dyn VectorStore>,
        fail_global: AtomicBool,
        fail_pinned: AtomicBool,
        fail_tasks: AtomicBool,
        /// Reads in this namespace fail, as a transient store error would.
        fail_reads_in: Mutex<Option<String>>,
        /// Every namespace other than `global` a read touched.
        read_namespaces: Mutex<BTreeSet<String>>,
        reads: AtomicUsize,
        rows: AtomicUsize,
        /// Per read kind: calls, rows and time spent.
        spent: Mutex<std::collections::BTreeMap<String, (usize, usize, Duration)>>,
    }

    impl ProbeStore {
        fn new(inner: Arc<dyn VectorStore>) -> Self {
            Self {
                inner,
                fail_global: AtomicBool::new(false),
                fail_pinned: AtomicBool::new(false),
                fail_tasks: AtomicBool::new(false),
                fail_reads_in: Mutex::new(None),
                read_namespaces: Mutex::new(BTreeSet::new()),
                reads: AtomicUsize::new(0),
                rows: AtomicUsize::new(0),
                spent: Mutex::new(std::collections::BTreeMap::new()),
            }
        }

        fn count<T>(&self, kind: &str, rows: &anyhow::Result<Vec<T>>, took: Duration) {
            let n = rows.as_ref().map(Vec::len).unwrap_or(0);
            self.tally(kind, n, took);
        }

        fn saw(&self, namespace: &str) {
            if namespace != "global" {
                self.read_namespaces
                    .lock()
                    .unwrap()
                    .insert(namespace.to_string());
            }
        }

        fn failing(&self, namespace: &str) -> bool {
            self.fail_reads_in.lock().unwrap().as_deref() == Some(namespace)
        }

        fn tally(&self, kind: &str, n: usize, took: Duration) {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.rows.fetch_add(n, Ordering::SeqCst);
            let mut spent = self.spent.lock().unwrap();
            let entry = spent.entry(kind.to_string()).or_default();
            entry.0 += 1;
            entry.1 += n;
            entry.2 += took;
        }

        fn reset(&self) {
            self.read_namespaces.lock().unwrap().clear();
            self.reads.store(0, Ordering::SeqCst);
            self.rows.store(0, Ordering::SeqCst);
            self.spent.lock().unwrap().clear();
        }

        fn breakdown(&self) -> String {
            self.spent
                .lock()
                .unwrap()
                .iter()
                .map(|(k, (calls, rows, took))| {
                    format!("{k}: calls={calls} rows={rows} ms={}", took.as_millis())
                })
                .collect::<Vec<_>>()
                .join("; ")
        }
    }

    impl crate::traits::AsAny for ProbeStore {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[async_trait::async_trait]
    impl VectorStore for ProbeStore {
        async fn init(&self, namespace: &str) -> anyhow::Result<()> {
            self.inner.init(namespace).await
        }

        async fn active_generation_snapshot(
            &self,
            namespace: &str,
        ) -> anyhow::Result<Vec<(String, u64, u64)>> {
            self.inner.active_generation_snapshot(namespace).await
        }

        async fn upsert(
            &self,
            namespace: &str,
            id: &str,
            vector: Vec<f32>,
            payload: MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            self.inner.upsert(namespace, id, vector, payload).await
        }

        async fn search(
            &self,
            namespace: &str,
            vector: Vec<f32>,
            limit: usize,
            include_tasks: bool,
            include_archived: bool,
        ) -> anyhow::Result<Vec<SearchResult>> {
            self.inner
                .search(namespace, vector, limit, include_tasks, include_archived)
                .await
        }

        async fn delete(&self, namespace: &str, id: &str) -> anyhow::Result<()> {
            self.inner.delete(namespace, id).await
        }

        async fn clear_ingested(&self, namespace: &str) -> anyhow::Result<()> {
            self.inner.clear_ingested(namespace).await
        }

        async fn relink_edges(&self, namespace: &str, source_key: &str) -> anyhow::Result<usize> {
            self.inner.relink_edges(namespace, source_key).await
        }

        async fn list(
            &self,
            namespace: &str,
            user_id: Option<&str>,
            memory_type: Option<&str>,
        ) -> anyhow::Result<Vec<SearchResult>> {
            if namespace == "global" && self.fail_global.load(Ordering::SeqCst) {
                anyhow::bail!("injected rules read failure");
            }
            if memory_type == Some("task") && self.fail_tasks.load(Ordering::SeqCst) {
                anyhow::bail!("injected task listing failure");
            }
            let started = Instant::now();
            self.saw(namespace);
            if self.failing(namespace) {
                anyhow::bail!("injected read failure in {namespace}");
            }
            let out = self.inner.list(namespace, user_id, memory_type).await;
            let kind = match (namespace, memory_type) {
                ("global", _) => "list global",
                (_, Some("task")) => "list tasks",
                _ => "list other",
            };
            self.count(kind, &out, started.elapsed());
            out
        }

        async fn list_pinned(&self, namespace: &str) -> anyhow::Result<Vec<SearchResult>> {
            if self.fail_pinned.load(Ordering::SeqCst) {
                anyhow::bail!("injected rules read failure");
            }
            let started = Instant::now();
            self.saw(namespace);
            let out = self.inner.list_pinned(namespace).await;
            self.count("list_pinned", &out, started.elapsed());
            out
        }

        async fn list_metadata_containing(
            &self,
            namespace: &str,
            needle: &str,
        ) -> anyhow::Result<Vec<SearchResult>> {
            let started = Instant::now();
            self.saw(namespace);
            let out = self.inner.list_metadata_containing(namespace, needle).await;
            self.count("list_metadata_containing", &out, started.elapsed());
            out
        }

        async fn list_marked_registry_rows(
            &self,
            namespace: &str,
            limit: usize,
        ) -> anyhow::Result<Vec<SearchResult>> {
            let started = Instant::now();
            self.saw(namespace);
            let out = self.inner.list_marked_registry_rows(namespace, limit).await;
            self.count("list_marked_registry_rows", &out, started.elapsed());
            out
        }

        async fn get(
            &self,
            namespace: &str,
            id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
            let started = Instant::now();
            self.saw(namespace);
            if self.failing(namespace) {
                anyhow::bail!("injected read failure in {namespace}");
            }
            let out = self.inner.get(namespace, id).await;
            let n = usize::from(matches!(&out, Ok(Some(_))));
            self.tally("get", n, started.elapsed());
            out
        }

        async fn relocate(
            &self,
            id: &str,
            from: &str,
            to: &str,
        ) -> anyhow::Result<crate::traits::RelocateOutcome> {
            self.inner.relocate(id, from, to).await
        }

        async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
            let started = Instant::now();
            let out = self.inner.list_namespaces().await;
            self.count("list_namespaces", &out, started.elapsed());
            out
        }

        async fn export_graph(
            &self,
            include_retired: bool,
            include_archived: bool,
            project_contexts: &HashMap<String, PathBuf>,
            anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
        ) -> anyhow::Result<Value> {
            self.inner
                .export_graph(
                    include_retired,
                    include_archived,
                    project_contexts,
                    anchor_override,
                )
                .await
        }

        async fn increment_access_count(&self, namespace: &str, id: &str) -> anyhow::Result<()> {
            self.inner.increment_access_count(namespace, id).await
        }

        async fn export_database(&self, dir: &str) -> anyhow::Result<()> {
            self.inner.export_database(dir).await
        }

        async fn checkpoint(&self) -> anyhow::Result<()> {
            self.inner.checkpoint().await
        }

        fn writes_finished(&self) -> Option<u64> {
            self.inner.writes_finished()
        }
    }
}
