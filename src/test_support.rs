//! Support shared by the whole crate's test build.
//!
//! `std::env` is process-global, so tests that mutate the same variable
//! must not run concurrently: one test's `remove_var` strands another's
//! `expect`. [`ENV_LOCK`] is the crate-wide lock that serializes the
//! env-mutating tests across module boundaries — the daemon tests
//! (`NEUROSTRATA_PROJECT_ROOT`) and the config tests (`TYPESAFE_API_KEY`).
//! It is re-exported here from [`crate::daemon`] (which owns the
//! project-root env contract) so every test module names the *same* lock
//! object — exactly one mutex per resource, never a parallel duplicate that
//! would fail to coordinate. A test mutating a variable no other test reads
//! does not race and needs no lock.
//!
//! The credential files are the second process-global resource:
//! `daemon.token` and `operator.token` under `~/.config/neurostrata` are
//! created by every spawned test daemon at startup and reread by its
//! shutdown path, while the server proxy tests rewrite and delete them.
//! Their shared lock is [`crate::daemon::CREDENTIAL_FILE_TEST_LOCK`], owned
//! by the daemon module that owns the files — see
//! [`crate::daemon::credential_file_test_lock`].

/// The crate-wide lock serializing the env-mutating tests that route through
/// it; held for each test's full body. Poisoning (a panic while holding it)
/// is tolerated — `.unwrap_or_else(|e| e.into_inner())`.
///
/// Re-exported from [`crate::daemon::ENV_LOCK`] so `crate::test_support` and
/// `crate::daemon` name the same object.
pub(crate) use crate::daemon::ENV_LOCK;

/// Acquire [`ENV_LOCK`] for an env-mutating test, recovering poison left by an
/// earlier panicking holder. Environment changes are restored by RAII guards
/// before unwind reaches this mutex, so a prior panic cannot leak a value and
/// must not cascade into later tests panicking on the poisoned lock.
pub(crate) fn env_test_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Holds [`ENV_LOCK`] while a request without a principal header runs as
/// `base`. Fields drop in order: the variables are restored, then the lock
/// is released.
pub(crate) struct BasePrincipal {
    _strict: crate::rebac::tests::EnvGuard,
    _principal: crate::rebac::tests::EnvGuard,
    _env: std::sync::MutexGuard<'static, ()>,
}

pub(crate) fn base_principal(base: &str) -> BasePrincipal {
    use crate::rebac::tests::EnvGuard;
    let env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    BasePrincipal {
        _strict: EnvGuard::unset("NEUROSTRATA_STRICT_REBAC"),
        _principal: EnvGuard::set("NEUROSTRATA_PRINCIPAL", base),
        _env: env,
    }
}

/// A new, empty folder under the system temp dir, removed with everything in
/// it when this guard drops. It reads as the folder's path (`dir.join(..)`,
/// `&dir` where a `&Path` is wanted), so a test keeps the guard in a local
/// for as long as it uses the folder. A helper that returns a store uses
/// `LadybugStore::for_testing_in_temp`, which keeps the guard inside the
/// store. Without this, every test run left its stores behind in the temp dir.
pub(crate) struct TempTestDir {
    /// One level inside `_dir`, so what the code under test writes beside the
    /// path (`<path>.wal`, `<path>.outbox`) is removed too.
    path: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

impl TempTestDir {
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// The same folder, named by its canonical path. For code that refuses a
    /// symlinked ancestor: on macOS the temp root `/var` is a symlink to
    /// `/private/var`.
    pub(crate) fn canonicalized(self) -> Self {
        self.map_path(|path| crate::paths::canonical(path).unwrap_or_else(|| path.to_path_buf()))
    }

    /// The same folder under another spelling of its path, for a test whose
    /// expected values must be spelled the way the code under test does.
    pub(crate) fn map_path(
        mut self,
        spell: impl FnOnce(&std::path::Path) -> std::path::PathBuf,
    ) -> Self {
        self.path = spell(&self.path);
        self
    }
}

impl std::ops::Deref for TempTestDir {
    type Target = std::path::Path;
    fn deref(&self) -> &std::path::Path {
        &self.path
    }
}

impl AsRef<std::path::Path> for TempTestDir {
    fn as_ref(&self) -> &std::path::Path {
        &self.path
    }
}

/// A [`TempTestDir`] that exists and is empty. `prefix` starts its name.
pub(crate) fn temp_test_dir(prefix: &str) -> TempTestDir {
    let dir = temp_test_path(prefix);
    std::fs::create_dir(&dir).expect("create a temp folder for the test");
    dir
}

/// Like [`temp_test_dir`], but nothing exists at the path yet: for a test that
/// opens a database there or checks that the code creates the folder.
pub(crate) fn temp_test_path(prefix: &str) -> TempTestDir {
    let dir = tempfile::Builder::new()
        .prefix("ns-test-")
        .tempdir()
        .expect("create a temp folder for the test");
    // The random part keeps the names of two folders with one prefix distinct.
    let outer = dir.path().file_name().unwrap().to_string_lossy();
    let unique = outer.trim_start_matches("ns-test-");
    let path = dir.path().join(format!("{prefix}-{unique}"));
    TempTestDir { path, _dir: dir }
}

impl AsRef<std::ffi::OsStr> for TempTestDir {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.path.as_os_str()
    }
}

impl std::fmt::Debug for TempTestDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.path.fmt(f)
    }
}

impl PartialEq<TempTestDir> for std::path::PathBuf {
    fn eq(&self, other: &TempTestDir) -> bool {
        *self == other.path
    }
}

impl PartialEq<std::path::PathBuf> for TempTestDir {
    fn eq(&self, other: &std::path::PathBuf) -> bool {
        self.path == *other
    }
}

impl serde::Serialize for TempTestDir {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.path.serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_folder_goes_with_its_guard_and_so_do_files_beside_the_path() {
        let dir = temp_test_dir("ns-guard");
        let outer = dir.parent().unwrap().to_path_buf();
        std::fs::write(dir.join("inside"), "x").unwrap();
        std::fs::write(dir.with_extension("wal"), "x").unwrap();
        drop(dir);
        assert!(!outer.exists(), "left behind: {}", outer.display());
    }

    #[test]
    fn a_test_folder_goes_when_the_test_panics() {
        let outer = std::sync::Mutex::new(None);
        let unwound = std::panic::catch_unwind(|| {
            let dir = temp_test_dir("ns-guard-panic");
            *outer.lock().unwrap() = Some(dir.parent().unwrap().to_path_buf());
            std::fs::write(dir.join("inside"), "x").unwrap();
            panic!("test failure");
        });
        assert!(unwound.is_err());
        let outer = outer.into_inner().unwrap().unwrap();
        assert!(!outer.exists(), "left behind: {}", outer.display());
    }

    #[tokio::test]
    async fn a_store_in_temp_removes_its_folder_when_it_drops() {
        use crate::traits::VectorStore;
        let store = crate::store::LadybugStore::for_testing_in_temp("ns-guard-store", 4).unwrap();
        store.init("probe").await.unwrap();
        let outer = store.test_dir().unwrap().parent().unwrap().to_path_buf();
        assert!(outer.exists());
        drop(store);
        assert!(!outer.exists(), "left behind: {}", outer.display());
    }
}
