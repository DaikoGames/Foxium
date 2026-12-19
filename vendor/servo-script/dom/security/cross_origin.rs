/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Cross-origin isolation policy parsing and helpers (G8 M9).
//!
//! Servo 0.8 has the policy-container storage for an embedder policy but does
//! not parse COOP or COEP response headers. These helpers implement the subset
//! that the engine can enforce without weakening another check.

use http::header::HeaderName;
use http::HeaderMap;
use hyper_serde::Serde;
use net_traits::policy_container::{EmbedderPolicy, EmbedderPolicyValue};
use net_traits::pub_domains::reg_suffix;
use servo_url::{ImmutableOrigin, ServoUrl};

/// <https://html.spec.whatwg.org/multipage/#cross-origin-opener-policy-value>
#[derive(Clone, Copy, Debug, Default, MallocSizeOf, PartialEq)]
pub(crate) enum CrossOriginOpenerPolicy {
    /// `unsafe-none`
    #[default]
    UnsafeNone,
    /// `same-origin-allow-popups`
    SameOriginAllowPopups,
    /// `same-origin`
    SameOrigin,
    /// `noopener-allow-popups`
    NoopenerAllowPopups,
}

fn single_header_value<'a>(
    headers: &'a HeaderMap,
    name: &'static str,
) -> Option<&'a str> {
    let header_name = HeaderName::from_static(name);
    let mut values = headers.get_all(header_name).iter();
    let value = values.next()?.to_str().ok()?.trim();
    if values.next().is_some() {
        return None;
    }
    // A second token in one header is a multi-value structured field. The
    // supported modes are single tokens, so treat it as invalid.
    if value.contains(',') {
        return None;
    }
    Some(value)
}

/// Parse `Cross-Origin-Opener-Policy` from a response header list.
pub(crate) fn parse_cross_origin_opener_policy(
    headers: &Option<Serde<HeaderMap>>,
) -> CrossOriginOpenerPolicy {
    let Some(headers) = headers.as_ref() else {
        return CrossOriginOpenerPolicy::UnsafeNone;
    };
    let Some(value) = single_header_value(headers, "cross-origin-opener-policy") else {
        return CrossOriginOpenerPolicy::UnsafeNone;
    };
    match value {
        "same-origin" => CrossOriginOpenerPolicy::SameOrigin,
        "same-origin-allow-popups" => CrossOriginOpenerPolicy::SameOriginAllowPopups,
        "noopener-allow-popups" => CrossOriginOpenerPolicy::NoopenerAllowPopups,
        // "unsafe-none", "same-origin-plus-COEP", unknown values and values
        // with parameters all fall back to unsafe-none for this subset.
        _ => CrossOriginOpenerPolicy::UnsafeNone,
    }
}

fn is_http_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() ||
        matches!(
            byte,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' |
                b'`' | b'|' | b'~'
        )
}

fn is_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(is_http_token_char)
}

fn is_quoted_string(value: &str) -> bool {
    let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) else {
        return false;
    };
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' || !ch.is_ascii() && ch.is_control() {
            return false;
        }
    }
    !escaped
}

/// Validate the optional parameters of a structured-field item for COEP.
fn has_valid_parameters(parameters: &str) -> bool {
    for parameter in parameters.split(';') {
        let parameter = parameter.trim();
        if parameter.is_empty() {
            return false;
        }
        let (key, value) = match parameter.split_once('=') {
            Some((key, value)) => (key.trim(), Some(value.trim())),
            None => (parameter, None),
        };
        if !is_token(key) {
            return false;
        }
        if let Some(value) = value &&
            !is_token(value) &&
            !is_quoted_string(value)
        {
            return false;
        }
    }
    true
}

/// Parse `Cross-Origin-Embedder-Policy` from a response header list.
pub(crate) fn parse_cross_origin_embedder_policy(
    headers: &Option<Serde<HeaderMap>>,
) -> EmbedderPolicy {
    let Some(headers) = headers.as_ref() else {
        return EmbedderPolicy::default();
    };
    let Some(value) = single_header_value(headers, "cross-origin-embedder-policy") else {
        return EmbedderPolicy::default();
    };
    let (token, parameters) = match value.split_once(';') {
        Some((token, parameters)) => (token.trim(), Some(parameters)),
        None => (value, None),
    };
    if parameters.is_some_and(|parameters| !has_valid_parameters(parameters)) {
        return EmbedderPolicy::default();
    }
    let value = match token {
        "require-corp" => EmbedderPolicyValue::RequireCorp,
        "unsafe-none" => EmbedderPolicyValue::UnsafeNone,
        // `credentialless` is unsupported in Servo 0.8. Unknown tokens also
        // behave as unsafe-none.
        _ => EmbedderPolicyValue::UnsafeNone,
    };
    EmbedderPolicy { value }
}

/// <https://html.spec.whatwg.org/multipage/#schemelessly-same-site>
fn is_schemelessly_same_site(site_a: &ImmutableOrigin, site_b: &ImmutableOrigin) -> bool {
    if !site_a.is_tuple() && !site_b.is_tuple() && site_a == site_b {
        true
    } else if site_a.is_tuple() && site_b.is_tuple() {
        let host_a = site_a.host().map(|host| host.to_string()).unwrap_or_default();
        let host_b = site_b.host().map(|host| host.to_string()).unwrap_or_default();
        let host_a_reg = reg_suffix(&host_a);
        let host_b_reg = reg_suffix(&host_b);
        (site_a.host() == site_b.host() && host_a_reg.is_empty()) ||
            (host_a_reg == host_b_reg && !host_a_reg.is_empty())
    } else {
        false
    }
}

/// Check a nested navigation response against its embedding document's
/// `require-corp` policy. Returns `true` when allowed.
///
/// <https://fetch.spec.whatwg.org/#cross-origin-resource-policy-check> and
/// <https://html.spec.whatwg.org/multipage/#check-a-navigation-response's-adherence-to-its-embedder-policy>
pub(crate) fn check_cross_origin_resource_policy_for_navigation(
    headers: &Option<Serde<HeaderMap>>,
    response_url: &ServoUrl,
    embedding_origin: &ImmutableOrigin,
) -> bool {
    let response_origin = response_url.origin();
    if &response_origin == embedding_origin {
        // Same-origin documents pass the CORP check with the default
        // `same-origin` policy.
        return true;
    }

    let policy = headers
        .as_ref()
        .and_then(|headers| single_header_value(headers, "cross-origin-resource-policy"))
        .filter(|value| {
            matches!(*value, "same-origin" | "same-site" | "cross-origin")
        })
        // With a `require-corp` embedder policy, a missing or invalid CORP
        // header acts as `same-origin`, which blocks this cross-origin load.
        .unwrap_or("same-origin");

    match policy {
        "cross-origin" => true,
        "same-site" => {
            is_schemelessly_same_site(embedding_origin, &response_origin) &&
                (embedding_origin.scheme() == Some("https") || response_url.scheme() != "https")
        }
        // "same-origin" and any invalid value.
        _ => false,
    }
}
