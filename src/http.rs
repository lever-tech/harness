//! One exchange at a time. Libraries own DNS/TLS/HTTP; callers own semantics.
use crate::{
    cancel::{self, Flag},
    error::{Error, Result},
};
use reqwest::{
    header::{HeaderName, HeaderValue},
    redirect::Policy,
};
use std::{path::Path, time::Duration};

pub struct Client {
    client: reqwest::Client,
    runtime: tokio::runtime::Runtime,
}
pub struct Request<'a> {
    pub method: &'a str,
    pub body: Vec<u8>,
    pub headers: &'a [(String, String)],
    pub timeout_ms: u32,
    pub response_limit: usize,
    pub content_type: &'a str,
}
impl Default for Request<'_> {
    fn default() -> Self {
        Self {
            method: "POST",
            body: Vec::new(),
            headers: &[],
            timeout_ms: 120_000,
            response_limit: 16 * 1024 * 1024,
            content_type: "application/json",
        }
    }
}
#[derive(Default)]
pub struct Exchange {
    pub status: u16,
    pub bytes: usize,
    pub error_body: Vec<u8>,
}

impl Client {
    pub fn new(ca: Option<&Path>, proxy_env: bool) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .http1_only()
            .pool_max_idle_per_host(0)
            .user_agent(concat!("harness/", env!("CARGO_PKG_VERSION")));
        if !proxy_env {
            builder = builder.no_proxy();
        }
        if let Some(path) = ca {
            let bytes = crate::config::read(path, 1024 * 1024)?;
            let roots = reqwest::Certificate::from_pem_bundle(&bytes)
                .map_err(|_| Error::new("InvalidCertificate"))?;
            if roots.is_empty() {
                return Err(Error::new("InvalidCertificate"));
            }
            builder = builder.tls_built_in_root_certs(false);
            for root in roots {
                builder = builder.add_root_certificate(root);
            }
        }
        let client = builder.build().map_err(|_| Error::new("TransportSetup"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self { client, runtime })
    }

    pub fn transfer(
        &self,
        url: &str,
        options: Request<'_>,
        flag: &Flag,
        exchange: &mut Exchange,
        consumer: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        cancel::check(flag)?;
        if options.body.len() > 4 * 1024 * 1024 || options.timeout_ms == 0 {
            return Err(Error::new("RequestLimit"));
        }
        let url = url::Url::parse(url).map_err(|_| Error::new("InvalidEndpoint"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(Error::new("InvalidEndpoint"));
        }
        let method = reqwest::Method::from_bytes(options.method.as_bytes())
            .map_err(|_| Error::new("InvalidMethod"))?;
        let mut request = self
            .client
            .request(method, url)
            .header("accept-encoding", "identity")
            .header("content-type", options.content_type);
        for (name, value) in options.headers {
            let name =
                HeaderName::from_bytes(name.as_bytes()).map_err(|_| Error::new("InvalidHeader"))?;
            let mut value =
                HeaderValue::from_str(value).map_err(|_| Error::new("InvalidHeader"))?;
            value.set_sensitive(true);
            request = request.header(name, value);
        }
        if options.method != "GET" {
            request = request.body(options.body);
        }
        *exchange = Exchange::default();
        // The timeout counts silence, not total time: a long, steady stream
        // is healthy. Each wait for headers or the next chunk gets the full budget.
        let idle = Duration::from_millis(options.timeout_ms.into());
        let timeout = |_| Error::new("RequestTimeout");
        self.runtime.block_on(async {
            let transfer = async {
                let mut response = tokio::time::timeout(idle, request.send())
                    .await
                    .map_err(timeout)?
                    .map_err(transport_error)?;
                exchange.status = response.status().as_u16();
                while let Some(bytes) = tokio::time::timeout(idle, response.chunk())
                    .await
                    .map_err(timeout)?
                    .map_err(transport_error)?
                {
                    if bytes.len() > options.response_limit.saturating_sub(exchange.bytes) {
                        return Err(Error::new("ResponseLimit"));
                    }
                    exchange.bytes += bytes.len();
                    if exchange.status == 200 {
                        consumer(&bytes)?;
                    } else {
                        let kept = bytes.len().min(4096 - exchange.error_body.len());
                        exchange.error_body.extend_from_slice(&bytes[..kept]);
                        if kept < bytes.len() {
                            return Err(Error::new("HttpStatus"));
                        }
                    }
                }
                cancel::check(flag)?;
                if exchange.status != 200 {
                    return Err(Error::new("HttpStatus"));
                }
                Ok(())
            };
            tokio::select! {
                result = transfer => result,
                _ = wait_cancel(flag) => Err(Error::new("Canceled")),
            }
        })
    }
    pub fn collect(
        &self,
        url: &str,
        request: Request<'_>,
        flag: &Flag,
        exchange: &mut Exchange,
    ) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.transfer(url, request, flag, exchange, &mut |chunk| {
            bytes.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(bytes)
    }
}
/// Whether an HTTP status is worth retrying: request timeout, too-early,
/// rate limit, or any server error. Everything else is a caller/provider
/// decision the harness must not paper over.
pub fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429) || (500..=599).contains(&status)
}

async fn wait_cancel(flag: &Flag) {
    while cancel::check(flag).is_ok() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
fn transport_error(error: reqwest::Error) -> Error {
    // reqwest's display can contain URLs; never expose it at the process boundary.
    Error::new(if error.is_timeout() {
        "RequestTimeout"
    } else {
        "TransportFailed"
    })
}
