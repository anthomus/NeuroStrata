//! The file a project's board is kept in, one page per project.

use super::board::{self, Board};
use super::task_rows;
use crate::model_choice::write_file_atomically;
use crate::store::task_changes::TaskChanges;
use crate::traits::{SearchResult, VectorStore};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Mutex, OwnedMutexGuard};

const NAME_CHARS: usize = 60;
/// How long a stopping daemon goes on writing pages.
const LAST_PASS: Duration = Duration::from_secs(1);

/// `boards/` in the folder of the credentials a daemon and its commands
/// share, so a daemon started with a folder of its own leaves the user's
/// pages alone. None in tests.
pub(crate) fn boards_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    boards_dir_in(
        crate::daemon::token_dir_from_env(),
        dirs::home_dir().map(|_| crate::embed::config_dir()),
    )
}

/// None for a relative folder, which could be in a repository.
fn boards_dir_in(token_dir: Option<PathBuf>, config_dir: Option<PathBuf>) -> Option<PathBuf> {
    token_dir
        .or(config_dir)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("boards"))
}

/// The readable part of the file name: the same for two spellings of a
/// namespace that differ in case.
fn readable_name(namespace: &str) -> String {
    namespace
        .chars()
        .take(NAME_CHARS)
        .map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9' | '-' | '_') => c,
            _ => '-',
        })
        .collect()
}

/// `example-project-1a2b3c4d.html`. The hash is of the exact namespace: two
/// namespaces can differ only in case or in a character that is replaced, and
/// `con` alone is a reserved name on Windows.
pub(crate) fn file_name(namespace: &str) -> String {
    let hash = hex::encode(Sha256::digest(namespace.as_bytes()));
    format!("{}-{}.html", readable_name(namespace), &hash[..8])
}

/// The page of `namespace` in `dir`, for a caller that cannot ask the store
/// how the namespace is spelled: the exact one, else the only one of a
/// namespace that differs in nothing but case.
pub(crate) fn find_page(dir: &Path, namespace: &str) -> Option<PathBuf> {
    let exact = dir.join(file_name(namespace));
    if exact.is_file() {
        return Some(exact);
    }
    // `a.b` and `a:b` have the same readable name, so the page itself is asked.
    let readable = readable_name(namespace);
    let mut like = pages(dir)
        .filter(|(name, _)| *name == readable)
        .map(|(_, path)| path)
        .filter(|path| {
            namespace_on(path).is_some_and(|other| other.eq_ignore_ascii_case(namespace))
        });
    let only = like.next()?;
    like.next().is_none().then_some(only)
}

/// The pages in `dir`, each with the readable part of its name.
fn pages(dir: &Path) -> impl Iterator<Item = (String, PathBuf)> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.filter_map(|entry| {
        let file = entry.file_name();
        let (name, hash) = file.to_str()?.strip_suffix(".html")?.rsplit_once('-')?;
        let is_page = hash.len() == 8 && hash.chars().all(|c| c.is_ascii_hexdigit());
        is_page.then(|| (name.to_string(), entry.path()))
    })
}

/// The namespace in the title of a page. It has no character that HTML escapes.
fn namespace_on(page: &Path) -> Option<String> {
    let html = std::fs::read_to_string(page).ok()?;
    let (_, rest) = html.split_once("<title>")?;
    let (title, _) = rest.split_once("</title>")?;
    Some(title.strip_suffix(": tasks")?.to_string())
}

/// Why there is no current page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NoPage {
    NoTasks,
    NoFolder,
    /// `left` says why the old page could not be removed.
    SwitchedOff {
        left: Option<String>,
    },
    /// The page could not be written, so an old one may be there.
    Failed(String),
}

/// The only writer of the pages in one folder.
pub(crate) struct BoardWriter {
    dir: PathBuf,
    /// What each namespace's page shows.
    written: Arc<Mutex<HashMap<String, Board>>>,
    #[cfg(test)]
    writes: std::sync::atomic::AtomicUsize,
}

#[derive(Debug)]
pub(crate) struct Refreshed {
    pub(crate) board: Board,
    pub(crate) page: Result<PathBuf, NoPage>,
    #[allow(dead_code)] // Only tests read it.
    pub(crate) wrote: bool,
}

impl BoardWriter {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            written: Arc::default(),
            #[cfg(test)]
            writes: Default::default(),
        }
    }

    /// Removes every page, for when the switch is off.
    async fn remove_all(&self) -> anyhow::Result<()> {
        let mut written = self.written.lock().await;
        written.clear();
        let mut result = Ok(());
        for (_, path) in pages(&self.dir) {
            result = remove_page(&path).and(result);
        }
        result
    }

    /// Reads the tasks and replaces the file when the board changed. With the
    /// switch off there is no file: an old page would look current. An error
    /// means that the tasks could not be read; one of the file is in `page`.
    pub(crate) async fn refresh(
        &self,
        store: &Arc<dyn VectorStore>,
        namespace: &str,
        enabled: impl Fn() -> bool + Send,
    ) -> anyhow::Result<Refreshed> {
        let path = self.dir.join(file_name(namespace));
        // Held from the reading to the replacement, so an older reading cannot
        // replace a newer one.
        let mut written = self.written.clone().lock_owned().await;
        let off = (!enabled()).then(|| {
            written.remove(namespace);
            let left = remove_page(&path).err().map(|e| format!("{e:#}"));
            NoPage::SwitchedOff { left }
        });
        let rows = task_rows(store, namespace)
            .await
            .map_err(anyhow::Error::msg)?;

        let dir = self.dir.clone();
        let namespace = namespace.to_string();
        // The lock goes along: a caller that gives up does not stop the write,
        // and the next reading still has to wait for it.
        let refreshed = tokio::task::spawn_blocking(move || {
            replace_page(&dir, path, &namespace, &rows, off, written)
        })
        .await
        .context("the board could not be made")?;
        #[cfg(test)]
        self.writes.fetch_add(
            usize::from(refreshed.wrote),
            std::sync::atomic::Ordering::SeqCst,
        );
        Ok(refreshed)
    }
}

