//! The source stage: get `[source]` material into the work tree.
//!
//! - `urls[]` — remote files: `curl -fsSL --retry 2 -o` into the source
//!   cache (reused when already cached and the sha256 matches), verified
//!   with [`gozpak_core::sha256`] (the M1 implementation, never
//!   re-implemented), extracted with the system `tar`
//!   (`tar.xz`/`tar.gz`/`tar.bz2`, `--strip-components=1`).
//!   Scheme-less URLs are local files relative to the recipe directory.
//!   A TOML file source without a declared sha256 is rejected (v1.2:
//!   required for non-git sources).
//! - `git` — `git clone --depth 1` plus checkout of the pinned ref;
//!   an unpinned ref is a hard error (reproducibility).
//! - `patches[]` — applied in recipe order via `patch -p1`.
//!
//! Variable markers in URLs use the same dialect as the M1 `checksum`
//! command: `$VERSION`-style for TOML recipes, bare-token style for
//! legacy ones (see `gozpak_recipe::subst`).

use std::path::{Path, PathBuf};

use gozpak_core::sha256;
use gozpak_recipe::subst::{cache_path_for, Subst};
use gozpak_recipe::{Recipe, RecipeKind, Source};

use crate::proc;
use crate::BuildError;

/// Per-package scratch layout (the shell `create_tmp_dirs` equivalents),
/// created under `base` (= `<proc>/<pid>`):
///
/// ```text
/// base/<pkg>/extract   unpacked source tree (git checkouts land here too)
/// base/<pkg>/build     out-of-tree build dir (meson/cmake)
/// base/<pkg>/dest      DESTDIR staging prefix
/// base/<pkg>/tmp       intermediates (rootfs tar, gpkg stage, scripts)
/// ```
#[derive(Debug, Clone)]
pub struct Work {
    pub root: PathBuf,
    pub extract: PathBuf,
    pub build: PathBuf,
    pub dest: PathBuf,
    pub tmp: PathBuf,
}

impl Work {
    /// Create `root/<pkg>/{extract,build,dest,tmp}` (fresh dirs).
    pub fn create(base: &Path, pkg: &str) -> Result<Self, BuildError> {
        let root = base.join(pkg);
        let extract = root.join("extract");
        let build = root.join("build");
        let dest = root.join("dest");
        let tmp = root.join("tmp");
        std::fs::create_dir_all(&extract)?;
        std::fs::create_dir_all(&build)?;
        std::fs::create_dir_all(&dest)?;
        std::fs::create_dir_all(&tmp)?;
        Ok(Self {
            root,
            extract,
            build,
            dest,
            tmp,
        })
    }
}

/// Source extensions the system `tar` extracts; anything else is a
/// plain file that is kept as-is (build scripts reference it directly).
const TARBALL_SUFFIXES: [&str; 6] = [".tar.xz", ".tar.gz", ".tgz", ".tar.bz2", ".tbz2", ".tar"];

