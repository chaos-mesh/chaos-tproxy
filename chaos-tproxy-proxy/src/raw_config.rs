use std::collections::HashMap;
use std::convert::{TryFrom, TryInto};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;
use std::{fs, io};

use anyhow::{anyhow, Error};
use http::header::{HeaderMap, HeaderName};
use http::StatusCode;
use rustls::OwnedTrustAnchor;
use rustls_pemfile::{certs, rsa_private_keys};
use serde::{Deserialize, Serialize};
use tokio_rustls::rustls::{Certificate, PrivateKey};
use wildmatch::WildMatch;

use crate::handler::http::action::{
    Actions, PatchAction, PatchBodyAction, PatchBodyActionContents, ReplaceAction,
    ReplaceBodyAction,
};
use crate::handler::http::rule::{Rule, Target};
use crate::handler::http::selector::Selector;
use crate::proxy::http::config::{Config, HTTPConfig, TLSConfig};

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize, Default)]
pub struct RawConfig {
    pub proxy_ports: Option<String>,
    pub listen_port: u16,
    pub safe_mode: bool,
    pub rules: Vec<RawRule>,
    pub role: Option<Role>,
    pub tls: Option<TLSRawConfig>,
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize)]
pub enum Role {
    Client(Vec<Ipv4Addr>),
    Server(Vec<Ipv4Addr>),
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize)]
#[serde(tag = "type", content = "value")]
pub enum RawFile {
    Path(PathBuf),
    Contents(Vec<u8>),
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize, Default)]
pub struct TLSRawConfig {
    pub ca_file: Option<RawFile>,
    pub cert_file: RawFile,
    pub key_file: RawFile,
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize)]
pub struct RawRule {
    pub target: RawTarget,
    pub selector: RawSelector,
    pub actions: RawActions,
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize)]
pub enum RawTarget {
    Request,
    Response,
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize)]
pub struct RawSelector {
    pub port: Option<u16>,
    /// Mathc path of `Uri` with wildcard matches.
    ///
    /// Both relative and absolute URIs contain a path component, though it
    /// might be the empty string. The path component is **case sensitive**.
    ///
    /// ```notrust
    /// abc://username:password@example.com:123/path/data?key=value&key2=value2#fragid1
    ///                                        |--------|
    ///                                             |
    ///                                           path
    /// ```
    /// [wildcard matches](https://www.wikiwand.com/en/Matching_wildcards)
    pub path: Option<String>,
    pub method: Option<String>,
    pub code: Option<u16>,
    pub request_headers: Option<HashMap<String, String>>,
    pub response_headers: Option<HashMap<String, String>>,
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize)]
pub struct RawActions {
    pub abort: Option<bool>,
    #[serde(default)]
    #[serde(with = "jiff::fmt::serde::unsigned_duration::friendly::compact::optional")]
    pub delay: Option<Duration>,
    pub replace: Option<RawReplaceAction>,
    pub patch: Option<RawPatchAction>,
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize)]
pub struct RawPatchAction {
    // patch body
    pub body: Option<RawPatchBody>,

    // append queries by key-value
    pub queries: Option<Vec<(String, String)>>,

    // append headers by key-value
    pub headers: Option<Vec<(String, String)>>,
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize)]
pub struct RawPatchBody {
    // the contents of body patch
    pub contents: RawPatchBodyContents,
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize)]
#[serde(tag = "type", content = "value")]
pub enum RawPatchBodyContents {
    // merge patch json as [rfc7396](https://tools.ietf.org/html/rfc7396)
    JSON(String),
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize)]
pub struct RawReplaceAction {
    pub path: Option<String>,
    pub method: Option<String>,
    pub body: Option<RawReplaceBody>,
    pub code: Option<u16>,
    pub queries: Option<HashMap<String, String>>,
    pub headers: Option<HashMap<String, String>>,
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize)]
pub struct RawReplaceBody {
    // the contents of body patch
    pub contents: RawReplaceBodyContents,
}

#[derive(Debug, Eq, PartialEq, Clone, Deserialize, Serialize)]
#[serde(tag = "type", content = "value")]
pub enum RawReplaceBodyContents {
    // replace body with text
    TEXT(String),