/// The part of a refresh that computes and writes.
fn replace_page(
    dir: &Path,
    path: PathBuf,
    namespace: &str,
    rows: &[SearchResult],
    off: Option<NoPage>,
    mut written: OwnedMutexGuard<HashMap<String, Board>>,
) -> Refreshed {
    let now = chrono::Local::now().fixed_offset();
    let board = board::build(namespace, rows, now.timestamp());
    #[cfg(test)]
    assert_ne!(namespace, tests::PANICS);
    let exists = path.is_file();
    let (page, wrote) = if let Some(off) = off {
        (Err(off), false)
    } else if rows.is_empty() && !exists {
        (Err(NoPage::NoTasks), false)
    } else if exists && written.get(namespace) == Some(&board) {
        (Ok(path), false)
    } else {
        let html = board::render_html(&board, now);
        match prepare_dir(dir).and_then(|()| write_file_atomically(&path, &html, false)) {
            Ok(()) => {
                written.insert(namespace.to_string(), board.clone());
                (Ok(path), true)
            }
            Err(e) => (Err(NoPage::Failed(format!("{e:#}"))), false),
        }
    };
    Refreshed { board, page, wrote }
}

/// The page, and the board as text when `with_text` asks for it. The text is
/// there whenever the tasks can be read, whatever became of the page. Without
/// a writer there is no page.
pub(crate) async fn page_and_text(
    writer: Option<&BoardWriter>,
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    with_text: bool,
) -> anyhow::Result<(Result<PathBuf, NoPage>, Option<String>)> {
    let render = |board: &Board| {
        let now = chrono::Local::now().fixed_offset();
        board::render_text(board, now)
    };
    let Some(writer) = writer else {
        let rows = task_rows(store, namespace)
            .await
            .map_err(anyhow::Error::msg)?;
        if !with_text {
            return Ok((Err(NoPage::NoFolder), None));
        }
        let namespace = namespace.to_string();
        let text = tokio::task::spawn_blocking(move || {
            let now = chrono::Utc::now().timestamp();
            render(&board::build(&namespace, &rows, now))
        });
        return Ok((Err(NoPage::NoFolder), Some(text.await?)));
    };
    let enabled = || super::coordination().task_board;
    let refreshed = writer.refresh(store, namespace, enabled).await?;
    if !with_text {
        return Ok((refreshed.page, None));
    }
    let board = refreshed.board;
    let text = tokio::task::spawn_blocking(move || render(&board)).await?;
    Ok((refreshed.page, Some(text)))
}

/// What a call gets while the board is turned off: one line naming the switch
/// and the file it is in.
pub(crate) fn switched_off_line(config: &str) -> String {
    format!("The task board is switched off (`coordination.task_board` in {config}).")
}

/// A call to the board tool while the switch is off. The server answers it
/// with a JSON-RPC error: `line` is the message, and the data carries
/// `no_page: {"switched_off": {"left": null}}`, so a caller can tell it from
/// a read error without reading the words.
#[derive(Debug, PartialEq)]
pub(crate) struct BoardSwitchedOff {
    pub(crate) line: String,
}

impl BoardSwitchedOff {
    /// The error's `data`.
    pub(crate) fn data(&self) -> serde_json::Value {
        serde_json::json!({ "no_page": NoPage::SwitchedOff { left: None } })
    }
}

/// `neurostrata_task_board`: brings the project's page up to date and replies
/// `{namespace, path, no_page}`, with `text` only when the caller asks for it.
/// It changes no task. While the switch is off the call is refused with
/// [`BoardSwitchedOff`] and nothing is touched; the daemon's loop removes
/// the pages.
pub(crate) async fn handle_task_board(
    args: serde_json::Value,
    store: Arc<dyn VectorStore>,
    writer: Option<&BoardWriter>,
) -> Result<String, BoardSwitchedOff> {
    let namespace = match super::required_str(&args, "namespace") {
        Ok(namespace) => namespace,
        Err(e) => return Ok(e),
    };
    if let Err(e) = super::check_namespace(namespace) {
        return Ok(e);
    }
    if !super::coordination().task_board {
        let config = super::coordination_file()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "the config file".to_string());
        return Err(BoardSwitchedOff {
            line: switched_off_line(&config),
        });
    }
    let as_text = args
        .get("text")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let namespace = crate::server::resolve_namespace(&store, namespace).await;
    let (page, text) = match page_and_text(writer, &store, &namespace, as_text).await {
        Ok(read) => read,
        Err(e) => {
            let why = format!("{e:#}");
            // The tasks' own error already says what to check.
            return Ok(if why.starts_with("ERROR") {
                why
            } else {
                format!("ERROR: the task board could not be made: {why}")
            });
        }
    };
    let (path, no_page) = match page {
        Ok(path) => (Some(path.to_string_lossy().into_owned()), None),
        Err(why) => (None, Some(why)),
    };
    let mut reply = serde_json::json!({
        "namespace": namespace, "path": path, "no_page": no_page,
    });
    if as_text {
        reply["text"] = serde_json::json!(text);
    }
    Ok(super::encode(&reply))
}

/// How long [`run`] waits.
pub(crate) struct Pace {
    /// Before it first looks at every project.
    pub(crate) start: Duration,
    /// After a change, for more to come.
    pub(crate) join: Duration,
    /// After a pass. Each graph lookup under a task writes that task's row,
    /// so without a pause a busy project would be read all the time.
    pub(crate) gap: Duration,
    /// Between two projects when all of them are written.
    pub(crate) apart: Duration,
    /// Between two looks at the switch when nothing changes.
    pub(crate) look: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            start: Duration::from_secs(5),
            join: Duration::from_secs(2),
            gap: Duration::from_secs(10),
            apart: Duration::from_millis(200),
            look: Duration::from_secs(60),
        }
    }
}

