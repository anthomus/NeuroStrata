//! The file a project's board is kept in, one page per project.

use super::board::{self, Board};
use super::task_rows;
use crate::model_choice::write_file_atomically;
use crate::traits::{SearchResult, VectorStore};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedMutexGuard};

const NAME_CHARS: usize = 60;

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
/// how the namespace is spelled: the exact one, else the only one whose name
/// differs in nothing but the hash.
pub(crate) fn find_page(dir: &Path, namespace: &str) -> Option<PathBuf> {
    let exact = dir.join(file_name(namespace));
    if exact.is_file() {
        return Some(exact);
    }
    let readable = readable_name(namespace);
    let is_like = |name: &str| {
        name.strip_prefix(readable.as_str())
            .and_then(|rest| rest.strip_prefix('-'))
            .and_then(|rest| rest.strip_suffix(".html"))
            .is_some_and(|hash| hash.len() == 8 && hash.chars().all(|c| c.is_ascii_hexdigit()))
    };
    let mut like = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(is_like))
        .map(|entry| entry.path())
        .filter(|path| path.is_file());
    let only = like.next()?;
    like.next().is_none().then_some(only)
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
        }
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
        tokio::task::spawn_blocking(move || {
            replace_page(&dir, path, &namespace, &rows, off, written)
        })
        .await
        .context("the board could not be made")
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

/// The page and the board as text. The text is there whenever the tasks can
/// be read, whatever became of the page. Without a writer there is no page.
pub(crate) async fn page_and_text(
    writer: Option<&BoardWriter>,
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> anyhow::Result<(Result<PathBuf, NoPage>, String)> {
    let render = |board: &Board| {
        let now = chrono::Local::now().fixed_offset();
        board::render_text(board, now)
    };
    let Some(writer) = writer else {
        let rows = task_rows(store, namespace)
            .await
            .map_err(anyhow::Error::msg)?;
        let namespace = namespace.to_string();
        let text = tokio::task::spawn_blocking(move || {
            let now = chrono::Utc::now().timestamp();
            render(&board::build(&namespace, &rows, now))
        });
        return Ok((Err(NoPage::NoFolder), text.await?));
    };
    let enabled = || super::coordination().task_board;
    let refreshed = writer.refresh(store, namespace, enabled).await?;
    let board = refreshed.board;
    let text = tokio::task::spawn_blocking(move || render(&board)).await?;
    Ok((refreshed.page, text))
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
            let (path, text) = page_and_text(Some(&writer), &store, NS).await.unwrap();
            assert_eq!(path, Err(NoPage::SwitchedOff { left: None }));
            assert!(text.contains("Example title"), "{text}");
        }
        let _on = config(true);
        let (path, text) = page_and_text(Some(&writer), &store, NS).await.unwrap();
        assert_eq!(path, Ok(page(&writer)));
        assert!(text.contains("Example title"), "{text}");
        let without_a_writer = page_and_text(None, &store, NS).await.unwrap();
        assert_eq!(without_a_writer, (Err(NoPage::NoFolder), text));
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
        let (failed, text) = page_and_text(Some(&writer), &store, NS).await.unwrap();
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
        let (failed, text) = page_and_text(Some(&writer), &store, NS).await.unwrap();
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
            std::fs::write(&path, "").unwrap();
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
}
