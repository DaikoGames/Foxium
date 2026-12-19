//! Foxium developer tools protocol, version 1.
//!
//! This is Foxium's own protocol between the tools frontend and the engine
//! bridge. It is not Chrome's protocol and not Servo's.
//!
//! A request has a tab (its session), a request number, and one method of a
//! closed set. The request number and the method travel with the engine's
//! answer as one tag:
//!
//! ```text
//! fox1.<tab>.<request>.<method>
//! ```
//!
//! so an answer can be matched to exactly one request, and an answer that
//! belongs to another tab is dropped. A method name outside the set is an
//! error, never a guess. Every list and every script has a size cap that is
//! checked before the engine sees it.

/// Version of this protocol. A different version is refused.
pub const PROTOCOL_VERSION: u16 = 1;

/// Prefix of every tag this protocol makes.
const TAG_PREFIX: &str = "fox1";

/// The longest request number this protocol makes. It is the pending table
/// limit, so a frontend cannot fill the table.
pub const MAX_REQUESTS_PER_SESSION: usize = 32;

/// The longest script the frontend may send for one request.
pub const MAX_SCRIPT_BYTES: usize = 1024 * 1024;

/// The longest tag this protocol makes, checked before it is sent.
pub const MAX_TAG_BYTES: usize = 64;

/// What a request asks the engine bridge for.
///
/// The set is closed: a name that is not here cannot be a request. The
/// parameters that select one node or one expression live in the script, which
/// the frontend builds; the answer is always text with the method's shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    /// The element tree of the page, as JSON.
    DomTree,
    /// The box and the computed styles of one node.
    Styles,
    /// Local storage, session storage and cookies, as JSON.
    Storage,
    /// Runs one line of JavaScript in the page and returns what it evaluates to.
    Eval,
    /// The scripts and style sheets of the page, as JSON.
    Scripts,
    /// The manifest of the page, as JSON.
    Manifest,
    /// One change the Elements view made to the page: an attribute, a child, a
    /// removed node or new HTML. The answer says whether the page took it.
    Edit,
}

impl Method {
    pub const ALL: [Method; 7] = [
        Method::DomTree,
        Method::Styles,
        Method::Storage,
        Method::Eval,
        Method::Scripts,
        Method::Manifest,
        Method::Edit,
    ];

    /// The name on the wire.
    pub fn name(self) -> &'static str {
        match self {
            Self::DomTree => "dom",
            Self::Styles => "styles",
            Self::Storage => "storage",
            Self::Eval => "eval",
            Self::Scripts => "scripts",
            Self::Manifest => "manifest",
            Self::Edit => "edit",
        }
    }

    /// The method with this wire name, if the name is in the set.
    pub fn from_name(name: &str) -> Result<Self, Error> {
        Self::ALL
            .into_iter()
            .find(|method| method.name() == name)
            .ok_or_else(|| Error::new(UNKNOWN_METHOD, format!("unknown method {name}")))
    }

    /// The tag an answer must carry for request `id` of `tab`.
    pub fn tag(self, tab: u64, id: u64) -> String {
        format!("{TAG_PREFIX}.{tab}.{id}.{}", self.name())
    }
}

/// A tag split back into its three parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub tab: u64,
    pub id: u64,
    pub method: Method,
}

/// Parses a tag. A tag from another protocol, another version, or a broken
/// shape is refused, so an old answer can never be taken for a new request.
pub fn parse_tag(tag: &str) -> Result<Tag, Error> {
    let mut parts = tag.split('.');
    let prefix = parts.next().unwrap_or_default();
    if prefix != TAG_PREFIX {
        return Err(Error::new(INVALID_TAG, "not a Foxium devtools tag"));
    }
    let tab = number(parts.next(), "tab")?;
    let id = number(parts.next(), "request")?;
    let name = parts.next().unwrap_or_default();
    if parts.next().is_some() {
        return Err(Error::new(INVALID_TAG, "too many parts in the tag"));
    }
    Ok(Tag {
        tab,
        id,
        method: Method::from_name(name)?,
    })
}

