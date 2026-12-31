//! Typed provider configuration. Validate the scheme table before loading keys.

use serde::{Deserialize, Deserializer, de::Error};

use crate::NonEmptyString;

/// Providers on the same HTTPS endpoint, in challenge order.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthSettings {
    #[serde(deserialize_with = "providers")]
    providers: Vec<ProviderSettings>,
}

impl AuthSettings {
    /// At least one provider, with a unique scheme for each entry.
    pub fn providers(&self) -> &[ProviderSettings] {
        &self.providers
    }
}

fn providers<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<ProviderSettings>, D::Error> {
    let providers = Vec::<ProviderSettings>::deserialize(de)?;
    if providers.is_empty() {
        return Err(D::Error::custom("auth.providers must not be empty"));
    }
    for (i, provider) in providers.iter().enumerate() {
        let scheme = provider.scheme();
        if providers[..i]
            .iter()
            .any(|other| other.scheme().eq_ignore_ascii_case(scheme))
        {
            return Err(D::Error::custom(format!(
                "conflicting auth.providers for scheme {scheme}"
            )));
        }
    }
    Ok(providers)
}

/// One `[[auth.providers]]` entry. Each provider declares its own wire scheme.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum ProviderSettings {
    /// HTTP Negotiate restricted to Kerberos.
    Kerberos(KerberosSettings),
    /// Fixture schema for tests that combine two providers on one listener.
    #[cfg(feature = "test-providers")]
    TestBearer {},
}

impl ProviderSettings {
    /// Case-insensitive Authorization scheme and initial HTTP challenge.
    pub fn scheme(&self) -> &'static str {
        match self {
            Self::Kerberos(_) => "Negotiate",
            #[cfg(feature = "test-providers")]
            Self::TestBearer {} => "Bearer",
        }
    }
}

/// The system selects the service keytab via `KRB5_KTNAME`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KerberosSettings {
    /// Full service principal, e.g. `HTTP/gateway.example.test@EXAMPLE.TEST`.
    pub service_principal: NonEmptyString,
    /// Require clients to bind the exchange to the gateway's TLS certificate.
    #[serde(default)]
    pub require_channel_binding: bool,
}
