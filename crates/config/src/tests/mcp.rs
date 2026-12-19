//! Native remote configuration is inert data, with redacted credential views.
use super::*;
use serde_json::json;

#[test]
fn remote_config_selects_exactly_one_transport_and_redacts_headers() {
    for dialect in [None, Some("current"), Some("legacy")] {
        let mut value = json!({"url":"https://mcp.invalid/rpc", "headers":{"Authorization":"Bearer synthetic"}});
        if let Some(dialect) = dialect {
            value["dialect"] = json!(dialect);
        }
        let server: McpServer = serde_json::from_value(value).unwrap();
        let McpTransport::Http(remote) = server.transport else {
            panic!("remote");
        };
        assert_eq!(remote.headers["Authorization"], "Bearer synthetic");
        assert!(!format!("{remote:?}").contains("synthetic"));
    }
    for fields in [
        json!({}),
        json!({"command":["cat"],"url":"https://mcp.invalid"}),
        json!({"command":["cat"],"dialect":"current"}),
        json!({"url":"https://mcp.invalid", "dialect":"guess"}),
        json!({"url":"http://mcp.invalid"}),
        json!({"url":"https://user:secret@mcp.invalid"}),
        json!({"url":"https://mcp.invalid?key=secret"}),
        json!({"url":"https://mcp.invalid#secret"}),
        json!({"url":"https://mcp.invalid", "oauth":{}}),
        json!({"url":"https://mcp.invalid", "headers":{"Host":"wrong"}}),
        json!({"url":"https://mcp.invalid", "headers":{"MCP-Method":"wrong"}}),
        json!({"url":"https://mcp.invalid", "headers":{"Authorization":"one", "authorization":"two"}}),
        json!({"url":"https://mcp.invalid", "headers":{"X-Test":"bad\r\nheader"}}),
    ] {
        assert!(serde_json::from_value::<McpServer>(fields).is_err());
    }
    for url in ["http://127.0.0.1/rpc", "http://[::1]/rpc"] {
        assert!(mcp_url(url, false).is_ok());
    }
    assert!(mcp_url("http://mcp.invalid/rpc", true).is_ok());
}

#[test]
fn static_header_limits_include_names_and_framing() {
    assert!(mcp_headers(&BTreeMap::from([("X".into(), "x".repeat(8192))])).is_ok());
    assert!(mcp_headers(&BTreeMap::from([("X".into(), "x".repeat(8193))])).is_err());
    let mut headers: BTreeMap<_, _> = (0..32).map(|n| (format!("X-{n}"), "x".into())).collect();
    assert!(mcp_headers(&headers).is_ok());
    headers.insert("X-extra".into(), "x".into());
    assert!(mcp_headers(&headers).is_err());
    let headers = (0..5)
        .map(|n| (format!("X-{n}"), "x".repeat(8192)))
        .collect();
    assert!(mcp_headers(&headers).is_err());
    assert!(mcp_header_name(&"x".repeat(128)));
    assert!(!mcp_header_name(&"x".repeat(129)));
}

#[test]
fn remote_credentials_choose_exactly_one_auth_source_and_pin_https_issuers() {
    for fields in [
        json!({"credential_command":["vault","read","mcp"]}),
        json!({"oauth":{"issuer":"https://issuer.invalid","client_id":"registered","scopes":["tools"]}}),
        json!({"oauth":{"issuer":"https://issuer.invalid"}}),
    ] {
        let mut value = json!({"url":"https://mcp.invalid/rpc"});
        value
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        assert!(serde_json::from_value::<McpServer>(value).is_ok());
    }
    for fields in [
        json!({"credential_command":[],"oauth":{"issuer":"https://issuer.invalid"}}),
        json!({"credential_command":["vault"],"oauth":{"issuer":"https://issuer.invalid"}}),
        json!({"credential_command":["vault"],"headers":{"Authorization":"Bearer static"}}),
        json!({"oauth":{"issuer":"http://127.0.0.1/"}}),
        json!({"oauth":{"issuer":"https://issuer.invalid","client_id":"https://client.invalid/metadata"}}),
        json!({"oauth":{"issuer":"https://issuer.invalid","scopes":["bad scope"]}}),
        json!({"oauth":{"issuer":"https://issuer.invalid","credential_helper":"must-not-exist"}}),
    ] {
        let mut value = json!({"url":"https://mcp.invalid/rpc"});
        value
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        assert!(serde_json::from_value::<McpServer>(value).is_err());
    }
}

#[test]
fn credential_executable_paths_keep_the_declaring_files_base() {
    for (program, expected) in [("./vault", "/included/vault"), ("vault", "vault")] {
        let value = json!({"profiles":{"a":{"model":{"id":"m","provider":{"endpoint":"https://provider.invalid/x"}},"mcp":[{"name":"remote","server":{
            "url":"https://mcp.invalid/rpc", "credential_command":[program,"read"]
        }}]}}});
        let path = std::path::Path::new("/included/config.yaml");
        let tree = crate::tree::Tree::load(path, &mut |path| {
            Ok(crate::tree::Source {
                path: path.to_owned(),
                label: "included".into(),
                text: value.to_string(),
            })
        })
        .unwrap();
        let cfg = crate::settings::Config::parse(path, &tree, None, None, |_| {
            Ok(crate::prompts::Prompts {
                compact: "Summarize.".into(),
                ..Default::default()
            })
        })
        .unwrap();
        let McpTransport::Http(remote) = &cfg.profile.mcp_servers["remote"].transport else {
            panic!("remote");
        };
        assert_eq!(
            remote.credential_command.as_ref().unwrap().program(),
            std::path::Path::new(expected)
        );
    }
}
