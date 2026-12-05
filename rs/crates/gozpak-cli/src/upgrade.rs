//! `u`/`update` and `U`/`upgrade` — the binary-repo port of the shell
//! `pkg_update` / `pkg_upgrade`.
//!
//! # Mapping from the shell version
//!
//! | shell (KISS fork)                         | Rust                                    |
//! |-------------------------------------------|-----------------------------------------|
//! | `pkg_update`: `git pull` every repo in `GOZPAK_PATH`, then `pkg_upgrade` | `update`: `sync` every configured binary repo (signature-verified), then `upgrade` |
//! | `pkg_upgrade`: installed version vs repo version, list `pkg old => new` | `upgrade`: installed `version-release` vs the highest candidate across the cached, verified indices |
//! | `equ` (any difference ⇒ "update")         | `vercmp`: only a strictly newer repo version is an upgrade |
//! | "Packages without repository" warning     | same warning (installed names absent from every synced index) |
//! | `gozpak` itself outdated ⇒ build it alone first, "Re-run 'gozpak update'" | same: the package manager (+ any new deps) is installed alone, then the run stops |
//! | `pkg_order` + `pkg_build_all` (rebuild from source) | dependency closure (`resolve_closure`: new deps pulled in, topological order) + the `install` transaction |
//! | `prompt` (skipped with `-y`)              | same prompt; EOF on stdin aborts (shell `read -r _ \|\| exit 1`) |
//! | `pkg_remove_files` of the old manifest    | files of the old manifest that the new one dropped are removed (see [`remove_stale`]) |
//!
//! Deliberate deviations:
//!
//! - Downgrades are never done: a repo version older than the installed
//!   one is reported and kept (the shell `equ` check would "update" to
//!   it).
//! - The installed DB records no epoch, so the installed side is taken
//!   as epoch 0 — but an identical `version-release` always counts as
//!   up to date, so an epoch-bumped package does not upgrade forever.
//! - Recipe (git) repos in `GOZPAK_PATH` are not pulled, and there are
//!   no `pre-update`/`post-update` user hooks; upgrades come from binary
//!   repos only (the M2b model).
//! - Package-name arguments restrict the check to those installed
//!   packages (the shell ignores arguments).
//! - Stale-file removal keeps anything under `etc/` (no `etcsums` to
//!   prove it unmodified) and anything another installed package owns;
//!   emptied directories are left in place.

use std::collections::{BTreeMap, BTreeSet};
use std::io::BufRead;
use std::path::{Component, Path};

use gozpak_core::{paths, Pkg, VersionKey, VersionRel};
use gozpak_repo::BinaryEntry;

use crate::cmd;
use crate::log::{die, log_line, war};
use crate::Ctx;

/// The package manager's own package name (shell: `contains "$*" gozpak`).
const SELF_PKG: &str = "gozpak";

/// One installed package with a newer repo candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outdated {
    pub name: String,
    pub from: VersionRel,
    pub to: BinaryEntry,
}

/// The result of comparing the installed DB against the indices.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    /// Strictly newer in a repo, sorted by name.
    pub outdated: Vec<Outdated>,
    /// Installed but in no synced index (shell: repository orphans).
    pub orphans: Vec<String>,
    /// Installed version is newer than every repo candidate: kept.
    pub ahead: Vec<(String, VersionRel, BinaryEntry)>,
}

/// `version-release`, with an `epoch:` prefix when the epoch is set.
pub(crate) fn entry_display(e: &BinaryEntry) -> String {
    if e.epoch > 0 {
        format!("{}:{}-{}", e.epoch, e.version, e.release)
    } else {
        format!("{}-{}", e.version, e.release)
    }
}

fn entry_key(e: &BinaryEntry) -> VersionKey {
    VersionKey::new(e.epoch, e.version.clone(), e.release.to_string())
}

