// SPDX-License-Identifier: GPL-3.0-or-later
//! What `takt-player --install` asks Windows itself: where the folders of the user are, and
//! whether the process runs with the rights of an administrator.
//!
//! Everything an install writes is `appkit-install`'s. These two questions `appkit-uninstall`
//! asks the same way, but keeps for itself; they are declared here instead of pulling in a crate.
#![allow(unsafe_code)]

use std::path::PathBuf;

/// `KNOWNFOLDERID`, the layout of a `GUID`.
#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

/// `FOLDERID_LocalAppData`.
const LOCAL_APP_DATA: Guid = Guid {
    data1: 0xf1b3_2785,
    data2: 0x6fba,
    data3: 0x4fcf,
    data4: [0x9d, 0x55, 0x7b, 0x8e, 0x7f, 0x15, 0x70, 0x91],
};
/// `FOLDERID_Programs`.
const PROGRAMS: Guid = Guid {
    data1: 0xa77f_5d77,
    data2: 0x2e2b,
    data3: 0x44c3,
    data4: [0xa6, 0xa2, 0xab, 0xa6, 0x01, 0x05, 0x4a, 0x51],
};
/// `FOLDERID_Desktop`.
const DESKTOP: Guid = Guid {
    data1: 0xb4bf_cc3a,
    data2: 0xdb2c,
    data3: 0x424c,
    data4: [0xb0, 0x29, 0x7f, 0xe9, 0x9a, 0x87, 0xc6, 0x41],
};

#[link(name = "shell32")]
unsafe extern "system" {
    fn SHGetKnownFolderPath(
        id: *const Guid,
        flags: u32,
        token: *mut core::ffi::c_void,
        path: *mut *mut u16,
    ) -> i32;
    fn IsUserAnAdmin() -> i32;
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoTaskMemFree(memory: *mut core::ffi::c_void);
}

/// A folder of the current user.
#[derive(Clone, Copy, Debug)]
pub enum Folder {
    /// `%LOCALAPPDATA%`.
    LocalAppData,
    /// Where the Start menu keeps its programs.
    Programs,
    /// The desktop (which a synced profile moves).
    Desktop,
}

/// Where `folder` is for the current user; `None` when the account has none (a service account).
pub fn folder(folder: Folder) -> Option<PathBuf> {
    let id = match folder {
        Folder::LocalAppData => LOCAL_APP_DATA,
        Folder::Programs => PROGRAMS,
        Folder::Desktop => DESKTOP,
    };
    let mut path: *mut u16 = core::ptr::null_mut();
    // SAFETY: `id` and `path` live across the call; a null token means the current user.
    let found =
        unsafe { SHGetKnownFolderPath(&raw const id, 0, core::ptr::null_mut(), &raw mut path) };
    let text = (found == 0 && !path.is_null()).then(|| {
        let mut len = 0;
        // SAFETY: on success `path` is a text of UTF-16 units that ends with a NUL; it is read no
        // further than that, and it is freed only below.
        let units = unsafe {
            while *path.add(len) != 0 {
                len += 1;
            }
            core::slice::from_raw_parts(path, len)
        };
        PathBuf::from(String::from_utf16_lossy(units))
    });
    // SAFETY: the text is the caller's to free, exactly once; null (after a failure) is allowed.
    unsafe { CoTaskMemFree(path.cast()) };
    text
}

/// Whether this process runs with the rights of an administrator.
pub fn elevated() -> bool {
    // SAFETY: IsUserAnAdmin takes nothing and only reads the token of the process.
    unsafe { IsUserAnAdmin() != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folders_are_the_ones_of_this_user() {
        let local = folder(Folder::LocalAppData).unwrap();
        assert!(local.is_dir(), "{}", local.display());
        let programs = folder(Folder::Programs).unwrap();
        assert!(
            programs.ends_with("Start Menu/Programs"),
            "{}",
            programs.display()
        );
        let desktop = folder(Folder::Desktop).unwrap();
        assert!(desktop.is_absolute() && desktop != programs && desktop != local);
        let _ = elevated();
    }
}