/// Keeps the pages current until `stop`. Takes no lock but the writer's, and
/// the store's only for one listing at a time. With the switch off it removes
/// the pages and reads nothing from the store.
pub(crate) async fn run(
    store: Arc<dyn VectorStore>,
    changes: Arc<TaskChanges>,
    writer: Arc<BoardWriter>,
    enabled: impl Fn() -> bool + Send + Sync,
    pace: Pace,
    mut stop: watch::Receiver<bool>,
) {
    let mut failing = BTreeSet::new();
    let follow = async {
        tokio::time::sleep(pace.start).await;
        // Without a daemon, or with the switch off, nobody followed the changes.
        let mut all_behind = true;
        let mut pages_gone = false;
        loop {
            if !enabled() {
                if !pages_gone {
                    let removed = writer.remove_all().await;
                    if let Err(error) = &removed {
                        tracing::warn!("a task board is still there: {error:#}");
                    }
                    pages_gone = removed.is_ok();
                }
                changes.take();
                all_behind = true;
                tokio::time::sleep(pace.look).await;
                continue;
            }
            pages_gone = false;
            let mut apart = Duration::ZERO;
            if all_behind {
                match store.list_namespaces().await {
                    Ok(all) => all.iter().for_each(|namespace| changes.mark(namespace)),
                    Err(error) => {
                        tracing::debug!(%error, "task board: could not list the projects");
                        tokio::time::sleep(pace.gap).await;
                        continue;
                    }
                }
                all_behind = false;
                apart = pace.apart;
            }
            let change = tokio::time::timeout(pace.look, changes.changed());
            if change.await.is_err() {
                continue;
            }
            tokio::time::sleep(pace.join).await;
            refresh_changed(&store, &changes, &writer, &enabled, &mut failing, apart).await;
            tokio::time::sleep(pace.gap).await;
        }
    };
    tokio::select! {
        _ = follow => {}
        _ = async { let _ = stop.wait_for(|stop| *stop).await; } => {}
    }
    let apart = Duration::ZERO;
    let last = refresh_changed(&store, &changes, &writer, &enabled, &mut failing, apart);
    if tokio::time::timeout(LAST_PASS, last).await.is_err() {
        tracing::debug!("task board: the rest is written at the next start");
    }
}

/// Projects taken from the changes. Those left when it is dropped go back.
struct Taken<'a> {
    changes: &'a TaskChanges,
    left: BTreeSet<String>,
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        for namespace in &self.left {
            self.changes.mark(namespace);
        }
    }
}

/// One pass over what is pending. `failing` has the projects that failed the
/// last time; one that fails is pending again. Ends when the switch is off.
async fn refresh_changed(
    store: &Arc<dyn VectorStore>,
    changes: &TaskChanges,
    writer: &BoardWriter,
    enabled: &(impl Fn() -> bool + Send + Sync),
    failing: &mut BTreeSet<String>,
    apart: Duration,
) {
    let mut taken = Taken {
        changes,
        left: changes.take(),
    };
    let mut first = true;
    while let Some(namespace) = taken.left.first().cloned() {
        if !std::mem::take(&mut first) {
            tokio::time::sleep(apart).await;
        }
        if !enabled() {
            return;
        }
        // A refused write marks its project too, and no row has such a name.
        let error = if crate::domain::validate_namespace_legacy(&namespace).is_err() {
            None
        } else {
            match writer.refresh(store, &namespace, enabled).await {
                Ok(refreshed) => match refreshed.page {
                    Err(NoPage::Failed(why) | NoPage::SwitchedOff { left: Some(why) }) => Some(why),
                    _ => None,
                },
                Err(error) => Some(format!("{error:#}")),
            }
        };
        taken.left.remove(&namespace);
        let Some(error) = error else {
            failing.remove(&namespace);
            continue;
        };
        changes.mark(&namespace);
        if failing.contains(&namespace) {
            tracing::debug!(%namespace, %error, "the task board is still behind");
        } else {
            tracing::warn!(%namespace, %error, "the task board is behind; trying again");
            failing.insert(namespace);
        }
    }
}

