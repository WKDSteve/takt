// SPDX-License-Identifier: Apache-2.0 OR MIT
//! What a player opens, and what a supplier says about it (`docs/SOURCES.md`).
//!
//! A source is a type and not a text, so that a file is never taken for an address and an address
//! never for a file. The secret of a live source has a type of its own that does not print itself.

use std::fmt;
use std::path::PathBuf;

use crate::{Error, Result, Timestamp};

/// The longest address of a live source, in bytes.
const MAX_URL: usize = 2_048;
/// The longest token of a live source, in bytes.
const MAX_TOKEN: usize = 4_096;

/// Something a backend can open.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Source {
    /// A file on this machine.
    File(PathBuf),
    /// A stream another program on this machine serves while it still grows.
    Live(LiveSource),
    /// A name the backend itself knows, such as a test picture (`null://motion`,
    /// `av://lavfi:testsrc2`). Only for measuring runs and tests, where the caller wrote it:
    /// never for a text from outside.
    Named(String),
}

impl Source {
    /// The file at `path`.
    #[must_use]
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self::File(path.into())
    }

    /// What the backend knows as `name` ([`Source::Named`]).
    #[must_use]
    pub fn named(name: impl Into<String>) -> Self {
        Self::Named(name.into())
    }
}

/// Where a live source is served and what opens it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSource {
    /// The address, on this machine.
    pub url: LoopbackUrl,
    /// Goes into the header `Authorization`, never into the address.
    pub token: BearerToken,
}

/// An address on this machine: `http://127.0.0.1:<port>/…` or `http://[::1]:<port>/…`.
///
/// The host is one of the two numbers and not `localhost`, which the system may resolve to another
/// machine. The port is there, a user part is not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopbackUrl(String);

impl LoopbackUrl {
    /// Checks `url`.
    ///
    /// # Errors
    ///
    /// [`Error::SourceUnavailable`] when it is anything else than the type says. The text does not
    /// repeat the address: a wrong one may carry a secret.
    pub fn parse(url: &str) -> Result<Self> {
        let refuse = |why: &str| Err(Error::SourceUnavailable(format!("a live address {why}")));
        if url.len() > MAX_URL {
            return refuse("that is too long");
        }
        if !url.bytes().all(|byte| byte.is_ascii_graphic()) || url.contains(['\\', '"', '#']) {
            return refuse("with a character that does not belong there");
        }
        let Some(rest) = url.strip_prefix("http://") else {
            return refuse("that does not begin with http://");
        };
        let authority = rest.split(['/', '?']).next().unwrap_or_default();
        let Some(port) = ["127.0.0.1:", "[::1]:"]
            .iter()
            .find_map(|host| authority.strip_prefix(host))
        else {
            return refuse("that is not 127.0.0.1 or [::1] with a port");
        };
        // `parse` alone would take a sign.
        let digits = port.bytes().all(|byte| byte.is_ascii_digit());
        if !digits || !port.parse::<u16>().is_ok_and(|port| port != 0) {
            return refuse("without a valid port");
        }
        Ok(Self(url.to_owned()))
    }

    /// The address.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The secret that opens a live source.
///
/// It prints as `BearerToken(…)`, has no `Display`, and no error repeats it: a token in a log or a
/// diagnosis opens the source to whoever reads that.
#[derive(Clone, PartialEq, Eq)]
pub struct BearerToken(String);

impl BearerToken {
    /// Checks `token`: letters, digits and `-._~+/=` (the `token68` of RFC 7235), so that it cannot
    /// end the header it goes into and begin another.
    ///
    /// # Errors
    ///
    /// [`Error::SourceUnavailable`] when it is empty, too long or has another character.
    pub fn new(token: impl Into<String>) -> Result<Self> {
        let token = token.into();
        let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~+/=".contains(&byte);
        if token.is_empty() || token.len() > MAX_TOKEN || !token.bytes().all(allowed) {
            return Err(Error::SourceUnavailable(
                "the token of a live source is not one".to_owned(),
            ));
        }
        Ok(Self(token))
    }

    /// The secret itself, for the header of the request and nothing else.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken(…)")
    }
}

/// Something a supplier says about a spot of its source.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Marker {
    /// Data is missing here: the player shows the gap and does not jump over it in silence.
    Gap {
        /// Where it begins.
        at: Timestamp,
        /// How long it is.
        length: Timestamp,
    },
    /// A chapter begins.
    Chapter {
        /// Where it begins.
        at: Timestamp,
        /// Its title: foreign text.
        title: String,
    },
    /// The picture goes on in another size or quality.
    QualityChange {
        /// From where on.
        at: Timestamp,
        /// The new width in pixels.
        width: u32,
        /// The new height in pixels.
        height: u32,
        /// The new bit rate in bits per second, when it is known.
        bitrate: Option<u64>,
    },
}

