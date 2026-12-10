//! The "alternatives" system (shell `pkg_conflicts` + `pkg_alternatives`
//! + `pkg_swap`).
//!
//! When a package being installed ships a file that another installed
//! package already owns, the new package's copy is not written over the
//! live one. It is moved to the *choices* directory
//! (`$GOZPAK_ROOT/var/db/gozpak/choices`) under the name
//! `<pkg>><path with '/' replaced by '>'>` (e.g. `busybox>usr>bin>ls`)
//! and the package's manifest records that location instead. The
//! `alternatives` command lists these entries and *swaps* one with the
//! live file: the current owner's copy becomes its choice entry, the
//! chosen copy goes live, and both manifests are rewritten.
//!
//! Manifest entries are root-relative (`usr/bin/ls`, no leading `/`),
//! the Rust installed-DB format. Legacy lines with a leading `/` are
//! matched too and keep their style when rewritten; directory lines
//! (trailing `/`) are ignored.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use gozpak_core::InstalledDb;

/// The choices directory, relative to `GOZPAK_ROOT` (shell `cho_db`).
pub const CHOICES_REL: &str = "var/db/gozpak/choices";

/// Conversion is refused when a conflict would land inside the
/// installed DB (shell: the `safe` check).
const INSTALLED_REL: &str = "var/db/gozpak/installed/";

/// `$GOZPAK_ROOT/var/db/gozpak/choices`.
pub fn choices_dir(root: &Path) -> PathBuf {
    root.join(CHOICES_REL)
}

/// One alternatives error.
#[derive(Debug)]
pub enum AltError {
    /// `<pkg>` is not installed.
    NotInstalled(String),
    /// No `choices/<pkg>><path>` entry.
    NoSuchAlternative { pkg: String, path: String },
    /// The live file exists but no installed package owns it.
    Unowned(String),
    /// Install-side: the package's files conflict with another
    /// package and conversion to choices is disabled or unsafe.
    Conflict {
        pkg: String,
        files: Vec<(String, String)>,
        reason: &'static str,
    },
    /// Bad `alternatives` arguments.
    Usage(String),
    Io(std::io::Error),
}

impl std::fmt::Display for AltError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AltError::NotInstalled(p) => write!(f, "'{p}' not found"),
            AltError::NoSuchAlternative { pkg, path } => {
                write!(f, "Alternative '{pkg} {path}' doesn't exist")
            }
            AltError::Unowned(p) => {
                write!(f, "File '{p}' exists on filesystem but isn't owned")
            }
            AltError::Conflict { pkg, files, reason } => {
                write!(f, "Package '{pkg}' conflicts with another package ({reason}):")?;
                for (path, owner) in files {
                    write!(f, " /{path} ({owner})")?;
                }
                Ok(())
            }
            AltError::Usage(m) => f.write_str(m),
            AltError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for AltError {}

impl From<std::io::Error> for AltError {
    fn from(e: std::io::Error) -> Self {
        AltError::Io(e)
    }
}

/// Normalize a manifest line / user path to the root-relative form.
/// Directory lines (trailing `/`) and empty lines yield `None`.
fn norm(line: &str) -> Option<&str> {
    let l = line.trim_end_matches(['\n', '\r']);
    if l.is_empty() || l.ends_with('/') {
        return None;
    }
    let r = l.trim_start_matches('/');
    (!r.is_empty()).then_some(r)
}

/// `pkg>usr>bin>ls` for (`pkg`, `usr/bin/ls`).
pub fn choice_name(pkg: &str, rel: &str) -> String {
    format!("{pkg}>{}", rel.replace('/', ">"))
}

/// Root-relative manifest entry of a choice.
fn choice_rel(pkg: &str, rel: &str) -> String {
    format!("{CHOICES_REL}/{}", choice_name(pkg, rel))
}

/// True when `p` exists as a file or symlink (dangling included).
fn present(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| !m.is_dir())
}

/// Path → owning packages, built from every installed manifest.
#[derive(Debug, Default, Clone)]
pub struct Owners {
    map: BTreeMap<String, BTreeSet<String>>,
}

impl Owners {
    /// Read every `<db>/<pkg>/manifest`.
    pub fn from_db(db: &InstalledDb) -> Self {
        let mut o = Owners::default();
        for p in db.list() {
            if let Ok(text) = std::fs::read_to_string(db.pkg_dir(&p.name).join("manifest")) {
                o.add(&p.name, text.lines());
            }
        }
        o
    }

