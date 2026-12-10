//! `gozpak remove` (M3): the removal side of the installed DB.
//!
//! Mirrors the shell `pkg_remove` / `pkg_remove_files` / `pkg_removable`:
//!
//! 1. [`removal_order`] — order the requested set so dependents go
//!    first (the shell walks `pkg_order`'s reversed list, `$redro`).
//! 2. [`dependents`] — a package is removable only when no *other*
//!    installed package lists it in `<db>/<pkg>/depends` (the shell
//!    `grep -lFx -- "$1" */depends`; `GOZPAK_FORCE=1` skips the check —
//!    that is the caller's decision).
//! 3. [`run_pre_remove`] — the package's own `<db>/<pkg>/pre-remove`
//!    hook (shell `run_hook_pkg pre-remove`).
//! 4. [`remove_files`] — the manifest in reverse order: files and
//!    symlinks are unlinked, real directories `rmdir`ed only when empty,
//!    directory symlinks deferred and dropped only when dangling,
//!    modified `etc/` files kept (checked against `<db>/<pkg>/etcsums`).
//!    Then the DB record goes ([`crate::forget_install`]).
//! 5. [`recorded_hooks`] — the registry post-hooks recorded at install
//!    time (e.g. `ldconfig`), rerun once per removal transaction.
//!
//! The extra DB files `depends`, `etcsums` and `hooks` are written at
//! install time by [`record_remove_meta`].

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use gozpak_core::{sha256, InstalledDb};

use crate::{transaction_hooks, Hook, InstallError, Staged};

/// `<db>/<pkg>/depends`: runtime dependency names, one per line (the
/// shell DB format — `grep -Fx` compatible; `<dep> make` lines are
/// build-only and never block a removal).
pub const DEPENDS_FILE: &str = "depends";
/// `<db>/<pkg>/etcsums`: `<sha256>  <relpath>` for every `etc/` file
/// as installed, so an unmodified config can be removed and a modified
/// one kept.
pub const ETCSUMS_FILE: &str = "etcsums";
/// `<db>/<pkg>/hooks`: the registry post-hooks the package planned at
/// install (after `match` filtering), one name per line.
pub const HOOKS_FILE: &str = "hooks";
/// `<db>/<pkg>/pre-remove`: optional executable run before removal.
pub const PRE_REMOVE_FILE: &str = "pre-remove";

// ---------------------------------------------------------------------------
// Install-time metadata.
// ---------------------------------------------------------------------------

/// Record what removal needs to know about a just-installed package:
/// its runtime `depends` names, the checksums of its `etc/` files (from
/// the verified staged tree, i.e. exactly what was installed) and its
/// planned registry post-hooks. Call after [`crate::record_install`].
pub fn record_remove_meta(db: &InstalledDb, staged: &Staged) -> Result<(), InstallError> {
    let dir = db.pkg_dir(staged.name());
    std::fs::create_dir_all(&dir)?;
    let m = &staged.manifest;

    let mut depends = String::new();
    for dep in &m.package.depends {
        let name = dep_name(dep);
        if !name.is_empty() {
            depends.push_str(name);
            depends.push('\n');
        }
    }
    std::fs::write(dir.join(DEPENDS_FILE), depends)?;

    let rootfs = staged.dir.join("rootfs");
    let mut etcsums = String::new();
    for rel in &m.manifest.files {
        let rel = normalize(rel);
        if !is_etc(&rel) {
            continue;
        }
        let p = rootfs.join(&rel);
        let is_file = std::fs::symlink_metadata(&p)
            .map(|md| md.file_type().is_file())
            .unwrap_or(false);
        if is_file {
            etcsums.push_str(&format!("{}  {rel}\n", sha256::hash_file(&p)?));
        }
    }
    std::fs::write(dir.join(ETCSUMS_FILE), etcsums)?;

    let hooks = transaction_hooks(&[(m.clone(), &m.manifest.files)]);
    let hooks: String = hooks.iter().map(|h| format!("{}\n", h.name)).collect();
    std::fs::write(dir.join(HOOKS_FILE), hooks)?;
    Ok(())
}

/// The bare package name of a dependency entry: `zlib>=1.3` → `zlib`,
/// `zlib make` → `zlib`.
fn dep_name(entry: &str) -> &str {
    let first = entry.split_whitespace().next().unwrap_or("");
    first
        .split(['<', '>', '='])
        .next()
        .unwrap_or("")
        .trim()
}

