//! A simple disk usage estimator.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use ignore::overrides::OverrideBuilder;
use ignore::{WalkBuilder, WalkState};
use portable_atomic::AtomicU64;

/// Determines the disk usage of all files in the given directory.
///
/// The given patterns are gitignore style patterns relative to the given
/// path. If there are patterns, it will only count things matching that
/// pattern. `!` can be used to exclude things. See [`OverrideBuilder::add`]
/// for more info.
///
/// This is a primitive implementation that doesn't handle hard links, and
/// isn't particularly fast (for example, not using `getattrlistbulk` on
/// macOS). It also only uses actual byte sizes instead of block counts (and
/// thus vastly undercounts directories with lots of small files). It would be
/// nice to improve this or replace it with something better.
///
/// Entries removed by someone else during the walk are not counted; `path`
/// itself must exist.
pub fn du(path: &Path, patterns: &[&str]) -> Result<u64> {
    du_inner(path, patterns).with_context(|| format!("failed to walk `{}`", path.display()))
}

fn du_inner(path: &Path, patterns: &[&str]) -> Result<u64> {
    let mut builder = OverrideBuilder::new(path);
    for pattern in patterns {
        builder.add(pattern)?;
    }
    let overrides = builder.build()?;

    // The walk skips what it does not find, which must not hide a missing root.
    std::fs::metadata(path)?;

    let mut builder = WalkBuilder::new(path);
    builder
        .overrides(overrides)
        .hidden(false)
        .parents(false)
        .ignore(false)
        .git_global(false)
        .git_ignore(false)
        .git_exclude(false);
    let walker = builder.build_parallel();

    let total = Arc::new(AtomicU64::new(0));

    // A slot used to indicate there was an error while walking.
    //
    // It is possible that more than one error happens (such as in different
    // threads). The error returned is arbitrary in that case.
    let err = Arc::new(Mutex::new(None));
    walker.run(|| {
        Box::new(|entry| {
            match entry {
                Ok(entry) => match entry.metadata() {
                    Ok(meta) => {
                        if meta.is_file() {
                            total.fetch_add(meta.len(), Ordering::Relaxed);
                        }
                    }
                    Err(e) if !is_not_found(&e) => {
                        *err.lock().unwrap() = Some(e.into());
                        return WalkState::Quit;
                    }
                    Err(_) => {}
                },
                Err(e) if !is_not_found(&e) => {
                    *err.lock().unwrap() = Some(e.into());
                    return WalkState::Quit;
                }
                Err(_) => {}
            }
            WalkState::Continue
        })
    });

    if let Some(e) = err.lock().unwrap().take() {
        return Err(e);
    }

    Ok(total.load(Ordering::Relaxed))
}

fn is_not_found(e: &ignore::Error) -> bool {
    e.io_error()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn tolerates_entries_removed_during_the_walk() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("kept"), "12345").unwrap();
        let churned = root.join("churned");
        let done = AtomicBool::new(false);
        let (started, wait_started) = mpsc::channel();

        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    for dir in 0..8 {
                        let dir = churned.join(dir.to_string());
                        fs::create_dir_all(&dir).unwrap();
                        for file in 0..32 {
                            fs::write(dir.join(file.to_string()), "x").unwrap();
                        }
                    }
                    let _ = started.send(());
                    fs::remove_dir_all(&churned).unwrap();
                }
            });
            wait_started.recv().unwrap();
            let results: Vec<_> = (0..50).map(|_| du(root, &[])).collect();
            // Stop the churn before asserting, or a failure would never join it.
            done.store(true, Ordering::Relaxed);
            for result in results {
                assert!(result.unwrap() >= 5);
            }
        });
    }

    #[test]
    fn missing_root_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(du(&tmp.path().join("missing"), &[]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_directory_is_an_error() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("unreadable");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway.
        let readable = fs::read_dir(&dir).is_ok();
        let result = du(tmp.path(), &[]);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        if !readable {
            assert!(result.is_err(), "{result:?}");
        }
    }
}
