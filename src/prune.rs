use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::build_lock::BuildLock;
use crate::disk::gigabytes;
use crate::git::Checkout;
use crate::target_dir::{
    STAGED_SUFFIX, cargo_targets, incremental_crate_dirs, newest_build, profile_dirs, units,
};

/// Builds of one unit made this close together belong to the same build
/// session, where cargo can need two of them at once.
const SAME_SESSION: Duration = Duration::from_secs(60 * 60);
/// The same for a target built in the last `RECENT`: people switch between
/// branches and feature sets there, and each of them needs its own build.
const SAME_WORK: Duration = Duration::from_secs(3 * 60 * 60);
const RECENT: Duration = Duration::from_secs(2 * 60 * 60);
/// A build of this age keeps every build that it links.
const LIVE: Duration = Duration::from_secs(24 * 60 * 60);

/// Which targets a prune looks at.
pub(crate) enum Scope {
    /// The targets of one repository's worktrees.
    Repo(PathBuf),
    /// Every cargo target under a directory.
    Root(PathBuf),
}

/// What a sweep removed, or would remove.
#[derive(Default)]
pub(crate) struct Swept {
    incremental_bytes: u64,
    incremental_dirs: usize,
    superseded_bytes: u64,
    superseded_units: usize,
}

impl Swept {
    fn add(&mut self, other: &Swept) {
        self.incremental_bytes += other.incremental_bytes;
        self.incremental_dirs += other.incremental_dirs;
        self.superseded_bytes += other.superseded_bytes;
        self.superseded_units += other.superseded_units;
    }

    fn is_empty(&self) -> bool {
        self.incremental_dirs == 0 && self.superseded_units == 0
    }

    fn describe(&self) -> String {
        format!(
            "{} of idle incremental state in {} crates, {} in {} superseded builds",
            gigabytes(self.incremental_bytes),
            self.incremental_dirs,
            gigabytes(self.superseded_bytes),
            self.superseded_units
        )
    }
}

/// `cargo seed prune [REPO] [--root DIR] [--idle-minutes N] [--wait-seconds N] [--apply]`
///
/// A target that a build uses waits for its turn, for `wait` at most. While
/// the prune holds cargo's locks it only renames, so a build that starts then
/// waits for a moment. The delete follows without a lock.
pub(crate) fn prune(scope: Scope, idle: Duration, wait: Duration, apply: bool) -> io::Result<()> {
    let targets = match scope {
        Scope::Repo(repo) => Checkout::new(&repo)
            .worktrees()?
            .into_iter()
            .map(|worktree| worktree.path.join("target"))
            .filter(|target| target.is_dir())
            .collect(),
        Scope::Root(root) => cargo_targets(&root)?,
    };
    let mut total = Swept::default();
    for target in targets {
        match prune_target(&target, idle, wait, apply) {
            Ok(Some(swept)) => {
                if !swept.is_empty() {
                    println!("{}: {}", target.display(), swept.describe());
                }
                total.add(&swept);
            }
            Ok(None) => println!("{}: a build is in flight; kept", target.display()),
            // Such as a worktree that somebody removed meanwhile.
            Err(error) => println!("{}: {error}", target.display()),
        }
    }
    let verb = if apply {
        "removed"
    } else {
        "would remove (--apply removes)"
    };
    println!("{verb} {}", total.describe());
    Ok(())
}

/// What went from `target`, or `None` while a build runs in it.
fn prune_target(
    target: &Path,
    idle: Duration,
    wait: Duration,
    apply: bool,
) -> io::Result<Option<Swept>> {
    let mut swept = Swept::default();
    if !apply {
        let trash = find(target, idle)?;
        for path in &trash.incremental {
            swept.incremental_bytes += size(path)?;
        }
        for path in &trash.superseded {
            swept.superseded_bytes += size(path)?;
        }
        swept.incremental_dirs = trash.incremental.len();
        swept.superseded_units = trash.superseded_units;
        return Ok(Some(swept));
    }
    let staged = target.join(format!("pruned{STAGED_SUFFIX}"));
    // The rest of a run that something stopped.
    if staged.exists() {
        fs::remove_dir_all(&staged)?;
    }
    // Sizes need most of the time, so they wait until the lock is free again.
    let trash = {
        let Some(_lock) = BuildLock::wait_shared(target, wait)? else {
            return Ok(None);
        };
        let trash = find(target, idle)?;
        for (name, paths) in [
            ("incremental", &trash.incremental),
            ("superseded", &trash.superseded),
        ] {
            if paths.is_empty() {
                continue;
            }
            fs::create_dir_all(staged.join(name))?;
            for (at, path) in paths.iter().enumerate() {
                // Windows renames nothing that a program has open. It stays.
                if let Err(error) = fs::rename(path, staged.join(name).join(at.to_string())) {
                    println!("{}: {error}", path.display());
                }
            }
        }
        trash
    };
    if staged.exists() {
        for (name, bytes) in [
            ("incremental", &mut swept.incremental_bytes),
            ("superseded", &mut swept.superseded_bytes),
        ] {
            if staged.join(name).exists() {
                *bytes = size(&staged.join(name))?;
            }
        }
        fs::remove_dir_all(&staged)?;
    }
    swept.incremental_dirs = trash.incremental.len();
    swept.superseded_units = trash.superseded_units;
    Ok(Some(swept))
}

/// The paths that a prune removes from a target.
#[derive(Default)]
struct Trash {
    incremental: Vec<PathBuf>,
    superseded: Vec<PathBuf>,
    superseded_units: usize,
}

