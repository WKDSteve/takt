// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The messages every helper speaks, whatever it does: who it is, how far it is, what went wrong,
//! stop, goodbye. What a helper does beyond that is its own protocol, in frames of a kind from
//! [`kind::APP`] on.

use crate::error::{ProtocolError, tame};
use crate::wire::{Reader, put_text, put_u16, put_u32, put_u64};

/// The version of the frame format and of the messages in this module. A change that an older peer
/// would misread raises it; both sides refuse another version in the handshake.
pub const PROTOCOL_VERSION: u16 = 1;

/// First field of a [`Hello`]: `TAKT`, so a program that merely writes to its stdout is told apart
/// in the first frame.
pub const MAGIC: u32 = u32::from_le_bytes(*b"TAKT");

/// Longest text of a [`Fault`], in bytes.
pub const MAX_FAULT_TEXT: usize = 1024;

/// The kinds of frames.
pub mod kind {
    /// [`super::Hello`], the first frame of each side.
    pub const HELLO: u16 = 1;
    /// [`super::Progress`], helper to parent.
    pub const PROGRESS: u16 = 2;
    /// [`super::Fault`], helper to parent.
    pub const FAULT: u16 = 3;
    /// Parent to helper, no payload: give up the request with this `seq`.
    pub const CANCEL: u16 = 4;
    /// Parent to helper, no payload: end now. The helper answers with the same and exits.
    pub const BYE: u16 = 5;
    /// [`super::Confinement`], helper to parent, right after its hello and only when the parent
    /// asked for it ([`crate::process::Limits::sandbox`]). A [`FAULT`] may come between the two:
    /// the reason why less holds than was asked for.
    pub const CONFINED: u16 = 6;
    /// First kind an application protocol may use.
    pub const APP: u16 = 0x0100;
}

/// Which helper this is: four ASCII bytes and a version of its own protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppId {
    /// The name, e.g. `*b"DMUX"`.
    pub name: [u8; 4],
    /// The version of the application protocol. Both sides must agree.
    pub version: u16,
}

/// The handshake: each side sends one as its first frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hello {
    /// [`PROTOCOL_VERSION`] of the sender.
    pub protocol: u16,
    /// The application the sender speaks.
    pub app: AppId,
}

impl Hello {
    /// The hello of this build for `app`.
    #[must_use]
    pub const fn ours(app: AppId) -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            app,
        }
    }

    /// The payload of the frame.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12);
        put_u32(&mut out, MAGIC);
        put_u16(&mut out, self.protocol);
        out.extend_from_slice(&self.app.name);
        put_u16(&mut out, self.app.version);
        out
    }

    /// Reads the payload of a frame of kind [`kind::HELLO`].
    ///
    /// # Errors
    /// [`ProtocolError::WrongPeer`] for another magic number, otherwise what the fields say.
    pub fn parse(payload: &[u8]) -> Result<Self, ProtocolError> {
        let mut r = Reader::new(payload);
        if r.u32()? != MAGIC {
            return Err(ProtocolError::WrongPeer);
        }
        let protocol = r.u16()?;
        let name = <[u8; 4]>::try_from(r.bytes(4)?).map_err(|_| ProtocolError::Truncated)?;
        let version = r.u16()?;
        r.finish()?;
        Ok(Self {
            protocol,
            app: AppId { name, version },
        })
    }

    /// Checks the other side's hello against what this side expects.
    ///
    /// # Errors
    /// [`ProtocolError::Version`] for another protocol or application version,
    /// [`ProtocolError::WrongPeer`] for another application.
    pub fn accept(&self, expected: AppId) -> Result<(), ProtocolError> {
        if self.protocol != PROTOCOL_VERSION {
            return Err(ProtocolError::Version {
                theirs: self.protocol,
                ours: PROTOCOL_VERSION,
            });
        }
        if self.app.name != expected.name {
            return Err(ProtocolError::WrongPeer);
        }
        if self.app.version != expected.version {
            return Err(ProtocolError::Version {
                theirs: self.app.version,
                ours: expected.version,
            });
        }
        Ok(())
    }
}

/// What the operating system holds a helper to since it confined itself: a set of layers. A
/// helper reports it once, so that a layer that is missing (an older kernel, a container, a
/// system this crate has no way for) is never missing silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Confinement(u32);