/// Installed vs repo. Identical `version-release` is always `Equal`
/// (the DB has no epoch); otherwise `vercmp` with the installed side at
/// epoch 0.
pub(crate) fn compare_installed(installed: &VersionRel, e: &BinaryEntry) -> std::cmp::Ordering {
    if installed.version == e.version && installed.release == e.release.to_string() {
        return std::cmp::Ordering::Equal;
    }
    let ik = VersionKey::new(0, installed.version.clone(), installed.release.clone());
    gozpak_core::vercmp(&ik, &entry_key(e))
}

/// Highest candidate for `name` across all indices.
fn best<'a>(name: &str, entries: &'a [BinaryEntry]) -> Option<&'a BinaryEntry> {
    entries
        .iter()
        .filter(|e| e.name == name)
        .max_by(|a, b| gozpak_core::vercmp(&entry_key(a), &entry_key(b)))
}

/// Compare every installed package (or only `only`, when non-empty)
/// with the indices.
pub(crate) fn plan(installed: &[Pkg], entries: &[BinaryEntry], only: &[String]) -> Plan {
    let mut p = Plan::default();
    for pkg in installed {
        if !only.is_empty() && !only.contains(&pkg.name) {
            continue;
        }
        let Some(cand) = best(&pkg.name, entries) else {
            p.orphans.push(pkg.name.clone());
            continue;
        };
        match compare_installed(&pkg.version, cand) {
            std::cmp::Ordering::Less => p.outdated.push(Outdated {
                name: pkg.name.clone(),
                from: pkg.version.clone(),
                to: cand.clone(),
            }),
            std::cmp::Ordering::Greater => {
                p.ahead.push((pkg.name.clone(), pkg.version.clone(), cand.clone()))
            }
            std::cmp::Ordering::Equal => {}
        }
    }
    p.outdated.sort_by(|a, b| a.name.cmp(&b.name));
    p.orphans.sort();
    p
}

/// Shell `prompt`: print, then wait for Enter unless `-y`. EOF or a
/// read error aborts with exit 1 (`read -r _ || exit 1`).
fn prompt(ctx: &Ctx, msg: &str) {
    if !msg.is_empty() {
        log_line(msg, "");
    }
    log_line("Continue?: Press Enter to continue or Ctrl+C to abort", "");
    if ctx.yes {
        return;
    }
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(n) if n > 0 => {}
        _ => std::process::exit(1),
    }
}

/// `u`/`update` — refresh every configured repository index, then
/// [`upgrade`]. A repo that fails to sync is warned about (by `sync`);
/// if none syncs, the run stops rather than upgrade from stale indices.
pub fn update(ctx: &Ctx, names: &[String]) -> i32 {
    log_line("Updating repositories", "");
    if cmd::sync(ctx, &[]) != 0 {
        die("update", "no repository could be synced");
    }
    upgrade(ctx, names)
}

/// `U`/`upgrade` — install every newer package version from the cached,
/// verified indices (dependency closure included, deps first).
pub fn upgrade(ctx: &Ctx, names: &[String]) -> i32 {
    log_line("Checking for new package versions", "");

    let entries: Vec<BinaryEntry> = gozpak_repo::cached_repos(&paths::repo_cache_dir())
        .into_iter()
        .flat_map(|(_, e)| e)
        .collect();
    if entries.is_empty() {
        die("upgrade", "no synced repositories (run 'gozpak sync' first)");
    }

    let installed = ctx.db.list();
    for n in names {
        if !installed.iter().any(|p| &p.name == n) {
            die(n, "not installed");
        }
    }
    let p = plan(&installed, &entries, names);

    for o in &p.outdated {
        println!("{} {} => {}", o.name, o.from.display(), entry_display(&o.to));
    }
    for (name, have, repo) in &p.ahead {
        log_line(
            name,
            &format!("installed {} is newer than the repository's {}; kept", have.display(), entry_display(repo)),
        );
    }
    if !p.orphans.is_empty() {
        war("", &format!("Packages without repository: {}", p.orphans.join(" ")));
    }

    if p.outdated.is_empty() {
        log_line("Nothing to do", "");
        return 0;
    }

    // The package manager first, alone (shell: "Detected package
    // manager update"): the rest of the upgrade then runs with the new
    // gozpak.
    if let Some(me) = p.outdated.iter().find(|o| o.name == SELF_PKG) {
        log_line("Detected package manager update", "");
        log_line("The package manager will be updated first", "");
        let rc = run_upgrade(ctx, std::slice::from_ref(me), &entries);
        if rc == 0 {
            log_line("Updated the package manager", "");
            log_line("Re-run 'gozpak update' to update your system", "");
        }
        return rc;
    }

    let rc = run_upgrade(ctx, &p.outdated, &entries);
    if rc == 0 {
        log_line("Updated all packages", "");
    }
    rc
}