/// Stage all of the recipe's sources; returns the directory the build
/// runs in: the git checkout (git-only recipes), the unpacked tree
/// (file sources), or the empty extract dir (source-less recipes).
pub fn stage(recipe: &Recipe, work: &Work, cache: &Path) -> Result<PathBuf, BuildError> {
    let subst = Subst::from_recipe(&recipe.name, &recipe.version, recipe.epoch);
    let pkg = recipe.name.as_str();

    let mut has_files = false;
    let mut git_dirs: Vec<PathBuf> = Vec::new();

    for src in &recipe.sources {
        match src {
            Source::Files { files } => {
                for f in files {
                    let url = match recipe.kind {
                        RecipeKind::Toml => subst.apply(&f.url),
                        RecipeKind::Legacy => subst.apply_shell(&f.url),
                    };
                    let local = !url.contains("://");
                    if local && recipe.kind == RecipeKind::Toml {
                        // v1.2: file sources carry a mandatory sha256,
                        // local ones included.
                        if f.sha256.is_none() {
                            return Err(BuildError::MissingSha256 {
                                pkg: pkg.to_string(),
                                url: url.clone(),
                            });
                        }
                    }
                    let file = if local {
                        let p = if Path::new(&url).is_absolute() {
                            PathBuf::from(&url)
                        } else {
                            recipe.dir.join(&url)
                        };
                        if !p.is_file() {
                            return Err(BuildError::MissingLocal {
                                pkg: pkg.to_string(),
                                path: p,
                            });
                        }
                        verify(pkg, &p, f.sha256.as_deref())?;
                        p
                    } else {
                        fetch(pkg, cache, &url, f.sha256.as_deref())?
                    };
                    if is_tarball(&file) {
                        let mut args: Vec<&str> = vec![
                            "xf",
                            file.to_str().ok_or_else(|| BuildError::Io(std::io::Error::other(
                                format!("non-UTF8 path: {}", file.display()),
                            )))?,
                            "-C",
                            work.extract.to_str().unwrap(),
                        ];
                        if f.strip_topdir.unwrap_or(true) {
                            args.push("--strip-components=1");
                        }
                        proc::run(pkg, &work.extract, "tar", &args, &[])?;
                    } else {
                        // Non-archive file source (a prebuilt binary, a
                        // patch used directly, …): place it in the source
                        // directory under its file name so `raw` build
                        // steps can reference it by that name.
                        let target = work.extract.join(
                            file.file_name().ok_or_else(|| {
                                BuildError::Io(std::io::Error::other(format!(
                                    "non-UTF8 name: {}",
                                    file.display()
                                )))
                            })?,
                        );
                        std::fs::copy(&file, &target)?;
                    }
                    has_files = true;
                }
            }
            Source::Git { repo, pin } => {
                let pin = pin
                    .as_deref()
                    .filter(|p| !p.trim().is_empty())
                    .ok_or(BuildError::UnpinnedGitRef {
                        pkg: pkg.to_string(),
                        repo: repo.clone(),
                    })?;
                let name = git_checkout_name(repo);
                let git_dir = work.extract.join(name);
                if git_dir.exists() {
                    std::fs::remove_dir_all(&git_dir)?;
                }
                // Git-source cache: when a clone under the source cache
                // already holds the pinned ref, build from a local clone
                // of it (no network) -- hermetic for chrooted builds,
                // where the proxy path to the remote is flaky.
                let cache_git = cache_path_for(pkg, cache, repo, None);
                let cache_has_pin = git_has_commit(&cache_git, pin);
                if cache_has_pin {
                    // A full local clone is fast and carries history, so
                    // the pin is reachable even when it is not the cache
                    // HEAD.
                    proc::run(
                        pkg,
                        &work.extract,
                        "git",
                        &["clone", cache_git.to_str().unwrap(), name],
                        &[],
                    )?;
                    proc::run(pkg, &git_dir, "git", &["checkout", pin], &[])?;
                } else {
                    clone_pinned(pkg, &work.extract, name, repo, pin)?;
                    // Backfill the cache so the next build is hermetic.
                    if !cache_git.exists() {
                        if let Some(parent) = cache_git.parent() {
                            let _ = std::fs::create_dir_all(parent);
                            let _ = proc::run(
                                pkg,
                                &work.extract,
                                "cp",
                                &[
                                    "-a",
                                    git_dir.to_str().unwrap(),
                                    cache_git.to_str().unwrap(),
                                ],
                                &[],
                            );
                        }
                    }
                }
                git_dirs.push(git_dir);
            }
            // `Source::Local` entries are the [source].patches (TOML) or
            // local source files (legacy); they apply/resolve after all
            // primary sources are in place, so they are handled below.
            Source::Local { .. } => {}
        }
    }

    // Patches: in recipe order, against the tree the build will use.
    let target = if git_dirs.is_empty() {
        work.extract.clone()
    } else {
        git_dirs[0].clone()
    };
    if recipe.kind == RecipeKind::Toml {
        apply_patches(pkg, &recipe_patch_files(recipe), &target)?;
    }

    if has_files {
        Ok(work.extract.clone())
    } else {
        match git_dirs.first() {
            Some(d) => Ok(d.clone()),
            None => Ok(work.extract.clone()), // no sources at all
        }
    }
}