    // replace body with base64 encoded data
    BASE64(String),
}

pub(crate) fn try_from_hash_map(
    t: Option<HashMap<String, String>>,
) -> Result<Option<HeaderMap>, anyhow::Error> {
    t.as_ref()
        .map(|headers| -> Result<_, anyhow::Error> {
            headers
                .try_into()
                .map_err(|e: http::Error| -> anyhow::Error { anyhow!(e) })
        })
        .transpose()
}

pub(crate) fn try_from_vec(
    t: Option<Vec<(String, String)>>,
) -> Result<Option<HeaderMap>, anyhow::Error> {
    t.map(|headers| -> Result<_, anyhow::Error> {
        let mut map = HeaderMap::new();
        for (key, value) in headers {
            map.append(key.parse::<HeaderName>()?, value.parse()?);
        }
        Ok(map)
    })
    .transpose()
}

impl Default for RawFile {
    fn default() -> Self {
        RawFile::Contents(Default::default())
    }
}

impl TryFrom<RawFile> for Vec<u8> {
    type Error = Error;

    fn try_from(value: RawFile) -> Result<Self, Self::Error> {
        match value {
            RawFile::Contents(c) => Ok(c),
            RawFile::Path(p) => Ok(fs::read(p)?),
        }
    }
}

impl TryFrom<RawConfig> for Config {
    type Error = Error;

    fn try_from(raw: RawConfig) -> Result<Self, Self::Error> {
        Ok(Self {
            http_config: HTTPConfig {
                listen_port: raw.listen_port,
                role: raw.role,
                rules: raw
                    .rules
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<Vec<_>, Self::Error>>()?,
            },

            tls_config: match raw.tls {
                None => None,
                Some(tls) => Some(tls.try_into()?),
            },
        })
    }
}

impl TryFrom<TLSRawConfig> for TLSConfig {
    type Error = Error;

    fn try_from(raw: TLSRawConfig) -> Result<Self, Self::Error> {
        let certs: Vec<Certificate> = certs(&mut &*Vec::<u8>::try_from(raw.cert_file)?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid cert"))
            .map(|mut certs| certs.drain(..).map(Certificate).collect())?;
        if certs.is_empty() {
            return Err(anyhow!("empty cert"));
        }

        let keys: Vec<PrivateKey> = rsa_private_keys(&mut &*Vec::<u8>::try_from(raw.key_file)?)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid key"))
            .map(|mut keys| keys.drain(..).map(PrivateKey).collect())?;

        if keys.is_empty() {
            return Err(anyhow!("empty key"));
        }
        let key = keys[0].clone();

        let mut root_cert_store = rustls::RootCertStore::empty();
        if let Some(cafile) = raw.ca_file {
            let certs = rustls_pemfile::certs(&mut &*Vec::<u8>::try_from(cafile)?)?;
            if certs.is_empty() {
                return Err(anyhow!("empty ca"));
            }
            for cert in certs {
                root_cert_store.add(&Certificate(cert))?;
            }
        } else {
            root_cert_store.add_server_trust_anchors(webpki_roots::TLS_SERVER_ROOTS.0.iter().map(
                |ta| {
                    OwnedTrustAnchor::from_subject_spki_name_constraints(
                        ta.subject,
                        ta.spki,
                        ta.name_constraints,
                    )
                },
            ));
        }

        let tls_config = Self {
            tls_client_config: rustls::ClientConfig::builder()
                .with_safe_defaults()
                .with_root_certificates(root_cert_store)
                .with_no_client_auth(),
            tls_server_config: rustls::ServerConfig::builder()
                .with_safe_defaults()
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?,
        };
        Ok(tls_config)
    }
}

impl TryFrom<RawRule> for Rule {
    type Error = Error;

    fn try_from(rule: RawRule) -> Result<Self, Self::Error> {
        Ok(Self {
            target: rule.target.into(),
            selector: rule.selector.try_into()?,
            actions: rule.actions.try_into()?,
        })
    }
}

impl From<RawTarget> for Target {
    fn from(target: RawTarget) -> Self {
        match target {
            RawTarget::Request => Target::Request,
            RawTarget::Response => Target::Response,
        }
    }
}

impl TryFrom<RawSelector> for Selector {
    type Error = Error;

