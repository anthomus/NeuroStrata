//! The file a project's board is kept in, one page per project.

use super::board::{self, Board};
use super::task_rows;
use crate::model_choice::write_file_atomically;
use crate::traits::VectorStore;
use anyhow::Context;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

const NAME_CHARS: usize = 60;

/// None without a home folder, and in tests: a relative folder could be in a
/// repository.
pub(crate) fn boards_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    dirs::home_dir()
        .filter(|home| home.is_absolute())
        .map(|_| crate::embed::config_dir().join("boards"))
}

/// `example-project-1a2b3c4d.html`. The hash is of the exact namespace: two
/// namespaces can differ only in case or in a character that is replaced, and
/// `con` alone is a reserved name on Windows.
pub(crate) fn file_name(namespace: &str) -> String {
    let name: String = namespace
        .chars()
        .take(NAME_CHARS)
        .map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9' | '-' | '_') => c,
            _ => '-',
        })
        .collect();
    let hash = hex::encode(Sha256::digest(namespace.as_bytes()));
    format!("{name}-{}.html", &hash[..8])
}

/// The only writer of the pages in one folder.
pub(crate) struct BoardWriter {
    dir: PathBuf,
    /// What each namespace's page shows.
    written: Arc<Mutex<HashMap<String, Board>>>,
}

pub(crate) struct Refreshed {
    pub(crate) board: Board,
    /// The page, when there is one.
    pub(crate) path: Option<PathBuf>,
    #[allow(dead_code)] // Only tests read it so far.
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
    /// switch off there is no file: an old page would look current.
    pub(crate) async fn refresh(
        &self,
        store: &Arc<dyn VectorStore>,
        namespace: &str,
        enabled: bool,
    ) -> anyhow::Result<Refreshed> {
        let path = self.dir.join(file_name(namespace));
        // Held from the reading to the replacement, so an older reading cannot
        // replace a newer one.
        let mut written = self.written.clone().lock_owned().await;
        if !enabled {
            written.remove(namespace);
            remove_page(&path)?;
        }
        let rows = task_rows(store, namespace)
            .await
            .map_err(anyhow::Error::msg)?;
        let now = chrono::Local::now().fixed_offset();
        let board = board::build(namespace, &rows, now.timestamp());
        let exists = path.is_file();
        let current = exists && written.get(namespace) == Some(&board);
        if !enabled || current || (rows.is_empty() && !exists) {
            return Ok(Refreshed {
                board,
                path: exists.then_some(path),
                wrote: false,
            });
        }

        let dir = self.dir.clone();
        // The lock goes along: a caller that gives up does not stop the write,
        // and the next reading still has to wait for it.
        tokio::task::spawn_blocking(move || -> anyhow::Result<Refreshed> {
            let html = board::render_html(&board, now);
            prepare_dir(&dir)?;
            write_file_atomically(&path, &html, false)?;
            written.insert(board.namespace.clone(), board.clone());
            Ok(Refreshed {
                board,
                path: Some(path),
                wrote: true,
            })
        })
        .await?
    }
}

/// The page, when there is one, and the board as text. Without a writer there
/// is no page.
pub(crate) async fn page_and_text(
    writer: Option<&BoardWriter>,
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> anyhow::Result<(Option<PathBuf>, String)> {
    let (board, path) = match writer {
        Some(writer) => {
            let enabled = super::coordination().task_board;
            let refreshed = writer.refresh(store, namespace, enabled).await?;
            (refreshed.board, refreshed.path)
        }
        None => {
            let rows = task_rows(store, namespace)
                .await
                .map_err(anyhow::Error::msg)?;
            let now = chrono::Utc::now().timestamp();
            (board::build(namespace, &rows, now), None)
        }
    };
    let now = chrono::Local::now().fixed_offset();
    Ok((path, board::render_text(&board, now)))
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
        let empty = writer.refresh(&store, NS, true).await.unwrap();
        assert!(!empty.wrote && empty.path.is_none());
        assert!(!writer.dir.exists(), "nothing is created without tasks");

        put(&store, "First title").await;
        let first = writer.refresh(&store, NS, true).await.unwrap();
        assert!(first.wrote);
        assert_eq!(first.path, Some(page(&writer)));
        assert_eq!(first.board.open.len(), 1);
        assert!(shows(&writer, "First title"));

        std::fs::write(page(&writer), "untouched").unwrap();
        let same = writer.refresh(&store, NS, true).await.unwrap();
        assert!(!same.wrote);
        assert_eq!(same.path, Some(page(&writer)));
        assert!(shows(&writer, "untouched"));

        put(&store, "Second title").await;
        assert!(writer.refresh(&store, NS, true).await.unwrap().wrote);
        assert!(shows(&writer, "Second title"));

        std::fs::remove_file(page(&writer)).unwrap();
        assert!(writer.refresh(&store, NS, true).await.unwrap().wrote);
        assert!(shows(&writer, "Second title"));

        store.delete(NS, "A").await.unwrap();
        let emptied = writer.refresh(&store, NS, true).await.unwrap();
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
                tokio::spawn(async move { writer.refresh(&store, NS, true).await })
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
        let off = writer.refresh(&store, NS, false).await.unwrap();
        assert!(!off.wrote && off.path.is_none());
        assert_eq!(off.board.open.len(), 1, "the board is read all the same");
        assert!(!writer.dir.exists());

        writer.refresh(&store, NS, true).await.unwrap();
        let other = writer.dir.join(file_name("other"));
        std::fs::write(&other, "other").unwrap();
        let off = writer.refresh(&store, NS, false).await.unwrap();
        assert!(!off.wrote && off.path.is_none());
        assert!(!page(&writer).exists());
        assert!(other.exists(), "only this project's page goes");

        let on = writer.refresh(&store, NS, true).await.unwrap();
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
            assert_eq!(path, None);
            assert!(text.contains("Example title"), "{text}");
        }
        let _on = config(true);
        let (path, text) = page_and_text(Some(&writer), &store, NS).await.unwrap();
        assert_eq!(path, Some(page(&writer)));
        assert!(text.contains("Example title"), "{text}");
        let without_a_writer = page_and_text(None, &store, NS).await.unwrap();
        assert_eq!(without_a_writer, (None, text));
    }

    #[tokio::test]
    async fn a_failed_replace_keeps_the_board_for_the_next_pass() {
        let (_root, writer) = writer();
        let store = store_with("Older title").await;
        writer.refresh(&store, NS, true).await.unwrap();
        put(&store, "Newer title").await;

        // A folder with something in it cannot be replaced by a file.
        let aside = writer.dir.join("aside");
        std::fs::rename(page(&writer), &aside).unwrap();
        std::fs::create_dir(page(&writer)).unwrap();
        std::fs::write(page(&writer).join("inside"), "").unwrap();
        assert!(writer.refresh(&store, NS, true).await.is_err());
        let left = std::fs::read_dir(&writer.dir).unwrap().count();
        assert_eq!(
            left, 3,
            "the page, `aside`, `.gitignore`; no temporary file"
        );

        std::fs::remove_dir_all(page(&writer)).unwrap();
        std::fs::rename(&aside, page(&writer)).unwrap();
        assert!(shows(&writer, "Older title"));
        let next = writer.refresh(&store, NS, true).await.unwrap();
        assert!(next.wrote, "a board that was not written is not remembered");
        assert!(shows(&writer, "Newer title"));
    }

    #[tokio::test]
    async fn the_boards_folder_cannot_be_committed() {
        let (_root, writer) = writer();
        let store = store_with("Example title").await;
        writer.refresh(&store, NS, true).await.unwrap();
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
