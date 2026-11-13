//! OAuth-only bounded exchanges over the host HTTP implementation.
use super::*;
use crate::http::{Client, Request};
use lh_core::error::{Error, Result};
use serde_json::Value;
use std::io::Read;

pub(super) const LIMIT: usize = 32 * 1024;
pub(super) struct Response {
    pub status: u16,
    pub challenges: Vec<String>,
    media: Option<String>,
    bytes: Vec<u8>,
}
impl Response {
    pub(super) fn json(self) -> Result<Value> {
        if self.media.as_deref() != Some("application/json") {
            return Err(Error::new("InvalidOAuthResponse"));
        }
        serde_json::from_slice(&self.bytes).map_err(|_| Error::new("InvalidOAuthResponse"))
    }
}
pub(super) struct Network {
    client: Client,
    pub clock: Clock,
    #[cfg(test)]
    pub script: Option<super::tests::Script>,
}
impl Network {
    pub(super) fn new(clock: &Clock) -> Result<Self> {
        Ok(Self {
            client: Client::with_environment(None, false, &[], clock.clone())?,
            clock: clock.clone(),
            #[cfg(test)]
            script: None,
        })
    }
    pub(super) fn request(
        &mut self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
        media: &str,
        until: Until<'_>,
    ) -> Result<Response> {
        check(&self.clock, until)?;
        if body.len() > LIMIT {
            return Err(Error::new("OAuthLimit"));
        }
        #[cfg(test)]
        if let Some(script) = &mut self.script {
            let response = script.exchange(method, url, headers, body)?;
            check(&self.clock, until)?;
            return Ok(response);
        }
        let options = Request {
            body,
            headers,
            content_type: media,
            response_limit: LIMIT,
            timeout_ms: 30_000,
            deadline: Some(until.0.min(self.clock.now() + Duration::from_secs(30))),
        };
        let mut response = match method {
            "GET" => self.client.get(url, options, until.1),
            "POST" => self.client.post(url, options, until.1),
            _ => return Err(Error::new("InvalidOAuthRequest")),
        }
        .map_err(safe)?;
        let status = response.status;
        let media = response.content_type.clone();
        let challenges = std::mem::take(&mut response.www_authenticate);
        let mut bytes = Vec::new();
        response
            .read_to_end(&mut bytes)
            .map_err(|_| Error::new("InvalidOAuthResponse"))?;
        check(&self.clock, until)?;
        Ok(Response {
            status,
            media,
            challenges,
            bytes,
        })
    }
}
#[cfg(test)]
impl Response {
    pub(super) fn fixture(bytes: &[u8]) -> Result<Self> {
        let (status, media, challenges, _, body) =
            crate::http::mcp_fixture(std::io::BufReader::new(bytes))?;
        let mut bytes = Vec::new();
        body.take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.len() > LIMIT {
            return Err(Error::new("OAuthLimit"));
        }
        Ok(Self {
            status,
            media,
            challenges,
            bytes,
        })
    }
}
