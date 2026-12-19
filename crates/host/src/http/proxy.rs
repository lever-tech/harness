//! Proxies from the environment, when `proxy_env` allows them: plain HTTP
//! proxies only, without credentials. HTTPS goes through a `CONNECT` tunnel,
//! so the proxy sees the host but not the request.
use lh_core::error::{Error, Result};
use lh_core::url::{Scheme, Url};
use std::ffi::OsString;

#[derive(Debug, Default)]
pub(super) struct Proxies {
    http: Option<Url>,
    https: Option<Url>,
    /// Hosts reached directly: exact names, their subdomains, or `*`. IPv6
    /// addresses without brackets.
    direct: Vec<String>,
}
impl Proxies {
    /// `http_proxy`, `https_proxy`, `all_proxy`, and `no_proxy`, each in
    /// lowercase or uppercase, lowercase first.
    pub(super) fn from_environment(variables: &[(OsString, OsString)]) -> Result<Self> {
        Self::parse(|name| {
            variables
                .iter()
                .find(|(key, _)| key == name)
                .and_then(|(_, value)| value.to_str().map(str::to_owned))
        })
    }
    pub(super) fn parse(var: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let get = |name: &str| {
            (var(name).or_else(|| var(&name.to_ascii_uppercase())))
                .filter(|value| !value.trim().is_empty())
        };
        let all = get("all_proxy");
        let proxy = |name| {
            get(name)
                .or_else(|| all.clone())
                .map(|v| parse(&v))
                .transpose()
        };
        Ok(Self {
            http: proxy("http_proxy")?,
            https: proxy("https_proxy")?,
            direct: (get("no_proxy").unwrap_or_default().split(','))
                .map(host)
                .filter(|entry| !entry.is_empty())
                .collect(),
        })
    }
    pub(super) fn get(&self, url: &Url) -> Option<&Url> {
        let host = url.name();
        let direct = self.direct.iter().any(|entry| {
            entry == "*"
                || host == entry
                || host
                    .strip_suffix(entry)
                    .is_some_and(|rest| rest.ends_with('.'))
        });
        match url.scheme() {
            _ if direct => None,
            Scheme::Https => self.https.as_ref(),
            Scheme::Http => self.http.as_ref(),
        }
    }
}
/// The host a `no_proxy` entry names. A port is dropped, so `host:8080`
/// covers the host on every port.
fn host(entry: &str) -> String {
    let entry = entry.trim().trim_start_matches('.').to_ascii_lowercase();
    if let Some(inner) = entry.strip_prefix('[') {
        return inner.split(']').next().unwrap_or_default().into();
    }
    match entry.split_once(':') {
        // One colon is a port; more are an IPv6 address.
        Some((name, port)) if !port.contains(':') => name.into(),
        _ => entry,
    }
}
/// `http://host[:port]`, or `host[:port]`.
fn parse(value: &str) -> Result<Url> {
    let value = value.trim();
    let url = match value.contains("://") {
        true => Url::parse(value),
        false => Url::parse(&format!("http://{value}")),
    };
    match url {
        Ok(url) if url.scheme() == Scheme::Http && url.path() == "/" && url.query().is_none() => {
            Ok(url)
        }
        _ => Err(Error::new("InvalidProxy")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn proxies(vars: &[(&str, &str)]) -> Result<Proxies> {
        let vars: HashMap<_, _> = vars.iter().copied().collect();
        Proxies::parse(|name| vars.get(name).map(|v| v.to_string()))
    }
    fn via(proxies: &Proxies, url: &str) -> Option<String> {
        (proxies.get(&Url::parse(url).unwrap())).map(|proxy| proxy.authority())
    }

    #[test]
    fn each_scheme_has_its_proxy_and_no_proxy_wins() {
        let set = proxies(&[
            ("https_proxy", "http://secure:3128"),
            ("HTTPS_PROXY", "http://ignored:1"),
            ("HTTP_PROXY", "plain:8080"),
            (
                "no_proxy",
                "localhost, .internal.example,[::1],10.0.0.1:443,[fe80::2]:80,fe80::3",
            ),
        ])
        .unwrap();
        assert_eq!(
            via(&set, "https://api.example/x").as_deref(),
            Some("secure:3128")
        );
        assert_eq!(
            via(&set, "http://api.example/x").as_deref(),
            Some("plain:8080")
        );
        for direct in [
            "http://localhost:9/",
            "https://internal.example/",
            "https://a.internal.example/",
            "http://[::1]:8/",
            "https://10.0.0.1/",
            "http://[fe80::2]/",
            "http://[fe80::3]/",
        ] {
            assert_eq!(via(&set, direct), None, "{direct}");
        }
        assert!(via(&set, "https://notinternal.example/").is_some());
        let all = proxies(&[("ALL_PROXY", "http://every:1"), ("NO_PROXY", "*")]).unwrap();
        assert_eq!(via(&all, "https://api.example/"), None);
        let all = proxies(&[("all_proxy", "http://every:1")]).unwrap();
        assert_eq!(
            via(&all, "https://api.example/").as_deref(),
            Some("every:1")
        );
        assert!(via(&proxies(&[]).unwrap(), "https://api.example/").is_none());
    }

    #[test]
    fn supplied_variables_preserve_case_precedence_and_ignore_non_utf8_values() {
        use std::os::unix::ffi::OsStringExt;

        let variables = vec![
            ("http_proxy".into(), "lower:81".into()),
            ("HTTP_PROXY".into(), "upper:82".into()),
            ("https_proxy".into(), OsString::from_vec(vec![0xff])),
            ("HTTPS_PROXY".into(), "secure:83".into()),
            ("NO_PROXY".into(), "local.invalid".into()),
        ];
        let proxies = Proxies::from_environment(&variables).unwrap();
        assert_eq!(
            via(&proxies, "http://origin.invalid/").as_deref(),
            Some("lower:81")
        );
        assert_eq!(
            via(&proxies, "https://origin.invalid/").as_deref(),
            Some("secure:83")
        );
        assert_eq!(via(&proxies, "https://local.invalid/"), None);
        let empty = Proxies::from_environment(&[]).unwrap();
        assert_eq!(via(&empty, "https://origin.invalid/"), None);
    }

    #[test]
    fn only_plain_proxies_without_credentials() {
        for value in [
            "https://proxy:1",
            "socks5://proxy:1",
            "http://user:pass@proxy:1",
            "http://proxy:1/path",
            "proxy:x",
        ] {
            let error = proxies(&[("https_proxy", value)]).unwrap_err();
            assert_eq!(error.name(), "InvalidProxy", "{value}");
        }
    }
}