/// The `[source].patches` list, in recipe order, resolved against the
/// recipe directory (TOML recipes only).
fn recipe_patch_files(recipe: &Recipe) -> Vec<PathBuf> {
    recipe
        .sources
        .iter()
        .filter_map(|s| match s {
            Source::Local { path } => {
                let p = if path.is_absolute() {
                    path.clone()
                } else {
                    recipe.dir.join(path)
                };
                Some(p)
            }
            _ => None,
        })
        .collect()
}

fn apply_patches(pkg: &str, patches: &[PathBuf], target: &Path) -> Result<(), BuildError> {
    for patch in patches {
        if !patch.is_file() {
            return Err(BuildError::MissingLocal {
                pkg: pkg.to_string(),
                path: patch.clone(),
            });
        }
        let file = std::fs::File::open(patch)?;
        proc::run_with_stdin(
            pkg,
            target,
            "patch",
            &["-p1", "--forward", "-s"],
            std::process::Stdio::from(file),
        )?;
    }
    Ok(())
}

/// Verify `path` against the declared sha256 (local file sources).
fn verify(pkg: &str, path: &Path, declared: Option<&str>) -> Result<(), BuildError> {
    let Some(expected) = declared else { return Ok(()) };
    let got = sha256::hash_file(path).map_err(BuildError::Io)?;
    if got != expected.to_lowercase() {
        return Err(BuildError::Sha256Mismatch {
            pkg: pkg.to_string(),
            url: path.display().to_string(),
            expected: expected.to_string(),
            got,
        });
    }
    Ok(())
}

/// Download (unless cached and verified) + sha256-verify one remote URL.
fn fetch(
    pkg: &str,
    cache: &Path,
    url: &str,
    declared: Option<&str>,
) -> Result<PathBuf, BuildError> {
    let Some(expected) = declared else {
        return Err(BuildError::MissingSha256 {
            pkg: pkg.to_string(),
            url: url.to_string(),
        });
    };
    let dest = cache_path_for(pkg, cache, url, None);
    fetch_to(pkg, &dest, url, expected).map(|_| dest)
}

/// Download `url` to `dest` unless a copy with the expected sha256 is
/// already there, then verify. Returns `true` when a download happened.
fn fetch_to(pkg: &str, dest: &Path, url: &str, expected: &str) -> Result<bool, BuildError> {
    // Reuse a cached copy only when its hash already matches; otherwise
    // re-download (the cache may hold a stale or corrupted file).
    let cached_ok = dest.is_file() && sha256_file_ok(dest, expected);
    if !cached_ok {
        curl(pkg, dest, url)?;
    }

    let got = sha256::hash_file(dest).map_err(BuildError::Io)?;
    if got != expected.to_lowercase() {
        std::fs::remove_file(dest).ok();
        return Err(BuildError::Sha256Mismatch {
            pkg: pkg.to_string(),
            url: url.to_string(),
            expected: expected.to_string(),
            got,
        });
    }
    Ok(!cached_ok)
}

/// `curl -fsSL --retry 2 -o <dest> <url>` (creates `dest`'s parent; a
/// partial file is removed on failure).
fn curl(pkg: &str, dest: &Path, url: &str) -> Result<(), BuildError> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let r = proc::run(
        pkg,
        parent,
        "curl",
        &["-fsSL", "--retry", "2", "-o", &dest.display().to_string(), url],
        &[],
    );
    if r.is_err() {
        std::fs::remove_file(dest).ok();
    }
    r
}