    /// Record `pkg` as an owner of `files`.
    pub fn add<'a>(&mut self, pkg: &str, files: impl IntoIterator<Item = &'a str>) {
        for f in files {
            if let Some(r) = norm(f) {
                self.map.entry(r.to_string()).or_default().insert(pkg.to_string());
            }
        }
    }

    /// `pkg`'s installed version is about to be replaced by one that
    /// ships `new_files`: drop its ownership of every path the new
    /// version no longer ships, so another package of the same
    /// transaction can take such a file over without it becoming a
    /// choice (and then being deleted as stale).
    pub fn release_dropped<'a>(&mut self, pkg: &str, new_files: impl IntoIterator<Item = &'a str>) {
        let keep: BTreeSet<&str> = new_files.into_iter().filter_map(norm).collect();
        self.map.retain(|path, owners| {
            if !keep.contains(path.as_str()) {
                owners.remove(pkg);
            }
            !owners.is_empty()
        });
    }

    /// The first owner of `rel` other than `except`.
    pub fn other_owner(&self, rel: &str, except: &str) -> Option<&str> {
        self.map
            .get(rel)?
            .iter()
            .find(|o| o.as_str() != except)
            .map(String::as_str)
    }
}

/// Resolve symlinked parent directories under `root` (shell
/// `resolve_path`: on a merged-usr system `bin/ls` is `usr/bin/ls`).
fn resolve(root: &Path, rel: &str) -> Option<String> {
    let croot = root.canonicalize().ok()?;
    let full = root.join(rel);
    let parent = full.parent()?.canonicalize().ok()?;
    let parent = parent.strip_prefix(&croot).ok()?;
    let name = full.file_name()?;
    Some(parent.join(name).to_string_lossy().into_owned())
}

/// Install side (shell `pkg_conflicts`): find the files of `pkg`
/// (its staged `rootfs`, its manifest `files`) that another package
/// owns, move each to `rootfs/var/db/gozpak/choices/<pkg>><path>` and
/// rewrite `files` accordingly. `owners` is updated with `pkg`'s final
/// file list so later packages of the same transaction see it.
///
/// Returns the converted `(path, other owner)` pairs. With `allow`
/// false (`GOZPAK_CHOICE=0`), or when a conflict sits inside the
/// installed DB, nothing is moved and [`AltError::Conflict`] is
/// returned.
pub fn convert_conflicts(
    root: &Path,
    pkg: &str,
    rootfs: &Path,
    files: &mut [String],
    owners: &mut Owners,
    allow: bool,
) -> Result<Vec<(String, String)>, AltError> {
    let mut found: Vec<(String, String)> = Vec::new();
    for f in files.iter() {
        let Some(rel) = norm(f) else { continue };
        let owner = owners.other_owner(rel, pkg).or_else(|| {
            resolve(root, rel)
                .filter(|r| r != rel)
                .and_then(|r| owners.other_owner(&r, pkg))
        });
        if let Some(o) = owner {
            found.push((rel.to_string(), o.to_string()));
        }
    }

    if !found.is_empty() {
        if found.iter().any(|(r, _)| r.starts_with(INSTALLED_REL)) {
            return Err(AltError::Conflict {
                pkg: pkg.into(),
                files: found,
                reason: "would overwrite the installed database",
            });
        }
        if !allow {
            return Err(AltError::Conflict {
                pkg: pkg.into(),
                files: found,
                reason: "GOZPAK_CHOICE=0 forbids alternatives",
            });
        }
        let cdir = rootfs.join(CHOICES_REL);
        std::fs::create_dir_all(&cdir)?;
        let moved: BTreeSet<&str> = found.iter().map(|(r, _)| r.as_str()).collect();
        for rel in &moved {
            std::fs::rename(rootfs.join(rel), cdir.join(choice_name(pkg, rel)))?;
        }
        for f in files.iter_mut() {
            if let Some(rel) = norm(f).filter(|r| moved.contains(r)) {
                *f = choice_rel(pkg, rel);
            }
        }
        files.sort();
    }
    owners.add(pkg, files.iter().map(String::as_str));
    Ok(found)
}

/// `alternatives` with no arguments: every `(pkg, /path)` choice,
/// sorted by entry name.
pub fn list(root: &Path) -> Vec<(String, String)> {
    let Ok(rd) = std::fs::read_dir(choices_dir(root)) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|n| {
            let (pkg, rest) = n.split_once('>')?;
            Some((pkg.to_string(), format!("/{}", rest.replace('>', "/"))))
        })
        .collect()
}

