//! Cross-site request forgery protection for the edit forms.
//!
//! The UI sits behind an authenticating proxy, so a browser that has
//! signed in will attach its session cookie to *any* request the
//! browser is told to make - including a form POST submitted by some
//! other site the user happens to be viewing. Without a check, that
//! other site could delete a trip.
//!
//! Two defences, because each covers the other's gap:
//!
//! 1. **A token in every form.** Rendered into a hidden field and
//!    checked on submission. An attacking page can cause a POST but
//!    can't read our HTML to learn the token, so it can't produce a
//!    valid one.
//! 2. **An `Origin` check.** Browsers set `Origin` on cross-site form
//!    posts and can't be talked out of it from script. This catches
//!    anything the token misses and costs nothing.
//!
//! The token is an HMAC over a per-process secret. That means it needs
//! no session store and no cookie, at the cost of every token becoming
//! invalid when the process restarts - a form open at that moment must
//! be reloaded. For a single-user tool that trade is worth it; a
//! shared deployment would want per-session tokens instead.

use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

/// The per-process secret the tokens are derived from.
#[derive(Clone)]
pub struct Secret([u8; 32]);

impl std::fmt::Debug for Secret {
    /// Never print the secret, not even by accident in a log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Default for Secret {
    fn default() -> Self {
        Self::new()
    }
}

impl Secret {
    /// A fresh random secret.
    ///
    /// Falling back to a fixed value if the OS random source failed
    /// would silently reduce this to no protection at all, so a
    /// failure here panics: it happens at startup, and a tool that
    /// can't get 32 random bytes has worse problems.
    pub fn new() -> Self {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).expect("OS random source for the CSRF secret");
        Secret(bytes)
    }

    /// The token to embed in a form.
    pub fn token(&self) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.0).expect("HMAC accepts any key length");
        mac.update(b"wayfare-csrf-v1");
        hex(&mac.finalize().into_bytes())
    }

    /// Whether a submitted token is one we issued.
    ///
    /// Compared in constant time. The comparison isn't really the
    /// weak point here, but a timing-independent check is one line
    /// and removes the question.
    pub fn verify(&self, presented: &str) -> bool {
        let expected = self.token();
        expected.as_bytes().ct_eq(presented.as_bytes()).into()
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Whether `origin` is this site.
///
/// Browsers send `Origin` on cross-site form posts; a same-site post
/// may omit it entirely, which is why a missing header is allowed
/// through to the token check rather than rejected here.
pub fn origin_allowed(origin: Option<&str>, host: Option<&str>, scheme: &str) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    let Some(host) = host else {
        // No Host to compare against: fail closed, since an Origin
        // was offered and we can't tell whether it matches.
        return false;
    };
    origin.eq_ignore_ascii_case(&format!("{scheme}://{host}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_verifies_against_its_own_secret() {
        let secret = Secret::new();
        assert!(secret.verify(&secret.token()));
    }

    #[test]
    fn a_token_from_another_secret_is_refused() {
        let a = Secret::new();
        let b = Secret::new();
        assert!(!a.verify(&b.token()));
        assert!(!a.verify(""));
        assert!(!a.verify("not-a-token"));
    }

    /// Two secrets must not collide, or the token would be worthless.
    #[test]
    fn secrets_differ() {
        assert_ne!(Secret::new().token(), Secret::new().token());
    }

    #[test]
    fn the_secret_is_not_printed() {
        let secret = Secret::new();
        assert_eq!(format!("{secret:?}"), "Secret(..)");
    }

    #[test]
    fn a_matching_origin_is_allowed() {
        assert!(origin_allowed(
            Some("https://rinze.eu"),
            Some("rinze.eu"),
            "https"
        ));
        // Scheme and host both have to match.
        assert!(!origin_allowed(
            Some("http://rinze.eu"),
            Some("rinze.eu"),
            "https"
        ));
        assert!(!origin_allowed(
            Some("https://evil.example"),
            Some("rinze.eu"),
            "https"
        ));
    }

    /// A same-site post may send no Origin at all; the token check
    /// still stands behind it.
    #[test]
    fn a_missing_origin_falls_through_to_the_token() {
        assert!(origin_allowed(None, Some("rinze.eu"), "https"));
    }

    /// An Origin we can't compare is refused rather than assumed good.
    #[test]
    fn an_origin_without_a_host_is_refused() {
        assert!(!origin_allowed(Some("https://rinze.eu"), None, "https"));
    }
}
