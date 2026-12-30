use std::net::IpAddr;

use http::header::HeaderMap;
use http::{Method, Request, Response, StatusCode, Uri};
use hyper::Body;
use wildmatch::WildMatch;

use crate::raw_config::Role;

/// Selector could
/// TODO(@STRRL): refactor to different filters, each with only required parameters.
/// Or make these functions as methods of `Selector`.
#[derive(Debug, Clone)]
pub struct Selector {
    pub port: Option<u16>,
    pub path: Option<WildMatch>,
    pub method: Option<Method>,
    pub code: Option<StatusCode>,
    pub request_headers: Option<HeaderMap>,
    pub response_headers: Option<HeaderMap>,
}

/// select_role checks the given src_ip (or dst_ip) is contained in the give role.
pub fn select_role(src_ip: &IpAddr, dst_ip: &IpAddr, role: &Role) -> bool {
    let src_ipv4 = match src_ip {
        IpAddr::V4(ipv4) => ipv4,
        _ => return false,
    };
    let dst_ipv4 = match dst_ip {
        IpAddr::V4(ipv4) => ipv4,
        _ => return false,
    };

    match role {
        Role::Client(ipv4s) => ipv4s.iter().any(|ipv4| ipv4 == src_ipv4),
        Role::Server(ipv4s) => ipv4s.iter().any(|ipv4| ipv4 == dst_ipv4),
    }
}

/// select_request would check the given request is matched with the given selector.
pub fn select_request(port: u16, request: &Request<Body>, selector: &Selector) -> bool {
    selector.port.iter().all(|p| port == *p)
        && selector
            .path
            .iter()
            .all(|p| p.matches(request.uri().path()))
        && selector.method.iter().all(|m| request.method() == m)
        && selector.request_headers.iter().all(|fields| {
            fields
                .iter()
                .all(|(header, value)| request.headers().get_all(header).iter().any(|f| f == value))
        })
}

/// select_response would check the given request and response is matched with the given selector.
pub fn select_response(
    port: u16,
    uri: &Uri,
    method: &Method,
    request_headers: &HeaderMap,
    response: &Response<Body>,
    selector: &Selector,
) -> bool {
    selector.port.iter().all(|p| port == *p)
        && selector.path.iter().all(|p| p.matches(uri.path()))
        && selector.method.iter().all(|m| method == m)
        && selector.code.iter().all(|code| response.status() == *code)
        && selector.request_headers.iter().all(|fields| {
            fields
                .iter()
                .all(|(header, value)| request_headers.get_all(header).iter().any(|f| f == value))
        })
        && selector.response_headers.iter().all(|fields| {
            fields.iter().all(|(header, value)| {
                response
                    .headers()
                    .get_all(header)
                    .iter()
                    .any(|f| f == value)
            })
        })
}

#[cfg(test)]
mod tests {
    use std::convert::TryInto;
    use std::net::{Ipv4Addr, Ipv6Addr};

    use serde_json::{json, Value};

    use super::*;
    use crate::raw_config::RawSelector;

    fn selector(fields: Value) -> Selector {
        let raw: RawSelector = serde_json::from_value(fields).unwrap();
        raw.try_into().unwrap()
    }

    #[test]
    fn roles_match_only_their_ipv4_endpoint() {
        let src = Ipv4Addr::new(192, 0, 2, 1);
        let dst = Ipv4Addr::new(192, 0, 2, 2);
        for (role, expected) in [
            (Role::Client(vec![src]), true),
            (Role::Client(vec![dst, src]), true),
            (Role::Client(vec![dst]), false),
            (Role::Server(vec![dst]), true),
            (Role::Server(vec![src]), false),
            (Role::Client(vec![]), false),
            (Role::Server(vec![]), false),
        ] {
            assert_eq!(
                select_role(&src.into(), &dst.into(), &role),
                expected,
                "{role:?}"
            );
        }
        let v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
        assert!(!select_role(&v6, &dst.into(), &Role::Server(vec![dst])));
        assert!(!select_role(&src.into(), &v6, &Role::Client(vec![src])));
    }

    #[test]
    fn request_matches_path_without_query_and_requires_all_headers() {
        let request = Request::post("http://example.com/src/?q=1")
            .header("x-tag", "first")
            .header("x-tag", "Second")
            .header("x-id", "42")
            .body(Body::empty())
            .unwrap();
        for (fields, expected) in [
            (json!({}), true),
            (json!({"port": 8080, "method": "POST"}), true),
            (json!({"port": 80}), false),
            (json!({"method": "GET"}), false),
            (json!({"path": "/src"}), false),
            (json!({"path": "src"}), false),
            (json!({"path": "/src/"}), true),
            (json!({"path": "/Src/"}), false),
            (json!({"path": "/src*"}), true),
            (json!({"path": "/src?"}), true),
            (
                json!({"request_headers": {"X-Tag": "Second", "x-id": "42"}}),
                true,
            ),
            (
                json!({"request_headers": {"x-tag": "second", "x-id": "42"}}),
                false,
            ),
            (
                json!({"request_headers": {"x-tag": "first", "missing": "42"}}),
                false,
            ),
            (
                json!({"code": 404, "response_headers": {"x-id": "other"}}),
                true,
            ),
        ] {
            assert_eq!(
                select_request(8080, &request, &selector(fields.clone())),
                expected,
                "{fields}"
            );
        }
    }

    #[test]
    fn response_checks_each_condition_against_the_correct_side() {
        let request = Request::post("/items/1?x=2")
            .header("x-id", "request")
            .body(Body::empty())
            .unwrap();
        let response = Response::builder()
            .status(201)
            .header("x-id", "response")
            .body(Body::empty())
            .unwrap();
        let matches = |fields| {
            select_response(
                8080,
                request.uri(),
                request.method(),
                request.headers(),
                &response,
                &selector(fields),
            )
        };
        let all = json!({
            "port": 8080, "path": "/items/*", "method": "POST", "code": 201,
            "request_headers": {"x-id": "request"}, "response_headers": {"x-id": "response"}
        });
        assert!(matches(json!({})));
        assert!(matches(all.clone()));
        for (field, wrong) in [
            ("port", json!(80)),
            ("path", json!("/other")),
            ("method", json!("GET")),
            ("code", json!(200)),
            ("request_headers", json!({"x-id": "response"})),
            ("response_headers", json!({"x-id": "request"})),
        ] {
            let mut fields = all.clone();
            fields[field] = wrong;
            assert!(!matches(fields), "{}", field);
        }
    }
}
