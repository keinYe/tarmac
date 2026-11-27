//! HTTP is injected: adapters build requests and parse responses, the caller (core) supplies the
//! client. Only the Kimi quota uses it (docs/app-hooks-usage.md, credential boundary); tests use a
//! fake.

use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("HTTP request failed: {0}")]
pub struct HttpError(pub String);

pub trait HttpClient: Sync {
    /// One GET with the given headers; redirects are not followed.
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpResponse, HttpError>;
}