/// What a prune removes from `target`: the incremental state of crates that
/// no build touched for `idle`, and every build that a newer build of the same
/// unit replaced and no recent build links.
///
/// Incremental state is most of a busy target, one directory per crate,
/// feature set, profile and test target; rustc renews a crate's directory
/// with every session, so its mtime is the crate's last build. Replaced
/// builds pile up too: a dependency update or a new compiler builds every
/// dependent unit again under a new hash, and cargo keeps the old ones.
/// Either kind costs at most a rebuild if it is needed again.
fn find(target: &Path, idle: Duration) -> io::Result<Trash> {
    let now = SystemTime::now();
    let mut trash = Trash::default();
    for crate_dir in incremental_crate_dirs(target)? {
        if age(now, fs::metadata(&crate_dir)?.modified()?) >= idle {
            trash.incremental.push(crate_dir);
        }
    }
    let in_use = newest_build(target)?.is_some_and(|built| age(now, built) < RECENT);
    let session = if in_use { SAME_WORK } else { SAME_SESSION };
    for unit in superseded_units(target, session, now)? {
        trash.superseded.extend(unit);
        trash.superseded_units += 1;
    }
    Ok(trash)
}

/// The paths of each build in `target` that a newer build of the same unit
/// replaced `session` or more later: same package, target, features, profile,
/// path, kind and flags, with other dependencies or another compiler.
///
/// A replaced build stays while a build of the last day links it. Two
/// commands can build one crate against two feature sets of a dependency, and
/// both stay in use. The newer of them then replaces only the date.
fn superseded_units(
    target: &Path,
    session: Duration,
    now: SystemTime,
) -> io::Result<Vec<Vec<PathBuf>>> {
    let mut builds = Vec::new();
    let mut groups: HashMap<String, Vec<(SystemTime, usize)>> = HashMap::new();
    for profile in profile_dirs(target)? {
        for unit in units(&profile) {
            let at = builds.len();
            let built = unit.built()?;
            let mut links = Vec::new();
            let mut prints = Vec::new();
            for record in fs::read_dir(&unit.fingerprint)? {
                let record = record?.path();
                if record.extension().is_none_or(|ext| ext != "json") {
                    continue;
                }
                let Ok(serde_json::Value::Object(mut fields)) =
                    serde_json::from_slice(&fs::read(&record)?)
                else {
                    continue;
                };
                prints.extend(fingerprint(&record.with_extension("")));
                // Each dependency is a list that ends with its fingerprint.
                if let Some(serde_json::Value::Array(deps)) = fields.get("deps") {
                    links.extend(
                        deps.iter()
                            .filter_map(|dep| dep.as_array()?.last()?.as_u64()),
                    );
                }
                for varying in ["rustc", "deps", "local"] {
                    fields.remove(varying);
                }
                let record_name = record.file_name().unwrap_or_default().to_string_lossy();
                let key = format!(
                    "{}\0{}\0{record_name}\0{}",
                    profile.display(),
                    unit.package,
                    serde_json::Value::Object(fields)
                );
                groups.entry(key).or_default().push((built, at));
            }
            builds.push(Build {
                paths: unit.paths,
                built,
                prints,
                links,
            });
        }
    }
    let mut replaced = vec![false; builds.len()];
    for same in groups.values() {
        let Some(&(newest, _)) = same.iter().max() else {
            continue;
        };
        for &(built, at) in same {
            replaced[at] |= age(newest, built) >= session;
        }
    }
    let live = (0..builds.len())
        .filter(|&at| !replaced[at] && age(now, builds[at].built) < LIVE)
        .collect();
    let linked = linked(&builds, live);
    Ok(builds
        .into_iter()
        .enumerate()
        .filter(|(at, _)| replaced[*at] && !linked[*at])
        .map(|(_, build)| build.paths)
        .collect())
}

/// What a prune needs to know of one build.
struct Build {
    paths: Vec<PathBuf>,
    built: SystemTime,
    /// The fingerprints of the build, one for each record.
    prints: Vec<u64>,
    /// The fingerprints of the builds that it links.
    links: Vec<u64>,
}

/// Which of `builds` the ones at `from` link, directly or through others. A
/// build for a platform links macros and build scripts of another profile.
fn linked(builds: &[Build], from: Vec<usize>) -> Vec<bool> {
    let mut by_print: HashMap<u64, Vec<usize>> = HashMap::new();
    for (at, build) in builds.iter().enumerate() {
        for &print in &build.prints {
            by_print.entry(print).or_default().push(at);
        }
    }
    let mut linked = vec![false; builds.len()];
    let mut pending = from;
    while let Some(at) = pending.pop() {
        for link in &builds[at].links {
            for &to in by_print.get(link).into_iter().flatten() {
                if !std::mem::replace(&mut linked[to], true) {
                    pending.push(to);
                }
            }
        }
    }
    linked
}

/// The fingerprint in the file `path` of cargo: the bytes of the number, lowest
/// first, as hex digits.
fn fingerprint(path: &Path) -> Option<u64> {
    let text = fs::read_to_string(path).ok()?;
    Some(u64::from_str_radix(text.trim(), 16).ok()?.swap_bytes())
}

fn age(now: SystemTime, then: SystemTime) -> Duration {
    now.duration_since(then).unwrap_or_default()
}

/// Bytes the files at or under `path` hold.
fn size(path: &Path) -> io::Result<u64> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    let mut total = 0;
    for entry in fs::read_dir(path)? {
        total += size(&entry?.path())?;
    }
    Ok(total)
}