fn sha256_file_ok(path: &Path, expected: &str) -> bool {
    sha256::hash_file(path)
        .map(|h| h == expected.to_lowercase())
        .unwrap_or(false)
}

fn is_tarball(p: &Path) -> bool {
    let Some(name) = p.file_name() else {
        return false;
    };
    let name = name.to_string_lossy();
    TARBALL_SUFFIXES.iter().any(|s| name.ends_with(s))
}

/// The checkout directory name for a git source URL (`.../repo.git` ->
/// `repo`).
fn git_checkout_name(repo: &str) -> &str {
    repo.rsplit('/')
        .next()
        .unwrap_or(repo)
        .trim_end_matches(['/', '.'])
        .trim_end_matches(".git")
}

/// Whether the git repository at `dir` (if any) already has `pin` as a
/// commit (quiet: the resolved hash is not echoed).
fn git_has_commit(dir: &Path, pin: &str) -> bool {
    dir.is_dir()
        && std::process::Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", &format!("{pin}^{{commit}}")])
            .current_dir(dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

/// Clone `repo` into `parent/name` and check out `pin` (shallow when the
/// host allows it, with tag/commit fallbacks).
fn clone_pinned(
    pkg: &str,
    parent: &Path,
    name: &str,
    repo: &str,
    pin: &str,
) -> Result<(), BuildError> {
    let git_dir = parent.join(name);
    // Dumb-http hosts (pagure, gitea, older gitlab) reject shallow
    // clones; fall back to a full clone, where pinned tags/commits are
    // already local refs.
    if proc::run(pkg, parent, "git", &["clone", "--depth", "1", repo, name], &[]).is_err() {
        let _ = std::fs::remove_dir_all(&git_dir);
        proc::run(pkg, parent, "git", &["clone", repo, name], &[])?;
    }
    // A pinned commit/tag is only in a depth-1 clone when it is the
    // remote default HEAD; fetch it explicitly if not. A tag fetched
    // without a refspec lands only in FETCH_HEAD, so map it into the
    // local refs/tags namespace explicitly.
    if proc::run(pkg, &git_dir, "git", &["checkout", pin], &[]).is_err() {
        let tag_fetch: &[&str] = &[
            "fetch",
            "--depth",
            "1",
            "origin",
            &format!("refs/tags/{pin}:refs/tags/{pin}"),
        ];
        if proc::run(pkg, &git_dir, "git", tag_fetch, &[]).is_err() {
            // Not a tag name (branch / commit): fetch it directly.
            proc::run(pkg, &git_dir, "git", &["fetch", "--depth", "1", "origin", pin], &[])?;
        }
        proc::run(pkg, &git_dir, "git", &["checkout", pin], &[])?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// `gozpak download`: fill the source cache without building.
// ---------------------------------------------------------------------------

/// How one source was satisfied by [`download`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchState {
    /// Fetched over the network (or `file://`) into the cache.
    Downloaded,
    /// Already in the cache (hash matched / git pin present): no fetch.
    Cached,
    /// A local file or directory next to the recipe (nothing to fetch).
    Local,
}

/// One source handled by [`download`].
#[derive(Debug, Clone)]
pub struct Fetched {
    /// The source as written in the recipe, markers substituted.
    pub source: String,
    /// Where it lives on disk (cache file, git cache clone, local path).
    pub path: PathBuf,
    pub state: FetchState,
    /// The sha256 that was checked, or `None` when nothing was verified
    /// (git sources, local directories/patches, legacy `SKIP` or missing
    /// checksum lines).
    pub sha256: Option<String>,
}

/// Download every source of `recipe` into `cache` without staging or
/// building anything (the shell `gozpak d` / `pkg_source`).
///
/// - Remote files land at the same cache path the build stage reads
///   from and are sha256-verified. TOML recipes must declare a sha256
///   (same rule as the build); legacy recipes are verified against their
///   `checksums` file, and a `SKIP`/missing line downloads unverified
///   (shell parity; a cached copy is then reused as-is).
/// - Local files are checked for existence and verified when a checksum
///   is declared; TOML patches only need to exist.
/// - Git sources must be pinned; the pinned ref is cloned into the
///   git-source cache the build stage reuses (a cache clone without the
///   pin is replaced).
///
/// Errors stop at the first failing source.
pub fn download(recipe: &Recipe, cache: &Path) -> Result<Vec<Fetched>, BuildError> {
    let subst = Subst::from_recipe(&recipe.name, &recipe.version, recipe.epoch);
    let pkg = recipe.name.as_str();
    let legacy = recipe.kind == RecipeKind::Legacy;

    // Legacy `checksums`: one line per non-git source line, in order
    // (`SKIP` = do not verify).
    let mut legacy_sums = recipe.checksums.iter().map(|s| s.trim());
    let mut next_legacy_sum = || -> Option<String> {
        legacy_sums
            .next()
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("SKIP"))
            .map(str::to_lowercase)
    };

    let mut out = Vec::new();
    for src in &recipe.sources {
        match src {
            Source::Files { files } => {
                for f in files {
                    let url = if legacy {
                        subst.apply_shell(&f.url)
                    } else {
                        subst.apply(&f.url)
                    };
                    let declared = if legacy {
                        next_legacy_sum()
                    } else {
                        f.sha256.as_ref().map(|s| s.to_lowercase())
                    };
                    if url.contains("://") {
                        out.push(download_remote(pkg, cache, &url, f.dest.as_deref(), declared, legacy)?);
                    } else {
                        if !legacy && declared.is_none() {
                            return Err(BuildError::MissingSha256 {
                                pkg: pkg.to_string(),
                                url,
                            });
                        }
                        let p = resolve_local_path(recipe, Path::new(&url));
                        if !p.is_file() {
                            return Err(BuildError::MissingLocal {
                                pkg: pkg.to_string(),
                                path: p,
                            });
                        }
                        verify(pkg, &p, declared.as_deref())?;
                        out.push(Fetched {
                            source: url,
                            path: p,
                            state: FetchState::Local,
                            sha256: declared,
                        });
                    }
                }
            }
            Source::Git { repo, pin } => {
                let pin = pin
                    .as_deref()
                    .filter(|p| !p.trim().is_empty())
                    .ok_or(BuildError::UnpinnedGitRef {
                        pkg: pkg.to_string(),
                        repo: repo.clone(),
                    })?;
                let cache_git = cache_path_for(pkg, cache, repo, None);
                let state = if git_has_commit(&cache_git, pin) {
                    FetchState::Cached
                } else {
                    if cache_git.exists() {
                        std::fs::remove_dir_all(&cache_git)?;
                    }
                    let parent = cache_git.parent().unwrap_or(cache);
                    std::fs::create_dir_all(parent)?;
                    let name = cache_git
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| git_checkout_name(repo).to_string());
                    if let Err(e) = clone_pinned(pkg, parent, &name, repo, pin) {
                        // Never leave a half clone for the build to trust.
                        let _ = std::fs::remove_dir_all(&cache_git);
                        return Err(e);
                    }
                    FetchState::Downloaded
                };
                out.push(Fetched {
                    source: format!("{repo}#{pin}"),
                    path: cache_git,
                    state,
                    sha256: None,
                });
            }
            Source::Local { path } => {
                let p = resolve_local_path(recipe, path);
                if !p.exists() {
                    return Err(BuildError::MissingLocal {
                        pkg: pkg.to_string(),
                        path: p,
                    });
                }
                // Legacy local *file* lines own a checksums line (the
                // shell's pkg_checksum_gen skips git sources and
                // directories); TOML patches carry no checksum.
                let declared = if legacy && p.is_file() {
                    next_legacy_sum()
                } else {
                    None
                };
                verify(pkg, &p, declared.as_deref())?;
                out.push(Fetched {
                    source: path.display().to_string(),
                    path: p,
                    state: FetchState::Local,
                    sha256: declared,
                });
            }
        }
    }
    Ok(out)
}

/// One remote file source for [`download`].
fn download_remote(
    pkg: &str,
    cache: &Path,
    url: &str,
    dest_subdir: Option<&str>,
    declared: Option<String>,
    legacy: bool,
) -> Result<Fetched, BuildError> {
    let fetched = |path: PathBuf, downloaded: bool, sha256: Option<String>| Fetched {
        source: url.to_string(),
        path,
        state: if downloaded {
            FetchState::Downloaded
        } else {
            FetchState::Cached
        },
        sha256,
    };
    if !legacy {
        // TOML: exactly the build stage's cache path + sha256 rule.
        let Some(sum) = declared else {
            return Err(BuildError::MissingSha256 {
                pkg: pkg.to_string(),
                url: url.to_string(),
            });
        };
        let dest = cache_path_for(pkg, cache, url, None);
        let downloaded = fetch_to(pkg, &dest, url, &sum)?;
        return Ok(fetched(dest, downloaded, Some(sum)));
    }
    // Legacy: the shell layout honours the optional second `sources`
    // column as a cache subdirectory.
    let dest = cache_path_for(pkg, cache, url, dest_subdir);
    match declared {
        Some(sum) => {
            let downloaded = fetch_to(pkg, &dest, url, &sum)?;
            Ok(fetched(dest, downloaded, Some(sum)))
        }
        None => {
            let downloaded = !dest.is_file();
            if downloaded {
                curl(pkg, &dest, url)?;
            }
            Ok(fetched(dest, downloaded, None))
        }
    }
}

fn resolve_local_path(recipe: &Recipe, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        recipe.dir.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn temp(name: &str) -> PathBuf {
        let pid = std::process::id();
        let d = std::env::temp_dir().join(format!("gozpak-build-{pid}-{name}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A minimal TOML recipe dir with one local file source.
    fn test_recipe(dir: &Path, local_file: &Path, declared: Option<&str>) -> Recipe {
        std::fs::create_dir_all(dir).unwrap();
        let sum_owned = match declared {
            Some(s) => s.to_string(),
            None => sha256::hash_file(local_file).unwrap(),
        };
        let sum = sum_owned.as_str();
        std::fs::write(
            dir.join("recipe.toml"),
            format!(
                "[package]\nname = \"t\"\nversion = \"1.0\"\nrelease = 1\n\n[source]\nurls = [ {{ url = \"{f}\", sha256 = \"{sum}\" }} ]\n",
                f = local_file.display()
            ),
        )
        .unwrap();
        Recipe::load(dir).unwrap()
    }

    fn make_tarball(dir: &Path, name: &str) -> PathBuf {
        // tar -czf <out> -C <dir> top — one top-level dir, so
        // --strip-components=1 is well-defined.
        let out = dir.join(name);
        Command::new("tar")
            .args([
                "-czf",
                &out.to_string_lossy(),
                "-C",
                &dir.to_string_lossy(),
                "top",
            ])
            .status()
            .unwrap()
            .success()
            .then(|| out)
            .expect("make tarball")
    }

    #[test]
    fn sha256_mismatch_rejects() {
        let t = temp("sha-mismatch");
        let file = t.join("data.txt");
        std::fs::write(&file, b"hello\n").unwrap();
        let dir = t.join("recipe");
        let recipe = test_recipe(&dir, &file, Some("0000000000000000000000000000000000000000000000000000000000000000"));
        let work = Work::create(&t, "p").unwrap();
        match stage(&recipe, &work, &t.join("cache")).unwrap_err() {
            BuildError::Sha256Mismatch { expected, got, .. } => {
                assert!(expected.starts_with("0000"));
                assert_eq!(got, sha256::hash_hex(b"hello\n"));
            }
            other => panic!("expected Sha256Mismatch, got {other:?}"),
        }
    }

    #[test]
    fn missing_sha256_rejects_toml_file_source() {
        let t = temp("sha-missing");
        let file = t.join("data.txt");
        std::fs::write(&file, b"hello\n").unwrap();
        let dir = t.join("recipe");
        // No sha256 in the entry: build the recipe by hand.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("recipe.toml"),
            format!(
                "[package]\nname = \"t\"\nversion = \"1.0\"\nrelease = 1\n\n[source]\nurls = [ {{ url = \"{f}\" }} ]\n",
                f = file.display()
            ),
        )
        .unwrap();
        // M1 only *warns* about the missing checksum (read-only world);
        // M2a's builder enforces it.
        let recipe = Recipe::load(&dir).unwrap();
        let work = Work::create(&t, "p").unwrap();
        match stage(&recipe, &work, &t.join("cache")).unwrap_err() {
            BuildError::MissingSha256 { .. } => {}
            other => panic!("expected MissingSha256, got {other:?}"),
        }
    }

    #[test]
    fn tarball_extracts_with_top_dir_stripped() {
        let t = temp("extract");
        let src_dir = t.join("s");
        std::fs::create_dir_all(src_dir.join("top/sub")).unwrap();
        std::fs::write(src_dir.join("top/file.txt"), b"content\n").unwrap();
        let tb = make_tarball(&src_dir, "data.tar.gz");
        let dir = t.join("recipe");
        let recipe = test_recipe(&dir, &tb, None);
        let work = Work::create(&t, "p").unwrap();
        let srcdir = stage(&recipe, &work, &t.join("cache")).unwrap();
        assert!(srcdir.join("file.txt").is_file(), "top-level dir stripped");
    }

    #[test]
    fn tarball_top_dir_kept_when_strip_topdir_false() {
        let t = temp("extract-keep");
        let src_dir = t.join("s");
        std::fs::create_dir_all(src_dir.join("top/sub")).unwrap();
        std::fs::write(src_dir.join("top/file.txt"), b"content\n").unwrap();
        let tb = make_tarball(&src_dir, "data.tar.gz");
        let dir = t.join("recipe");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("recipe.toml"),
            format!(
                "[package]\nname = \"t\"\nversion = \"1.0\"\nrelease = 1\n\n[source]\nurls = [ {{ url = \"{f}\", sha256 = \"{s}\", strip_topdir = false }} ]\n",
                f = tb.display(),
                s = sha256::hash_file(&tb).unwrap()
            ),
        )
        .unwrap();
        let recipe = Recipe::load(&dir).unwrap();
        let work = Work::create(&t, "p").unwrap();
        let srcdir = stage(&recipe, &work, &t.join("cache")).unwrap();
        assert!(
            srcdir.join("top/file.txt").is_file(),
            "top-level dir kept when strip_topdir = false"
        );
        assert!(
            !srcdir.join("file.txt").exists(),
            "contents must NOT be flattened into the source dir"
        );
    }

    #[test]
    fn non_archive_file_source_lands_in_extract() {
        let t = temp("plain-file");
        let file = t.join("tool.bin");
        std::fs::write(&file, b"\x7fELF-fake-binary").unwrap();
        let dir = t.join("recipe");
        let recipe = test_recipe(&dir, &file, None);
        let work = Work::create(&t, "p").unwrap();
        let srcdir = stage(&recipe, &work, &t.join("cache")).unwrap();
        let staged = srcdir.join("tool.bin");
        assert!(staged.is_file(), "plain file kept as-is in the source dir");
        assert_eq!(
            std::fs::read(&staged).unwrap(),
            b"\x7fELF-fake-binary"
        );
    }

    #[test]
    fn missing_local_source_is_error() {
        let t = temp("missing-local");
        let dir = t.join("recipe");
        let recipe = test_recipe(&dir, &t.join("nope.tar.gz"), Some("0000000000000000000000000000000000000000000000000000000000000000"));
        let work = Work::create(&t, "p").unwrap();
        match stage(&recipe, &work, &t.join("cache")) {
            Err(BuildError::MissingLocal { path, .. }) => {
                assert_eq!(path, t.join("nope.tar.gz"));
            }
            other => panic!("expected MissingLocal, got {other:?}"),
        }
    }

    #[test]
    fn patches_apply_in_order() {
        let t = temp("patched");
        let src_dir = t.join("s");
        std::fs::create_dir_all(src_dir.join("top")).unwrap();
        std::fs::write(src_dir.join("top/file.txt"), b"line one\nline two\n").unwrap();
        let tb = make_tarball(&src_dir, "data.tar.gz");

        let dir = t.join("recipe");
        std::fs::create_dir_all(dir.join("patches")).unwrap();
        std::fs::write(
            dir.join("patches/fix.patch"),
            "--- a/file.txt\n+++ b/file.txt\n@@ -1,2 +1,2 @@\n line one\n-line two\n+line two patched\n",
        )
        .unwrap();
        let sum = sha256::hash_file(&tb).unwrap();
        std::fs::write(
            dir.join("recipe.toml"),
            format!(
                "[package]\nname = \"t\"\nversion = \"1.0\"\nrelease = 1\n\n[source]\nurls = [ {{ url = \"{f}\", sha256 = \"{sum}\" }} ]\npatches = [\"patches/fix.patch\"]\n",
                f = tb.display()
            ),
        )
        .unwrap();
        let recipe = Recipe::load(&dir).unwrap();
        let work = Work::create(&t, "p").unwrap();
        let srcdir = stage(&recipe, &work, &t.join("cache")).unwrap();
        let patched = std::fs::read_to_string(srcdir.join("file.txt")).unwrap();
        assert_eq!(patched, "line one\nline two patched\n");
    }

    /// Legacy `checksums` lines map to local *file* sources only (shell
    /// `pkg_checksum_gen` skips directories and git lines).
    #[test]
    fn download_legacy_checksums_skip_directories() {
        let t = temp("dl-legacy-map");
        let dir = t.join("pkg");
        std::fs::create_dir_all(dir.join("files")).unwrap();
        std::fs::write(dir.join("a.txt"), b"a\n").unwrap();
        std::fs::write(dir.join("version"), "1 1\n").unwrap();
        std::fs::write(dir.join("sources"), "files\na.txt\n").unwrap();
        std::fs::write(dir.join("checksums"), format!("{}\n", sha256::hash_hex(b"a\n"))).unwrap();
        let recipe = Recipe::load(&dir).unwrap();
        let got = download(&recipe, &t.join("cache")).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].sha256, None, "directory: no checksum line");
        assert_eq!(got[1].sha256.as_deref(), Some(sha256::hash_hex(b"a\n").as_str()));
        assert!(got.iter().all(|f| f.state == FetchState::Local));

        // A wrong line for the file is caught.
        std::fs::write(dir.join("checksums"), format!("{}\n", "f".repeat(64))).unwrap();
        let recipe = Recipe::load(&dir).unwrap();
        assert!(matches!(
            download(&recipe, &t.join("cache")),
            Err(BuildError::Sha256Mismatch { .. })
        ));
    }

    #[test]
    fn unpinned_git_ref_rejected_at_load() {
        let t = temp("git-unpinned");
        let dir = t.join("recipe");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("recipe.toml"),
            "[package]\nname = \"g\"\nversion = \"1\"\nrelease = 1\n\n[source]\ngit = \"git+https://example.com/o/r#main\"\n",
        )
        .unwrap();
        // The M1 validator already rejects branch-like refs; the builder
        // adds a second guard for legacy unpinned git+ lines.
        match Recipe::load(&dir) {
            Err(e) => assert!(e.to_string().contains("pin"), "{e}"),
            Ok(_) => panic!("unpinned git ref must not load"),
        }
    }
}
