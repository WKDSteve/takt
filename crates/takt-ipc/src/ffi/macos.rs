// SPDX-License-Identifier: Apache-2.0 OR MIT
//! macOS: what a helper gives up before it reads its first foreign byte.
//!
//! One layer: the sandbox profile for pure computation, which the process applies to itself. It
//! refuses opening a file by path, sockets, starting programs and processes; the tests of this
//! crate try each of these. Whether it refuses looking up a service of the system no test here
//! tries. Descriptors that are open already stay usable: that is how the helper keeps its pipes,
//! its ring and the file it was handed. The profile binds the process with all its threads and
//! cannot be taken off again.
//!
//! Apple marks `sandbox_init` as deprecated in favour of the App Sandbox, which needs a signed
//! program with entitlements and binds a program from its start, not from a point it chooses.
#![allow(unsafe_code)]

use std::ffi::{CStr, c_char, c_int};

use crate::message::Confinement;

/// `SANDBOX_NAMED`: the profile is one of the names the system knows, not a text of its own.
const SANDBOX_NAMED: u64 = 1;
/// The value of `kSBXProfilePureComputation`.
const PURE_COMPUTATION: &CStr = c"pure-computation";

// `sandbox.h`, in the C library every program is linked with.
unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, error: *mut *mut c_char) -> c_int;
    fn sandbox_free_error(error: *mut c_char);
}

/// Gives up what a helper does not need: what holds, and why nothing does when the system refused.
pub(crate) fn confine() -> (Confinement, Option<String>) {
    match apply(PURE_COMPUTATION) {
        Ok(()) => (Confinement::SANDBOX_PROFILE, None),
        Err(why) => (Confinement::NONE, Some(why)),
    }
}

/// Puts this process under the profile the system knows as `profile`; the error is its text.
fn apply(profile: &CStr) -> Result<(), String> {
    let mut error: *mut c_char = std::ptr::null_mut();
    // SAFETY: the profile is a string that ends with a zero and lives across the call; `error`
    // is a place the call may write one pointer to.
    let done = unsafe { sandbox_init(profile.as_ptr(), SANDBOX_NAMED, &raw mut error) };
    let refused = std::io::Error::last_os_error();
    let mut text = String::new();
    if !error.is_null() {
        // SAFETY: the call above wrote a string that ends with a zero; it is freed below, after
        // this copy of it.
        text = unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: the call above made this text and leaves it to its caller, who frees it once.
        unsafe { sandbox_free_error(error) };
    }
    if done == 0 {
        Ok(())
    } else if text.trim().is_empty() {
        Err(format!("sandbox_init: {refused}"))
    } else {
        Err(format!("sandbox_init: {}", text.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A name the system does not know: the call fails and puts the test under no profile.
    #[test]
    fn a_profile_the_system_refuses_is_an_error_with_its_text() {
        let why = apply(c"takt-no-such-profile").unwrap_err();
        println!("{why}");
        assert!(why.len() > "sandbox_init: ".len(), "{why}");
        assert!(
            std::fs::read_dir("/").is_ok(),
            "the test itself is confined"
        );
    }
}