/// Resolve the transaction (outdated + newly needed deps, topological
/// order), prompt, install it, then drop files the new versions no
/// longer ship.
fn run_upgrade(ctx: &Ctx, outdated: &[Outdated], entries: &[BinaryEntry]) -> i32 {
    let installed = gozpak_install::installed_list(&ctx.db);
    let seed: Vec<BinaryEntry> = outdated.iter().map(|o| o.to.clone()).collect();
    let tx = cmd::resolve_closure(seed, entries, &installed);
    let order: Vec<String> = tx.iter().map(|e| e.name.clone()).collect();

    let upgrading: BTreeSet<&str> = outdated.iter().map(|o| o.name.as_str()).collect();
    let new_deps: Vec<&str> = order
        .iter()
        .map(String::as_str)
        .filter(|n| !upgrading.contains(n) && !ctx.db.is_installed(n))
        .collect();
    if !new_deps.is_empty() {
        log_line(&format!("New dependencies ({}): {}", new_deps.len(), new_deps.join(" ")), "");
    }
    prompt(ctx, &format!("Packages to update ({}): {}", order.len(), order.join(" ")));

    // The file lists of the versions being replaced, before install
    // overwrites the DB records.
    let old: BTreeMap<String, Vec<String>> = order
        .iter()
        .filter(|n| ctx.db.is_installed(n))
        .map(|n| (n.clone(), read_manifest(&ctx.db.pkg_dir(n))))
        .collect();

    let rc = cmd::install(ctx, &order);
    if rc != 0 {
        return rc;
    }
    remove_stale(ctx, &old);
    0
}

