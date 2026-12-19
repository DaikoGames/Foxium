//! What the omnibox text means: a URL, a search, or nothing.
//!
//! The rules are explicit and tested, so the address bar never guesses:
//!
//! - a string that parses as `http` or `https` is a URL;
//! - a bare host such as `example.com`, `localhost:8000` or `127.0.0.1` gets
//!   `https://` in front (`http://` for localhost, which has no certificate);
//! - anything else is a search query for the engine chosen in settings;
//! - another scheme (`file:`, `javascript:`) is refused, with the reason.

use url::Url;

/// What Enter in the omnibox should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A normalised, absolute URL with an allowed scheme.
    Url(String),
    /// The text to search for.
    Search(String),
    /// Nothing was sent, and why.
    Refused(String),
}

/// Turns typed text into a navigation target.
pub fn resolve(input: &str) -> Target {
    let text = input.trim();
    if text.is_empty() {
        return Target::Refused("Type an address or a search".into());
    }

    // A full URL is taken as it is, if the scheme is allowed.
    if text.contains("://") {
        return match Url::parse(text) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => Target::Url(url.to_string()),
            Ok(url) => Target::Refused(format!("Foxium cannot open a {}: address yet", url.scheme())),
            Err(error) => Target::Refused(format!("Not a web address: {error}")),
        };
    }

    if text.eq_ignore_ascii_case("about:blank") {
        return Target::Url("about:blank".into());
    }

    // `localhost:8000` would parse as a URL with scheme `localhost`, and
    // `127.0.0.1:3000` does not parse at all, so a bare host is checked first.
    if is_bare_host(text) {
        let scheme = if is_local(text) { "http" } else { "https" };
        return match Url::parse(&format!("{scheme}://{text}")) {
            Ok(url) => Target::Url(url.to_string()),
            Err(error) => Target::Refused(format!("Not an address: {error}")),
        };
    }

    // A scheme without `//`, such as `javascript:` or `mailto:`.
    if let Ok(url) = Url::parse(text) {
        return Target::Refused(format!("Foxium cannot open a {}: address yet", url.scheme()));
    }

    Target::Search(text.to_string())
}

/// A name that is clearly a host, not a search phrase.
fn is_bare_host(text: &str) -> bool {
    if text.contains(char::is_whitespace) {
        return false;
    }
    let host = text.split('/').next().unwrap_or(text);
    let host = host.split(':').next().unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok()
        || (host.contains('.') && !host.starts_with('.') && !host.ends_with('.'))
}

/// Local hosts use `http`, because they usually have no certificate.
fn is_local(text: &str) -> bool {
    let host = text.split('/').next().unwrap_or(text);
    let host = host.split(':').next().unwrap_or(host);
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_url_is_kept() {
        assert_eq!(
            resolve("https://servo.org/"),
            Target::Url("https://servo.org/".into())
        );
        assert_eq!(
            resolve("  http://example.com/a?b=1  "),
            Target::Url("http://example.com/a?b=1".into())
        );
    }

    #[test]
    fn a_bare_domain_gets_https() {
        assert_eq!(
            resolve("example.com"),
            Target::Url("https://example.com/".into())
        );
        assert_eq!(
            resolve("doc.rust-lang.org/std/"),
            Target::Url("https://doc.rust-lang.org/std/".into())
        );
    }

    #[test]
    fn localhost_and_addresses_use_http() {
        assert_eq!(
            resolve("localhost:8000"),
            Target::Url("http://localhost:8000/".into())
        );
        assert_eq!(
            resolve("127.0.0.1:3000"),
            Target::Url("http://127.0.0.1:3000/".into())
        );
    }

    #[test]
    fn words_become_a_search() {
        assert_eq!(
            resolve("servo browser"),
            Target::Search("servo browser".into())
        );
    }

    #[test]
    fn other_schemes_are_refused_with_a_reason() {
        for input in ["javascript:alert(1)", "file:///etc/passwd", "ftp://x.org"] {
            match resolve(input) {
                Target::Refused(reason) => assert!(!reason.is_empty(), "{input}"),
                other => panic!("{input} must be refused, got {other:?}"),
            }
        }
    }

    #[test]
    fn empty_text_does_nothing() {
        assert!(matches!(resolve("   "), Target::Refused(_)));
    }

    #[test]
    fn a_sentence_with_a_dot_is_still_a_search() {
        assert_eq!(
            resolve("what is servo.org"),
            Target::Search("what is servo.org".into())
        );
    }
}
