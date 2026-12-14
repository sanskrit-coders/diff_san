//! HTTP transport abstraction so the GitHub client can be tested against a
//! fake transport (mirrors the Python client's injectable `requests.Session`).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde_json::Value;

pub use diff_san_shared::helpers::which_in_path;

#[derive(Debug, Clone)]
pub struct TransportRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub query: Vec<(String, String)>,
    pub body: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct TransportResponse {
    pub status: u16,
    pub text: String,
    pub headers: Vec<(String, String)>,
}

impl TransportResponse {
    pub fn json_value(&self) -> Result<Value, String> {
        serde_json::from_str(&self.text).map_err(|e| e.to_string())
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub type TransportFuture<'a> = Pin<Box<dyn Future<Output = Result<TransportResponse, String>> + Send + 'a>>;

pub trait Transport: Send + Sync {
    fn execute(&self, req: TransportRequest) -> TransportFuture<'_>;
}

pub struct ReqwestTransport {
    client: reqwest::Client,
    timeout_secs: u64,
}

impl ReqwestTransport {
    pub fn new(timeout_secs: u64) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        ReqwestTransport { client, timeout_secs }
    }
}

impl Transport for ReqwestTransport {
    fn execute(&self, req: TransportRequest) -> TransportFuture<'_> {
        let client = self.client.clone();
        Box::pin(async move {
            let method = reqwest::Method::from_bytes(req.method.to_uppercase().as_bytes())
                .map_err(|e| e.to_string())?;
            let mut builder = client.request(method, &req.url);
            for (k, v) in &req.headers {
                builder = builder.header(k.as_str(), v.as_str());
            }
            if !req.query.is_empty() {
                builder = builder.query(&req.query);
            }
            if let Some(body) = &req.body {
                builder = builder.json(body);
            }
            let resp = builder.send().await.map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let headers: Vec<(String, String)> = resp
                .headers()
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
                .collect();
            let text = resp.text().await.map_err(|e| e.to_string())?;
            Ok(TransportResponse { status, text, headers })
        })
    }
}

pub fn headers_map_to_vec(map: &HashMap<String, String>) -> Vec<(String, String)> {
    map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}
