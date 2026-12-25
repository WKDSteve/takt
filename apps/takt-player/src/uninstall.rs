// SPDX-License-Identifier: GPL-3.0-or-later
//! `takt-player --uninstall`: the program removes the install it is part of, in its own process.
//!
//! This is what the entry in Settings > Apps runs. The work is `appkit-uninstall`'s (a crate of
//! the kit the author's other apps share, MIT): it takes away what `--install`
//! ([`crate::install`]) made: the Start menu entry and the desktop shortcut when they lead into
//! this install, the files of a release, and last the entry in Settings > Apps. It asks first, in a window; no shell and no other process
//! is started. The program cannot delete its own file and moves it to the folder for temporary
//! files instead.
//!
//! Here is only what is takt's own: [`PRODUCT`], and the script an earlier install left.

use appkit_uninstall::Step;
pub use appkit_uninstall::{Product, run};

/// takt: the player; it has no start with Windows.
pub const PRODUCT: Product = Product {
    name: "takt",
    program: "takt-player.exe",
    program_dir: "",
    link: "Takt.lnk",
    programs: &["takt-player.exe"],
    files: &[
        "takt-player.exe",
        "LICENSE",
        "README.md",
        "VERSION",
        // Next to the program in an install from the checkout (`--install --with-libmpv`).
        "libmpv-2.dll",
    ],
    folders: &[],
    run_value: None,
    env: "TAKT",
    close: "close its window",
    kept: "your media files",
    first: Some(old_script),
};

/// The `uninstall.ps1` of an earlier install, when its text is one an install had.
#[allow(clippy::unnecessary_wraps, reason = "the kit's form of a step")]
fn old_script(step: &mut Step<'_>) -> Result<(), String> {
    let outcome = crate::old_script::remove(step.install());
    for file in outcome.removed {
        step.removed(file);
    }
    for line in outcome.kept {
        step.kept(line);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::PRODUCT;

    #[test]
    fn the_product_fits_together() {
        assert_eq!(PRODUCT.check(), Ok(()));
    }
}
