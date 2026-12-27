//! Who sent a request (spec section 1.1).

use std::net::IpAddr;

/// Finds the user behind a source IP. In production this is the Domain
/// Controller, which maintains the mapping.
pub trait Identity: Send + Sync + 'static {
    /// The identity of the user at `ip`, or `None` if nobody is known there.
    ///
    /// The future may be dropped at any time, when the client goes away or
    /// its deadline passes.
    fn user(
        &self,
        ip: IpAddr,
    ) -> impl Future<Output = Result<Option<String>, IdentityError>> + Send;
}

/// A lookup that gave no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("identity lookup failed: {0}")]
pub struct IdentityError(pub String);

/// Fails every lookup, so that every request is answered as unavailable.
///
/// Holds the place of the LDAP lookup, which is separate work (issue 2).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoDirectory;

impl Identity for NoDirectory {
    async fn user(&self, _ip: IpAddr) -> Result<Option<String>, IdentityError> {
        Err(IdentityError(
            "this version has no Domain Controller lookup".to_owned(),
        ))
    }
}
