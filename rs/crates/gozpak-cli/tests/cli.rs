//! End-to-end tests for the `gozpak` binary (M1).
//!
//! Every invocation runs in a hermetic environment (`env_clear` + explicit
//! vars) so the tests never touch the developer's real `~/.cache`,
//! `GOZPAK_*` vars, or installed packages.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_gozpak")
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// A unique scratch directory (created; left in place for inspection).
fn scratch(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    let p = std::env::temp_dir().join(format!("gozpak-cli-{pid}-{n}-{name}"));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Run the binary hermetically: cleared env + the given vars + args.
fn gozpak(vars: &[(&str, &str)], args: &[&str]) -> std::process::Output {
    let home = scratch("home");
    let mut c = Command::new(bin());
    c.env_clear();
    c.env("HOME", &home);
    for (k, v) in vars {
        c.env(k, v);
    }
    c.args(args);
    c.output().expect("failed to spawn gozpak")
}

fn out_str(s: &[u8]) -> String {
    String::from_utf8_lossy(s).to_string()
}

// ---------------------------------------------------------------------------
// version
// ---------------------------------------------------------------------------

#[test]
fn version_prints_package_version() {
    let o = gozpak(&[], &["version"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(out_str(&o.stdout), "6.0.0\n");
}

#[test]
fn version_alias_and_yes_flag() {
    let o = gozpak(&[], &["v"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(out_str(&o.stdout), "6.0.0\n");

    let o = gozpak(&[], &["-y", "v"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(out_str(&o.stdout), "6.0.0\n");
}

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

#[test]
fn list_all_from_installed_db() {
    let root = fixtures().join("root");
    let o = gozpak(&[("GOZPAK_ROOT", root.to_str().unwrap())], &["l"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(out_str(&o.stdout), "hello 1.2.3-1\nzlib 1.3.1-1\n");
}

#[test]
fn list_specific_package() {
    let root = fixtures().join("root");
    let o = gozpak(&[("GOZPAK_ROOT", root.to_str().unwrap())], &["list", "zlib"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(out_str(&o.stdout), "zlib 1.3.1-1\n");
}

#[test]
fn list_missing_package_is_error() {
    let root = fixtures().join("root");
    let o = gozpak(&[("GOZPAK_ROOT", root.to_str().unwrap())], &["l", "does-not-exist"]);
    assert_eq!(o.status.code(), Some(1));
    let err = out_str(&o.stderr);
    assert!(err.contains("ERROR"), "stderr: {err}");
    assert!(err.contains("not found"), "stderr: {err}");
}

#[test]
fn list_empty_when_db_root_missing() {
    // GOZPAK_ROOT pointing at a directory without the DB → nothing listed.
    let empty = scratch("empty-root");
    let o = gozpak(&[("GOZPAK_ROOT", empty.to_str().unwrap())], &["l"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(out_str(&o.stdout), "");
}

// ---------------------------------------------------------------------------
// search
// ---------------------------------------------------------------------------

#[test]
fn search_finds_toml_recipe() {
    let pkgs = fixtures().join("pkgs");
    let o = gozpak(&[("GOZPAK_PATH", pkgs.to_str().unwrap())], &["s", "toml-openssl"]);
    assert_eq!(o.status.code(), Some(0));
    let expected = pkgs.join("toml-openssl").display().to_string();
    assert_eq!(out_str(&o.stdout), format!("{expected}\n"));
}

#[test]
fn search_glob_matches() {
    let pkgs = fixtures().join("pkgs");
    let o = gozpak(&[("GOZPAK_PATH", pkgs.to_str().unwrap())], &["search", "legacy-*"]);
    assert_eq!(o.status.code(), Some(0));
    let expected = pkgs.join("legacy-acl").display().to_string();
    assert_eq!(out_str(&o.stdout), format!("{expected}\n"));
}

#[test]
fn search_no_match_is_error() {
    let pkgs = fixtures().join("pkgs");
    let o = gozpak(&[("GOZPAK_PATH", pkgs.to_str().unwrap())], &["s", "nonexistent"]);
    assert_eq!(o.status.code(), Some(1));
    let err = out_str(&o.stderr);
    assert!(err.contains("ERROR"), "stderr: {err}");
    assert!(err.contains("not found"), "stderr: {err}");
}

#[test]
fn search_without_gozpak_path_finds_nothing() {
    // No GOZPAK_PATH, db root absent → the query cannot match.
    let empty = scratch("empty-root2");
    let o = gozpak(
        &[("GOZPAK_ROOT", empty.to_str().unwrap())],
        &["s", "mesa"],
    );
    assert_eq!(o.status.code(), Some(1));
    assert!(out_str(&o.stderr).contains("not found"));
}

// ---------------------------------------------------------------------------
// checksum
// ---------------------------------------------------------------------------

fn copy_tree(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let p = entry.unwrap().path();
        let q = dst.join(p.file_name().unwrap());
        if p.is_dir() {
            std::fs::create_dir_all(&q).unwrap();
            copy_tree(&p, &q);
        } else {
            std::fs::copy(&p, &q).unwrap();
        }
    }
}

#[test]
fn checksum_legacy_local_source_writes_file() {
    let pkgs = fixtures().join("pkgs");
    let tmp = scratch("chk-pkgs");
    let tmp_pkgs = tmp.join("pkgs");
    std::fs::create_dir_all(&tmp_pkgs).unwrap();
    copy_tree(&pkgs.join("local-hello"), &tmp_pkgs.join("local-hello"));

    let cache = tmp.join("cache");
    let o = gozpak(
        &[
            ("GOZPAK_PATH", tmp_pkgs.to_str().unwrap()),
            ("XDG_CACHE_HOME", cache.to_str().unwrap()),
        ],
        &["c", "local-hello"],
    );
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    let err = out_str(&o.stderr);
    assert!(err.contains("legacy recipe"), "stderr: {err}");
    assert!(err.contains("Generated checksums"), "stderr: {err}");

    let written = std::fs::read_to_string(tmp_pkgs.join("local-hello/checksums")).unwrap();
    let expected = gozpak_core::sha256::hash_hex(b"gozpak local source file\n");
    assert_eq!(written, expected + "\n");
}

#[test]
fn checksum_toml_recipe_no_network_no_file() {
    let pkgs = fixtures().join("pkgs");
    let tmp = scratch("chk-toml");
    let tmp_pkgs = tmp.join("pkgs");
    std::fs::create_dir_all(&tmp_pkgs).unwrap();
    copy_tree(&pkgs.join("toml-openssl"), &tmp_pkgs.join("toml-openssl"));

    let cache = tmp.join("cache");
    let o = gozpak(
        &[
            ("GOZPAK_PATH", tmp_pkgs.to_str().unwrap()),
            ("XDG_CACHE_HOME", cache.to_str().unwrap()),
        ],
        &["c", "toml-openssl"],
    );
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    // v1.1: TOML recipes keep their checksum in [source].urls[].sha256,
    // not a file.
    assert!(!tmp_pkgs.join("toml-openssl/checksums").exists());
    let err = out_str(&o.stderr);
    assert!(!err.contains("legacy recipe"), "stderr: {err}");
}

#[test]
fn checksum_remote_only_source_without_cache_is_noop() {
    let pkgs = fixtures().join("pkgs");
    let tmp = scratch("chk-remote");
    let tmp_pkgs = tmp.join("pkgs");
    std::fs::create_dir_all(&tmp_pkgs).unwrap();
    copy_tree(&pkgs.join("legacy-acl"), &tmp_pkgs.join("legacy-acl"));

    let cache = tmp.join("cache");
    let o = gozpak(
        &[
            ("GOZPAK_PATH", tmp_pkgs.to_str().unwrap()),
            ("XDG_CACHE_HOME", cache.to_str().unwrap()),
        ],
        &["c", "legacy-acl"],
    );
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    let err = out_str(&o.stderr);
    assert!(err.contains("No sources needing checksums"), "stderr: {err}");
    // The pre-existing fixture checksums file (a "SKIP" marker) is untouched.
    let existing = std::fs::read_to_string(tmp_pkgs.join("legacy-acl/checksums")).unwrap();
    assert_eq!(existing.trim(), "SKIP");
}

// ---------------------------------------------------------------------------
// missing repo + extension fallback
// ---------------------------------------------------------------------------

#[test]
fn m2b_commands_without_repo_die_cleanly() {
    // The M2b binary-repo commands must die with a clean, specific error
    // when no repository is configured / synced (hermetic env, no
    // GOZPAK_REPOS, no cached indices) — not panic, not "not implemented".
    for action in ["i", "g", "f", "L"] {
        let o = gozpak(&[], &[action, "somepkg"]);
        assert_eq!(o.status.code(), Some(1), "action {action}");
        let err = out_str(&o.stderr);
        assert!(
            err.contains("no synced repositories"),
            "action {action}: stderr: {err}"
        );
    }
    // `sync` with no configured repos reports the configuration gap.
    let o = gozpak(&[], &["S"]);
    assert_eq!(o.status.code(), Some(1));
    let err = out_str(&o.stderr);
    assert!(
        err.contains("no repositories configured"),
        "S: stderr: {err}"
    );
}

// ---------------------------------------------------------------------------
// alternatives
// ---------------------------------------------------------------------------

/// A root where coreutils owns /usr/bin/ls and busybox holds its ls as a
/// choice (what `install` leaves behind on a conflict).
fn alt_root() -> PathBuf {
    let root = scratch("alt");
    let db = root.join("var/db/gozpak/installed");
    let ch = root.join("var/db/gozpak/choices");
    for (pkg, manifest) in [
        ("coreutils", "usr/bin/cat\nusr/bin/ls\n"),
        ("busybox", "usr/bin/vi\nvar/db/gozpak/choices/busybox>usr>bin>ls\n"),
    ] {
        std::fs::create_dir_all(db.join(pkg)).unwrap();
        std::fs::write(db.join(pkg).join("version"), "1.0 1\n").unwrap();
        std::fs::write(db.join(pkg).join("manifest"), manifest).unwrap();
    }
    std::fs::create_dir_all(root.join("usr/bin")).unwrap();
    std::fs::create_dir_all(&ch).unwrap();
    std::fs::write(root.join("usr/bin/ls"), "gnu").unwrap();
    std::fs::write(root.join("usr/bin/cat"), "gnu").unwrap();
    std::fs::write(root.join("usr/bin/vi"), "bb").unwrap();
    std::fs::write(ch.join("busybox>usr>bin>ls"), "bb").unwrap();
    root
}

#[test]
fn alternatives_lists_and_swaps() {
    let root = alt_root();
    let r = root.to_str().unwrap();
    let o = gozpak(&[("GOZPAK_ROOT", r)], &["a"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(out_str(&o.stdout), "busybox /usr/bin/ls\n");

    let o = gozpak(&[("GOZPAK_ROOT", r)], &["alternatives", "busybox", "/usr/bin/ls"]);
    assert_eq!(o.status.code(), Some(0), "{}", out_str(&o.stderr));
    assert!(out_str(&o.stderr).contains("from 'coreutils' to 'busybox'"));
    assert_eq!(std::fs::read_to_string(root.join("usr/bin/ls")).unwrap(), "bb");
    let o = gozpak(&[("GOZPAK_ROOT", r)], &["a"]);
    assert_eq!(out_str(&o.stdout), "coreutils /usr/bin/ls\n");
    let m = std::fs::read_to_string(root.join("var/db/gozpak/installed/coreutils/manifest")).unwrap();
    assert_eq!(m, "usr/bin/cat\nvar/db/gozpak/choices/coreutils>usr>bin>ls\n");
}

#[test]
fn alternatives_stdin_bulk_form() {
    use std::io::Write;
    let root = alt_root();
    let home = scratch("home");
    let mut c = Command::new(bin())
        .env_clear()
        .env("HOME", &home)
        .env("GOZPAK_ROOT", &root)
        .args(["a", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Swap to busybox and straight back: the last line wins.
    c.stdin
        .take()
        .unwrap()
        .write_all(b"busybox /usr/bin/ls\n\ncoreutils /usr/bin/ls\n")
        .unwrap();
    let o = c.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", out_str(&o.stderr));
    assert_eq!(std::fs::read_to_string(root.join("usr/bin/ls")).unwrap(), "gnu");
    let o = gozpak(&[("GOZPAK_ROOT", root.to_str().unwrap())], &["a"]);
    assert_eq!(out_str(&o.stdout), "busybox /usr/bin/ls\n");
}

#[test]
fn alternatives_errors() {
    let root = alt_root();
    let r = root.to_str().unwrap();
    for (args, want) in [
        (&["a", "nope", "/usr/bin/ls"][..], "'nope' not found"),
        (&["a", "busybox", "/usr/bin/cat"][..], "doesn't exist"),
        (&["a", "bad/name", "/usr/bin/ls"][..], "Invalid argument"),
        (&["a", "busybox"][..], "doesn't exist"),
    ] {
        let o = gozpak(&[("GOZPAK_ROOT", r)], args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert!(out_str(&o.stderr).contains(want), "{args:?}: {}", out_str(&o.stderr));
    }
    // An empty system lists nothing.
    let o = gozpak(&[("GOZPAK_ROOT", scratch("alt-empty").to_str().unwrap())], &["a"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(o.stdout.is_empty());
}

#[test]
fn extension_fallback_missing_is_error() {
    let o = gozpak(&[], &["frobnicate", "x"]);
    assert_eq!(o.status.code(), Some(1));
    let err = out_str(&o.stderr);
    assert!(err.contains("gozpak-frobnicate"), "stderr: {err}");
    assert!(err.contains("M2"), "stderr: {err}");
}

#[test]
fn extension_fallback_found_in_path_refused_in_m1() {
    // Put a fake extension on PATH; M1 must still refuse to run it.
    let dir = scratch("extbin");
    let ext = dir.join("gozpak-fakeext");
    std::fs::write(&ext, "#!/bin/sh\necho never\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ext, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut c = Command::new(bin());
    c.env_clear();
    c.env("PATH", &dir);
    c.arg("fakeext").arg("x");
    let o = c.output().expect("spawn");
    assert_eq!(o.status.code(), Some(1), "stderr: {}", out_str(&o.stderr));
    let err = out_str(&o.stderr);
    assert!(err.contains("gozpak-fakeext"), "stderr: {err}");
    assert!(err.contains("not implemented in M1"), "stderr: {err}");
    // The extension itself must not have run.
    assert!(!out_str(&o.stdout).contains("never"));
}

// ---------------------------------------------------------------------------
// M2a: build / repo-build (stage + build + pack)
// ---------------------------------------------------------------------------

/// The workspace-level M2a fixture (`rs/tests/fixtures`), two levels up
/// from this crate.
fn m2a_fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .canonicalize()
        .expect("rs/tests/fixtures exists")
}

/// Run a pipeline command hermetically with isolated cache + work dirs.
fn m2a(vars_extra: &[(&str, &str)], args: &[&str]) -> (std::process::Output, PathBuf, PathBuf) {
    let cache = scratch("m2a-cache");
    let tmpdir = scratch("m2a-proc");
    let fixtures = m2a_fixtures();
    let fixtures_str = fixtures.to_str().unwrap();
    let cache_str = cache.to_str().unwrap();
    let tmpdir_str = tmpdir.to_str().unwrap();
    let mut vars: Vec<(&str, &str)> = vec![
        ("GOZPAK_PATH", fixtures_str),
        ("XDG_CACHE_HOME", cache_str),
        ("GOZPAK_TMPDIR", tmpdir_str),
    ];
    vars.extend(vars_extra.iter().copied());
    let o = gozpak(&vars, args);
    (o, cache, tmpdir)
}

#[test]
fn repo_build_fixture_produces_gpkg() {
    let (o, cache, _) = m2a(&[], &["repo-build", "hello-raw"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    let gpkg = cache.join("gozpak/bin/hello-raw-1.0.0-1.gpkg");
    assert!(gpkg.is_file(), "missing {gpkg:?}");
    // stdout: one sha256sum-style line: `<sha256>  <path>`.
    let stdout = out_str(&o.stdout);
    let expected_hash = gozpak_core::sha256::hash_file(&gpkg).unwrap();
    let line = format!("{expected_hash}  {}", gpkg.display());
    assert!(stdout.contains(&line), "stdout: {stdout}");
    // stderr log trail.
    let err = out_str(&o.stderr);
    assert!(err.contains("staging sources"), "stderr: {err}");
    assert!(err.contains("built"), "stderr: {err}");
    assert!(err.contains("packed"), "stderr: {err}");
}

#[test]
fn build_alias_packs_without_repo_metadata() {
    let (o, cache, _) = m2a(&[], &["b", "hello-raw"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    let gpkg = cache.join("gozpak/bin/hello-raw-1.0.0-1.gpkg");
    assert!(gpkg.is_file(), "missing {gpkg:?}");
    let stdout = out_str(&o.stdout);
    let expected_hash = gozpak_core::sha256::hash_file(&gpkg).unwrap();
    assert!(stdout.contains(&expected_hash), "stdout: {stdout}");
}

#[test]
fn repo_build_b_flag_builds_without_packing() {
    let (o, cache, _) = m2a(&[], &["repo-build", "-b", "hello-raw"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    let bin = cache.join("gozpak/bin");
    assert!(
        !bin.exists() || bin.read_dir().unwrap().next().is_none(),
        "-b must not write a .gpkg"
    );
    let err = out_str(&o.stderr);
    assert!(err.contains("build-only"), "stderr: {err}");
}

#[test]
fn repo_build_unknown_package_is_error() {
    let (o, _, _) = m2a(&[], &["repo-build", "no-such-pkg"]);
    assert_eq!(o.status.code(), Some(1));
    let err = out_str(&o.stderr);
    assert!(err.contains("ERROR"), "stderr: {err}");
    assert!(err.contains("not found"), "stderr: {err}");
}

// ---------------------------------------------------------------------------
// download (d): fetch + verify sources into the cache, no build
// ---------------------------------------------------------------------------

/// A scratch "upstream" (origin dir with the hello-raw tarball, served
/// via file://), a recipe tree and a cache. Returns (pkgs, cache, origin
/// tarball, its sha256).
fn dl_setup(name: &str) -> (PathBuf, PathBuf, PathBuf, String) {
    let t = scratch(name);
    let origin = t.join("origin");
    std::fs::create_dir_all(&origin).unwrap();
    let tb = origin.join("hello-raw-src.tar.gz");
    std::fs::copy(m2a_fixtures().join("hello-raw/hello-raw-src.tar.gz"), &tb).unwrap();
    let sum = gozpak_core::sha256::hash_file(&tb).unwrap();
    (t.join("pkgs"), t.join("cache"), tb, sum)
}

/// A TOML recipe `<pkgs>/<name>` whose only source is `url` (+ sha256),
/// with the hello-raw build steps so it can also be built afterwards.
fn dl_toml_recipe(pkgs: &Path, name: &str, url: &str, sum: &str) {
    let dir = pkgs.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("recipe.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nrelease = 1\n\n\
             [source]\nurls = [ {{ url = \"{url}\", sha256 = \"{sum}\" }} ]\n\n\
             [build]\nsystem = \"raw\"\nsteps = [ \"mkdir -p \\\"$DESTDIR/share\\\"\", \
             \"cp README.txt \\\"$DESTDIR/share/README.txt\\\"\" ]\n"
        ),
    )
    .unwrap();
}

fn dl(pkgs: &Path, cache: &Path, args: &[&str]) -> std::process::Output {
    let tmpdir = cache.with_file_name("proc");
    gozpak(
        &[
            ("GOZPAK_PATH", pkgs.to_str().unwrap()),
            ("XDG_CACHE_HOME", cache.to_str().unwrap()),
            ("GOZPAK_TMPDIR", tmpdir.to_str().unwrap()),
            ("PATH", &std::env::var("PATH").unwrap_or_default()),
        ],
        args,
    )
}

#[test]
fn download_fetches_verifies_and_reuses_cache() {
    let (pkgs, cache, tb, sum) = dl_setup("dl-toml");
    let url = format!("file://{}", tb.display());
    dl_toml_recipe(&pkgs, "dl-hello", &url, &sum);

    let o = dl(&pkgs, &cache, &["d", "dl-hello"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    let cached = cache.join("gozpak/sources/dl-hello/hello-raw-src.tar.gz");
    assert!(cached.is_file(), "missing {cached:?}");
    assert_eq!(out_str(&o.stdout), format!("{sum}  {}\n", cached.display()));
    assert!(out_str(&o.stderr).contains("downloaded"), "stderr: {}", out_str(&o.stderr));

    // Second run: the verified copy is reused (no fetch even with the
    // upstream gone).
    std::fs::remove_file(&tb).unwrap();
    let o = dl(&pkgs, &cache, &["download", "dl-hello"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    assert!(out_str(&o.stderr).contains("cached"), "stderr: {}", out_str(&o.stderr));

    // ...and the build stage finds it in the same place (offline build).
    let o = dl(&pkgs, &cache, &["b", "dl-hello"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    assert!(cache.join("gozpak/bin/dl-hello-1.0.0-1.gpkg").is_file());
}

#[test]
fn download_sha256_mismatch_fails_and_drops_file() {
    let (pkgs, cache, tb, _) = dl_setup("dl-bad");
    let url = format!("file://{}", tb.display());
    dl_toml_recipe(&pkgs, "dl-bad", &url, &"0".repeat(64));

    let o = dl(&pkgs, &cache, &["d", "dl-bad"]);
    assert_eq!(o.status.code(), Some(1));
    let err = out_str(&o.stderr);
    assert!(err.contains("sha256 mismatch"), "stderr: {err}");
    assert!(!cache.join("gozpak/sources/dl-bad/hello-raw-src.tar.gz").exists());
    assert_eq!(out_str(&o.stdout), "");
}

#[test]
fn download_failed_fetch_is_error() {
    let (pkgs, cache, tb, sum) = dl_setup("dl-404");
    let url = format!("file://{}.missing", tb.display());
    dl_toml_recipe(&pkgs, "dl-404", &url, &sum);
    let o = dl(&pkgs, &cache, &["d", "dl-404"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(out_str(&o.stderr).contains("ERROR"), "stderr: {}", out_str(&o.stderr));
}

#[test]
fn download_legacy_skip_checksum_downloads_unverified() {
    let (pkgs, cache, tb, _) = dl_setup("dl-legacy");
    let dir = pkgs.join("dl-legacy");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("version"), "1.0.0 1\n").unwrap();
    // VERSION marker substituted, second column = cache subdir (shell).
    let url = format!("file://{}", tb.display()).replace("hello-raw-src", "hello-raw-VERSION");
    std::fs::rename(&tb, tb.with_file_name("hello-raw-1.0.0.tar.gz")).unwrap();
    std::fs::write(dir.join("sources"), format!("{url} sub\n")).unwrap();
    std::fs::write(dir.join("checksums"), "SKIP\n").unwrap();

    let o = dl(&pkgs, &cache, &["d", "dl-legacy"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    assert!(cache.join("gozpak/sources/dl-legacy/sub/hello-raw-1.0.0.tar.gz").is_file());
    let err = out_str(&o.stderr);
    assert!(err.contains("not verified"), "stderr: {err}");
    assert_eq!(out_str(&o.stdout), "", "nothing verified, nothing on stdout");
}

#[test]
fn download_legacy_checksum_mismatch_fails() {
    let (pkgs, cache, tb, _) = dl_setup("dl-legacy-bad");
    let dir = pkgs.join("dl-legacy-bad");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("version"), "1.0.0 1\n").unwrap();
    std::fs::write(dir.join("sources"), format!("file://{}\n", tb.display())).unwrap();
    std::fs::write(dir.join("checksums"), format!("{}\n", "1".repeat(64))).unwrap();
    let o = dl(&pkgs, &cache, &["d", "dl-legacy-bad"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(out_str(&o.stderr).contains("sha256 mismatch"), "stderr: {}", out_str(&o.stderr));
}

#[test]
fn download_legacy_local_source_only_checks_presence() {
    let pkgs = fixtures().join("pkgs");
    let cache = scratch("dl-local").join("cache");
    let o = dl(&pkgs, &cache, &["d", "local-hello"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    let err = out_str(&o.stderr);
    assert!(err.contains("local src/hello.txt"), "stderr: {err}");
    assert!(!cache.join("gozpak/sources").exists(), "nothing to download");
}

#[test]
fn download_git_source_fills_git_cache() {
    let t = scratch("dl-git");
    let upstream = t.join("upstream/proj");
    std::fs::create_dir_all(&upstream).unwrap();
    std::fs::write(upstream.join("README.txt"), "hi\n").unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&upstream, &["init", "-q"]);
    git(&upstream, &["add", "."]);
    git(&upstream, &["commit", "-qm", "one"]);
    git(&upstream, &["tag", "v1.0"]);
    // Move the default branch past the tag so the pin is not HEAD.
    std::fs::write(upstream.join("README.txt"), "later\n").unwrap();
    git(&upstream, &["commit", "-qam", "two"]);

    let pkgs = t.join("pkgs");
    let dir = pkgs.join("dl-git");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("recipe.toml"),
        format!(
            "[package]\nname = \"dl-git\"\nversion = \"1.0\"\nrelease = 1\n\n\
             [source]\ngit = \"git+file://{}#v1.0\"\n",
            upstream.display()
        ),
    )
    .unwrap();

    let cache = t.join("cache");
    let o = dl(&pkgs, &cache, &["d", "dl-git"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    let clone = cache.join("gozpak/sources/dl-git/proj");
    assert_eq!(std::fs::read_to_string(clone.join("README.txt")).unwrap(), "hi\n");

    // Second run: pin already in the cache clone -> no fetch.
    std::fs::remove_dir_all(t.join("upstream")).unwrap();
    let o = dl(&pkgs, &cache, &["d", "dl-git"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    assert!(out_str(&o.stderr).contains("cached"), "stderr: {}", out_str(&o.stderr));
}

#[test]
fn download_unknown_package_points_at_fetch() {
    let pkgs = fixtures().join("pkgs");
    let cache = scratch("dl-unknown").join("cache");
    let o = dl(&pkgs, &cache, &["d", "no-such-pkg"]);
    assert_eq!(o.status.code(), Some(1));
    let err = out_str(&o.stderr);
    assert!(err.contains("not found"), "stderr: {err}");
    assert!(err.contains("gozpak fetch"), "stderr: {err}");
}

// ---------------------------------------------------------------------------
// usage
// ---------------------------------------------------------------------------

#[test]
fn no_args_prints_usage() {
    let o = gozpak(&[], &[]);
    assert_eq!(o.status.code(), Some(0));
    let err = out_str(&o.stderr);
    assert!(err.contains("alternatives"), "stderr: {err}");
    assert!(err.contains("-y, --yes"), "stderr: {err}");
    assert!(err.contains("upgrade"), "stderr: {err}");
    assert!(!err.contains("stub"), "stderr: {err}");
    assert_eq!(out_str(&o.stdout), "");
}

// ---------------------------------------------------------------------------
// remove (M3)
// ---------------------------------------------------------------------------

/// Build the `hello-raw` fixture, index the bin cache as a local repo
/// and plant it as an already-synced repo (the cache is the trusted,
/// post-verification copy), then `install` it into a fresh GOZPAK_ROOT.
/// Returns (root, cache, tmpdir).
fn installed_hello_raw() -> (PathBuf, PathBuf, PathBuf) {
    let (o, cache, tmpdir) = m2a(&[], &["repo-build", "hello-raw"]);
    assert_eq!(o.status.code(), Some(0), "build: {}", out_str(&o.stderr));
    let bin = cache.join("gozpak/bin");
    let o = gozpak(&[], &["index-build", bin.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(0), "index-build: {}", out_str(&o.stderr));
    let repo = cache.join("gozpak/repos/local");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::copy(bin.join("index.json"), repo.join("index.json")).unwrap();
    std::fs::write(repo.join("base"), bin.to_str().unwrap()).unwrap();

    let root = scratch("rm-root");
    let o = gozpak(&env_for(&root, &cache, &tmpdir), &["install", "hello-raw"]);
    assert_eq!(o.status.code(), Some(0), "install: {}", out_str(&o.stderr));
    (root, cache, tmpdir)
}

fn env_for<'a>(root: &'a Path, cache: &'a Path, tmpdir: &'a Path) -> Vec<(&'a str, &'a str)> {
    vec![
        ("GOZPAK_ROOT", root.to_str().unwrap()),
        ("XDG_CACHE_HOME", cache.to_str().unwrap()),
        ("GOZPAK_TMPDIR", tmpdir.to_str().unwrap()),
    ]
}

#[test]
fn remove_installed_package_cleans_root_and_db() {
    let (root, cache, tmpdir) = installed_hello_raw();
    let db = root.join("var/db/gozpak/installed/hello-raw");
    assert!(root.join("bin/hello-raw").is_file());
    assert!(root.join("share/hello-raw/README.txt").is_file());
    // Install recorded what removal needs.
    let sums = std::fs::read_to_string(db.join("etcsums")).unwrap();
    assert!(sums.contains("  etc/hello-raw.conf"), "etcsums: {sums}");
    assert!(db.join("depends").is_file());

    let o = gozpak(&env_for(&root, &cache, &tmpdir), &["r", "hello-raw"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    let err = out_str(&o.stderr);
    assert!(err.contains("Removed successfully"), "stderr: {err}");
    assert!(!root.join("bin/hello-raw").exists());
    assert!(!root.join("etc/hello-raw.conf").exists(), "unmodified config removed");
    assert!(!root.join("share/hello-raw").exists(), "emptied dir pruned");
    assert!(!db.exists(), "DB entry gone");

    let o = gozpak(&env_for(&root, &cache, &tmpdir), &["l", "hello-raw"]);
    assert_eq!(o.status.code(), Some(1), "no longer listed");
}

#[test]
fn remove_keeps_modified_config() {
    let (root, cache, tmpdir) = installed_hello_raw();
    std::fs::write(root.join("etc/hello-raw.conf"), "user edit\n").unwrap();
    let o = gozpak(&env_for(&root, &cache, &tmpdir), &["remove", "hello-raw"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    let err = out_str(&o.stderr);
    assert!(err.contains("Skipping /etc/hello-raw.conf (modified)"), "stderr: {err}");
    assert_eq!(
        std::fs::read_to_string(root.join("etc/hello-raw.conf")).unwrap(),
        "user edit\n"
    );
    assert!(!root.join("bin/hello-raw").exists());
}

#[test]
fn remove_refuses_with_dependents_unless_forced() {
    let (root, cache, tmpdir) = installed_hello_raw();
    // A second installed package that depends on hello-raw.
    let user = root.join("var/db/gozpak/installed/hello-user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(user.join("version"), "1.0 1\n").unwrap();
    std::fs::write(user.join("manifest"), "").unwrap();
    std::fs::write(user.join("depends"), "hello-raw\n").unwrap();

    let env = env_for(&root, &cache, &tmpdir);
    let o = gozpak(&env, &["r", "hello-raw"]);
    assert_eq!(o.status.code(), Some(1));
    let err = out_str(&o.stderr);
    assert!(err.contains("Not removable, has dependents (hello-user)"), "stderr: {err}");
    assert!(root.join("bin/hello-raw").is_file(), "nothing touched");

    // Removing both at once works (dependents go first), in any order.
    let o = gozpak(&env, &["r", "hello-raw", "hello-user"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    let err = out_str(&o.stderr);
    let (a, b) = (err.find("hello-user Removing").unwrap(), err.find("hello-raw Removing").unwrap());
    assert!(a < b, "dependent removed first: {err}");
    assert!(!root.join("bin/hello-raw").exists());
}

#[test]
fn remove_force_ignores_dependents() {
    let (root, cache, tmpdir) = installed_hello_raw();
    let user = root.join("var/db/gozpak/installed/hello-user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(user.join("version"), "1.0 1\n").unwrap();
    std::fs::write(user.join("depends"), "hello-raw\n").unwrap();
    let mut env = env_for(&root, &cache, &tmpdir);
    env.push(("GOZPAK_FORCE", "1"));
    let o = gozpak(&env, &["r", "hello-raw"]);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", out_str(&o.stderr));
    assert!(!root.join("bin/hello-raw").exists());
    assert!(user.is_dir(), "the dependent stays installed");
}

#[test]
fn remove_not_installed_or_invalid_name_is_error() {
    let root = scratch("rm-empty");
    let env = [("GOZPAK_ROOT", root.to_str().unwrap())];
    let o = gozpak(&env, &["r", "nope"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(out_str(&o.stderr).contains("'nope' not installed"));
    let o = gozpak(&env, &["r", "../etc"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(out_str(&o.stderr).contains("Invalid argument"));
}
