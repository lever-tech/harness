//! Bounded dialect choice before tools; a dispatched tool is never a probe.
use super::*;
use lh_config::layer::{McpDialect, RemoteMcp};

pub(super) const CURRENT: &str = "2026-07-28";

impl Server {
    pub(super) fn remote(
        remote: &RemoteMcp,
        name: &str,
        context: Option<&credentials::Context>,
        client: Arc<crate::http::Client>,
        until: Until<'_>,
        clock: &Clock,
    ) -> Result<Self, Failure> {
        let oauth_server = remote.oauth.as_ref().map(|_| name);
        let credentials = credentials::Shared::new(
            credentials::make(remote, context, name, client.clone(), clock)
                .map_err(|error| credentials::failure(error, oauth_server))?,
        );
        Self::remote_with(remote, until, clock, |dialect| {
            let mut http = http::Http::new(remote, name, dialect, client.clone())?;
            http.credentials(Box::new(credentials.clone()));
            Ok(Box::new(http))
        })
    }

    pub(super) fn remote_with(
        remote: &RemoteMcp,
        until: Until<'_>,
        clock: &Clock,
        mut build: impl FnMut(McpDialect) -> Result<Box<dyn Transport>, Failure>,
    ) -> Result<Self, Failure> {
        let dialects: &[McpDialect] = match remote.dialect {
            Some(McpDialect::Current) => &[McpDialect::Current],
            Some(McpDialect::Legacy) => &[McpDialect::Legacy],
            None => &[McpDialect::Current, McpDialect::Legacy],
        };
        let mut failure = Failure::Incompatible(Incompatibility::Version);
        for dialect in dialects {
            let wire = build(*dialect)?;
            let mut server = Self::new(wire, Settings::Http(remote.clone()), clock);
            let started = match dialect {
                McpDialect::Current => server.discover(until),
                McpDialect::Legacy => server.initialize(until),
            };
            match started {
                Ok(()) => return Ok(server),
                Err(error) if incompatible(&error) => failure = error,
                Err(error) => return Err(error),
            }
        }
        Err(failure)
    }

    fn discover(&mut self, until: Until<'_>) -> Result<(), Failure> {
        let reply = self.request("server/discover", json!({}), until)?;
        if !reply
            .get("supportedVersions")
            .and_then(Value::as_array)
            .is_some_and(|versions| versions.iter().any(|v| v.as_str() == Some(CURRENT)))
        {
            return Err(Failure::Incompatible(Incompatibility::Version));
        }
        Ok(())
    }
}

/// Only explicit incompatibility permits the second, pre-tool attempt.
fn incompatible(error: &Failure) -> bool {
    matches!(
        error,
        Failure::Incompatible(
            Incompatibility::UnknownMethod
                | Incompatibility::Version
                | Incompatibility::Http(400 | 404 | 406 | 415)
        )
    )
}

pub(super) fn metadata(params: &mut Value) {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": CURRENT,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": NAME, "version": env!("CARGO_PKG_VERSION")}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_typed_mismatches_allow_fallback() {
        for kind in [
            Incompatibility::UnknownMethod,
            Incompatibility::Version,
            Incompatibility::Http(400),
            Incompatibility::Http(404),
            Incompatibility::Http(406),
            Incompatibility::Http(415),
        ] {
            assert!(!incompatible(&Failure::Failed(kind.message())));
            assert!(incompatible(&Failure::Incompatible(kind)));
        }
        assert!(!incompatible(&Failure::Incompatible(
            Incompatibility::Http(401)
        )));
    }
}