impl Marker {
    /// Where it is in the source.
    #[must_use]
    pub const fn at(&self) -> Timestamp {
        match self {
            Self::Gap { at, .. } | Self::Chapter { at, .. } | Self::QualityChange { at, .. } => *at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "s3cr3t-T0ken.of~the+source/42=";

    #[test]
    fn a_token_shows_itself_in_no_debug_text_and_in_no_error() {
        let token = BearerToken::new(SECRET).unwrap();
        assert_eq!(token.expose(), SECRET);
        let live = LiveSource {
            url: LoopbackUrl::parse("http://127.0.0.1:8123/live").unwrap(),
            token,
        };
        let source = Source::Live(live.clone());
        for text in [
            format!("{:?}", live.token),
            format!("{:#?}", live.token),
            format!("{live:?}"),
            format!("{source:?}"),
            format!("{source:#?}"),
            format!("{:?}", Some(&source)),
        ] {
            assert!(text.contains("BearerToken(…)"), "{text}");
            assert!(!text.contains("s3cr3t"), "{text}");
        }
        // Refused, with the secret in what was refused.
        let no_token = BearerToken::new(format!("{SECRET}\r\nX-Other: 1")).unwrap_err();
        let no_url = LoopbackUrl::parse(&format!("http://u:{SECRET}@127.0.0.1:1/")).unwrap_err();
        for error in [no_token, no_url] {
            for text in [format!("{error}"), format!("{error:?}")] {
                assert!(!text.contains("s3cr3t"), "{text}");
            }
        }
    }

    #[test]
    fn a_token_is_one_word_of_a_header() {
        assert!(BearerToken::new("a".repeat(MAX_TOKEN)).is_ok());
        for bad in ["", "a b", "a\r\nb", "a\nb", "a,b", "a\"b", "ä", "a\0"] {
            assert!(BearerToken::new(bad).is_err(), "{bad:?}");
        }
        assert!(BearerToken::new("a".repeat(MAX_TOKEN + 1)).is_err());
    }

    #[test]
    fn a_live_address_is_on_this_machine_and_has_a_port() {
        for good in [
            "http://127.0.0.1:8123/session/42.mp4",
            "http://127.0.0.1:1",
            "http://127.0.0.1:65535?back=20",
            "http://[::1]:80/a?b=c&d=http://x/",
        ] {
            assert_eq!(LoopbackUrl::parse(good).unwrap().as_str(), good);
        }
        for bad in [
            "",
            "127.0.0.1:80/a",
            "https://127.0.0.1:80/a",
            "HTTP://127.0.0.1:80/a",
            "file:///C:/a.mp4",
            "http://localhost:80/a",
            "http://127.0.0.1/a",
            "http://127.0.0.1:/a",
            "http://127.0.0.1:0/a",
            "http://127.0.0.1:+80/a",
            "http://127.0.0.1:65536/a",
            "http://127.0.0.1:80@example.org/a",
            "http://user@127.0.0.1:80/a",
            "http://127.0.0.1.example.org:80/a",
            "http://127.0.0.2:80/a",
            "http://0.0.0.0:80/a",
            "http://example.org:80/http://127.0.0.1:80/",
            "http://[::1]/a",
            "http://[::2]:80/a",
            "http://127.0.0.1:80\\@example.org/a",
            "http://127.0.0.1:80/a b",
            "http://127.0.0.1:80/a\r\nHost: x",
            "http://127.0.0.1:80/a#b",
            "http://127.0.0.1:80/ä",
        ] {
            assert!(LoopbackUrl::parse(bad).is_err(), "{bad:?}");
        }
        let long = |length: usize| {
            let start = "http://127.0.0.1:80/";
            format!("{start}{}", "a".repeat(length - start.len()))
        };
        assert!(LoopbackUrl::parse(&long(MAX_URL)).is_ok());
        assert!(LoopbackUrl::parse(&long(MAX_URL + 1)).is_err());
    }

    #[test]
    fn every_marker_says_where_it_is() {
        let at = Timestamp::from_millis(1_500);
        let length = Timestamp::from_millis(20);
        for marker in [
            Marker::Gap { at, length },
            Marker::Chapter {
                at,
                title: "Zwei".to_owned(),
            },
            Marker::QualityChange {
                at,
                width: 640,
                height: 360,
                bitrate: None,
            },
        ] {
            assert_eq!(marker.at(), at);
        }
    }
}