fn number(text: Option<&str>, field: &str) -> Result<u64, Error> {
    let text = text.ok_or_else(|| Error::new(INVALID_TAG, format!("no {field} in the tag")))?;
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::new(
            INVALID_TAG,
            format!("{field} is not a number"),
        ));
    }
    let value: u64 = text
        .parse()
        .map_err(|_| Error::new(INVALID_TAG, format!("{field} is too large")))?;
    if value == 0 {
        return Err(Error::new(INVALID_TAG, format!("{field} is 0")));
    }
    Ok(value)
}

/// The tag `tab`/`id`/`method` would make is inside the cap.
pub fn check_tag(tag: &str) -> Result<(), Error> {
    if tag.len() > MAX_TAG_BYTES {
        return Err(Error::new(
            LIMIT_EXCEEDED,
            format!("tag is {} bytes, limit is {MAX_TAG_BYTES}", tag.len()),
        ));
    }
    Ok(())
}

/// Why a request was refused.
pub const INVALID_TAG: &str = "invalid_tag";
pub const UNKNOWN_METHOD: &str = "unknown_method";
pub const LIMIT_EXCEEDED: &str = "limit_exceeded";
pub const INVALID_ARGUMENT: &str = "invalid_argument";
pub const TOO_MANY_REQUESTS: &str = "too_many_requests";
pub const STALE_SESSION: &str = "stale_session";

/// A refused request, or a failed answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: &'static str,
    pub message: String,
}

impl Error {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        let mut message = message.into();
        message.truncate(256);
        Self { code, message }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Error {}

/// Checks a script before it goes to the engine.
pub fn check_script(script: &str) -> Result<(), Error> {
    if script.is_empty() {
        return Err(Error::new(INVALID_ARGUMENT, "script is empty"));
    }
    if script.len() > MAX_SCRIPT_BYTES {
        return Err(Error::new(
            LIMIT_EXCEEDED,
            format!("script is {} bytes, limit is {MAX_SCRIPT_BYTES}", script.len()),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_roundtrips() {
        let tag = Method::Styles.tag(7, 12);
        assert_eq!(tag, "fox1.7.12.styles");
        check_tag(&tag).expect("tag is inside the cap");
        assert_eq!(
            parse_tag(&tag).expect("tag parses"),
            Tag {
                tab: 7,
                id: 12,
                method: Method::Styles
            }
        );
    }

    #[test]
    fn every_method_has_one_name() {
        let mut names: Vec<&str> = Method::ALL.iter().map(|method| method.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Method::ALL.len());
        for method in Method::ALL {
            assert_eq!(Method::from_name(method.name()), Ok(method));
        }
    }

    #[test]
    fn a_tag_from_elsewhere_is_refused() {
        for tag in [
            "dom",
            "1.2.dom",
            "fox2.7.12.dom",
            "fox1.0.12.dom",
            "fox1.7.0.dom",
            "fox1.7.12.blur",
            "fox1.7.12.dom.extra",
            "fox1.x.12.dom",
            "",
        ] {
            assert!(parse_tag(tag).is_err(), "{tag:?} must be refused");
        }
    }

    #[test]
    fn a_script_is_bounded() {
        assert!(check_script("").is_err());
        assert!(check_script("1+1").is_ok());
        let long = "a".repeat(MAX_SCRIPT_BYTES + 1);
        assert_eq!(
            check_script(&long).expect_err("too long").code,
            LIMIT_EXCEEDED
        );
    }

    #[test]
    fn a_tag_stays_short() {
        let tag = Method::Manifest.tag(u64::from(u32::MAX), u64::from(u32::MAX));
        check_tag(&tag).expect("the longest tag is inside the cap");
    }
}