impl Confinement {
    /// Nothing holds.
    pub const NONE: Self = Self(0);
    /// Linux: nothing the process starts can gain rights (`no_new_privs`).
    pub const NO_NEW_PRIVS: Self = Self(1);
    /// Linux: a Landlock domain without rules. No path can be opened, created, removed or
    /// executed; with a newer kernel no TCP socket, no signal and no abstract socket leaves it.
    pub const LANDLOCK: Self = Self(1 << 1);
    /// Linux: a seccomp filter refuses opening by path, sockets, starting programs and
    /// processes, reading other processes and more.
    pub const SECCOMP: Self = Self(1 << 2);
    /// Windows: the token of the process is a restricted one and the thread gave up the token it
    /// borrowed for its start. Nothing that is opened by a name opens: no file, no key of the
    /// registry, no named object.
    pub const RESTRICTED_TOKEN: Self = Self(1 << 3);
    /// Windows: the integrity level of the process is low. Nothing of the user is written to.
    pub const LOW_INTEGRITY: Self = Self(1 << 4);
    /// Windows: the job of the process keeps it from the clipboard, the desktop, the handles of
    /// other processes' windows, the global atoms and the settings of the system.
    pub const JOB_UI: Self = Self(1 << 5);
    /// macOS: the sandbox profile for pure computation. No path can be opened, created, removed
    /// or executed, no socket made, no process started.
    pub const SANDBOX_PROFILE: Self = Self(1 << 6);
    /// Every layer this build knows a name for.
    const KNOWN: u32 = 0b111_1111;

    /// These layers and those of `other`.
    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether every layer of `other` holds.
    #[must_use]
    pub const fn has(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether everything holds that this crate knows how to ask for on this system. Never true
    /// where it has no way (a Unix that is neither Linux nor macOS).
    #[must_use]
    pub const fn is_whole(self) -> bool {
        if cfg!(target_os = "linux") {
            self.has(Self::NO_NEW_PRIVS) && self.has(Self::LANDLOCK) && self.has(Self::SECCOMP)
        } else if cfg!(windows) {
            self.has(Self::RESTRICTED_TOKEN)
                && self.has(Self::LOW_INTEGRITY)
                && self.has(Self::JOB_UI)
        } else if cfg!(target_os = "macos") {
            self.has(Self::SANDBOX_PROFILE)
        } else {
            false
        }
    }

    /// Whether no layer holds.
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == 0
    }

    /// The payload of the frame.
    #[must_use]
    pub fn encode(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4);
        put_u32(&mut out, self.0);
        out
    }

    /// Reads the payload of a frame of kind [`kind::CONFINED`].
    ///
    /// # Errors
    /// What the fields say; a layer this build has no name for is [`ProtocolError::Invalid`].
    pub fn parse(payload: &[u8]) -> Result<Self, ProtocolError> {
        let mut r = Reader::new(payload);
        let bits = r.u32()?;
        r.finish()?;
        if bits & !Self::KNOWN != 0 {
            return Err(ProtocolError::Invalid("confinement"));
        }
        Ok(Self(bits))
    }
}

impl std::fmt::Display for Confinement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_none() {
            return f.write_str("not confined");
        }
        let names = [
            (Self::NO_NEW_PRIVS, "no_new_privs"),
            (Self::LANDLOCK, "landlock"),
            (Self::SECCOMP, "seccomp"),
            (Self::RESTRICTED_TOKEN, "restricted_token"),
            (Self::LOW_INTEGRITY, "low_integrity"),
            (Self::JOB_UI, "job_ui"),
            (Self::SANDBOX_PROFILE, "sandbox_profile"),
        ];
        let mut first = true;
        for (layer, name) in names {
            if self.has(layer) {
                if !first {
                    f.write_str(", ")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        Ok(())
    }
}

/// How far a long request is. `total` is 0 while the helper does not know it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Units done (bytes, frames: the application says which).
    pub done: u64,
    /// Units in all, 0 for unknown.
    pub total: u64,
}

impl Progress {
    /// The payload of the frame.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16);
        put_u64(&mut out, self.done);
        put_u64(&mut out, self.total);
        out
    }

    /// Reads the payload of a frame of kind [`kind::PROGRESS`].
    ///
    /// # Errors
    /// A [`ProtocolError`]; also when more is done than there is in all.
    pub fn parse(payload: &[u8]) -> Result<Self, ProtocolError> {
        let mut r = Reader::new(payload);
        let done = r.u64()?;
        let total = r.u64()?;
        r.finish()?;
        if total != 0 && done > total {
            return Err(ProtocolError::Invalid("progress beyond its total"));
        }
        Ok(Self { done, total })
    }
}

/// An error the helper reports itself, as the answer to the request with the frame's `seq`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    /// A code of the application protocol.
    pub code: u32,
    /// A text for a person. Foreign text: [`Fault::parse`] bounds it and replaces control characters.
    pub text: String,
}