/// Shell `pkg_manifest_replace`: replace the manifest line equal to
/// `from` (root-relative compare) with `to`, keeping the line's
/// leading-`/` style; the result is re-sorted and written atomically.
fn manifest_replace(db: &InstalledDb, pkg: &str, from: &str, to: &str) -> Result<(), AltError> {
    let path = db.pkg_dir(pkg).join("manifest");
    let text = std::fs::read_to_string(&path)?;
    let mut lines: Vec<String> = text
        .lines()
        .map(|l| {
            if norm(l) == Some(from) {
                if l.starts_with('/') {
                    format!("/{to}")
                } else {
                    to.to_string()
                }
            } else {
                l.to_string()
            }
        })
        .collect();
    lines.sort();
    let tmp = path.with_extension(format!("gozpak-new-{}", std::process::id()));
    std::fs::write(&tmp, lines.iter().map(|l| format!("{l}\n")).collect::<String>())?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// The installed package whose manifest lists `rel`.
fn owner_of(db: &InstalledDb, rel: &str) -> Option<String> {
    db.list().into_iter().map(|p| p.name).find(|name| {
        std::fs::read_to_string(db.pkg_dir(name).join("manifest"))
            .is_ok_and(|t| t.lines().any(|l| norm(l) == Some(rel)))
    })
}

/// Copy a file or symlink (as a symlink, `cp -P`) to `dst`, replacing it.
fn copy_entry(src: &Path, dst: &Path) -> std::io::Result<()> {
    let tmp = dst.with_extension(format!("gozpak-new-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let meta = std::fs::symlink_metadata(src)?;
    #[cfg(unix)]
    if meta.file_type().is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(src)?, &tmp)?;
        return std::fs::rename(&tmp, dst);
    }
    let _ = meta;
    std::fs::copy(src, &tmp)?;
    std::fs::rename(&tmp, dst)
}

/// What a swap did.
#[derive(Debug, PartialEq, Eq)]
pub struct Swapped {
    /// The package that owned the live file before (now holding it as
    /// a choice), if the path existed.
    pub from: Option<String>,
}

/// Shell `pkg_swap`: make `pkg`'s alternative for `path` the live
/// file. The current owner's live copy becomes its choice entry; both
/// manifests are rewritten.
pub fn swap(db: &InstalledDb, root: &Path, pkg: &str, path: &str) -> Result<Swapped, AltError> {
    if !db.is_installed(pkg) {
        return Err(AltError::NotInstalled(pkg.into()));
    }
    let rel = norm(path)
        .filter(|r| !r.split('/').any(|c| c == ".." || c == "."))
        .ok_or_else(|| AltError::Usage(format!("invalid path '{path}'")))?;
    let cdir = choices_dir(root);
    let choice = cdir.join(choice_name(pkg, rel));
    if !present(&choice) {
        return Err(AltError::NoSuchAlternative {
            pkg: pkg.into(),
            path: path.into(),
        });
    }

    let live = root.join(rel);
    let mut from = None;
    if present(&live) {
        let owner = owner_of(db, rel).ok_or_else(|| AltError::Unowned(format!("/{rel}")))?;
        if owner != pkg {
            copy_entry(&live, &cdir.join(choice_name(&owner, rel)))?;
            manifest_replace(db, &owner, rel, &choice_rel(&owner, rel))?;
        }
        from = Some(owner);
    }

    if let Some(parent) = live.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(&choice, &live)?;
    manifest_replace(db, pkg, &choice_rel(pkg, rel), rel)?;
    Ok(Swapped { from })
}

/// Shell `args()` check for `alternatives <pkg>`: no glob, space,
/// slash or newline characters in the package name.
pub fn valid_pkg_arg(pkg: &str) -> bool {
    !pkg.contains(['*', '!', '[', ']', ' ', '/', '\n'])
}

#[cfg(test)]
mod tests {
    use super::*;
    use gozpak_core::paths;

    fn temp(name: &str) -> PathBuf {
        let t = std::env::temp_dir()
            .join(format!("gozpak-alt-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(&t).unwrap();
        t
    }

    fn put(p: &Path, content: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    /// An installed package: live files under `root` + DB record.
    fn installed(root: &Path, db: &InstalledDb, pkg: &str, files: &[(&str, &str)]) {
        for (rel, c) in files {
            put(&root.join(rel), c);
        }
        let list: Vec<String> = files.iter().map(|(r, _)| r.to_string()).collect();
        crate::record_install(db, pkg, "1.0", "1", &list).unwrap();
    }

    fn manifest(db: &InstalledDb, pkg: &str) -> Vec<String> {
        std::fs::read_to_string(db.pkg_dir(pkg).join("manifest"))
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }

    #[test]
    fn choice_names_round_trip() {
        assert_eq!(choice_name("busybox", "usr/bin/ls"), "busybox>usr>bin>ls");
        let root = temp("names");
        put(&choices_dir(&root).join("busybox>usr>bin>ls"), "x");
        put(&choices_dir(&root).join("bsd-tools>usr>bin>ls"), "y");
        assert_eq!(
            list(&root),
            vec![
                ("bsd-tools".into(), "/usr/bin/ls".into()),
                ("busybox".into(), "/usr/bin/ls".into()),
            ]
        );
        assert!(list(&temp("empty")).is_empty());
        assert!(valid_pkg_arg("busybox"));
        assert!(!valid_pkg_arg("a/b") && !valid_pkg_arg("a*") && !valid_pkg_arg("a b"));
    }

    #[test]
    fn conflicts_become_choices_then_swap_back_and_forth() {
        let t = temp("flow");
        let root = t.join("root");
        let db = InstalledDb::new(paths::installed_db_root(&root));
        installed(&root, &db, "coreutils", &[("usr/bin/ls", "gnu"), ("usr/bin/cat", "gnu")]);

        // busybox is staged with one conflicting and one new file.
        let rootfs = t.join("rootfs");
        put(&rootfs.join("usr/bin/ls"), "bb");
        put(&rootfs.join("usr/bin/vi"), "bb");
        let mut files = vec!["usr/bin/ls".to_string(), "usr/bin/vi".to_string()];
        let mut owners = Owners::from_db(&db);
        let found =
            convert_conflicts(&root, "busybox", &rootfs, &mut files, &mut owners, true).unwrap();
        assert_eq!(found, vec![("usr/bin/ls".into(), "coreutils".into())]);
        assert_eq!(files, vec!["usr/bin/vi", "var/db/gozpak/choices/busybox>usr>bin>ls"]);
        assert!(!rootfs.join("usr/bin/ls").exists());
        assert_eq!(
            std::fs::read_to_string(rootfs.join("var/db/gozpak/choices/busybox>usr>bin>ls"))
                .unwrap(),
            "bb"
        );
        // A later package in the same transaction sees busybox's files.
        assert_eq!(owners.other_owner("usr/bin/vi", "x"), Some("busybox"));

        // "Install" busybox: copy its tree, record it.
        for f in &files {
            put(&root.join(f), &std::fs::read_to_string(rootfs.join(f)).unwrap());
        }
        crate::record_install(&db, "busybox", "1.0", "1", &files).unwrap();
        assert_eq!(list(&root), vec![("busybox".into(), "/usr/bin/ls".into())]);

        // Swap to busybox's ls.
        let s = swap(&db, &root, "busybox", "/usr/bin/ls").unwrap();
        assert_eq!(s.from.as_deref(), Some("coreutils"));
        assert_eq!(std::fs::read_to_string(root.join("usr/bin/ls")).unwrap(), "bb");
        assert_eq!(list(&root), vec![("coreutils".into(), "/usr/bin/ls".into())]);
        assert_eq!(manifest(&db, "busybox"), vec!["usr/bin/ls", "usr/bin/vi"]);
        assert_eq!(
            manifest(&db, "coreutils"),
            vec!["usr/bin/cat", "var/db/gozpak/choices/coreutils>usr>bin>ls"]
        );

        // And back (path without the leading slash works too).
        swap(&db, &root, "coreutils", "usr/bin/ls").unwrap();
        assert_eq!(std::fs::read_to_string(root.join("usr/bin/ls")).unwrap(), "gnu");
        assert_eq!(manifest(&db, "coreutils"), vec!["usr/bin/cat", "usr/bin/ls"]);
        assert_eq!(list(&root), vec![("busybox".into(), "/usr/bin/ls".into())]);
    }

    #[test]
    fn conflict_refused_when_disabled_or_in_db() {
        let t = temp("refuse");
        let root = t.join("root");
        let db = InstalledDb::new(paths::installed_db_root(&root));
        installed(&root, &db, "a", &[("usr/bin/x", "a")]);
        let rootfs = t.join("rootfs");
        put(&rootfs.join("usr/bin/x"), "b");
        let mut files = vec!["usr/bin/x".to_string()];
        let mut owners = Owners::from_db(&db);
        let e = convert_conflicts(&root, "b", &rootfs, &mut files, &mut owners, false)
            .unwrap_err();
        assert!(e.to_string().contains("GOZPAK_CHOICE=0"), "{e}");
        assert!(rootfs.join("usr/bin/x").exists());
        assert_eq!(files, vec!["usr/bin/x"]);

        // A package's own (re)install is no conflict.
        let mut files = vec!["usr/bin/x".to_string()];
        assert!(convert_conflicts(&root, "a", &rootfs, &mut files, &mut owners, true)
            .unwrap()
            .is_empty());

        // Files inside the installed DB are never converted.
        let mut o = Owners::default();
        o.add("a", ["var/db/gozpak/installed/a/manifest"]);
        let mut files = vec!["var/db/gozpak/installed/a/manifest".to_string()];
        let e = convert_conflicts(&root, "b", &rootfs, &mut files, &mut o, true).unwrap_err();
        assert!(e.to_string().contains("installed database"), "{e}");
    }

    #[test]
    fn dropped_file_of_upgraded_owner_is_no_conflict() {
        // `a` is being upgraded in the same transaction and drops x:
        // `b` taking x over must not turn it into a choice.
        let t = temp("forget");
        let rootfs = t.join("rootfs");
        put(&rootfs.join("usr/share/x"), "b");
        let mut o = Owners::default();
        o.add("a", ["usr/share/x", "usr/bin/a"]);
        o.release_dropped("a", ["usr/bin/a"]);
        let mut files = vec!["usr/share/x".to_string()];
        let found = convert_conflicts(&t, "b", &rootfs, &mut files, &mut o, true).unwrap();
        assert!(found.is_empty());
        assert_eq!(files, vec!["usr/share/x"]);
        assert_eq!(o.other_owner("usr/share/x", "a"), Some("b"));
        assert_eq!(o.other_owner("usr/bin/a", "b"), Some("a"));
    }

    #[cfg(unix)]
    #[test]
    fn merged_usr_symlink_parent_is_a_conflict() {
        let t = temp("merged");
        let root = t.join("root");
        let db = InstalledDb::new(paths::installed_db_root(&root));
        installed(&root, &db, "a", &[("usr/bin/x", "a")]);
        std::os::unix::fs::symlink("usr/bin", root.join("bin")).unwrap();
        let rootfs = t.join("rootfs");
        put(&rootfs.join("bin/x"), "b");
        let mut files = vec!["bin/x".to_string()];
        let mut owners = Owners::from_db(&db);
        let found = convert_conflicts(&root, "b", &rootfs, &mut files, &mut owners, true).unwrap();
        assert_eq!(found, vec![("bin/x".into(), "a".into())]);
        assert_eq!(files, vec!["var/db/gozpak/choices/b>bin>x"]);
    }

    #[test]
    fn swap_errors() {
        let t = temp("errs");
        let root = t.join("root");
        let db = InstalledDb::new(paths::installed_db_root(&root));
        installed(&root, &db, "a", &[("usr/bin/x", "a")]);
        assert!(matches!(swap(&db, &root, "nope", "/usr/bin/x"), Err(AltError::NotInstalled(_))));
        assert!(matches!(
            swap(&db, &root, "a", "/usr/bin/y"),
            Err(AltError::NoSuchAlternative { .. })
        ));
        // Live file nobody owns.
        installed(&root, &db, "b", &[]);
        put(&choices_dir(&root).join("b>etc>stray"), "b");
        put(&root.join("etc/stray"), "?");
        assert!(matches!(swap(&db, &root, "b", "/etc/stray"), Err(AltError::Unowned(_))));
        assert!(matches!(swap(&db, &root, "b", "/etc/../x"), Err(AltError::Usage(_))));
    }

    #[test]
    fn legacy_slash_manifest_lines_keep_style() {
        let t = temp("legacy");
        let root = t.join("root");
        let db = InstalledDb::new(paths::installed_db_root(&root));
        put(&root.join("usr/bin/x"), "a");
        crate::record_install(&db, "a", "1", "1", &["/usr/bin/x".into(), "/usr/bin/".into()])
            .unwrap();
        crate::record_install(&db, "b", "1", "1", &["/var/db/gozpak/choices/b>usr>bin>x".into()])
            .unwrap();
        put(&choices_dir(&root).join("b>usr>bin>x"), "b");
        swap(&db, &root, "b", "/usr/bin/x").unwrap();
        assert_eq!(manifest(&db, "a"), vec!["/usr/bin/", "/var/db/gozpak/choices/a>usr>bin>x"]);
        assert_eq!(manifest(&db, "b"), vec!["/usr/bin/x"]);
    }
}
