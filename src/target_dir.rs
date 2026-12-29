use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Cargo's lock files. Since Cargo keeps no `.fingerprint` folder any more,
/// they also tell a profile's directory from any other.
pub(crate) const LOCKS: [&str; 3] = [".cargo-build-lock", ".cargo-artifact-lock", ".cargo-lock"];

/// What a removal is renamed to first, so a build that starts at that moment
/// never meets a half-deleted directory.
pub(crate) const STAGED_SUFFIX: &str = ".cargo-seed-gc";

fn is_profile(dir: &Path) -> bool {
    dir.join(".fingerprint").is_dir() || LOCKS.iter().any(|lock| dir.join(lock).is_file())
}

/// The directories of a cargo target that hold builds:
/// `<target>/<profile>` and `<target>/<triple>/<profile>`.
pub(crate) fn profile_dirs(target: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for level in fs::read_dir(target)? {
        let level = level?.path();
        if !level.is_dir() {
            continue;
        }
        if is_profile(&level) {
            found.push(level);
            continue;
        }
        for nested in fs::read_dir(&level)?.flatten() {
            if is_profile(&nested.path()) {
                found.push(nested.path());
            }
        }
    }
    Ok(found)
}

/// One build that cargo keeps under a hash of its own: a crate compiled with
/// one set of flags and dependencies, or one run of a build script.
///
/// Older cargo spreads it over three folders of the profile:
/// `.fingerprint/<package>-<hash>`, `deps/*-<hash>.*` and
/// `build/<package>-<hash>`. Newer cargo keeps all of it in
/// `build/<package>/<hash>`, as `fingerprint`, `out` and `run`.
pub(crate) struct Unit {
    pub(crate) package: String,
    pub(crate) hash: String,
    /// Cargo's records of the build. Without them cargo builds the unit again.
    pub(crate) fingerprint: PathBuf,
    /// What the build script printed, when the unit is a run of one.
    pub(crate) script_output: PathBuf,
    /// Every path of the unit.
    pub(crate) paths: Vec<PathBuf>,
}

impl Unit {
    /// When cargo last built the unit. A second build under the same hash
    /// rewrites the records in place, so the folder's own time is not enough.
    pub(crate) fn built(&self) -> io::Result<SystemTime> {
        let mut newest = fs::metadata(&self.fingerprint)?.modified()?;
        for record in fs::read_dir(&self.fingerprint)? {
            newest = newest.max(record?.metadata()?.modified()?);
        }
        Ok(newest)
    }
}

fn is_hash(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn subdirs(dir: &Path) -> impl Iterator<Item = (String, PathBuf)> + use<> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            )
        })
}

/// Every build in `profile` that has cargo's records, in either layout.
pub(crate) fn units(profile: &Path) -> Vec<Unit> {
    let mut found = Vec::new();
    for (package, dir) in subdirs(&profile.join("build")) {
        for (hash, dir) in subdirs(&dir) {
            let fingerprint = dir.join("fingerprint");
            if is_hash(&hash) && fingerprint.is_dir() {
                found.push(Unit {
                    package: package.clone(),
                    hash,
                    fingerprint,
                    script_output: dir.join("run").join("stdout"),
                    paths: vec![dir],
                });
            }
        }
    }
    let old: Vec<_> = subdirs(&profile.join(".fingerprint")).collect();
    if old.is_empty() {
        return found;
    }
    let mut outputs: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for entry in fs::read_dir(profile.join("deps"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        let stem = name.split_once('.').map_or(name.as_str(), |(stem, _)| stem);
        if let Some((_, hash)) = stem.rsplit_once('-') {
            outputs
                .entry(hash.to_owned())
                .or_default()
                .push(entry.path());
        }
    }
    for (name, fingerprint) in old {
        let Some((package, hash)) = name.rsplit_once('-') else {
            continue;
        };
        let build = profile.join("build").join(&name);
        let mut paths = vec![fingerprint.clone()];
        paths.extend(build.is_dir().then(|| build.clone()));
        paths.extend(outputs.get(hash).into_iter().flatten().cloned());
        found.push(Unit {
            package: package.to_owned(),
            hash: hash.to_owned(),
            fingerprint,
            script_output: build.join("output"),
            paths,
        });
    }
    found
}

/// One directory per crate unit with rustc incremental state, in every profile.
pub(crate) fn incremental_crate_dirs(target: &Path) -> io::Result<Vec<PathBuf>> {
    Ok(profile_dirs(target)?
        .iter()
        .flat_map(|profile| subdirs(&profile.join("incremental")))
        .map(|(_, dir)| dir)
        .collect())
}

/// Every cargo target under `root`: a directory carrying the cache tag and a
/// profile. Other tools, ruff for one, tag their caches too. The walk skips
/// `.git` and `node_modules` and enters no tagged cache.
pub(crate) fn cargo_targets(root: &Path) -> io::Result<Vec<PathBuf>> {
    const SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let tag = dir.join("CACHEDIR.TAG");
        if fs::read_to_string(&tag).is_ok_and(|text| text.starts_with(SIGNATURE)) {
            if !profile_dirs(&dir)?.is_empty() {
                found.push(dir);
            }
            continue;
        }
        for (name, path) in subdirs(&dir) {
            if name != ".git" && name != "node_modules" {
                pending.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// The time of the newest build in the target. Cargo renews the time of a
/// profile's directory, of `.fingerprint` or of a package's folder in `build`
/// when it makes something new there, and rewrites the records of a unit that
/// it builds again.
pub(crate) fn newest_build(target: &Path) -> io::Result<Option<SystemTime>> {
    let mut newest = None;
    let mut see = |time: io::Result<SystemTime>| newest = newest.max(time.ok());
    let modified = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified());
    for profile in profile_dirs(target)? {
        see(modified(&profile));
        see(modified(&profile.join(".fingerprint")));
        for (_, package) in subdirs(&profile.join("build")) {
            see(modified(&package));
        }
        for unit in units(&profile) {
            see(unit.built());
        }
    }
    Ok(newest)
}

/// The entries of `target` that cargo does not make, such as the results that
/// a test run keeps there. They can have no copy.
pub(crate) fn foreign_entries(target: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(target)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let from_cargo = match name.as_str() {
            "CACHEDIR.TAG"
            | ".rustc_info.json"
            | ".rustdoc_fingerprint.json"
            | ".future-incompat-report.json"
            | ".DS_Store" => true,
            "doc" | "package" | "tmp" | "cargo-timings" => path.is_dir(),
            _ => is_profile(&path),
        };
        if from_cargo {
            continue;
        }
        // The folder of a target platform carries the cache tag and holds
        // profiles.
        if path.join("CACHEDIR.TAG").is_file() {
            found.extend(foreign_entries(&path)?);
        } else {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}