fn remove_page(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("could not remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Some people keep their home folder in Git, and tasks stay on the machine.
fn prepare_dir(dir: &Path) -> anyhow::Result<()> {
    let ignore = dir.join(".gitignore");
    if ignore.is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("could not make {} private", dir.display()))?;
    }
    write_file_atomically(&ignore, "*\n", false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::testkit::MockStore;
    use crate::task::tests::one_tree_per_session::LimitConfig;
    use crate::traits::MemoryPayload;
    use serde_json::json;

    /// A namespace whose board cannot be made.
    pub(super) const PANICS: &str = "panics";
    const NS: &str = "example-project";

    /// A writer for a folder that does not exist yet, in a temporary one.
    fn writer() -> (tempfile::TempDir, BoardWriter) {
        let root = tempfile::tempdir().unwrap();
        let writer = BoardWriter::new(root.path().join("boards"));
        (root, writer)
    }

    /// Adds the open task `A`, or gives it another title.
    async fn put(store: &Arc<dyn VectorStore>, title: &str) {
        let payload = MemoryPayload {
            content: title.into(),
            user_id: NS.into(),
            memory_type: "task".into(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: json!({ "task": { "status": "open", "priority": 1 } }),
        };
        store.upsert(NS, "A", vec![0.0], payload).await.unwrap();
    }

    async fn store_with(title: &str) -> Arc<dyn VectorStore> {
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        put(&store, title).await;
        store
    }

    fn page(writer: &BoardWriter) -> PathBuf {
        writer.dir.join(file_name(NS))
    }

    fn shows(writer: &BoardWriter, title: &str) -> bool {
        std::fs::read_to_string(page(writer))
            .unwrap()
            .contains(title)
    }

    #[test]
    fn a_namespace_gives_a_safe_file_name() {
        let long = "n".repeat(200);
        let long_start = format!("{}-", &long[..60]);
        for (namespace, start) in [
            ("example-project", "example-project-"),
            ("a:b", "a-b-"),
            ("con", "con-"),
            ("x.", "x--"),
            ("../up", "---up-"),
            ("Foo_1", "foo_1-"),
            (long.as_str(), long_start.as_str()),
        ] {
            let name = file_name(namespace);
            let hash = name
                .strip_prefix(start)
                .and_then(|rest| rest.strip_suffix(".html"))
                .unwrap_or_else(|| panic!("{namespace}: {name}"));
            assert_eq!(hash.len(), 8, "{name}");
            assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{name}");
        }
        assert_ne!(file_name("Foo"), file_name("foo"));
        assert_ne!(file_name("a:b"), file_name("a.b"));
        assert_ne!(file_name(&long), file_name(&long[..199]));
        // SHA-256 of "abc" starts with ba7816bf.
        assert_eq!(file_name("abc"), "abc-ba7816bf.html");
    }

    #[test]
    fn tests_have_no_boards_folder() {
        assert_eq!(boards_dir(), None);
    }

    #[tokio::test]
    async fn refresh_writes_once_and_skips_an_unchanged_board() {
        let (_root, writer) = writer();
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let empty = writer.refresh(&store, NS, || true).await.unwrap();
        assert!(!empty.wrote);
        assert_eq!(empty.page, Err(NoPage::NoTasks));
        assert!(!writer.dir.exists(), "nothing is created without tasks");

        put(&store, "First title").await;
        let first = writer.refresh(&store, NS, || true).await.unwrap();
        assert!(first.wrote);
        assert_eq!(first.page, Ok(page(&writer)));
        assert_eq!(first.board.open.len(), 1);
        assert!(shows(&writer, "First title"));

        std::fs::write(page(&writer), "untouched").unwrap();
        let same = writer.refresh(&store, NS, || true).await.unwrap();
        assert!(!same.wrote);
        assert_eq!(same.page, Ok(page(&writer)));
        assert!(shows(&writer, "untouched"));

        put(&store, "Second title").await;
        assert!(writer.refresh(&store, NS, || true).await.unwrap().wrote);
        assert!(shows(&writer, "Second title"));

        std::fs::remove_file(page(&writer)).unwrap();
        assert!(writer.refresh(&store, NS, || true).await.unwrap().wrote);
        assert!(shows(&writer, "Second title"));

        store.delete(NS, "A").await.unwrap();
        let emptied = writer.refresh(&store, NS, || true).await.unwrap();
        assert!(emptied.wrote, "the last task is gone from the page too");
        assert!(!shows(&writer, "Second title"));
    }

    /// The first write is held up until the second refresh has come, and the
    /// first caller gives up meanwhile.
    #[test]
    fn two_refreshes_at_once_leave_the_newer_board() {
        async fn settle() {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_root, writer) = writer();
            let writer = Arc::new(writer);
            let mock = Arc::new(MockStore::new());
            let store: Arc<dyn VectorStore> = mock.clone();
            put(&store, "Older title").await;
            let (release, held) = std::sync::mpsc::channel::<()>();
            let hold = tokio::task::spawn_blocking(move || held.recv().is_ok());
            let refresh = || {
                let (writer, store) = (writer.clone(), store.clone());
                tokio::spawn(async move { writer.refresh(&store, NS, || true).await })
            };

            let first = refresh();
            settle().await;
            assert_eq!(mock.list_calls(), 1);
            put(&store, "Newer title").await;
            let second = refresh();
            settle().await;
            assert_eq!(mock.list_calls(), 1, "no reading before the write");
            first.abort();
            settle().await;
            assert_eq!(mock.list_calls(), 1, "the write goes on without a caller");

            release.send(()).unwrap();
            assert!(hold.await.unwrap());
            assert!(second.await.unwrap().unwrap().wrote);
            assert!(shows(&writer, "Newer title"));
        });
    }

    #[tokio::test]
    async fn with_the_switch_off_no_file_is_written_and_the_old_one_goes() {
        let (_root, writer) = writer();
        let store = store_with("Example title").await;
        let switched_off = Err(NoPage::SwitchedOff { left: None });
        let off = writer.refresh(&store, NS, || false).await.unwrap();
        assert!(!off.wrote);
        assert_eq!(off.page, switched_off);
        assert_eq!(off.board.open.len(), 1, "the board is read all the same");
        assert!(!writer.dir.exists());

        writer.refresh(&store, NS, || true).await.unwrap();
        let other = writer.dir.join(file_name("other"));
        std::fs::write(&other, "other").unwrap();
        let off = writer.refresh(&store, NS, || false).await.unwrap();
        assert!(!off.wrote);
        assert_eq!(off.page, switched_off);
        assert!(!page(&writer).exists());
        assert!(other.exists(), "only this project's page goes");

        let on = writer.refresh(&store, NS, || true).await.unwrap();
        assert!(on.wrote, "the page is back with the same board");
    }

    #[tokio::test]
    async fn the_switch_comes_from_the_config_file() {
        let (_root, writer) = writer();
        let store = store_with("Example title").await;
        let config = |on: bool| {
            let switches = json!({ "coordination": { "task_board": on } });
            LimitConfig::new(&switches.to_string())
        };
        {
            let _off = config(false);
            let (path, text) = page_and_text(Some(&writer), &store, NS, true)
                .await
                .unwrap();
            let text = text.unwrap();
            assert_eq!(path, Err(NoPage::SwitchedOff { left: None }));
            assert!(text.contains("Example title"), "{text}");
        }
        let _on = config(true);
        let (path, text) = page_and_text(Some(&writer), &store, NS, true)
            .await
            .unwrap();
        let text = text.unwrap();
        assert_eq!(path, Ok(page(&writer)));
        assert!(text.contains("Example title"), "{text}");
        let without_a_writer = page_and_text(None, &store, NS, true).await.unwrap();
        assert_eq!(without_a_writer, (Err(NoPage::NoFolder), Some(text)));
        let without_text = page_and_text(Some(&writer), &store, NS, false)
            .await
            .unwrap();
        assert_eq!(
            without_text,
            (Ok(page(&writer)), None),
            "no text unless asked"
        );
    }

    #[tokio::test]
    async fn a_failed_replace_keeps_the_board_for_the_next_pass() {
        let (_root, writer) = writer();
        let store = store_with("Older title").await;
        writer.refresh(&store, NS, || true).await.unwrap();
        put(&store, "Newer title").await;

        // A folder with something in it cannot be replaced by a file.
        let aside = writer.dir.join("aside");
        std::fs::rename(page(&writer), &aside).unwrap();
        std::fs::create_dir(page(&writer)).unwrap();
        std::fs::write(page(&writer).join("inside"), "").unwrap();
        let failed = writer.refresh(&store, NS, || true).await.unwrap();
        assert!(matches!(failed.page, Err(NoPage::Failed(_))), "{failed:?}");
        let _on = LimitConfig::new("{}");
        let (failed, text) = page_and_text(Some(&writer), &store, NS, true)
            .await
            .unwrap();
        let text = text.unwrap();
        assert!(matches!(failed, Err(NoPage::Failed(_))), "{failed:?}");
        assert!(text.contains("Newer title"), "the text needs no file");
        let left = std::fs::read_dir(&writer.dir).unwrap().count();
        assert_eq!(
            left, 3,
            "the page, `aside`, `.gitignore`; no temporary file"
        );

        std::fs::remove_dir_all(page(&writer)).unwrap();
        std::fs::rename(&aside, page(&writer)).unwrap();
        assert!(shows(&writer, "Older title"));
        let next = writer.refresh(&store, NS, || true).await.unwrap();
        assert!(next.wrote, "a board that was not written is not remembered");
        assert!(shows(&writer, "Newer title"));
    }

    #[tokio::test]
    async fn a_page_that_cannot_be_removed_does_not_stop_the_text() {
        let (_root, writer) = writer();
        let store = store_with("Example title").await;
        std::fs::create_dir_all(page(&writer).join("inside")).unwrap();
        let switches = json!({ "coordination": { "task_board": false } });
        let _off = LimitConfig::new(&switches.to_string());
        let (failed, text) = page_and_text(Some(&writer), &store, NS, true)
            .await
            .unwrap();
        let text = text.unwrap();
        let Err(NoPage::SwitchedOff { left: Some(why) }) = failed else {
            panic!("{failed:?}");
        };
        assert!(why.contains("could not remove"), "{why}");
        assert!(text.contains("Example title"), "{text}");
    }

    #[tokio::test]
    async fn the_switch_is_read_when_it_is_the_callers_turn() {
        let (_root, writer) = writer();
        let store = store_with("Example title").await;
        let on = std::sync::atomic::AtomicBool::new(true);
        let turn = writer.written.clone().lock_owned().await;
        let refresh = writer.refresh(&store, NS, || on.load(std::sync::atomic::Ordering::SeqCst));
        let switch_off = async {
            on.store(false, std::sync::atomic::Ordering::SeqCst);
            drop(turn);
        };
        let (refreshed, ()) = tokio::join!(refresh, switch_off);
        let off = Err(NoPage::SwitchedOff { left: None });
        assert_eq!(refreshed.unwrap().page, off);
    }

    #[tokio::test]
    async fn a_panic_leaves_the_writer_usable() {
        let (_root, writer) = writer();
        let store = store_with("Example title").await;
        assert!(writer.refresh(&store, PANICS, || true).await.is_err());
        assert!(writer.refresh(&store, NS, || true).await.unwrap().wrote);
    }

    #[test]
    fn an_old_page_is_found_in_another_case_only_when_it_is_the_only_one() {
        let dir = tempfile::tempdir().unwrap();
        let add = |namespace: &str| {
            let path = dir.path().join(file_name(namespace));
            let now = chrono::Local::now().fixed_offset();
            let html = board::render_html(&board::build(namespace, &[], 0), now);
            std::fs::write(&path, html).unwrap();
            path
        };
        assert_eq!(find_page(dir.path(), "Foo"), None);
        let foo = add("Foo");
        add("foo-bar");
        assert_eq!(find_page(dir.path(), "Foo"), Some(foo.clone()));
        assert_eq!(find_page(dir.path(), "foo"), Some(foo.clone()));
        assert_eq!(find_page(dir.path(), "fo"), None);
        add("FOO");
        assert_eq!(find_page(dir.path(), "foo"), None, "two could be meant");
        assert_eq!(find_page(dir.path(), "Foo"), Some(foo));
        assert_eq!(find_page(&dir.path().join("none"), "Foo"), None);

        let dotted = add("A.b");
        assert_eq!(find_page(dir.path(), "a:b"), None, "another project");
        assert_eq!(find_page(dir.path(), "a.b"), Some(dotted));
    }

    #[test]
    fn the_boards_are_beside_the_credentials_in_use() {
        let root = std::env::temp_dir();
        let (token, config) = (root.join("token"), root.join("config"));
        let both = boards_dir_in(Some(token.clone()), Some(config.clone()));
        assert_eq!(both, Some(token.join("boards")));
        let home = boards_dir_in(None, Some(config.clone()));
        assert_eq!(home, Some(config.join("boards")));
        assert_eq!(boards_dir_in(Some("relative".into()), Some(config)), None);
        assert_eq!(boards_dir_in(None, None), None);
    }

    #[tokio::test]
    async fn the_boards_folder_cannot_be_committed() {
        let (_root, writer) = writer();
        let store = store_with("Example title").await;
        writer.refresh(&store, NS, || true).await.unwrap();
        let ignored = std::fs::read_to_string(writer.dir.join(".gitignore")).unwrap();
        assert_eq!(ignored, "*\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&writer.dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    const FAST: Pace = Pace {
        start: Duration::from_millis(1),
        join: Duration::from_millis(20),
        gap: Duration::from_millis(20),
        apart: Duration::from_millis(1),
        look: Duration::from_millis(50),
    };

    /// The loop, and what stops it.
    fn follow(
        store: &Arc<dyn VectorStore>,
        changes: &Arc<TaskChanges>,
        writer: &Arc<BoardWriter>,
        pace: Pace,
    ) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        let (stop, stopped) = watch::channel(false);
        let (store, changes, writer) = (store.clone(), changes.clone(), writer.clone());
        let follow = run(store, changes, writer, || true, pace, stopped);
        (stop, tokio::spawn(follow))
    }

    async fn until(what: &str, is_so: impl Fn() -> bool) {
        for _ in 0..1000 {
            if is_so() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("not within ten seconds: {what}");
    }

    fn shown(writer: &BoardWriter) -> String {
        std::fs::read_to_string(page(writer)).unwrap_or_default()
    }

    /// One project in a real store, with the loop that follows it.
    struct Followed {
        store: Arc<dyn VectorStore>,
        writer: Arc<BoardWriter>,
        bus: Arc<crate::events::ThalamicBus>,
        before: Option<Board>,
        _stop: watch::Sender<bool>,
    }

    impl Followed {
        async fn new(root: &Path) -> Self {
            let store = crate::store::LadybugStore::for_testing(&root.join("db"), 4).unwrap();
            let changes = store.task_changes();
            let store: Arc<dyn VectorStore> = Arc::new(store);
            // The registry of projects is in `global`.
            store.init("global").await.unwrap();
            store.init(NS).await.unwrap();
            let rule = MemoryPayload {
                content: "A rule, so that the project exists".into(),
                user_id: "admin".into(),
                memory_type: "rule".into(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: json!({}),
            };
            store.upsert(NS, "rule", vec![0.1; 4], rule).await.unwrap();
            let writer = Arc::new(BoardWriter::new(root.join("boards")));
            let (stop, _) = follow(&store, &changes, &writer, FAST);
            Self {
                store,
                writer,
                bus: Arc::new(crate::events::ThalamicBus::new(64)),
                before: None,
                _stop: stop,
            }
        }

        /// One tool call, as a client makes it.
        async fn call(&self, tool: &str, mut args: serde_json::Value) -> serde_json::Value {
            args["namespace"] = json!(NS);
            let request = serde_json::from_value(json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": format!("neurostrata_{tool}"), "arguments": args },
            }))
            .unwrap();
            let reply = crate::server::process_mcp_request(
                request,
                Arc::new(crate::guard::testkit::StubEmbedder),
                self.store.clone(),
                Arc::new(crate::ingest_jobs::IngestJobs::new()),
                None,
                self.bus.clone(),
            );
            // As the daemon's own caller, not whoever the machine's config or
            // environment names: an action checks the caller's role.
            let reply = crate::server::with_authenticated_principal_for_test("admin", reply).await;
            let text = reply["result"]["content"][0]["text"].as_str();
            let text = text.unwrap_or_else(|| panic!("{tool}: {reply}"));
            assert!(!text.starts_with("ERROR"), "{tool}: {text}");
            serde_json::from_str(text).unwrap_or(json!(text))
        }

        async fn create(&self, title: &str) -> String {
            let task = self.call("task_create", json!({ "title": title })).await;
            task["id"].as_str().unwrap().to_string()
        }

        async fn claim(&self, id: &str, session: &str) {
            let args = json!({ "id": id, "assignee": "agent", "session_id": session });
            self.call("task_claim", args).await;
        }

        async fn event(&self, root: &Path, mut event: serde_json::Value) {
            event["namespace"] = json!(NS);
            event["folder"] = json!(root.to_string_lossy());
            let event = crate::task::session_events::SessionEvent::from_json(&event);
            let store = self.store.clone();
            let did =
                crate::task::session_events::handle_session_event(event, store, "admin").await;
            assert_eq!(did["ok"], true, "{did}");
        }

        /// Waits until the page has what the rows say. `changes` is whether
        /// the change can be seen on the board at all.
        async fn follows(&mut self, what: &str, changes: bool) {
            for _ in 0..1000 {
                let Ok(rows) = task_rows(&self.store, NS).await else {
                    // The loop or a detached write has the store.
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                };
                let now = chrono::Utc::now().timestamp();
                let expected = board::build(NS, &rows, now);
                let written = self.writer.written.lock().await.get(NS).cloned();
                if written.as_ref() == Some(&expected) {
                    let changed = self.before.as_ref() != Some(&expected);
                    assert_eq!(changed, changes, "{what}: {expected:?}");
                    self.before = written;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("the page does not follow: {what}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_board_follows_each_kind_of_change() {
        let root = tempfile::tempdir().unwrap();
        let mut p = Followed::new(root.path()).await;

        let a = p.create("Example a").await;
        p.follows("create", true).await;
        let (b, c) = (p.create("Example b").await, p.create("Example c").await);
        p.follows("create two", true).await;
        p.claim(&a, "ses-a").await;
        p.follows("claim", true).await;
        let by_a = |mut args: serde_json::Value| {
            args["id"] = json!(a);
            args["session_id"] = json!("ses-a");
            args
        };
        p.call("task_update", by_a(json!({ "note": "halfway" })))
            .await;
        p.follows("note", false).await;
        p.call("task_update", by_a(json!({ "title": "Renamed a" })))
            .await;
        p.follows("rename", true).await;
        p.call("task_update", json!({ "id": b, "blocked_by": [c] }))
            .await;
        p.follows("change of blockers", true).await;
        p.call("task_update", json!({ "id": b, "parent_id": a }))
            .await;
        p.follows("change of parent", true).await;
        p.call("task_update", by_a(json!({ "status": "open" })))
            .await;
        p.follows("release", true).await;
        p.call(
            "task_update",
            json!({ "id": c, "status": "blocked", "note": "waits on a decision" }),
        )
        .await;
        p.follows("block", true).await;
        p.call(
            "task_update",
            json!({ "id": c, "status": "open", "note": "the decision came" }),
        )
        .await;
        p.follows("unblock", true).await;

        p.claim(&c, "ses-c").await;
        p.follows("claim another", true).await;
        let finish = json!({
            "id": c, "session_id": "ses-c", "reason": "shipped",
            "memory": { "content": "What this example taught" },
        });
        p.call("task_complete", finish).await;
        p.follows("complete", true).await;
        let drop_it = json!({ "id": b, "resolution": "wont_do", "reason": "not needed" });
        p.call("task_complete", drop_it).await;
        p.follows("wont_do", true).await;

        // The folder proves that a session report is about this project.
        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join(".NeuroStrata")).unwrap();
        // A whole marker: one without its version is unreadable, and an
        // unreadable marker refuses the folder.
        let marker = crate::root_marker::RootConfig::new(NS);
        let marker = serde_json::to_string(&marker).unwrap();
        std::fs::write(repo.join(".NeuroStrata/config.json"), marker).unwrap();
        let git = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status();
        assert!(git.unwrap().success());
        let emb: Arc<dyn crate::traits::Embedder> = Arc::new(crate::guard::testkit::StubEmbedder);
        let folder = repo.to_string_lossy().into_owned();
        crate::registry::cache_project_root(&p.store, Some(&emb), NS, &folder).await;
        p.claim(&a, "ses-old").await;
        p.follows("claim before /clear", true).await;
        // The old session's end comes first: a start's word that the session
        // it replaces ended is not proof, and a live claim never moves.
        let ended = json!({ "kind": "end", "reason": "clear", "session_id": "ses-old" });
        p.event(&repo, ended).await;
        let clear = json!({
            "kind": "start", "reason": "clear", "session_id": "ses-new",
            "replaces": "ses-old",
        });
        p.event(&repo, clear).await;
        let rows = task_rows(&p.store, NS).await.unwrap();
        let held = rows.iter().find(|r| r.id == a).unwrap();
        let holder = &held.payload.metadata["task"]["claim"]["holder"];
        assert_eq!(holder["session_id"], "ses-new", "/clear hands the claim on");
        // No session is shown, so the board can stay the same.
        p.before = None;
        p.follows("/clear", true).await;
        let end = json!({ "kind": "end", "reason": "exit", "session_id": "ses-new" });
        p.event(&repo, end).await;
        p.follows("session end", true).await;

        let d = p.create("Example d").await;
        p.follows("create d", true).await;
        let start = json!({
            "slug": "start-it", "title": "Start it", "description": "Starts a task",
            "required_role": "editor",
            "parameters": { "task_id": {
                "param_type": "memory_id", "required": true, "target_memory_type": "task",
            } },
            "submission_criteria": [],
            "effects": [{
                "op": "transition_task", "target_param": "task_id",
                "new_status": "in_progress", "note_template": "started",
            }],
        });
        let define = json!({ "action": "define", "definition": start });
        assert_eq!(p.call("action", define).await["ok"], true);
        let apply = json!({
            "action": "apply", "slug": "start-it", "params": { "task_id": d },
        });
        let applied = p.call("action", apply).await;
        assert_eq!(applied["ok"], true, "{applied}");
        p.follows("action", true).await;
        let receipt = &applied["applied"]["receipt_id"];
        let undo = json!({ "action": "revert", "receipt_id": receipt });
        let undone = p.call("action", undo).await;
        assert_eq!(undone["ok"], true, "{undone}");
        p.follows("revert", true).await;
        for step in [
            json!({ "action": "create", "title": "example" }),
            json!({
                "action": "apply_action", "slug": "start-it", "params": { "task_id": d },
            }),
            json!({ "action": "commit" }),
        ] {
            let mut args = step;
            args["scenario_id"] = json!("example");
            let reply = p.call("scenario", args).await;
            assert_eq!(reply["ok"], true, "{reply}");
        }
        p.follows("scenario commit", true).await;

        let issues = root.path().join("issues.jsonl");
        let issue = json!({
            "_type": "issue", "id": "old-1", "title": "Imported", "status": "open",
            "priority": 2, "issue_type": "task", "created_at": "2026-05-25T16:54:42Z",
        });
        std::fs::write(&issues, format!("{issue}\n")).unwrap();
        let issues = issues.to_string_lossy();
        let imported = crate::task::import_beads(p.store.clone(), emb, NS, &issues).await;
        imported.unwrap();
        p.follows("import", true).await;

        let e = p.create("Example e").await;
        p.follows("create e", true).await;
        let (_, payload) = p.store.get(NS, &e).await.unwrap().unwrap();
        let mut metadata = payload.metadata;
        metadata["task"]["priority"] = json!(0);
        let edit = crate::server::set_metadata(p.store.as_ref(), NS, &e, metadata, "admin");
        edit.await.unwrap();
        p.follows("metadata edit", true).await;
        let reworded = json!({ "id": d, "content": "Reworded d" });
        p.call("supersede_memory", reworded).await;
        p.follows("supersede", true).await;
        p.call("archive_memory", json!({ "id": e, "reason": "example" }))
            .await;
        p.follows("archive", true).await;
        p.store.delete(NS, &a).await.unwrap();
        p.follows("delete", true).await;
    }

    #[tokio::test]
    async fn many_changes_give_few_writes() {
        let (_root, writer) = writer();
        let writer = Arc::new(writer);
        let store = store_with("Title 0").await;
        let changes = Arc::new(TaskChanges::default());
        let pace = Pace {
            join: Duration::from_millis(200),
            ..FAST
        };
        let (_stop, _running) = follow(&store, &changes, &writer, pace);
        until("the first page", || page(&writer).is_file()).await;
        for i in 1..=100 {
            put(&store, &format!("Title {i}")).await;
            changes.mark(NS);
        }
        until("the last title", || shown(&writer).contains("Title 100")).await;
        let writes = writer.writes.load(std::sync::atomic::Ordering::SeqCst);
        assert!(writes <= 3, "{writes} writes");
    }

    /// The one blocking thread is taken, so the page waits after its reading.
    #[test]
    fn a_change_during_a_pass_is_written_too() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_root, writer) = writer();
            let writer = Arc::new(writer);
            let mock = Arc::new(MockStore::new());
            let store: Arc<dyn VectorStore> = mock.clone();
            put(&store, "Older title").await;
            let changes = Arc::new(TaskChanges::default());
            let (release, held) = std::sync::mpsc::channel::<()>();
            let hold = tokio::task::spawn_blocking(move || held.recv().is_ok());
            let (_stop, _running) = follow(&store, &changes, &writer, FAST);
            until("the reading", || mock.list_calls() == 1).await;
            put(&store, "Newer title").await;
            changes.mark(NS);
            release.send(()).unwrap();
            assert!(hold.await.unwrap());
            until("the newer title", || shown(&writer).contains("Newer title")).await;
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_slow_board_does_not_hold_up_a_task_call() {
        let root = tempfile::tempdir().unwrap();
        let p = Followed::new(root.path()).await;
        let busy = p.writer.written.clone().lock_owned().await;
        let calls = async {
            let id = p.create("Example").await;
            p.claim(&id, "ses-a").await;
            let note = json!({ "id": id, "session_id": "ses-a", "title": "Renamed" });
            p.call("task_update", note).await;
        };
        let limit = Duration::from_secs(60);
        let calls = tokio::time::timeout(limit, calls).await;
        assert!(calls.is_ok(), "a task call waits for the board");
        assert!(!page(&p.writer).exists());
        drop(busy);
        until("the page", || shown(&p.writer).contains("Renamed")).await;
    }

    #[tokio::test]
    async fn a_start_writes_boards_that_were_behind() {
        let (_root, writer) = writer();
        let writer = Arc::new(writer);
        let store = store_with("Changed without a daemon").await;
        std::fs::create_dir(&writer.dir).unwrap();
        std::fs::write(page(&writer), "from before").unwrap();
        let changes = Arc::new(TaskChanges::default());
        let (_stop, _running) = follow(&store, &changes, &writer, FAST);
        until("the page", || {
            shown(&writer).contains("Changed without a daemon")
        })
        .await;
    }

    #[tokio::test]
    async fn the_loop_reads_nothing_while_the_switch_is_off() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (_root, writer) = writer();
        let writer = Arc::new(writer);
        let mock = Arc::new(MockStore::new());
        let store: Arc<dyn VectorStore> = mock.clone();
        put(&store, "First title").await;
        let changes = Arc::new(TaskChanges::default());
        let on = Arc::new(AtomicBool::new(true));
        let switch = on.clone();
        let (_stop, stopped) = watch::channel(false);
        tokio::spawn(run(
            store.clone(),
            changes.clone(),
            writer.clone(),
            move || switch.load(Ordering::SeqCst),
            FAST,
            stopped,
        ));
        until("the page", || shown(&writer).contains("First title")).await;

        // A page of a project that does not change, and a file of the user's.
        let other = writer.dir.join(file_name("other"));
        let notes = writer.dir.join("notes.html");
        std::fs::write(&other, "").unwrap();
        std::fs::write(&notes, "").unwrap();
        on.store(false, Ordering::SeqCst);
        until("no pages", || !page(&writer).exists() && !other.exists()).await;
        assert!(notes.exists());
        let reads = || (mock.list_calls(), mock.list_namespaces_calls());
        let before = reads();
        put(&store, "Second title").await;
        changes.mark(NS);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(reads(), before);
        assert!(!page(&writer).exists());

        on.store(true, Ordering::SeqCst);
        until("the page again", || shown(&writer).contains("Second title")).await;
    }

    #[tokio::test]
    async fn a_stop_writes_what_is_pending() {
        let (_root, writer) = writer();
        let writer = Arc::new(writer);
        let store = store_with("Example title").await;
        let changes = Arc::new(TaskChanges::default());
        // It is still waiting for more when it has to stop.
        let pace = Pace {
            start: Duration::from_secs(600),
            ..FAST
        };
        let (stop, running) = follow(&store, &changes, &writer, pace);
        changes.mark(NS);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!page(&writer).exists());
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), running)
            .await
            .expect("it stops")
            .unwrap();
        assert!(shows(&writer, "Example title"));
        assert!(changes.take().is_empty());
    }

    #[tokio::test]
    async fn a_failure_is_tried_again_and_does_not_stop_the_rest() {
        let (_root, writer) = writer();
        let writer = Arc::new(writer);
        let store = store_with("Example title").await;
        // Cannot be made at all, and comes first in the order.
        let (vector, payload) = store.get(NS, "A").await.unwrap().unwrap();
        let first = "a-project";
        store.upsert(first, "B", vector, payload).await.unwrap();
        let blocked = writer.dir.join(file_name(first));
        std::fs::create_dir_all(blocked.join("inside")).unwrap();
        let changes = Arc::new(TaskChanges::default());
        for name in [first, NS, "bad/name", PANICS] {
            changes.mark(name);
        }
        let mut failing = BTreeSet::new();
        refresh_changed(
            &store,
            &changes,
            &writer,
            &|| true,
            &mut failing,
            Duration::ZERO,
        )
        .await;
        assert!(shows(&writer, "Example title"));
        let again = BTreeSet::from([first.to_string(), PANICS.to_string()]);
        assert_eq!(failing, again);
        assert_eq!(changes.take(), again);

        std::fs::remove_dir_all(&blocked).unwrap();
        changes.mark(first);
        refresh_changed(
            &store,
            &changes,
            &writer,
            &|| true,
            &mut failing,
            Duration::ZERO,
        )
        .await;
        assert!(blocked.is_file());
        assert!(!failing.contains(first));
    }
}
