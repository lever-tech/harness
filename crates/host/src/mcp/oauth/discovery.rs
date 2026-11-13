//! Pinned-resource/issuer discovery; no redirects or credential forwarding.
use super::*;
use lh_config::layer::{McpOAuth, mcp_headers, mcp_url};
use lh_core::{
    error::{Error, Result},
    url::Url,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Resource {
    resource: String,
    authorization_servers: Vec<String>,
    scopes_supported: Option<Vec<String>>,
}
#[derive(Deserialize)]
pub(super) struct Metadata {
    pub(super) issuer: String,
    pub(super) authorization_endpoint: String,
    pub(super) token_endpoint: String,
    code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    pub(super) authorization_response_iss_parameter_supported: bool,
    #[serde(default)]
    pub(super) registration_endpoint: Option<String>,
    response_types_supported: Vec<String>,
    grant_types_supported: Option<Vec<String>>,
    #[serde(skip)]
    pub(super) scopes: Vec<String>,
}
fn get_json(client: &mut net::Network, url: &str, until: Until<'_>) -> Result<Option<Value>> {
    let response = client.request("GET", url, &[], &[], "application/json", until)?;
    if matches!(response.status, 404 | 405) {
        return Ok(None);
    }
    if response.status != 200 {
        return Err(Error::new("OAuthDiscoveryFailed"));
    }
    response.json().map(Some)
}
fn origin(url: &Url) -> String {
    format!("{}://{}", url.scheme, url.authority())
}
fn resource_urls(resource: &str) -> Result<Vec<String>> {
    let url = Url::endpoint(resource)?;
    let root = format!("{}/.well-known/oauth-protected-resource", origin(&url));
    let mut urls = Vec::new();
    if url.path != "/" {
        urls.push(format!("{root}{}", url.path));
    }
    urls.push(root);
    Ok(urls)
}
fn issuer_urls(issuer: &str) -> Result<Vec<String>> {
    let url = Url::endpoint(issuer)?;
    let path = if url.path == "/" { "" } else { &url.path };
    let root = origin(&url);
    let mut urls = vec![
        format!("{root}/.well-known/oauth-authorization-server{path}"),
        format!("{root}/.well-known/openid-configuration{path}"),
    ];
    if !path.is_empty() {
        urls.push(format!(
            "{root}{}/.well-known/openid-configuration",
            path.trim_end_matches('/')
        ));
    }
    Ok(urls)
}
/// Parse bounded HTTP auth challenges, including quoted commas and escapes.
/// Ambiguous duplicate Bearer parameters fail closed; other schemes are ignored.
fn challenge(headers: &[String]) -> Result<BTreeMap<String, String>> {
    let mut result = BTreeMap::new();
    for header in headers {
        let mut pieces = Vec::new();
        let (mut start, mut quoted, mut escaped) = (0, false, false);
        for (i, b) in header.bytes().enumerate() {
            if escaped {
                escaped = false;
                continue;
            }
            if quoted && b == b'\\' {
                escaped = true;
                continue;
            }
            if b == b'"' {
                quoted = !quoted;
            }
            if b == b',' && !quoted {
                pieces.push(&header[start..i]);
                start = i + 1;
            }
        }
        if quoted || escaped {
            return Err(Error::new("OAuthChallengeInvalid"));
        }
        pieces.push(&header[start..]);
        let mut bearer = false;
        for piece in pieces {
            let piece = piece.trim();
            let piece = if let Some((scheme, rest)) = piece.split_once(' ')
                && !scheme.contains('=')
                && !rest.trim_start().starts_with('=')
            {
                bearer = scheme.eq_ignore_ascii_case("bearer");
                rest.trim()
            } else {
                piece
            };
            if !bearer || piece.is_empty() {
                continue;
            }
            let (name, value) = piece
                .split_once('=')
                .ok_or(Error::new("OAuthChallengeInvalid"))?;
            let value = value.trim();
            let value = if value.starts_with('"') && value.ends_with('"') && value.len() >= 2 {
                let mut out = String::new();
                let mut escaped = false;
                for c in value[1..value.len() - 1].chars() {
                    if escaped {
                        out.push(c);
                        escaped = false;
                    } else if c == '\\' {
                        escaped = true;
                    } else {
                        out.push(c);
                    }
                }
                out
            } else {
                value.to_owned()
            };
            if result
                .insert(name.trim().to_ascii_lowercase(), value)
                .is_some()
            {
                return Err(Error::new("OAuthChallengeInvalid"));
            }
        }
    }
    Ok(result)
}
fn valid_scope(scope: &str) -> bool {
    !scope.is_empty()
        && scope.len() <= 128
        && scope
            .bytes()
            .all(|b| b == 0x21 || (0x23..=0x5b).contains(&b) || (0x5d..=0x7e).contains(&b))
}
fn as_url(text: &str) -> Result<Url> {
    lh_config::layer::mcp_oauth_url(text)
}
/// A server-supplied challenge cannot authorize discovery on another origin,
/// downgrade HTTPS, or reach a newly discovered loopback/private endpoint.
fn resource_metadata_url(resource: &Url, text: &str) -> Result<Url> {
    let metadata = Url::endpoint(text)?;
    if metadata.scheme != resource.scheme
        || metadata.host != resource.host
        || metadata.port != resource.port
    {
        return Err(Error::new("OAuthResourceMetadataOriginMismatch"));
    }
    Ok(metadata)
}
/// RFC 3986 section 6.2.3: an empty HTTPS root path and `/` identify
/// the same server URL. ONLY PRM selection uses this equivalence. Discovery
/// is built from the configured issuer, which metadata and callbacks must
/// match byte-for-byte. No host/case/port/tenant/encoding aliases are accepted.
fn advertised_server(advertised: &str, issuer: &str) -> bool {
    if advertised == issuer {
        return true;
    }
    let (Ok(url), Ok(other)) = (as_url(issuer), as_url(advertised)) else {
        return false;
    };
    url.path == "/"
        && other.path == "/"
        && (advertised.strip_suffix('/') == Some(issuer)
            || issuer.strip_suffix('/') == Some(advertised))
}
pub(super) fn discover(
    remote: &RemoteMcp,
    oauth: &McpOAuth,
    client: &mut net::Network,
    until: Until<'_>,
) -> Result<Metadata> {
    let resource_url = mcp_url(&remote.url, remote.allow_http)?;
    mcp_headers(&remote.headers)?;
    as_url(&oauth.issuer)?;
    // An unauthenticated, non-mutating probe, never a tool call or replay.
    let mut params = json!({});
    super::super::dialect::metadata(&mut params);
    let probe =
        json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":params}).to_string();
    let mut headers = vec![
        (
            "accept".into(),
            "application/json, text/event-stream".into(),
        ),
        (
            "mcp-protocol-version".into(),
            super::super::dialect::CURRENT.into(),
        ),
        ("mcp-method".into(), "server/discover".into()),
    ];
    // Public routing metadata belongs ONLY to this configured MCP endpoint,
    // never the subsequently discovered PRM, authorization server or token URL.
    headers.extend(remote.headers.iter().map(|(n, v)| (n.clone(), v.clone())));
    let response = client.request(
        "POST",
        &remote.url,
        &headers,
        probe.as_bytes(),
        "application/json",
        until,
    )?;
    if response.status == 403 {
        return Err(Error::new("Denied"));
    }
    if !matches!(response.status, 200 | 401) {
        return Err(Error::new("OAuthDiscoveryFailed"));
    }
    let challenge = challenge(&response.challenges)?;
    drop(response);
    let urls = match challenge.get("resource_metadata") {
        Some(url) => vec![url.clone()],
        None => resource_urls(&remote.url)?,
    };
    let mut resource = None;
    for url in urls {
        resource_metadata_url(&resource_url, &url)?;
        if let Some(value) = get_json(client, &url, until)? {
            resource = Some(
                serde_json::from_value::<Resource>(value)
                    .map_err(|_| Error::new("OAuthDiscoveryFailed"))?,
            );
            break;
        }
    }
    let resource = resource.ok_or(Error::new("OAuthDiscoveryFailed"))?;
    // Fail closed rather than guessing a parent resource or switching AS.
    if resource.resource != remote.url
        || !resource
            .authorization_servers
            .iter()
            .any(|server| advertised_server(server, &oauth.issuer))
    {
        return Err(Error::new("OAuthIssuerMismatch"));
    }
    let mut scopes = if let Some(scope) = challenge.get("scope") {
        scope.split(' ').map(str::to_owned).collect::<Vec<_>>()
    } else if oauth.scopes.is_empty() {
        resource.scopes_supported.unwrap_or_default()
    } else {
        Vec::new()
    };
    scopes.extend(oauth.scopes.iter().cloned());
    scopes.sort();
    scopes.dedup();
    if scopes.len() > 32 || scopes.iter().any(|s| !valid_scope(s)) {
        return Err(Error::new("OAuthScopeInvalid"));
    }
    for url in issuer_urls(&oauth.issuer)? {
        if let Some(value) = get_json(client, &url, until)? {
            let mut meta: Metadata =
                serde_json::from_value(value).map_err(|_| Error::new("OAuthDiscoveryFailed"))?;
            if meta.issuer != oauth.issuer {
                return Err(Error::new("OAuthIssuerMismatch"));
            }
            as_url(&meta.authorization_endpoint)?;
            as_url(&meta.token_endpoint)?;
            if !meta
                .code_challenge_methods_supported
                .iter()
                .any(|m| m == "S256")
                || !meta.response_types_supported.iter().any(|m| m == "code")
                || meta
                    .grant_types_supported
                    .as_ref()
                    .is_some_and(|m| !m.iter().any(|m| m == "authorization_code"))
            {
                return Err(Error::new("OAuthProviderUnsupported"));
            }
            // A pre-registered public client sends no secret. Global AS metadata
            // may list confidential clients only; never infer another method.
            meta.scopes = scopes;
            return Ok(meta);
        }
    }
    Err(Error::new("OAuthDiscoveryFailed"))
}
