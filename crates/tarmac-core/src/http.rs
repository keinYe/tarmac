//! Production HTTP client for `tarmac-agents` (Kimi plan quota only).

use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use tarmac_agents::http::{HttpClient, HttpError, HttpResponse};

#[derive(Debug, Default)]
pub struct ReqwestHttpClient;

impl HttpClient for ReqwestHttpClient {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<HttpResponse, HttpError> {
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|e| HttpError(e.to_string()))?;
        let mut request = client.get(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().map_err(|e| HttpError(e.to_string()))?;
        let status = response.status().as_u16();
        let body = response
            .bytes()
            .map_err(|e| HttpError(e.to_string()))?
            .to_vec();
        Ok(HttpResponse { status, body })
    }
}
