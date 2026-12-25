//! Walking a folder tree, several folders at a time. On a network share most
//! of a walk is spent waiting for one listing after another.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{DirEntry, Metadata};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};

use tintype_catalog::SidecarStamp;

use crate::sidecars::{is_sidecar, stamp_of};

/// Folders listed at once. The threads mostly wait, so this doesn't follow the core count.
const THREADS: usize = 8;

/// What one folder holds.
pub(crate) struct Folder {
    pub path: PathBuf,
    pub photos: Vec<(PathBuf, Metadata)>,
    /// Every sidecar in the folder, or `None` if it could not be listed completely.
    pub sidecars: Option<HashMap<OsString, SidecarStamp>>,
    /// Entries (or the folder itself) that could not be read.
    pub failed: u64,
}

struct Walk<'a> {
    cancel: &'a AtomicBool,
    /// A folder was left out because of `cancel`.
    cut_short: AtomicBool,
}

/// Calls `on_folder`, on this thread, for `root` and every folder below it, in
/// no particular order. Symlinks are not followed. Returns whether it got
/// through all of them, which it doesn't when cancelled.
pub(crate) fn walk(root: &Path, cancel: &AtomicBool, mut on_folder: impl FnMut(Folder)) -> bool {
    let walk = Walk { cancel, cut_short: AtomicBool::new(false) };
    pool().in_place_scope(|scope| {
        let (tx, rx) = channel();
        let (walk, root) = (&walk, root.to_path_buf());
        scope.spawn(move |scope| visit(scope, walk, root, tx));
        // Ends when the last folder's sender is dropped.
        for folder in rx {
            on_folder(folder);
        }
    });
    !walk.cut_short.into_inner()
}

fn visit<'s>(scope: &rayon::Scope<'s>, walk: &'s Walk<'s>, dir: PathBuf, tx: Sender<Folder>) {
    if walk.cancel.load(Ordering::Relaxed) {
        walk.cut_short.store(true, Ordering::Relaxed);
        return;
    }
    let (folder, subfolders) = list(dir);
    for sub in subfolders {
        let tx = tx.clone();
        scope.spawn(move |scope| visit(scope, walk, sub, tx));
    }
    let _ = tx.send(folder);
}

fn list(dir: PathBuf) -> (Folder, Vec<PathBuf>) {
    let mut folder = Folder { path: dir, photos: Vec::new(), sidecars: None, failed: 0 };
    let mut subfolders = Vec::new();
    let Ok(entries) = std::fs::read_dir(&folder.path) else {
        folder.failed = 1;
        return (folder, subfolders);
    };
    let mut sidecars = HashMap::new();
    let mut complete = true;
    for entry in entries {
        let Ok((entry, kind)) = entry.and_then(|e| e.file_type().map(|kind| (e, kind))) else {
            folder.failed += 1;
            complete = false;
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            if !is_ignored(&entry) {
                subfolders.push(path);
            }
        } else if is_sidecar(&path) {
            match entry.metadata().ok().as_ref().and_then(stamp_of) {
                Some(stamp) => {
                    sidecars.insert(entry.file_name(), stamp);
                }
                None => complete = false,
            }
        } else if kind.is_file() && tintype_meta::file_kind(&path).is_some() {
            match entry.metadata() {
                Ok(md) => folder.photos.push((path, md)),
                Err(_) => folder.failed += 1,
            }
        }
    }
    folder.sidecars = complete.then_some(sidecars);
    (folder, subfolders)
}

/// Hidden folders and NAS/OS thumbnail caches.
fn is_ignored(folder: &DirEntry) -> bool {
    folder.file_name().to_str().is_some_and(|n| n.starts_with('.') || n == "@eaDir" || n == "$RECYCLE.BIN")
}

fn pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(THREADS)
            .thread_name(|i| format!("tintype-walk-{i}"))
            .build()
            .expect("a thread pool")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_everything_in_a_wide_and_deep_tree() {
        let dir = tempfile::tempdir().unwrap();
        let mut expected = Vec::new();
        for i in 0..40 {
            let mut sub = dir.path().join(format!("d{i}"));
            for j in 0..4 {
                sub = sub.join(format!("s{j}"));
                std::fs::create_dir_all(&sub).unwrap();
                let photo = sub.join("p.jpg");
                std::fs::write(&photo, "x").unwrap();
                std::fs::write(sub.join("p.jpg.xmp"), "x").unwrap();
                std::fs::write(sub.join("notes.txt"), "x").unwrap();
                expected.push(photo);
            }
        }
        for ignored in [".hidden", "@eaDir"] {
            std::fs::create_dir(dir.path().join(ignored)).unwrap();
            std::fs::write(dir.path().join(ignored).join("p.jpg"), "x").unwrap();
        }
        let (mut found, mut sidecars, mut folders) = (Vec::new(), 0, 0);
        let complete = walk(dir.path(), &AtomicBool::new(false), |f| {
            assert_eq!(f.failed, 0);
            folders += 1;
            sidecars += f.sidecars.unwrap().len();
            found.extend(f.photos.into_iter().map(|(path, _)| path));
        });
        found.sort();
        expected.sort();
        assert!(complete);
        assert_eq!(found, expected);
        assert_eq!((sidecars, folders), (160, 1 + 40 * 5));
    }

    #[test]
    fn cancelling_midway_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        // A chain, so folders are still to come when the first is handled.
        std::fs::create_dir_all((0..60).fold(dir.path().to_path_buf(), |p, _| p.join("d"))).unwrap();
        let cancel = AtomicBool::new(true);
        assert!(!walk(dir.path(), &cancel, |_| {}));
        cancel.store(false, Ordering::Relaxed);
        assert!(walk(dir.path(), &cancel, |_| {}));
    }

    #[test]
    fn an_unreadable_folder_is_counted_and_its_sidecars_unknown() {
        let mut folders = Vec::new();
        assert!(walk(Path::new("no/such/folder"), &AtomicBool::new(false), |f| folders.push(f)));
        assert_eq!(folders.len(), 1);
        assert!(folders[0].failed == 1 && folders[0].sidecars.is_none());
    }
}