// ---------------------------------------------------------------------------
// Dependents + ordering.
// ---------------------------------------------------------------------------

/// The runtime dependency names recorded for an installed package
/// (empty when the package has no `depends` file). Comment lines and
/// build-only (`<dep> make`) lines are ignored, like the shell's
/// `grep -Fx` which only matches a bare name line.
pub fn installed_depends(db: &InstalledDb, name: &str) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(db.pkg_dir(name).join(DEPENDS_FILE)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let mut words = line.split_whitespace();
            let first = words.next()?;
            if words.next() == Some("make") {
                return None;
            }
            Some(dep_name(first).to_string())
        })
        .filter(|n| !n.is_empty())
        .collect()
}

/// Installed packages (other than `name` and those in `ignoring`) that
/// depend on `name`. Sorted by name.
pub fn dependents(db: &InstalledDb, name: &str, ignoring: &BTreeSet<String>) -> Vec<String> {
    db.list()
        .into_iter()
        .map(|p| p.name)
        .filter(|other| other != name && !ignoring.contains(other))
        .filter(|other| installed_depends(db, other).iter().any(|d| d == name))
        .collect()
}

/// Order a removal set so that every package comes before the packages
/// it depends on (dependents first — the shell's reversed `$redro`).
/// Ties keep the command-line order; duplicates are dropped; a cycle is
/// broken at the first package seen.
pub fn removal_order(db: &InstalledDb, names: &[String]) -> Vec<String> {
    let mut set: Vec<String> = Vec::new();
    for n in names {
        if !set.contains(n) {
            set.push(n.clone());
        }
    }
    let deps: Vec<Vec<String>> = set.iter().map(|n| installed_depends(db, n)).collect();

    fn visit(
        i: usize,
        set: &[String],
        deps: &[Vec<String>],
        state: &mut [u8],
        out: &mut Vec<String>,
    ) {
        if state[i] != 0 {
            return;
        }
        state[i] = 1;
        // Everything in the set that depends on set[i] must go first.
        for (j, d) in deps.iter().enumerate() {
            if j != i && d.contains(&set[i]) {
                visit(j, set, deps, state, out);
            }
        }
        state[i] = 2;
        out.push(set[i].clone());
    }

    let mut state = vec![0u8; set.len()];
    let mut out = Vec::new();
    for i in 0..set.len() {
        visit(i, &set, &deps, &mut state, &mut out);
    }
    out
}

// ---------------------------------------------------------------------------
// Hooks.
// ---------------------------------------------------------------------------

/// Result of looking for a package's `pre-remove` hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreRemove {
    /// No hook file.
    None,
    /// Hook ran and exited 0.
    Ran,
    /// Hook file exists but is not executable — skipped (shell: `war`).
    NotExecutable,
    /// Hook ran and failed (the caller aborts, like the shell's `set -e`).
    Failed(String),
}

/// Run `<db>/<pkg>/pre-remove` if present. Like the shell, the hook runs
/// directly on the host (not chrooted), without arguments; it gets
/// `GOZPAK_ROOT` in its environment to find the target root.
pub fn run_pre_remove(root: &Path, db: &InstalledDb, name: &str) -> PreRemove {
    let hook = db.pkg_dir(name).join(PRE_REMOVE_FILE);
    let Ok(md) = std::fs::metadata(&hook) else {
        return PreRemove::None;
    };
    if !md.is_file() {
        return PreRemove::None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if md.permissions().mode() & 0o111 == 0 {
            return PreRemove::NotExecutable;
        }
    }
    match std::process::Command::new(&hook)
        .env("GOZPAK_ROOT", root)
        .status()
    {
        Ok(s) if s.success() => PreRemove::Ran,
        Ok(s) => PreRemove::Failed(s.to_string()),
        Err(e) => PreRemove::Failed(e.to_string()),
    }
}

