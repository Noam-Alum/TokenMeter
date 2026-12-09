use std::fmt;

use serde::Deserialize;
use url::Url;

/// An absolute `http` or `https` URL with a host, such as
/// `http://vllm.internal:8000`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct HttpUrl(Url);

impl HttpUrl {
    /// Returns the parsed URL.
    pub fn as_url(&self) -> &Url {
        &self.0
    }
}

impl TryFrom<String> for HttpUrl {
    type Error = InvalidHttpUrl;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let url = Url::parse(&value).map_err(|err| InvalidHttpUrl(err.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(InvalidHttpUrl(format!(
                "scheme {:?} is not http or https",
                url.scheme()
            )));
        }
        if url.host_str().is_none_or(str::is_empty) {
            return Err(InvalidHttpUrl("URL has no host".to_owned()));
        }
        Ok(Self(url))
    }
}

impl fmt::Display for HttpUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Error for a value that is not an absolute http(s) URL.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("expected an http(s) base URL such as http://vllm:8000: {0}")]
pub struct InvalidHttpUrl(String);

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: &str) -> Result<HttpUrl, InvalidHttpUrl> {
        HttpUrl::try_from(value.to_owned())
    }

    #[test]
    fn accepts_http_and_https_base_urls() {
        let url = parse("http://vllm.internal:8000").expect("valid");
        assert_eq!(url.as_url().host_str(), Some("vllm.internal"));
        assert_eq!(url.as_url().port(), Some(8000));
        assert!(parse("https://vllm.internal").is_ok());
    }

    #[test]
    fn rejects_bare_host_other_schemes_and_garbage() {
        assert!(parse("vllm.internal:8000").is_err());
        assert!(parse("ftp://vllm.internal").is_err());
        assert!(parse("<VLLM_HOST>").is_err());
        assert!(parse("").is_err());
    }
}
