// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The `unsafe` of this crate, all of it: the calls of the operating system (an anonymous mapping, a
//! handle a child inherits, a job that ends the child with its parent) and the raw access to memory
//! another process writes at the same time. Everything outside this module is safe code on top of
//! [`Region`] and [`SharedMemory`].

pub(crate) mod region;
pub(crate) mod shm;

#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(unix)]
pub(crate) mod unix;
#[cfg(windows)]
pub(crate) mod windows;

pub use region::Region;
pub(crate) use shm::SharedMemory;

/// Gives up what a helper does not need, as far as this system has a way, and says what holds.
/// Called by a helper that has one thread, before it reads anything foreign.
///
/// An error means that the helper could not give up what it was started to give up (Windows: the
/// token it borrowed): it must not go on. A layer this system or kernel does not have is no
/// error; it is missing from what the helper says.
pub(crate) fn confine() -> std::io::Result<(crate::message::Confinement, Option<String>)> {
    #[cfg(target_os = "linux")]
    {
        Ok((linux::confine(), None))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(macos::confine())
    }
    #[cfg(windows)]
    {
        use crate::message::Confinement;

        let held = windows::confine()?;
        let mut layers = Confinement::LOW_INTEGRITY;
        if held.restricted_token {
            layers = layers.with(Confinement::RESTRICTED_TOKEN);
        }
        if held.job_ui {
            layers = layers.with(Confinement::JOB_UI);
        }
        Ok((layers, None))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Ok((crate::message::Confinement::NONE, None))
    }
}
