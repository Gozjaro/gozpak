//! `gozpak alternatives` (a) — shell `pkg_alternatives`/`pkg_swap` —
//! plus the install-side conversion of file conflicts into choices
//! (shell `pkg_conflicts`). The logic lives in
//! [`gozpak_install::alternatives`].
//!
//! ```text
//! gozpak a                   list choices: "<pkg> </path>" per line (stdout)
//! gozpak a <pkg> <path>      make <pkg>'s copy of <path> the live file
//! gozpak a -                 the same for each "<pkg> <path>" line on stdin
//! ```

use std::io::BufRead;

use gozpak_install::alternatives::{self as alt, AltError, Owners};
use gozpak_install::Staged;

use crate::log::{die, log_line};
use crate::Ctx;

/// Dispatch entry for `alternatives`.
pub fn run(ctx: &Ctx, names: &[String]) -> i32 {
    match names {
        [] => {
            for (pkg, path) in alt::list(&ctx.root) {
                println!("{pkg} {path}");
            }
            0
        }
        [dash] if dash == "-" => {
            for line in std::io::stdin().lock().lines() {
                let line = line.unwrap_or_else(|e| die("alternatives", &e.to_string()));
                let mut words = line.split_whitespace();
                let Some(pkg) = words.next() else { continue };
                let path = words.next().unwrap_or("");
                swap_one(ctx, pkg, path);
            }
            0
        }
        [pkg] => {
            swap_one(ctx, pkg, "");
            0
        }
        [pkg, path] => {
            swap_one(ctx, pkg, path);
            0
        }
        _ => die(
            "alternatives",
            "usage: gozpak alternatives [<pkg> <path> | -]",
        ),
    }
}

fn swap_one(ctx: &Ctx, pkg: &str, path: &str) {
    if !alt::valid_pkg_arg(pkg) {
        die("", &format!("Invalid argument: '!*[ ]/\\n' ({pkg})"));
    }
    if path.is_empty() {
        die("", &AltError::NoSuchAlternative { pkg: pkg.into(), path: "null".into() }.to_string());
    }
    match alt::swap(&ctx.db, &ctx.root, pkg, path) {
        Ok(s) => match s.from {
            Some(from) if from != pkg => {
                log_line("", &format!("Swapped '{path}' from '{from}' to '{pkg}'"))
            }
            _ => log_line("", &format!("Swapped '{path}' to '{pkg}'")),
        },
        Err(e) => die("", &e.to_string()),
    }
}

/// Install side, between verify and copy: move every staged file that
/// another installed package (or an earlier package of this
/// transaction) owns into the package's choices entries and rewrite its
/// manifest file list. `GOZPAK_CHOICE=0` turns this off: a conflict
/// then aborts the install before anything is written.
pub fn convert_staged(ctx: &Ctx, staged: &mut [Staged]) {
    let allow = std::env::var("GOZPAK_CHOICE").map_or(true, |v| v != "0");
    let mut owners = Owners::from_db(&ctx.db);
    // Packages of this transaction replace their installed versions: a
    // file the new version no longer ships is not owned any more, so a
    // file moving from one upgraded package to another stays live.
    for s in staged.iter() {
        let files = s.manifest.manifest.files.iter().map(String::as_str);
        owners.release_dropped(&s.manifest.package.name, files);
    }
    for s in staged.iter_mut() {
        let name = s.manifest.package.name.clone();
        let rootfs = s.dir.join("rootfs");
        match alt::convert_conflicts(
            &ctx.root,
            &name,
            &rootfs,
            &mut s.manifest.manifest.files,
            &mut owners,
            allow,
        ) {
            Ok(found) if !found.is_empty() => {
                for (path, owner) in &found {
                    log_line(&name, &format!("Found conflict /{path} (owned by {owner})"));
                }
                log_line(&name, "Converted all conflicts to choices (gozpak a)");
            }
            Ok(_) => {}
            Err(e) => die(&name, &e.to_string()),
        }
    }
}