/// The registry post-hooks recorded for an installed package (see
/// [`record_remove_meta`]); empty when none were recorded.
pub fn recorded_hooks(db: &InstalledDb, name: &str) -> Vec<Hook> {
    std::fs::read_to_string(db.pkg_dir(name).join(HOOKS_FILE))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| Hook {
            name: l.to_string(),
            match_filter: None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// File removal.
// ---------------------------------------------------------------------------

/// What [`remove_files`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RemoveReport {
    /// Entries unlinked (files, symlinks, empty directories).
    pub removed: Vec<String>,
    /// `etc/` files kept because they differ from the installed copy
    /// (or no checksum was recorded — the shell keeps those too).
    pub kept_modified: Vec<String>,
    /// Files kept because another installed package's manifest lists
    /// them too.
    pub kept_shared: Vec<String>,
    /// Manifest entries refused as unsafe (absolute after
    /// normalization, `..`, `.`).
    pub refused: Vec<String>,
}

/// Normalize a manifest entry to a root-relative path: strip leading
/// `/` and trailing `/` (shell manifests use absolute paths and mark
/// directories with a trailing slash).
fn normalize(entry: &str) -> String {
    entry.trim().trim_start_matches('/').trim_end_matches('/').to_string()
}

/// A normalized entry is safe when it is non-empty and every component
/// is a plain name (no `..`, no `.`, no root).
fn is_safe(rel: &str) -> bool {
    !rel.is_empty()
        && Path::new(rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// `etc/` config files (shell pattern `/etc/?*[!/]`).
fn is_etc(rel: &str) -> bool {
    rel.starts_with("etc/") && rel.len() > 4
}

/// The normalized manifest of an installed package (empty when missing).
pub fn read_manifest(db: &InstalledDb, name: &str) -> Vec<String> {
    std::fs::read_to_string(db.pkg_dir(name).join("manifest"))
        .unwrap_or_default()
        .lines()
        .map(normalize)
        .filter(|l| !l.is_empty())
        .collect()
}

fn read_etcsums(db: &InstalledDb, name: &str) -> Vec<(String, String)> {
    std::fs::read_to_string(db.pkg_dir(name).join(ETCSUMS_FILE))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (sum, path) = l.split_once("  ")?;
            Some((normalize(path), sum.trim().to_string()))
        })
        .collect()
}

/// Remove an installed package's files from `root` (the DB record is
/// left alone — call [`crate::forget_install`] afterwards).
///
/// Shell parity (`pkg_remove_files`): reverse manifest order; files and
/// file symlinks unlinked; real directories removed only when empty;
/// directory symlinks deferred and removed only if dangling at the end
/// (and never top-level ones such as `lib -> usr/lib`); `etc/` files
/// removed only when their content still matches the install-time
/// checksum.
///
/// Additions over the shell: files also listed by another installed
/// package are kept; manifest entries with `..`/`.` are refused; parent
/// directories left empty are pruned (Rust manifests list files only,
/// not directories), never the root or a top-level directory.
pub fn remove_files(
    root: &Path,
    db: &InstalledDb,
    name: &str,
) -> Result<RemoveReport, InstallError> {
    let mut report = RemoveReport::default();
    let mut entries = read_manifest(db, name);
    // Reverse lexicographic: children before their parent directory.
    entries.sort();
    entries.dedup();
    entries.reverse();

    let shared: BTreeSet<String> = db
        .list()
        .into_iter()
        .filter(|p| p.name != name)
        .flat_map(|p| read_manifest(db, &p.name))
        .collect();
    let etcsums = read_etcsums(db, name);

    let mut deferred_dir_links: Vec<(String, PathBuf)> = Vec::new();
    let mut parents: BTreeSet<PathBuf> = BTreeSet::new();

    for rel in entries {
        if !is_safe(&rel) {
            report.refused.push(rel);
            continue;
        }
        let path = root.join(&rel);
        let Ok(md) = std::fs::symlink_metadata(&path) else {
            continue; // already gone
        };
        let ft = md.file_type();

        if !ft.is_dir() && shared.contains(&rel) {
            report.kept_shared.push(rel);
            continue;
        }

        if ft.is_file() && is_etc(&rel) {
            let want = etcsums.iter().find(|(p, _)| *p == rel).map(|(_, s)| s);
            let got = sha256::hash_file(&path).ok();
            if want.is_none() || got.as_ref() != want {
                report.kept_modified.push(rel);
                continue;
            }
        }

        if ft.is_symlink() {
            if path.is_dir() {
                // Directory symlink: only nested ones, only if dangling
                // once everything else is gone.
                if rel.contains('/') {
                    deferred_dir_links.push((rel, path));
                }
                continue;
            }
            std::fs::remove_file(&path)?;
        } else if ft.is_dir() {
            if std::fs::remove_dir(&path).is_err() {
                continue; // not empty: shared with something else
            }
        } else {
            std::fs::remove_file(&path)?;
        }
        if let Some(parent) = Path::new(&rel).parent() {
            parents.insert(parent.to_path_buf());
        }
        report.removed.push(rel);
    }

    // Prune first: a directory symlink into the package's own (now
    // emptied) tree only dangles once that tree is gone. The shell gets
    // this for free because its manifests list directories.
    prune_empty_parents(root, &parents);

    let mut link_parents: BTreeSet<PathBuf> = BTreeSet::new();
    for (rel, path) in deferred_dir_links {
        if !path.exists() && std::fs::remove_file(&path).is_ok() {
            if let Some(parent) = Path::new(&rel).parent() {
                link_parents.insert(parent.to_path_buf());
            }
            report.removed.push(rel);
        }
    }
    prune_empty_parents(root, &link_parents);
    Ok(report)
}

/// `rmdir` every now-empty ancestor (depth ≥ 2) of the removed
/// entries, deepest first. Symlinked directories and non-empty ones are
/// left alone.
fn prune_empty_parents(root: &Path, parents: &BTreeSet<PathBuf>) {
    let mut all: BTreeSet<PathBuf> = BTreeSet::new();
    for p in parents {
        let mut cur = Some(p.as_path());
        while let Some(c) = cur {
            if c.components().count() >= 2 {
                all.insert(c.to_path_buf());
            }
            cur = c.parent();
        }
    }
    let mut ordered: Vec<PathBuf> = all.into_iter().collect();
    ordered.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for rel in ordered {
        let path = root.join(&rel);
        let is_real_dir = std::fs::symlink_metadata(&path)
            .map(|m| m.file_type().is_dir())
            .unwrap_or(false);
        if is_real_dir {
            let _ = std::fs::remove_dir(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record_install;
    use gozpak_core::paths;

    fn temp(name: &str) -> PathBuf {
        let t = std::env::temp_dir().join(format!("gozpak-remove-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(&t).unwrap();
        t
    }

    fn put(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn db_for(root: &Path) -> InstalledDb {
        InstalledDb::new(paths::installed_db_root(root))
    }

    fn set_depends(db: &InstalledDb, name: &str, deps: &str) {
        std::fs::write(db.pkg_dir(name).join(DEPENDS_FILE), deps).unwrap();
    }

    #[test]
    fn dep_name_strips_constraints_and_types() {
        assert_eq!(dep_name("zlib>=1.3"), "zlib");
        assert_eq!(dep_name("zlib make"), "zlib");
        assert_eq!(dep_name("openssl=3.5"), "openssl");
        assert_eq!(dep_name("curl"), "curl");
    }

    #[test]
    fn dependents_ignore_make_deps_and_comments() {
        let root = temp("deps");
        let db = db_for(&root);
        for n in ["zlib", "curl", "cmake-user", "git"] {
            record_install(&db, n, "1", "1", &[]).unwrap();
        }
        set_depends(&db, "curl", "# comment\nzlib\n");
        set_depends(&db, "cmake-user", "zlib make\n");
        set_depends(&db, "git", "curl\nzlib\n");
        assert_eq!(dependents(&db, "zlib", &BTreeSet::new()), vec!["curl", "git"]);
        let ignoring: BTreeSet<String> = ["git".to_string()].into();
        assert_eq!(dependents(&db, "zlib", &ignoring), vec!["curl"]);
        assert!(dependents(&db, "git", &BTreeSet::new()).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn removal_order_puts_dependents_first() {
        let root = temp("order");
        let db = db_for(&root);
        for n in ["zlib", "curl", "git"] {
            record_install(&db, n, "1", "1", &[]).unwrap();
        }
        set_depends(&db, "curl", "zlib\n");
        set_depends(&db, "git", "curl\n");
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(removal_order(&db, &v(&["zlib", "curl", "git"])), v(&["git", "curl", "zlib"]));
        assert_eq!(removal_order(&db, &v(&["zlib", "git", "zlib"])), v(&["zlib", "git"]));
        // A cycle still yields every package once.
        set_depends(&db, "zlib", "git\n");
        let mut got = removal_order(&db, &v(&["zlib", "curl", "git"]));
        got.sort();
        assert_eq!(got, v(&["curl", "git", "zlib"]));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn remove_files_mirrors_shell_semantics() {
        let root = temp("files");
        let db = db_for(&root);
        put(&root, "usr/bin/demo", "bin");
        put(&root, "usr/share/demo/data/a.txt", "a");
        put(&root, "usr/share/keep/other.txt", "not ours");
        put(&root, "etc/demo.conf", "default\n");
        put(&root, "etc/demo/edited.conf", "default\n");
        put(&root, "etc/demo/nosum.conf", "x\n");
        put(&root, "usr/lib/libshared.so", "shared");
        std::os::unix::fs::symlink("demo", root.join("usr/bin/demo-link")).unwrap();
        // Nested dir symlink pointing into the package's own tree.
        std::os::unix::fs::symlink("data", root.join("usr/share/demo/data-link")).unwrap();
        // Top-level dir symlink: never removed.
        std::os::unix::fs::symlink("usr/lib", root.join("lib")).unwrap();

        let files: Vec<String> = [
            "/usr/bin/demo",
            "usr/bin/demo-link",
            "usr/share/demo/data/a.txt",
            "usr/share/demo/data-link",
            "usr/share/keep/",
            "etc/demo.conf",
            "etc/demo/edited.conf",
            "etc/demo/nosum.conf",
            "usr/lib/libshared.so",
            "lib",
            "../escape",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        record_install(&db, "demo", "1", "1", &files).unwrap();
        record_install(&db, "other", "1", "1", &["usr/lib/libshared.so".to_string()]).unwrap();
        let sum = sha256::hash_hex(b"default\n");
        std::fs::write(
            db.pkg_dir("demo").join(ETCSUMS_FILE),
            format!("{sum}  etc/demo.conf\n{sum}  etc/demo/edited.conf\n"),
        )
        .unwrap();
        // The user edits one config after install.
        put(&root, "etc/demo/edited.conf", "user\n");

        let r = remove_files(&root, &db, "demo").unwrap();
        assert!(!root.join("usr/bin/demo").exists());
        assert!(std::fs::symlink_metadata(root.join("usr/bin/demo-link")).is_err());
        assert!(!root.join("usr/share/demo").exists(), "emptied dirs pruned");
        assert!(root.join("usr/share/keep/other.txt").exists(), "non-empty dir kept");
        assert!(!root.join("etc/demo.conf").exists(), "unmodified config removed");
        assert!(root.join("etc/demo/edited.conf").exists(), "modified config kept");
        assert!(root.join("etc/demo/nosum.conf").exists(), "unknown checksum kept");
        assert!(root.join("usr/lib/libshared.so").exists(), "shared file kept");
        assert!(std::fs::symlink_metadata(root.join("lib")).is_ok(), "top-level dir link kept");
        assert!(root.join("usr/bin").is_dir() || !root.join("usr/bin").exists());
        assert!(root.join("usr").is_dir(), "top-level dir never pruned");
        assert_eq!(r.kept_modified, vec!["etc/demo/nosum.conf", "etc/demo/edited.conf"]);
        assert_eq!(r.kept_shared, vec!["usr/lib/libshared.so"]);
        assert_eq!(r.refused, vec!["../escape"]);
        assert!(r.removed.contains(&"usr/share/demo/data-link".to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn pre_remove_hook_runs_and_failure_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp("prerm");
        let db = db_for(&root);
        record_install(&db, "p", "1", "1", &[]).unwrap();
        assert_eq!(run_pre_remove(&root, &db, "p"), PreRemove::None);

        let hook = db.pkg_dir("p").join(PRE_REMOVE_FILE);
        std::fs::write(&hook, "#!/bin/sh\ntouch \"$GOZPAK_ROOT/ran\"\n").unwrap();
        assert_eq!(run_pre_remove(&root, &db, "p"), PreRemove::NotExecutable);
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(run_pre_remove(&root, &db, "p"), PreRemove::Ran);
        assert!(root.join("ran").exists());

        std::fs::write(&hook, "#!/bin/sh\nexit 3\n").unwrap();
        assert!(matches!(run_pre_remove(&root, &db, "p"), PreRemove::Failed(_)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recorded_hooks_roundtrip() {
        let root = temp("hooks");
        let db = db_for(&root);
        record_install(&db, "p", "1", "1", &[]).unwrap();
        assert!(recorded_hooks(&db, "p").is_empty());
        std::fs::write(db.pkg_dir("p").join(HOOKS_FILE), "ldconfig\n\nfontconfig\n").unwrap();
        let names: Vec<_> = recorded_hooks(&db, "p").into_iter().map(|h| h.name).collect();
        assert_eq!(names, vec!["ldconfig", "fontconfig"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