    fn try_from(raw: RawSelector) -> Result<Self, Self::Error> {
        Ok(Self {
            port: raw.port,
            path: raw.path.as_ref().map(|p| WildMatch::new(p)),
            method: raw
                .method
                .as_ref()
                .map(|method| method.parse())
                .transpose()?,
            request_headers: try_from_hash_map(raw.request_headers)?,
            code: raw.code.map(StatusCode::from_u16).transpose()?,
            response_headers: try_from_hash_map(raw.response_headers)?,
        })
    }
}

impl TryFrom<RawActions> for Actions {
    type Error = Error;

    fn try_from(raw: RawActions) -> Result<Self, Self::Error> {
        Ok(Self {
            abort: raw.abort.unwrap_or(false),
            delay: raw.delay,
            replace: raw.replace.map(TryInto::try_into).transpose()?,
            patch: raw.patch.map(TryInto::try_into).transpose()?,
        })
    }
}

impl TryFrom<RawPatchAction> for PatchAction {
    type Error = Error;

    fn try_from(raw: RawPatchAction) -> Result<Self, Self::Error> {
        Ok(Self {
            body: raw.body.map(TryInto::try_into).transpose()?,
            queries: raw.queries.map(serde_urlencoded::to_string).transpose()?,
            headers: try_from_vec(raw.headers)?,
        })
    }
}

impl TryFrom<RawPatchBodyContents> for PatchBodyActionContents {
    type Error = Error;

    fn try_from(raw: RawPatchBodyContents) -> Result<Self, Self::Error> {
        match raw {
            RawPatchBodyContents::JSON(ref raw) => {
                Ok(PatchBodyActionContents::JSON(serde_json::from_str(raw)?))
            }
        }
    }
}

impl TryFrom<RawPatchBody> for PatchBodyAction {
    type Error = Error;

    fn try_from(raw: RawPatchBody) -> Result<Self, Self::Error> {
        Ok(Self {
            contents: raw.contents.try_into()?,
        })
    }
}

impl TryFrom<RawReplaceBody> for ReplaceBodyAction {
    type Error = Error;

    fn try_from(raw: RawReplaceBody) -> Result<Self, Self::Error> {
        Ok(Self {
            contents: match raw.contents {
                RawReplaceBodyContents::TEXT(text) => text.into_bytes(),
                RawReplaceBodyContents::BASE64(encoded) => base64::decode(encoded)?,
            },
        })
    }
}

impl TryFrom<RawReplaceAction> for ReplaceAction {
    type Error = Error;

