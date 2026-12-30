use chaos_tproxy_proxy::handler::http::action::{apply_request_action, Actions, ReplaceAction};
use http::header::CONTENT_LENGTH;
use http::HeaderMap;
use hyper::{Body, Client, Request};

#[tokio::test]
#[ignore]
async fn test_http_content_length_replace() {
    let client = Client::new();
    let data = r#""Hallo""#;
    let req = Request::post("http://127.0.0.1:8080/set-body")
        .body(Body::from(data))
        .unwrap();

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_LENGTH,
        (data.len() - 2).to_string().parse().unwrap(),
    );
    let actions = Actions {
        abort: false,
        delay: None,
        replace: Some(ReplaceAction {
            path: None,
            method: None,
            body: None,
            code: None,
            queries: None,
            headers: Some(headers),
        }),
        patch: None,
    };

    let req = apply_request_action(req, &actions).await.unwrap();
    let err = client.request(req).await.unwrap_err();
    assert!(err.is_incomplete_message());
}