fn read_manifest(pkg_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(pkg_dir.join("manifest"))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// A manifest path that is safe to delete under the root: relative, no
/// `..`, not under `etc/`.
fn removable(rel: &str) -> bool {
    let p = Path::new(rel);
    !rel.is_empty()
        && p.components().all(|c| matches!(c, Component::Normal(_)))
        && !(rel == "etc" || rel.starts_with("etc/"))
}

/// Files listed in a package's old manifest but not its new one, minus
/// anything another installed package still lists. Pure; see
/// [`remove_stale`].
pub(crate) fn stale_files(
    old: &BTreeMap<String, Vec<String>>,
    manifests: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    let mut out = BTreeSet::new();
    for (name, old_files) in old {
        let new_files: BTreeSet<&str> = manifests
            .get(name)
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default();
        for f in old_files {
            if new_files.contains(f.as_str()) || !removable(f) {
                continue;
            }
            let owned_elsewhere = manifests
                .iter()
                .any(|(other, files)| other != name && files.iter().any(|g| g == f));
            if !owned_elsewhere {
                out.insert(f.clone());
            }
        }
    }
    out.into_iter().collect()
}

/// Remove the files the upgraded versions dropped (shell: the old
/// manifest's `pkg_remove_files`). Regular files and symlinks only.
fn remove_stale(ctx: &Ctx, old: &BTreeMap<String, Vec<String>>) {
    let manifests: BTreeMap<String, Vec<String>> = ctx
        .db
        .list()
        .into_iter()
        .map(|p| {
            let files = read_manifest(&ctx.db.pkg_dir(&p.name));
            (p.name, files)
        })
        .collect();
    let mut removed = 0usize;
    for rel in stale_files(old, &manifests) {
        let path = ctx.root.join(&rel);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if !m.is_dir() => match std::fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(e) => war(&rel, &format!("could not remove stale file ({e})")),
            },
            _ => {}
        }
    }
    if removed > 0 {
        log_line("upgrade", &format!("removed {removed} stale file(s)"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, epoch: u64, version: &str, release: u32) -> BinaryEntry {
        BinaryEntry {
            name: name.into(),
            version: version.into(),
            release,
            epoch,
            arch: "x86_64".into(),
            sha256: String::new(),
            size: 0,
            url: format!("{name}.gpkg"),
            depends: vec![],
            provides: vec![],
            conflicts: vec![],
            replaces: vec![],
        }
    }

    fn pkg(name: &str, version: &str, release: &str) -> Pkg {
        Pkg {
            name: name.into(),
            version: VersionRel::new(version, release),
        }
    }

    #[test]
    fn compare_uses_vercmp_not_string_equality() {
        let have = VersionRel::new("1.9", "1");
        assert_eq!(compare_installed(&have, &entry("a", 0, "1.10", 1)), std::cmp::Ordering::Less);
        assert_eq!(compare_installed(&have, &entry("a", 0, "1.9", 2)), std::cmp::Ordering::Less);
        assert_eq!(compare_installed(&have, &entry("a", 0, "1.9", 1)), std::cmp::Ordering::Equal);
        assert_eq!(compare_installed(&have, &entry("a", 0, "1.8", 5)), std::cmp::Ordering::Greater);
    }

    #[test]
    fn epoch_bump_upgrades_once_then_settles() {
        // Repo bumped the epoch to go back to 1.0: an upgrade.
        let have = VersionRel::new("2.0", "1");
        assert_eq!(compare_installed(&have, &entry("a", 1, "1.0", 1)), std::cmp::Ordering::Less);
        // After installing it the DB says 1.0-1 (no epoch): up to date.
        let have = VersionRel::new("1.0", "1");
        assert_eq!(compare_installed(&have, &entry("a", 1, "1.0", 1)), std::cmp::Ordering::Equal);
    }

    #[test]
    fn plan_picks_highest_candidate_and_reports_orphans() {
        let installed = vec![
            pkg("curl", "8.0", "1"),
            pkg("local-only", "1", "1"),
            pkg("newer-here", "3.0", "1"),
            pkg("zlib", "1.3.1", "1"),
        ];
        let entries = vec![
            entry("curl", 0, "8.1", 1),
            entry("curl", 0, "8.10", 1), // another channel, higher
            entry("newer-here", 0, "2.0", 1),
            entry("zlib", 0, "1.3.1", 1),
        ];
        let p = plan(&installed, &entries, &[]);
        assert_eq!(p.outdated.len(), 1);
        assert_eq!(p.outdated[0].name, "curl");
        assert_eq!(p.outdated[0].to.version, "8.10");
        assert_eq!(p.orphans, vec!["local-only".to_string()]);
        assert_eq!(p.ahead.len(), 1);
        assert_eq!(p.ahead[0].0, "newer-here");

        // Restricted to zlib: nothing to do, no orphan noise.
        let p = plan(&installed, &entries, &["zlib".to_string()]);
        assert!(p.outdated.is_empty() && p.orphans.is_empty());
    }

    #[test]
    fn stale_files_respect_new_manifest_other_owners_and_etc() {
        let mut old = BTreeMap::new();
        old.insert(
            "a".to_string(),
            vec![
                "usr/bin/a".to_string(),
                "usr/lib/liba.so.1".to_string(),
                "usr/share/shared".to_string(),
                "etc/a.conf".to_string(),
                "../escape".to_string(),
            ],
        );
        let mut now = BTreeMap::new();
        now.insert(
            "a".to_string(),
            vec!["usr/bin/a".to_string(), "usr/lib/liba.so.2".to_string()],
        );
        now.insert("b".to_string(), vec!["usr/share/shared".to_string()]);
        assert_eq!(stale_files(&old, &now), vec!["usr/lib/liba.so.1".to_string()]);
    }

    #[test]
    fn epoch_display() {
        assert_eq!(entry_display(&entry("a", 0, "1.0", 2)), "1.0-2");
        assert_eq!(entry_display(&entry("a", 3, "1.0", 2)), "3:1.0-2");
    }
}