    fn try_from(raw: RawReplaceAction) -> Result<Self, Self::Error> {
        Ok(Self {
            path: raw.path,
            method: raw
                .method
                .as_ref()
                .map(|method| method.parse())
                .transpose()?,
            body: raw.body.map(TryFrom::try_from).transpose()?,
            code: raw.code.map(StatusCode::from_u16).transpose()?,
            queries: raw.queries,
            headers: try_from_hash_map(raw.headers)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use http::Method;
    use serde_json::json;

    use super::*;

    #[test]
    fn raw_files_read_inline_or_from_disk() {
        assert_eq!(RawFile::default(), RawFile::Contents(vec![]));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cert");
        assert!(Vec::<u8>::try_from(RawFile::Path(path.clone())).is_err());
        fs::write(&path, CERT).unwrap();
        for file in [RawFile::Contents(CERT.to_vec()), RawFile::Path(path)] {
            assert_eq!(Vec::<u8>::try_from(file).unwrap(), CERT);
        }
    }

    #[test]
    fn config_preserves_role_port_and_rule_order_with_or_without_tls() {
        let role = Role::Server(vec![Ipv4Addr::LOCALHOST]);
        let mut raw = RawConfig {
            listen_port: 8080,
            role: Some(role.clone()),
            rules: serde_json::from_value(json!([
                {"target": "Response", "selector": {"code": 503, "response_headers": {"x-id": "1"}},
                 "actions": {"replace": {"code": 200, "headers": {"x-id": "2"}}}},
                {"target": "Request", "selector": {"method": "GET", "request_headers": {"x-id": "3"}},
                 "actions": {"replace": {"method": "POST"}}}
            ])).unwrap(),
            ..Default::default()
        };
        let config = Config::try_from(raw.clone()).unwrap();
        assert!(config.tls_config.is_none());
        let http = config.http_config;
        assert_eq!(http.listen_port, 8080);
        assert_eq!(http.role, Some(role));
        let [response, request] = http.rules.as_slice() else {
            panic!("expected two rules");
        };
        assert_eq!(response.target, Target::Response);
        assert_eq!(
            response.selector.code,
            Some(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(
            response.selector.response_headers.as_ref().unwrap()["x-id"],
            "1"
        );
        let replace = response.actions.replace.as_ref().unwrap();
        assert_eq!(replace.code, Some(StatusCode::OK));
        assert_eq!(replace.headers.as_ref().unwrap()["x-id"], "2");
        assert_eq!(request.target, Target::Request);
        assert_eq!(request.selector.method, Some(Method::GET));
        assert_eq!(
            request.selector.request_headers.as_ref().unwrap()["x-id"],
            "3"
        );
        assert_eq!(
            request.actions.replace.as_ref().unwrap().method,
            Some(Method::POST)
        );

        raw.tls = Some(tls_raw_config(None));
        assert!(Config::try_from(raw.clone()).unwrap().tls_config.is_some());
        raw.rules[1].selector.method = Some("bad method".into());
        assert!(Config::try_from(raw).is_err());
    }

    #[test]
    fn selectors_and_replacements_validate_http_fields() {
        for fields in [json!({"method": "bad method"}), json!({"code": 99})] {
            let raw: RawSelector = serde_json::from_value(fields.clone()).unwrap();
            assert!(Selector::try_from(raw).is_err());
            let replace: RawReplaceAction = serde_json::from_value(fields).unwrap();
            assert!(ReplaceAction::try_from(replace).is_err());
        }
        for fields in [
            json!({"request_headers": {"bad name": "ok"}}),
            json!({"response_headers": {"x-tag": "bad\nvalue"}}),
        ] {
            let raw: RawSelector = serde_json::from_value(fields).unwrap();
            assert!(Selector::try_from(raw).is_err());
        }
    }

    #[test]
    fn actions_decode_replacements_and_reject_malformed_input() {
        for (kind, value, bytes) in [
            ("TEXT", "hi", &b"hi"[..]),
            ("BASE64", "AP8=", &b"\0\xff"[..]),
        ] {
            let raw: RawActions = serde_json::from_value(json!({
                "replace": {"body": {"contents": {"type": kind, "value": value}}}
            }))
            .unwrap();
            let actions = Actions::try_from(raw).unwrap();
            assert!(!actions.abort);
            assert_eq!(actions.replace.unwrap().body.unwrap().contents, bytes);
        }
        for fields in [
            json!({"replace": {"body": {"contents": {"type": "BASE64", "value": "!"}}}}),
            json!({"replace": {"headers": {"bad name": "x"}}}),
            json!({"patch": {"body": {"contents": {"type": "JSON", "value": "{"}}}}),
        ] {
            let raw: RawActions = serde_json::from_value(fields).unwrap();
            assert!(Actions::try_from(raw).is_err());
        }
    }

    #[test]
    fn patch_body_accepts_any_json_value() {
        for value in [json!({"key": 1}), json!([1, 2]), json!(null)] {
            let raw = RawPatchBodyContents::JSON(value.to_string());
            assert_eq!(
                PatchBodyActionContents::try_from(raw).unwrap(),
                PatchBodyActionContents::JSON(value)
            );
        }
    }

    #[test]
    fn patch_queries_encode_special_characters_and_preserve_duplicates() {
        let raw: RawPatchAction = serde_json::from_value(json!({
            "queries": [["a b", "+&=/"], ["a b", ""]]
        }))
        .unwrap();
        assert_eq!(
            PatchAction::try_from(raw).unwrap().queries.as_deref(),
            Some("a+b=%2B%26%3D%2F&a+b=")
        );
    }

    #[test]
    fn delay_round_trips_through_proxy_config() {
        for (input, expected) in [
            (r#"{}"#, None),
            (r#"{"delay":null}"#, None),
            (r#"{"delay":"0s"}"#, Some(Duration::ZERO)),
            (r#"{"delay":"500ms"}"#, Some(Duration::from_millis(500))),
            (r#"{"delay":"1.5s"}"#, Some(Duration::from_millis(1500))),
            (r#"{"delay":"2h45m"}"#, Some(Duration::from_secs(9900))),
        ] {
            let actions: RawActions = serde_json::from_str(input).unwrap();
            assert_eq!(actions.delay, expected);
            let encoded = serde_json::to_vec(&actions).unwrap();
            let decoded: RawActions = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, actions);
        }
        assert!(serde_json::from_str::<RawActions>(r#"{"delay":"-1s"}"#).is_err());
    }

    #[test]
    fn patch_headers_preserve_case_insensitive_duplicates() {
        let raw = RawPatchAction {
            body: None,
            queries: None,
            headers: Some(vec![
                ("X-Tag".into(), "first".into()),
                ("x-other".into(), "other".into()),
                ("x-tag".into(), "second".into()),
            ]),
        };
        let headers = PatchAction::try_from(raw).unwrap().headers.unwrap();

        assert_eq!(
            headers.get_all("x-tag").iter().collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(headers["x-other"], "other");
    }

    #[test]
    fn patch_headers_reject_invalid_names_and_values() {
        for (name, value) in [("bad name", "value"), ("x-tag", "bad\nvalue")] {
            let raw = RawPatchAction {
                body: None,
                queries: None,
                headers: Some(vec![(name.into(), value.into())]),
            };

            assert!(PatchAction::try_from(raw).is_err());
        }
    }

    const CERT: &[u8] = include_bytes!("../testdata/tls.crt");
    const KEY: &[u8] = include_bytes!("../testdata/tls-pkcs1.key");
    const INVALID_CA: &[u8] = b"-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";

    fn tls_raw_config(ca: Option<Vec<u8>>) -> TLSRawConfig {
        TLSRawConfig {
            ca_file: ca.map(RawFile::Contents),
            cert_file: RawFile::Contents(CERT.to_vec()),
            key_file: RawFile::Contents(KEY.to_vec()),
        }
    }

    #[test]
    fn tls_rejects_missing_or_invalid_pem_material() {
        let invalid = b"-----BEGIN RSA PRIVATE KEY-----\n!\n-----END RSA PRIVATE KEY-----\n";
        // A valid PKCS#8 Ed25519 test key with an all-zero seed.
        let pkcs8 = b"-----BEGIN PRIVATE KEY-----\n\
            MC4CAQAwBQYDK2VwBCIEIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n\
            -----END PRIVATE KEY-----\n";
        for (cert, key, ca, expected) in [
            (&b""[..], KEY, None, "empty cert"),
            (CERT, &b""[..], None, "empty key"),
            (CERT, invalid, None, "invalid key"),
            (CERT, pkcs8, None, "empty key"),
            (CERT, KEY, Some(vec![]), "empty ca"),
        ] {
            let raw = TLSRawConfig {
                cert_file: RawFile::Contents(cert.to_vec()),
                key_file: RawFile::Contents(key.to_vec()),
                ca_file: ca.map(RawFile::Contents),
            };
            let error = match TLSConfig::try_from(raw) {
                Err(error) => error,
                Ok(_) => panic!("expected {}", expected),
            };
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn tls_config_accepts_valid_ca_with_pkcs1_key() {
        assert!(TLSConfig::try_from(tls_raw_config(Some(CERT.to_vec()))).is_ok());
    }

    #[test]
    fn tls_config_rejects_ca_with_invalid_der() {
        assert!(TLSConfig::try_from(tls_raw_config(Some(INVALID_CA.to_vec()))).is_err());
    }

    #[test]
    fn tls_config_rejects_mixed_valid_and_invalid_ca_bundle() {
        for bundle in [[CERT, INVALID_CA].concat(), [INVALID_CA, CERT].concat()] {
            assert!(TLSConfig::try_from(tls_raw_config(Some(bundle))).is_err());
        }
    }

    #[test]
    fn tls_config_accepts_absent_ca() {
        assert!(TLSConfig::try_from(tls_raw_config(None)).is_ok());
    }
}