impl Fault {
    /// The payload of the frame; the text is cut to [`MAX_FAULT_TEXT`].
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(6 + self.text.len().min(MAX_FAULT_TEXT));
        put_u32(&mut out, self.code);
        put_text(&mut out, &self.text, MAX_FAULT_TEXT);
        out
    }

    /// Reads the payload of a frame of kind [`kind::FAULT`].
    ///
    /// # Errors
    /// A [`ProtocolError`].
    pub fn parse(payload: &[u8]) -> Result<Self, ProtocolError> {
        let mut r = Reader::new(payload);
        let code = r.u32()?;
        let text = tame(r.text(MAX_FAULT_TEXT)?, MAX_FAULT_TEXT);
        r.finish()?;
        Ok(Self { code, text })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: AppId = AppId {
        name: *b"TEST",
        version: 3,
    };

    #[test]
    fn a_confinement_comes_back_and_an_unknown_layer_is_refused() {
        let held = Confinement::NO_NEW_PRIVS.with(Confinement::SECCOMP);
        assert_eq!(Confinement::parse(&held.encode()), Ok(held));
        assert!(held.has(Confinement::SECCOMP) && !held.has(Confinement::LANDLOCK));
        assert!(!held.is_whole());
        assert_eq!(held.to_string(), "no_new_privs, seccomp");
        assert_eq!(Confinement::NONE.to_string(), "not confined");
        assert_eq!(
            Confinement::parse(&Confinement::NONE.encode()),
            Ok(Confinement::NONE)
        );
        let windows = Confinement::RESTRICTED_TOKEN
            .with(Confinement::LOW_INTEGRITY)
            .with(Confinement::JOB_UI);
        assert_eq!(Confinement::parse(&windows.encode()), Ok(windows));
        assert_eq!(
            windows.to_string(),
            "restricted_token, low_integrity, job_ui"
        );
        assert_eq!(windows.is_whole(), cfg!(windows));
        assert!(!Confinement::RESTRICTED_TOKEN.is_whole());
        let macos = Confinement::SANDBOX_PROFILE;
        assert_eq!(Confinement::parse(&macos.encode()), Ok(macos));
        assert_eq!(macos.to_string(), "sandbox_profile");
        assert_eq!(macos.is_whole(), cfg!(target_os = "macos"));
        // A layer this build has no name for is not taken for one that holds.
        assert_eq!(
            Confinement::parse(&[0b1000_0000, 0, 0, 0]),
            Err(ProtocolError::Invalid("confinement"))
        );
        assert_eq!(
            Confinement::parse(&[0, 1, 0, 0]),
            Err(ProtocolError::Invalid("confinement"))
        );
        assert_eq!(
            Confinement::parse(&[1, 0, 0]),
            Err(ProtocolError::Truncated)
        );
        assert_eq!(
            Confinement::parse(&[1, 0, 0, 0, 0]),
            Err(ProtocolError::Trailing)
        );
    }

    #[test]
    fn a_hello_comes_back_and_is_accepted() {
        let hello = Hello::ours(APP);
        let back = Hello::parse(&hello.encode()).unwrap();
        assert_eq!(back, hello);
        assert_eq!(back.accept(APP), Ok(()));
    }

    #[test]
    fn another_version_or_program_is_refused() {
        let mut other = Hello::ours(APP);
        other.protocol = PROTOCOL_VERSION + 1;
        assert_eq!(
            other.accept(APP),
            Err(ProtocolError::Version {
                theirs: PROTOCOL_VERSION + 1,
                ours: PROTOCOL_VERSION
            })
        );
        let newer = AppId {
            name: *b"TEST",
            version: 4,
        };
        assert_eq!(
            Hello::ours(newer).accept(APP),
            Err(ProtocolError::Version { theirs: 4, ours: 3 })
        );
        let stranger = AppId {
            name: *b"ELSE",
            version: 3,
        };
        assert_eq!(
            Hello::ours(stranger).accept(APP),
            Err(ProtocolError::WrongPeer)
        );
        assert_eq!(Hello::parse(b"hello world!"), Err(ProtocolError::WrongPeer));
        let mut long = Hello::ours(APP).encode();
        long.push(0);
        assert_eq!(Hello::parse(&long), Err(ProtocolError::Trailing));
    }

    #[test]
    fn progress_cannot_pass_its_total() {
        let p = Progress { done: 5, total: 9 };
        assert_eq!(Progress::parse(&p.encode()), Ok(p));
        let unknown = Progress { done: 5, total: 0 };
        assert_eq!(Progress::parse(&unknown.encode()), Ok(unknown));
        let lie = Progress { done: 10, total: 9 };
        assert_eq!(
            Progress::parse(&lie.encode()),
            Err(ProtocolError::Invalid("progress beyond its total"))
        );
    }

    #[test]
    fn the_text_of_a_fault_is_tamed() {
        let fault = Fault {
            code: 2,
            text: "bad\x1b[2Jfile\r\n".to_owned(),
        };
        let back = Fault::parse(&fault.encode()).unwrap();
        assert_eq!(back.code, 2);
        assert_eq!(back.text, "bad [2Jfile  ");
        let long = Fault {
            code: 1,
            text: "x".repeat(5000),
        };
        assert_eq!(
            Fault::parse(&long.encode()).unwrap().text.len(),
            MAX_FAULT_TEXT
        );
    }
}
