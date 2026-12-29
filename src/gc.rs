//! Whole cargo targets go, least recently built first.
//!
//! A target is a cache: a rebuild restores it. One unused for `max_idle`
//! goes whatever the disk holds, so a repository nobody works on costs
//! nothing; under `min_free`, more go, oldest first, until the disk has room.
//! Targets with a build running or finished recently stay: tests may still
//! run from them. So does everything in a target that cargo did not make.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::build_lock::BuildLock;
use crate::disk::{free_bytes, gigabytes};
use crate::target_dir::{STAGED_SUFFIX, cargo_targets, foreign_entries, newest_build};

/// A target built within this long may have tests running from it.
const RECENT: Duration = Duration::from_secs(2 * 60 * 60);
/// `cargo seed gc --root DIR [--min-free-gb N] [--max-idle-days N] [--apply]`
pub(crate) fn gc(root: &Path, min_free: u64, max_idle: Duration, apply: bool) -> io::Result<()> {
    remove_staged(root)?;
    let now = SystemTime::now();
    let mut targets: Vec<(SystemTime, PathBuf)> = Vec::new();
    for target in cargo_targets(root)? {
        // A worktree can go away meanwhile.
        let Ok(built) = newest_build(&target) else {
            continue;
        };
        let built = built.unwrap_or(SystemTime::UNIX_EPOCH);
        targets.push((built, target));
    }
    targets.sort();
    let start_free = free_bytes(root).unwrap_or(u64::MAX);
    let mut free = start_free;
    let mut removed = 0;
    for (built, target) in targets {
        let idle = now.duration_since(built).unwrap_or_default();
        if idle < max_idle && free >= min_free {
            continue;
        }
        if idle < RECENT {
            continue;
        }
        let days = idle.as_secs() / 86_400;
        match remove(&target, apply) {
            Ok(None) => continue,
            Ok(Some(kept)) => {
                removed += 1;
                free = free_bytes(root).unwrap_or(free);
                let verb = if apply { "removed" } else { "would remove" };
                println!(
                    "{}: built {days} days ago; {verb}, {} free{}",
                    target.display(),
                    gigabytes(free),
                    describe_kept(&target, &kept)
                );
            }
            Err(error) => println!("{}: {error}", target.display()),
        }
    }
    if apply {
        let freed = free.saturating_sub(start_free);
        println!("removed {removed} targets, {} freed", gigabytes(freed));
    } else {
        println!("would remove {removed} targets (--apply removes)");
    }
    Ok(())
}

/// Removes `target` and returns what stays of it, or `None` while a build runs
/// in it. Results that a test run put into the target can have no copy, so
/// they stay with the cache tag: cargo tags no folder that it finds.
fn remove(target: &Path, apply: bool) -> io::Result<Option<Vec<PathBuf>>> {
    let staged = target.with_file_name(format!(
        "{}{STAGED_SUFFIX}",
        target.file_name().unwrap_or_default().to_string_lossy()
    ));
    let kept = {
        let Some(_lock) = BuildLock::try_shared(target)? else {
            return Ok(None);
        };
        let kept = foreign_entries(target)?;
        if !apply {
            return Ok(Some(kept));
        }
        // Windows renames no folder with an open file in it, such as the locks.
        #[cfg(windows)]
        drop(_lock);
        if kept.is_empty() {
            fs::rename(target, &staged)?;
        } else {
            fs::create_dir(&staged)?;
            for (at, path) in made_by_cargo(target, &kept)?.iter().enumerate() {
                fs::rename(path, staged.join(at.to_string()))?;
            }
        }
        kept
    };
    fs::remove_dir_all(&staged)?;
    Ok(Some(kept))
}

/// The entries of `dir` without `kept`, the folders around them and the tag.
fn made_by_cargo(dir: &Path, kept: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if kept.contains(&path) || path.ends_with("CACHEDIR.TAG") {
            continue;
        }
        if kept.iter().any(|kept| kept.starts_with(&path)) {
            found.extend(made_by_cargo(&path, kept)?);
        } else {
            found.push(path);
        }
    }
    Ok(found)
}

fn describe_kept(target: &Path, kept: &[PathBuf]) -> String {
    let names: Vec<String> = kept
        .iter()
        .map(|path| path.strip_prefix(target).unwrap_or(path))
        .map(|path| path.display().to_string())
        .collect();
    match names.is_empty() {
        true => String::new(),
        false => format!("; kept what cargo did not make: {}", names.join(", ")),
    }
}

/// Finishes removals an interrupted run left renamed.
fn remove_staged(root: &Path) -> io::Result<()> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir())
                || name == ".git"
                || name == "node_modules"
            {
                continue;
            }
            if name.to_string_lossy().ends_with(STAGED_SUFFIX) {
                fs::remove_dir_all(entry.path())?;
            } else if !entry.path().join("CACHEDIR.TAG").exists()
                && dir.components().count() < root.components().count() + 4
            {
                pending.push(entry.path());
            }
        }
    }
    Ok(())
}
