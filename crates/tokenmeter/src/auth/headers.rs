//! Only one Authorization field with one token is eligible for dispatch.

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, header};
use http_body_util::BodyExt;

pub(super) const ALTERNATE_CREDENTIALS: &[&str] = &[
    "proxy-authorization",
    "x-forwarded-authorization",
    "x-original-authorization",
    "x-forwarded-access-token",
    "x-api-key",
    "api-key",
    "x-auth-token",
    "x-access-token",
];

pub(super) fn credential(headers: &HeaderMap) -> Option<(&str, &str)> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some()
        || ALTERNATE_CREDENTIALS
            .iter()
            .any(|name| headers.contains_key(*name))
    {
        return None;
    }
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim_matches(' ');
    // Some intermediaries coalesce repeated fields into a single comma list.
    if token.is_empty() || token.bytes().any(|b| b == b',' || b.is_ascii_whitespace()) {
        return None;
    }
    Some((scheme, token))
}

pub(super) fn sanitize(mut request: Request) -> Request {
    strip_credentials(request.headers_mut());
    // HTTP trailers arrive after the last chunk. Filter their metadata only
    // when the downstream handler polls them. Never collect or change data.
    request.map(|body| {
        Body::new(body.map_frame(|mut frame| {
            if let Some(trailers) = frame.trailers_mut() {
                strip_credentials(trailers);
            }
            frame
        }))
    })
}

fn strip_credentials(headers: &mut HeaderMap) {
    headers.remove(header::AUTHORIZATION);
    headers.remove(header::COOKIE);
    headers.remove(header::WWW_AUTHENTICATE);
    for name in ALTERNATE_CREDENTIALS {
        headers.remove(*name);
    }
    // HeaderName normalizes names to ASCII lowercase. Preserve application
    // headers (including duplicates) while removing client identity claims.
    let claims: Vec<_> = headers
        .keys()
        .filter(|name| {
            let name = name.as_str();
            matches!(
                name,
                "remote-user"
                    | "x-real-user"
                    | "x-user"
                    | "x-username"
                    | "x-principal"
                    | "x-kerberos-principal"
                    | "x-subject"
                    | "x-identity"
                    | "x-forwarded-user"
                    | "x-forwarded-username"
                    | "x-forwarded-user-id"
                    | "x-forwarded-subject"
                    | "x-forwarded-principal"
                    | "x-forwarded-email"
                    | "x-forwarded-groups"
                    | "x-forwarded-preferred-username"
                    | "x-forwarded-client-cert"
            ) || name.starts_with("x-remote-")
                || name.starts_with("x-user-")
                || name.starts_with("x-identity-")
                || name.starts_with("x-auth-")
                || name.starts_with("x-authenticated-")
                || name.starts_with("x-tokenmeter-")
        })
        .cloned()
        .collect();
    for name in claims {
        headers.remove(name);
    }
}
