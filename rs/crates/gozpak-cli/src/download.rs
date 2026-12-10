//! `d`/`download` — fetch a recipe's sources into the source cache
//! without building (the shell `gozpak d` / `pkg_source`).
//!
//! The fetching itself is [`gozpak_build::download`], the same code the
//! build stage uses (cache layout, `curl`, sha256 verification, the
//! git-source cache), so a later `gozpak build` finds everything cached.
//!
//! Scope: recipe sources only. Binary packages from remote repositories
//! are `gozpak fetch` (`f`), which already downloads `.gpkg`s into the
//! bin cache verified against the signed index; `download` does not
//! duplicate it. Like the shell, only the named packages are handled
//! (no dependency resolution).
//!
//! Output: progress on stderr (`->` lines); stdout gets one
//! sha256sum-style `<sha256>  <path>` line per verified file, so
//! `gozpak d pkg | sha256sum -c` re-checks the cache. Git checkouts,
//! patches and unverified legacy sources are logged on stderr only.

use std::path::PathBuf;

use gozpak_build::FetchState;
use gozpak_core::paths;
use gozpak_recipe::{Recipe, RecipeKind};

use crate::cmd::pwd_fallback;
use crate::log::{die, log_line, war};
use crate::Ctx;

/// `d`/`download` — see the module docs. With no names, the current
/// directory is the recipe (shell parity, like `checksum`/`build`).
pub fn download(ctx: &Ctx, names: &[String]) -> i32 {
    let (queries, extra_base) = pwd_fallback(names);
    let mut bases: Vec<PathBuf> = Vec::new();
    if let Some(p) = extra_base {
        bases.push(p);
    }
    bases.extend(ctx.recipe_paths.iter().cloned());

    let cache = paths::source_cache_dir();
    for q in &queries {
        let dir = match Recipe::find(q, &bases) {
            Some(d) => d,
            None => die(
                q,
                "not found (no recipe in GOZPAK_PATH; binary packages: 'gozpak fetch')",
            ),
        };
        let recipe = match Recipe::load(&dir) {
            Ok(r) => r,
            Err(e) => die(q, &format!("invalid recipe: {e}")),
        };
        if recipe.kind == RecipeKind::Legacy {
            log_line(&recipe.name, "using legacy recipe format (recipe.toml is preferred)");
        }
        for w in &recipe.warnings {
            war(&recipe.name, w);
        }

        if recipe.sources.is_empty() {
            log_line(&recipe.name, "no sources");
            continue;
        }
        log_line(&recipe.name, "Reading sources");
        let fetched = match gozpak_build::download(&recipe, &cache) {
            Ok(f) => f,
            Err(e) => die(&recipe.name, &e.to_string()),
        };
        for f in &fetched {
            let what = match f.state {
                FetchState::Downloaded => "downloaded",
                FetchState::Cached => "cached",
                FetchState::Local => "local",
            };
            log_line(&recipe.name, &format!("{what} {} -> {}", f.source, f.path.display()));
            match &f.sha256 {
                Some(sum) => println!("{sum}  {}", f.path.display()),
                None if recipe.kind == RecipeKind::Legacy
                    && f.state != FetchState::Local
                    && f.path.is_file() =>
                {
                    war(
                        &recipe.name,
                        &format!("{} not verified (no checksum / SKIP)", f.source),
                    );
                }
                None => {}
            }
        }
    }
    0
}
