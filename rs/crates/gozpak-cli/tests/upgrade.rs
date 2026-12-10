//! End-to-end tests for `gozpak update` / `gozpak upgrade`.
//!
//! Real `.gpkg` files are packed with the M2a packer into a local
//! (file path) repo; the repo cache is pre-seeded the way `sync` leaves
//! it (`<cache>/gozpak/repos/<id>/{index.json,base}`) because the
//! signature trust root is the embedded production key, which tests
//! cannot sign for. Every run is hermetic (`env_clear`).

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use gozpak_core::{DepReq, VersionRel};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// `build_index` stages under `$TMPDIR/gozpak-index-<pid>-<file>`, which
/// collides across this process's parallel test threads: serialize it.
static INDEX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn scratch(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let p = std::env::temp_dir().join(format!("gozpak-upg-{}-{n}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// One test world: a target root, a cache, a HOME, and a repo dir.
struct World {
    root: PathBuf,
    cache: PathBuf,
    home: PathBuf,
    repo: PathBuf,
    work: PathBuf,
}

impl World {
    fn new(name: &str) -> Self {
        let t = scratch(name);
        let w = World {
            root: t.join("root"),
            cache: t.join("cache"),
            home: t.join("home"),
            repo: t.join("repo"),
            work: t.join("work"),
        };
        for d in [&w.root, &w.cache, &w.home, &w.repo, &w.work] {
            std::fs::create_dir_all(d).unwrap();
        }
        w
    }

    /// Pack `name version-release` with `files` + `depends` into the repo.
    fn pack(&self, name: &str, version: &str, release: &str, depends: &[&str], files: &[(&str, &str)]) {
        let id = format!("{name}-{version}-{release}");
        let dest = self.work.join(format!("{id}-dest"));
        for (rel, content) in files {
            let p = dest.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, content).unwrap();
        }
        let dir = self.work.join(&id);
        std::fs::create_dir_all(&dir).unwrap();
        let recipe = gozpak_recipe::Recipe {
            kind: gozpak_recipe::RecipeKind::Toml,
            name: name.into(),
            epoch: 0,
            version: VersionRel::new(version, release),
            dir: dir.clone(),
            arch: Some("x86_64".into()),
            desc: None,
            license: None,
            homepage: None,
            depends: depends
                .iter()
                .map(|d| DepReq::parse_constraint(d, false).unwrap())
                .collect(),
            build_depends: vec![],
            provides: vec![],
            conflicts: vec![],
            replaces: vec![],
            sources: vec![],
            checksums: vec![],
            meta: std::collections::BTreeMap::new(),
            build_system: None,
            build_steps: vec![],
            meson_args: vec![],
            cmake_args: vec![],
            configure_args: vec![],
            make_target: None,
            install_post: vec![],
            install_files: "auto".into(),
            install_backup: vec![],
            warnings: vec![],
        };
        gozpak_build::pack::pack(&recipe, &dest, &dir, &self.repo, false).unwrap();
    }

    /// Drop every `.gpkg` of `name` from the repo (a "removed" version).
    fn unpublish(&self, name: &str) {
        for e in std::fs::read_dir(&self.repo).unwrap().flatten() {
            let f = e.file_name().to_string_lossy().to_string();
            if f.starts_with(&format!("{name}-")) && f.ends_with(".gpkg") {
                std::fs::remove_file(e.path()).unwrap();
            }
        }
    }

    /// Re-index the repo and seed the cache like `sync` would.
    fn publish(&self) {
        let entries = {
            let _g = INDEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            gozpak_build::build_index(&self.repo, "").unwrap()
        };
        gozpak_build::write_index(&self.repo, &entries).unwrap();
        let c = self.cache.join("gozpak/repos/local");
        std::fs::create_dir_all(&c).unwrap();
        std::fs::copy(self.repo.join("index.json"), c.join("index.json")).unwrap();
        std::fs::write(c.join("base"), self.repo.to_string_lossy().as_bytes()).unwrap();
        std::fs::write(c.join("url"), self.repo.to_string_lossy().as_bytes()).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_gozpak"));
        c.env_clear();
        c.env("HOME", &self.home);
        c.env("XDG_CACHE_HOME", &self.cache);
        c.env("GOZPAK_ROOT", &self.root);
        c.env("GOZPAK_TMPDIR", self.work.join("tmp"));
        if let Ok(p) = std::env::var("PATH") {
            c.env("PATH", p);
        }
        c.args(args);
        c.output().unwrap()
    }

    fn db_version(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(format!("var/db/gozpak/installed/{name}/version")))
            .ok()
            .map(|s| s.trim().to_string())
    }
}

fn s(b: &[u8]) -> String {
    String::from_utf8_lossy(b).to_string()
}

fn ok(o: &Output) {
    assert_eq!(o.status.code(), Some(0), "stdout: {}\nstderr: {}", s(&o.stdout), s(&o.stderr));
}

/// app 1.0 (+lib) installed from the first publish.
fn installed_world(name: &str) -> World {
    let w = World::new(name);
    w.pack("lib", "1.0", "1", &[], &[("usr/lib/libx.so", "lib v1\n")]);
    w.pack("app", "1.0", "1", &["lib"], &[
        ("usr/bin/app", "app v1\n"),
        ("usr/share/app/old.txt", "old\n"),
        ("etc/app.conf", "conf v1\n"),
    ]);
    w.publish();
    ok(&w.run(&["-y", "i", "app"]));
    assert_eq!(w.db_version("app").as_deref(), Some("1.0 1"));
    assert_eq!(w.db_version("lib").as_deref(), Some("1.0 1"));
    w
}

#[test]
fn upgrade_installs_newer_versions_with_new_deps_and_drops_stale_files() {
    let w = installed_world("main");
    // Nothing newer yet.
    let o = w.run(&["-y", "U"]);
    ok(&o);
    assert!(s(&o.stderr).contains("Nothing to do"), "{}", s(&o.stderr));

    // app 1.10 (vercmp: > 1.9 > 1.0) now also needs newdep.
    w.unpublish("app");
    w.pack("newdep", "0.1", "1", &[], &[("usr/lib/libnew.so", "new\n")]);
    w.pack("app", "1.10", "1", &["lib", "newdep"], &[
        ("usr/bin/app", "app v2\n"),
        ("usr/share/app/new.txt", "new\n"),
    ]);
    w.publish();

    let o = w.run(&["-y", "upgrade"]);
    ok(&o);
    assert_eq!(s(&o.stdout), "app 1.0-1 => 1.10-1\n");
    let err = s(&o.stderr);
    assert!(err.contains("New dependencies (1): newdep"), "{err}");
    assert!(err.contains("Packages to update (2): newdep app"), "{err}");
    assert!(err.contains("Updated all packages"), "{err}");

    assert_eq!(w.db_version("app").as_deref(), Some("1.10 1"));
    assert_eq!(w.db_version("newdep").as_deref(), Some("0.1 1"));
    assert_eq!(std::fs::read_to_string(w.root.join("usr/bin/app")).unwrap(), "app v2\n");
    assert!(w.root.join("usr/share/app/new.txt").is_file());
    // Dropped by the new version → removed; config under etc/ is kept.
    assert!(!w.root.join("usr/share/app/old.txt").exists());
    assert!(w.root.join("etc/app.conf").is_file());

    // Idempotent.
    let o = w.run(&["-y", "U"]);
    ok(&o);
    assert_eq!(s(&o.stdout), "");
    assert!(s(&o.stderr).contains("Nothing to do"));
}

#[test]
fn upgrade_without_yes_aborts_on_eof() {
    let w = installed_world("prompt");
    w.unpublish("app");
    w.pack("app", "2.0", "1", &["lib"], &[("usr/bin/app", "app v2\n")]);
    w.publish();
    let o = w.run(&["U"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(s(&o.stderr).contains("Continue?"), "{}", s(&o.stderr));
    assert_eq!(w.db_version("app").as_deref(), Some("1.0 1"));
}

#[test]
fn upgrade_never_downgrades_and_warns_about_orphans() {
    let w = installed_world("down");
    // Repo now serves an OLDER app, and lib vanished from the repo.
    w.unpublish("app");
    w.unpublish("lib");
    w.pack("app", "0.9", "1", &[], &[("usr/bin/app", "old\n")]);
    w.publish();
    let o = w.run(&["-y", "U"]);
    ok(&o);
    let err = s(&o.stderr);
    assert!(err.contains("newer than the repository"), "{err}");
    assert!(err.contains("Packages without repository: lib"), "{err}");
    assert!(err.contains("Nothing to do"), "{err}");
    assert_eq!(w.db_version("app").as_deref(), Some("1.0 1"));
}

#[test]
fn package_manager_is_upgraded_first_and_alone() {
    let w = installed_world("self");
    w.pack("gozpak", "6.0.0", "1", &[], &[("usr/bin/gozpak-fake", "v6\n")]);
    w.publish();
    ok(&w.run(&["-y", "i", "gozpak"]));

    w.unpublish("gozpak");
    w.unpublish("app");
    w.pack("gozpak", "6.1.0", "1", &[], &[("usr/bin/gozpak-fake", "v6.1\n")]);
    w.pack("app", "2.0", "1", &["lib"], &[("usr/bin/app", "app v2\n")]);
    w.publish();

    let o = w.run(&["-y", "U"]);
    ok(&o);
    let err = s(&o.stderr);
    assert!(err.contains("Detected package manager update"), "{err}");
    assert!(err.contains("Re-run 'gozpak update'"), "{err}");
    assert_eq!(w.db_version("gozpak").as_deref(), Some("6.1.0 1"));
    assert_eq!(w.db_version("app").as_deref(), Some("1.0 1"));

    // Second run upgrades the rest.
    ok(&w.run(&["-y", "U"]));
    assert_eq!(w.db_version("app").as_deref(), Some("2.0 1"));
}

#[test]
fn upgrade_names_restrict_and_must_be_installed() {
    let w = installed_world("names");
    w.unpublish("app");
    w.unpublish("lib");
    w.pack("app", "2.0", "1", &["lib"], &[("usr/bin/app", "app v2\n")]);
    w.pack("lib", "1.1", "1", &[], &[("usr/lib/libx.so", "lib v1.1\n")]);
    w.publish();

    let o = w.run(&["-y", "U", "lib"]);
    ok(&o);
    assert_eq!(s(&o.stdout), "lib 1.0-1 => 1.1-1\n");
    assert_eq!(w.db_version("lib").as_deref(), Some("1.1 1"));
    assert_eq!(w.db_version("app").as_deref(), Some("1.0 1"));

    let o = w.run(&["-y", "U", "not-installed"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(s(&o.stderr).contains("not-installed not installed"));
}

#[test]
fn upgrade_and_update_without_repos_die_cleanly() {
    let w = World::new("norepo");
    let o = w.run(&["-y", "U"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(s(&o.stderr).contains("no synced repositories"), "{}", s(&o.stderr));

    let o = w.run(&["-y", "u"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(s(&o.stderr).contains("no repositories configured"), "{}", s(&o.stderr));
}

#[test]
fn update_refuses_to_upgrade_when_no_repo_syncs() {
    // A configured repo that cannot be fetched → update refuses to
    // upgrade from the (possibly stale) cache.
    let w = installed_world("updfail");
    let mut c = Command::new(env!("CARGO_BIN_EXE_gozpak"));
    c.env_clear();
    c.env("HOME", &w.home);
    c.env("XDG_CACHE_HOME", &w.cache);
    c.env("GOZPAK_ROOT", &w.root);
    c.env("GOZPAK_REPOS", w.work.join("missing-repo"));
    c.args(["-y", "update"]);
    let o = c.output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    let err = s(&o.stderr);
    assert!(err.contains("Updating repositories"), "{err}");
    assert!(err.contains("no repository could be synced"), "{err}");
}

// ---------------------------------------------------------------------------
// cross-feature: upgrade / remove / alternatives
// ---------------------------------------------------------------------------

fn read(w: &World, rel: &str) -> Option<String> {
    std::fs::read_to_string(w.root.join(rel)).ok()
}

fn db_file(w: &World, pkg: &str, file: &str) -> String {
    read(w, &format!("var/db/gozpak/installed/{pkg}/{file}")).unwrap_or_default()
}

const TOOL_A: &str = "var/db/gozpak/choices/a>usr>bin>tool";
const TOOL_B: &str = "var/db/gozpak/choices/b>usr>bin>tool";

/// `a` and `b` both ship usr/bin/tool; `a` came first, so `b`'s copy
/// is an alternative.
fn alternatives_world(name: &str) -> World {
    let w = World::new(name);
    w.pack("a", "1.0", "1", &[], &[("usr/bin/tool", "a1\n")]);
    w.pack("b", "1.0", "1", &[], &[("usr/bin/tool", "b1\n"), ("usr/bin/b", "b\n")]);
    w.publish();
    ok(&w.run(&["-y", "i", "a"]));
    ok(&w.run(&["-y", "i", "b"]));
    assert_eq!(read(&w, "usr/bin/tool").as_deref(), Some("a1\n"));
    assert_eq!(read(&w, TOOL_B).as_deref(), Some("b1\n"));
    w
}

#[test]
fn upgrade_keeps_alternatives_and_own_files_live() {
    let w = alternatives_world("alt-upg");

    // The live owner upgrades: its own old version is not a conflict
    // owner, so the new copy goes live (no a> choice), b's choice stays.
    w.unpublish("a");
    w.pack("a", "2.0", "1", &[], &[("usr/bin/tool", "a2\n")]);
    w.publish();
    ok(&w.run(&["-y", "U", "a"]));
    assert_eq!(read(&w, "usr/bin/tool").as_deref(), Some("a2\n"));
    assert!(read(&w, TOOL_A).is_none());
    assert_eq!(read(&w, TOOL_B).as_deref(), Some("b1\n"));

    // The alternative's package upgrades: its choice is refreshed, the
    // live file is untouched, nothing is reported stale.
    w.unpublish("b");
    w.pack("b", "2.0", "1", &[], &[("usr/bin/tool", "b2\n"), ("usr/bin/b", "b\n")]);
    w.publish();
    ok(&w.run(&["-y", "U", "b"]));
    assert_eq!(read(&w, "usr/bin/tool").as_deref(), Some("a2\n"));
    assert_eq!(read(&w, TOOL_B).as_deref(), Some("b2\n"));

    // b drops the file: its stale choice goes, a's live file stays.
    w.unpublish("b");
    w.pack("b", "3.0", "1", &[], &[("usr/bin/b", "b\n")]);
    w.publish();
    ok(&w.run(&["-y", "U", "b"]));
    assert_eq!(read(&w, "usr/bin/tool").as_deref(), Some("a2\n"));
    assert!(read(&w, TOOL_B).is_none());
}

#[test]
fn upgrade_moving_a_file_between_packages_keeps_it_live() {
    // usr/share/x moves from `old` to `new` in one upgrade transaction.
    let w = World::new("move");
    w.pack("old", "1.0", "1", &[], &[("usr/share/x", "x1\n"), ("usr/bin/old", "o\n")]);
    w.pack("new", "1.0", "1", &[], &[("usr/bin/new", "n\n")]);
    w.publish();
    ok(&w.run(&["-y", "i", "old", "new"]));

    w.unpublish("old");
    w.unpublish("new");
    w.pack("old", "2.0", "1", &[], &[("usr/bin/old", "o\n")]);
    w.pack("new", "2.0", "1", &[], &[("usr/share/x", "x2\n"), ("usr/bin/new", "n\n")]);
    w.publish();
    ok(&w.run(&["-y", "U"]));

    assert_eq!(read(&w, "usr/share/x").as_deref(), Some("x2\n"));
    assert!(read(&w, "var/db/gozpak/choices/new>usr>share>x").is_none());
    assert!(db_file(&w, "new", "manifest").lines().any(|l| l == "usr/share/x"));
}

#[test]
fn upgrade_refreshes_remove_metadata() {
    let w = installed_world("meta");
    assert_eq!(db_file(&w, "app", "depends"), "lib\n");
    // The user edits the config before the upgrade.
    std::fs::write(w.root.join("etc/app.conf"), "mine\n").unwrap();

    w.unpublish("app");
    w.pack("newdep", "0.1", "1", &[], &[("usr/lib/libnew.so", "new\n")]);
    w.pack("app", "2.0", "1", &["lib", "newdep"], &[
        ("usr/bin/app", "app v2\n"),
        ("etc/app.conf", "conf v2\n"),
    ]);
    w.publish();
    ok(&w.run(&["-y", "U"]));

    assert_eq!(db_file(&w, "app", "depends"), "lib\nnewdep\n");
    let sums = db_file(&w, "app", "etcsums");
    assert!(sums.ends_with("  etc/app.conf\n"), "{sums}");
    let live = gozpak_core::sha256::hash_file(&w.root.join("etc/app.conf")).unwrap();
    assert!(sums.starts_with(&live), "etcsums {sums} vs live {live}");

    // newdep is now a dependency of app: not removable alone.
    let o = w.run(&["-y", "r", "newdep"]);
    assert_ne!(o.status.code(), Some(0), "{}", s(&o.stderr));
    // app goes; its unmodified (per the refreshed etcsums) config too.
    ok(&w.run(&["-y", "r", "app"]));
    assert!(!w.root.join("usr/bin/app").exists());
    assert!(!w.root.join("etc/app.conf").exists());
}

#[test]
fn remove_drops_own_choices_and_leaves_the_live_owner() {
    let w = alternatives_world("alt-rm");
    ok(&w.run(&["-y", "r", "b"]));
    assert!(read(&w, TOOL_B).is_none());
    assert!(!w.root.join("usr/bin/b").exists());
    assert_eq!(read(&w, "usr/bin/tool").as_deref(), Some("a1\n"));

    // After a swap the roles flip: removing the live owner leaves the
    // other package's choice alone.
    let w = alternatives_world("alt-rm-swap");
    ok(&w.run(&["a", "b", "/usr/bin/tool"]));
    assert_eq!(read(&w, "usr/bin/tool").as_deref(), Some("b1\n"));
    assert_eq!(read(&w, TOOL_A).as_deref(), Some("a1\n"));
    ok(&w.run(&["-y", "r", "b"]));
    assert!(!w.root.join("usr/bin/tool").exists());
    assert_eq!(read(&w, TOOL_A).as_deref(), Some("a1\n"));
}
