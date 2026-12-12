//! Per file mutation serialization.
//!
//! The agent loop runs tool calls in parallel by default. Two edits to the
//! same file racing each other means the second one reads stale content and
//! either fails to match or silently reverts the first. Mutations to the
//! same file must run one at a time, while different files stay parallel.
//!
//! One `Mutex` per file provides this guarantee, lock, do the work,
//! drop the guard. Files are keyed by their *canonical* path so `./src/a.rs`
//! and `src/a.rs` (or a symlink) share a lock. New files use their nearest
//! canonical ancestor plus the missing suffix.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use tokio::sync::Mutex as AsyncMutex;

/// Global registry, canonical path → its mutation lock.
///
/// A `StdMutex` protects the map (held only for microseconds while
/// looking up/inserting), the `AsyncMutex` inside is the actual
/// per file lock (held across await points for the whole mutation). Mixing
/// the two like this is the standard pattern. Never hold a std mutex across
/// an await.
fn registry() -> &'static StdMutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>> {
    static REGISTRY: OnceLock<StdMutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Shared identity for mutation locks and duplicate patch targets.
pub(crate) async fn queue_key(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        let lookup = if ancestor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            ancestor
        };
        match tokio::fs::canonicalize(lookup).await {
            Ok(mut resolved) => {
                if let Ok(suffix) = path.strip_prefix(ancestor) {
                    resolved.extend(suffix.components());
                    return resolved;
                }
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => break,
        }
    }
    path.to_path_buf()
}

/// Acquire the mutation lock for `path`, returning a guard. Mutating tools
/// await this function and hold the guard for their whole read modify write cycle,
/// preventing another mutation from interleaving on the same file.
pub async fn lock_file_for_mutation(path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    lock_mutation_key(queue_key(path).await).await
}

pub(crate) async fn lock_mutation_key(key: PathBuf) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut map = registry().lock().expect("file queue registry poisoned");
        Arc::clone(map.entry(key).or_default())
    };
    // Entries are never removed, a lock is 16 bytes and the set of files an
    // agent session touches is small. Locks hold nothing once unlocked.
    lock.lock_owned().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn new_file_aliases_share_a_lock_before_and_after_creation() {
        use futures_util::FutureExt as _;

        let root =
            std::env::temp_dir().join(format!("cupel-file-queue-new-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("nested")).unwrap();
        let root = root.canonicalize().unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("nested", root.join("alias")).unwrap();
        for (path, alias) in [
            ("new.txt", "nested/../new.txt"),
            #[cfg(unix)]
            ("nested/new/deep/f", "alias/new/deep/f"),
        ] {
            let (path, alias) = (root.join(path), root.join(alias));
            let guard = lock_file_for_mutation(&alias).await;
            let key_before_creation = queue_key(&path).await;
            assert_eq!(key_before_creation, queue_key(&alias).await);
            let mut other = Box::pin(lock_mutation_key(key_before_creation.clone()));
            assert!(
                other.as_mut().now_or_never().is_none(),
                "aliases of a new file must share a lock"
            );
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            assert_eq!(queue_key(&alias).await, key_before_creation);
            std::fs::write(&path, "created\n").unwrap();
            let mut after_creation = Box::pin(lock_mutation_key(queue_key(&path).await));
            assert!(after_creation.as_mut().now_or_never().is_none());
            assert_eq!(queue_key(&alias).await, key_before_creation);
            drop(after_creation);
            drop(guard);
            assert!(other.now_or_never().is_some());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn same_file_mutations_are_serialized() {
        let path = PathBuf::from("/tmp/cupel-test-file-queue-same");
        let in_critical_section = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let path = path.clone();
            let in_critical_section = Arc::clone(&in_critical_section);
            let max_seen = Arc::clone(&max_seen);
            tasks.push(tokio::spawn(async move {
                let _guard = lock_file_for_mutation(&path).await;
                let now = in_critical_section.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                in_critical_section.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for task in tasks {
            task.await.expect("task completes");
        }
        // Never more than one task inside the critical section at once.
        assert_eq!(max_seen.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn different_files_do_not_block_each_other() {
        let _guard_a = lock_file_for_mutation(Path::new("/tmp/cupel-test-queue-a")).await;
        // If files shared a lock this second acquisition would deadlock,
        // the timeout proves it doesn't.
        let guard_b = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            lock_file_for_mutation(Path::new("/tmp/cupel-test-queue-b")),
        )
        .await;
        assert!(guard_b.is_ok(), "distinct files must not share a lock");
    }
}
