//! `r`/`remove` — remove installed packages (shell `pkg_remove`).
//!
//! Flow for `gozpak remove a b ...`:
//!
//! 1. no names → the basename of the current directory (shell parity);
//!    names are validated (no `/`, globs, spaces) and must be installed;
//! 2. order the set dependents-first ([`removal_order`]);
//! 3. unless `GOZPAK_FORCE=1`: refuse when any package outside the set
//!    still depends on a package in it — checked for the whole set
//!    before anything is touched;
//! 4. per package: `pre-remove` hook, files ([`remove_files`]), DB
//!    record ([`forget_install`]);
//! 5. the removed packages' recorded registry post-hooks, deduplicated.

use std::collections::BTreeSet;

use gozpak_install::remove::{
    dependents, recorded_hooks, remove_files, removal_order, run_pre_remove, PreRemove,
};
use gozpak_install::{forget_install, run_hooks, HookOutcome};

use crate::log::{die, log_line, war};
use crate::Ctx;

/// Characters the shell refuses in package arguments (`!*[ ]/\n`).
fn invalid_name(name: &str) -> bool {
    name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['!', '*', '[', ']', ' ', '/', '\n'])
}

/// `GOZPAK_FORCE=1` skips the dependents check (shell parity).
fn force() -> bool {
    std::env::var("GOZPAK_FORCE").map(|v| v == "1").unwrap_or(false)
}

pub fn remove(ctx: &Ctx, names: &[String]) -> i32 {
    let names: Vec<String> = if names.is_empty() {
        let cwd = std::env::current_dir().unwrap_or_default();
        match cwd.file_name() {
            Some(n) => vec![n.to_string_lossy().into_owned()],
            None => die("remove", "no package given"),
        }
    } else {
        names.to_vec()
    };

    for n in &names {
        if invalid_name(n) {
            die("", &format!("Invalid argument: '!*[ ]/\\n' ('{n}')"));
        }
        if !ctx.db.is_installed(n) {
            die("", &format!("'{n}' not installed"));
        }
    }

    let db = &ctx.db;
    let order = removal_order(db, &names);

    if !force() {
        let set: BTreeSet<String> = order.iter().cloned().collect();
        for n in &order {
            log_line(n, "Checking if package removable");
            let deps = dependents(db, n, &set);
            if !deps.is_empty() {
                die(n, &format!("Not removable, has dependents ({})", deps.join(" ")));
            }
        }
    }

    let mut hooks = BTreeSet::new();
    for n in &order {
        match run_pre_remove(&ctx.root, db, n) {
            PreRemove::None => {}
            PreRemove::Ran => log_line(n, "Ran pre-remove hook"),
            PreRemove::NotExecutable => war(n, "skipping pre-remove hook: not executable"),
            PreRemove::Failed(status) => die(n, &format!("pre-remove hook failed ({status})")),
        }
        hooks.extend(recorded_hooks(db, n));

        log_line(n, "Removing package");
        let report = remove_files(&ctx.root, db, n)
            .unwrap_or_else(|e| die(n, &format!("remove failed: {e}")));
        for f in &report.kept_modified {
            log_line(n, &format!("Skipping /{f} (modified)"));
        }
        for f in &report.kept_shared {
            log_line(n, &format!("Keeping /{f} (owned by another package)"));
        }
        for f in &report.refused {
            war(n, &format!("refusing unsafe manifest entry '{f}'"));
        }
        forget_install(db, n).unwrap_or_else(|e| die(n, &format!("db: {e}")));
        log_line(n, "Removed successfully");
    }

    let hooks: Vec<_> = hooks.into_iter().collect();
    for outcome in run_hooks(&ctx.root, &hooks) {
        match outcome {
            HookOutcome::Ran { command } => log_line("hook", &format!("ran {command}")),
            HookOutcome::Skipped { name, reason } => war("hook", &format!("{name} skipped ({reason})")),
            HookOutcome::Failed { command, status } => {
                war("hook", &format!("{command} failed ({status})"))
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::invalid_name;

    #[test]
    fn invalid_names_rejected() {
        for bad in ["", ".", "..", "a/b", "a*", "a b", "x[1]", "!x"] {
            assert!(invalid_name(bad), "{bad:?}");
        }
        for good in ["zlib", "gtk+3", "python3.12", "lib-foo_bar"] {
            assert!(!invalid_name(good), "{good:?}");
        }
    }
}
