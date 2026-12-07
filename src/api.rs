//! A small client for the Heimdall API (the parts a contributor needs).

use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value};
use ureq::http::Response;
use ureq::{Agent, Body, SendBody};

use crate::VERSION;
use crate::error::{Error, Result};

/// Statuses after which processing doesn't change any more.
pub const TERMINAL: [&str; 4] = ["published", "flagged", "rejected", "failed"];

pub struct Client {
    agent: Agent,
    base: String,
    key: Option<String>,
}

impl Client {
    pub fn new(base_url: &str, key: Option<String>) -> Self {
        let agent: Agent = Agent::config_builder()
            .http_status_as_error(false)
            .user_agent(format!("heimdall-cli/{VERSION}"))
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_per_read(Some(Duration::from_secs(120)))
            .timeout_per_write(Some(Duration::from_secs(600))) // large files on slow uplinks
            .build()
            .into();
        Client {
            agent,
            base: base_url.trim_end_matches('/').to_owned(),
            key,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn unreachable(&self, err: impl std::fmt::Display) -> Error {
        Error::network(format!("can't reach {}: {err}", self.base))
    }

    fn check(&self, mut resp: Response<Body>) -> Result<Value> {
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get("Retry-After")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse().ok());
        let body = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| self.unreachable(e))?;
        if (200..300).contains(&status) {
            if body.is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_str(&body).map_err(|e| Error::Api {
                status,
                message: format!("the server's answer isn't JSON: {e}"),
                retry_after: None,
            });
        }
        Err(Error::Api {
            status,
            message: describe(status, &body),
            retry_after,
        })
    }

    fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        let mut req = self
            .agent
            .get(&self.url(path))
            .header("Accept", "application/json");
        if let Some(key) = &self.key {
            req = req.header("X-API-Key", key);
        }
        for (k, v) in query {
            req = req.query(*k, v);
        }
        let resp = req.call().map_err(|e| self.unreachable(e))?;
        self.check(resp)
    }

    pub fn me(&self) -> Result<Value> {
        self.get("/v1/me", &[])
    }

    pub fn satellites(&self) -> Result<Value> {
        self.get("/v1/satellites", &[])
    }

    /// What one upload may hold, and each tier's quotas (servers before 0.2.5 answer 404).
    pub fn limits(&self) -> Result<Value> {
        self.get("/v1/limits", &[])
    }

    /// The key's account: its tier's quotas and what it has used of them.
    pub fn my_limits(&self) -> Result<Value> {
        self.get("/v1/me/limits", &[])
    }

    pub fn contribution(&self, id: &str) -> Result<Value> {
        self.get(&format!("/v1/contributions/{id}"), &[])
    }

    pub fn contributions(&self, limit: i64, status: Option<&str>) -> Result<Value> {
        let mut query = vec![("limit", limit.to_string())];
        if let Some(s) = status {
            query.push(("status", s.to_owned()));
        }
        self.get("/v1/contributions", &query)
    }

    /// POST one capture: the metadata document plus each file under the name the metadata uses.
    /// The files are streamed from disk, never held in memory.
    pub fn upload(
        &self,
        metadata: &Map<String, Value>,
        files: &[(String, PathBuf)],
    ) -> Result<Value> {
        let boundary = boundary();
        let meta = serde_json::to_string(metadata).expect("JSON");
        let mut body: Box<dyn Read> = Box::new(io::empty());
        let mut length: u64 = 0;
        let mut text = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"metadata\"\r\n\r\n{meta}\r\n"
        );
        for (name, path) in files {
            let unreadable = |e: io::Error| {
                Error::fatal(format!("heimdall: can't read {}: {e}", path.display()))
            };
            let file = File::open(path).map_err(unreadable)?;
            let size = file.metadata().map_err(unreadable)?.len();
            text.push_str(&format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"{name}\"\r\n\
                 Content-Type: application/octet-stream\r\n\r\n"
            ));
            length += text.len() as u64 + size;
            // `take`: exactly the size announced in Content-Length, even if the file grows meanwhile.
            body = Box::new(
                body.chain(Cursor::new(std::mem::take(&mut text).into_bytes()))
                    .chain(file.take(size)),
            );
            text.push_str("\r\n");
        }
        text.push_str(&format!("--{boundary}--\r\n"));
        length += text.len() as u64;
        let body = body.chain(Cursor::new(text.into_bytes()));

        let mut req = self
            .agent
            .post(&self.url("/v1/contributions"))
            .header("Accept", "application/json")
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .header("Content-Length", length.to_string());
        if let Some(key) = &self.key {
            req = req.header("X-API-Key", key);
        }
        let resp = req
            .send(SendBody::from_owned_reader(body))
            .map_err(|e| self.unreachable(e))?;
        self.check(resp)
    }
}

/// A multipart boundary that won't occur in the files: 128 random bits.
fn boundary() -> String {
    use std::hash::{BuildHasher, RandomState};
    let a = RandomState::new().hash_one(std::process::id());
    let b = RandomState::new().hash_one(std::time::SystemTime::now());
    format!("heimdall-{a:016x}{b:016x}")
}

/// The server's reason for refusing a request, from FastAPI's `detail`.
fn describe(status: u16, body: &str) -> String {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("detail").cloned());
    match detail {
        Some(Value::String(s)) => s,
        Some(Value::Array(items)) => items
            .iter()
            .map(|d| {
                let loc: Vec<String> = d
                    .get("loc")
                    .and_then(Value::as_array)
                    .map(|l| {
                        l.iter()
                            .filter(|p| p.as_str() != Some("body"))
                            .map(|p| {
                                p.as_str()
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| p.to_string())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let msg = match d.get("msg") {
                    Some(Value::String(s)) => s.clone(),
                    None | Some(Value::Null) => "None".to_owned(),
                    Some(other) => other.to_string(),
                };
                if loc.is_empty() {
                    msg
                } else {
                    format!("{}: {msg}", loc.join("."))
                }
            })
            .collect::<Vec<_>>()
            .join("; "),
        _ => format!(
            "HTTP {status}: {}",
            body.chars().take(200).collect::<String>()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_server_errors() {
        assert_eq!(
            describe(401, r#"{"detail": "missing or invalid API key"}"#),
            "missing or invalid API key"
        );
        assert_eq!(
            describe(
                422,
                r#"{"detail": [{"loc": ["body", "metadata", 0], "msg": "bad"}, {"msg": "worse"}]}"#
            ),
            "metadata.0: bad; worse"
        );
        assert_eq!(describe(502, "Bad Gateway"), "HTTP 502: Bad Gateway");
    }
}
