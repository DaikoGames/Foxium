//! Version comparison for extensions from both stores.
//!
//! Chrome and Firefox both use a dotted numeric version. Chrome allows one to
//! four components (`1`, `1.2`, `1.2.3`, `1.2.3.4`) and Firefox allows a
//! `-suffix` or `+build` tail. [`compare`] puts a missing component at zero, so
//! `1.0` and `1.0.0` are the same version and `1.2.10` is newer than `1.2.9`,
//! which a plain string comparison would get wrong.
//!
//! Nothing here downloads or installs anything; the update path uses it only to
//! answer "is the package in the store newer than the one I have?".

use std::cmp::Ordering;

/// The four numeric components of a version string.
fn components(version: &str) -> [u64; 4] {
    let text = version.trim();
    let text = text
        .strip_prefix('v')
        .or_else(|| text.strip_prefix('V'))
        .unwrap_or(text);
    // `1.2.3-beta`, `1.2.3+build5` and `1.2.3 (beta)` compare as `1.2.3`.
    let text = text.split(['-', '+', ' ']).next().unwrap_or_default();
    let mut parts = [0u64; 4];
    for (index, part) in text.split('.').take(4).enumerate() {
        parts[index] = part.parse().unwrap_or(0);
    }
    parts
}

/// Orders two version strings the way the stores do.
pub fn compare(left: &str, right: &str) -> Ordering {
    components(left).cmp(&components(right))
}

/// True when `candidate` is a real step up from `current`.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    compare(candidate, current) == Ordering::Greater
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_component_is_zero() {
        assert_eq!(compare("1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare("1.0.0.0", "1.0"), Ordering::Equal);
        assert_eq!(compare("1", "1.0.0.0"), Ordering::Equal);
    }

    #[test]
    fn numbers_compare_as_numbers_not_text() {
        assert_eq!(compare("1.2.10", "1.2.9"), Ordering::Greater);
        assert_eq!(compare("1.2.9", "1.2.10"), Ordering::Less);
        assert_eq!(compare("2", "1.9.9.9"), Ordering::Greater);
        assert_eq!(compare("0.10", "0.9"), Ordering::Greater);
    }

    #[test]
    fn a_prefix_v_and_a_suffix_are_ignored() {
        assert_eq!(compare("v1.2.3", "1.2.3"), Ordering::Equal);
        assert_eq!(compare("1.2.3-beta", "1.2.3"), Ordering::Equal);
        assert_eq!(compare("1.2.3+build9", "1.2.3"), Ordering::Equal);
        assert_eq!(compare(" 1.2 ", "1.2"), Ordering::Equal);
    }

    #[test]
    fn a_broken_component_counts_as_zero() {
        assert_eq!(compare("1.x.3", "1.0.3"), Ordering::Equal);
        assert_eq!(compare("", "0.0.0.0"), Ordering::Equal);
        assert_eq!(compare("abc", "0"), Ordering::Equal);
    }

    #[test]
    fn is_newer_covers_equal_and_older() {
        assert!(is_newer("1.2.4", "1.2.3"));
        assert!(is_newer("1.3", "1.2.9.9"));
        assert!(!is_newer("1.2.3", "1.2.3"));
        assert!(!is_newer("1.2.2", "1.2.3"));
        assert!(!is_newer("0", "0.0.0.1"));
    }
}
