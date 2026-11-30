use super::*;
use axum::{extract::Request, response::IntoResponse, Router};
use std::sync::Mutex;

#[derive(Clone, Debug)]
struct Call { path: String, method: String, auth: Option<String>, id: Option<String>, secret: Option<String> }
type Reply = (u16, String, Option<String>);
const MARKER: &str = r#"{"name":"AI Harness","version":"0.1.0","connection_probe":1,"access":false,"tailscale":false}"#;

struct Fixture { client: Client, calls: Arc<Mutex<Vec<Call>>>, task: tokio::task::JoinHandle<()> }
impl Drop for Fixture { fn drop(&mut self) { self.task.abort(); } }
async fn fixture(handler: impl Fn(&Call) -> Reply + Send + Sync + 'static) -> Fixture {
    let calls = Arc::new(Mutex::new(Vec::new())); let recorded = calls.clone(); let handler = Arc::new(handler);
    let app = Router::new().fallback(move |request: Request| {
        let recorded = recorded.clone(); let handler = handler.clone();
        async move {
            let get = |key: &str| request.headers().get(key).map(|v| v.to_str().unwrap().to_string());
            let call = Call { path: request.uri().path().into(), method: request.method().to_string(), auth: get("authorization"), id: get("cf-access-client-id"), secret: get("cf-access-client-secret") };
            let reply = handler(&call); recorded.lock().unwrap().push(call);
            let mut response = (axum::http::StatusCode::from_u16(reply.0).unwrap(), reply.1).into_response();
            if let Some(location) = reply.2 { response.headers_mut().insert("location", location.parse().unwrap()); }
            response
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = Client::fixture(format!("http://{}", listener.local_addr().unwrap()));
    client.probe = true;
    client.access_headers.insert("cf-access-client-id", "fixture-id".parse().unwrap());
    client.access_headers.insert("cf-access-client-secret", "fixture-secret".parse().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Fixture { client, calls, task }
}
fn response(status: u16, body: &str) -> Reply { (status, body.into(), None) }
fn assert_headers(calls: &[Call], access: bool) {
    assert!(calls.iter().any(|c| c.path == "/v1/connection"));
    for call in calls {
        if call.path == "/v1/connection" {
            assert_eq!((&call.auth, &call.id, &call.secret), (&None, &None, &None));
        } else {
            assert_eq!(call.auth.as_deref(), Some("Bearer fixture-token"));
            assert_eq!(call.id.as_deref(), access.then_some("fixture-id"));
            assert_eq!(call.secret.as_deref(), access.then_some("fixture-secret"));
        }
    }
}

#[tokio::test]
async fn anonymous_probe_omits_access_but_keeps_account_for_api() {
    let f = fixture(|c| response(200, if c.path == "/v1/connection" { MARKER } else { "{}" })).await;
    f.client.get("/api").await.unwrap();
    assert_headers(&f.calls.lock().unwrap(), false);
}

#[tokio::test]
async fn denied_old_invalid_oversized_probe_preserves_configured_headers() {
    for (status, body) in [(401, "{}".into()), (403, "{}".into()), (404, "{}".into()), (200, "<html>Login</html>".into()), (200, "{broken".into()), (200, "x".repeat(9000))] {
        let f = fixture(move |c| if c.path == "/v1/connection" { response(status, &body) } else { response(200, "{}") }).await;
        f.client.get("/api").await.unwrap();
        assert_headers(&f.calls.lock().unwrap(), true);
    }
}

#[tokio::test]
async fn probe_and_authenticated_redirects_never_reach_another_origin() {
    let destination = fixture(|_| response(200, MARKER)).await;
    let url = format!("{}/leak", destination.client.base);
    let f = fixture(move |_| (302, String::new(), Some(url.clone()))).await;
    assert!(f.client.get("/api").await.is_err());
    assert!(destination.calls.lock().unwrap().is_empty());
    assert_headers(&f.calls.lock().unwrap(), true);
}

#[tokio::test]
async fn route_change_retries_get_once_but_never_replays_post() {
    for method in [Method::GET, Method::POST] {
        let probes = Arc::new(Mutex::new(0)); let p = probes.clone();
        let f = fixture(move |c| {
            if c.path == "/v1/connection" { let mut n = p.lock().unwrap(); *n += 1; return if *n == 1 { response(200, MARKER) } else { response(401, "{}") }; }
            if c.id.is_some() { response(200, "{}") } else { response(401, r#"{"error":{"message":"network gate"}}"#) }
        }).await;
        let result = f.client.call(method.clone(), "/api", Some(&serde_json::json!({"text":"draft"}))).await;
        let calls = f.calls.lock().unwrap(); let api = calls.iter().filter(|c| c.path == "/api").collect::<Vec<_>>();
        if method == Method::GET {
            result.unwrap(); assert_eq!(api.len(), 2); assert!(api[0].id.is_none()); assert!(api[1].id.is_some());
        } else {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("connection changed"), "{error}");
            assert!(!error.starts_with("not signed in")); assert_eq!(api.len(), 1); assert_eq!(api[0].method, "POST");
        }
        assert_eq!(*probes.lock().unwrap(), 2);
    }
}

#[tokio::test]
async fn account_expiration_stays_an_authentication_error() {
    let f = fixture(|c| if c.path == "/v1/connection" { response(200, MARKER) } else { response(401, r#"{"error":{"message":"expired"}}"#) }).await;
    assert!(f.client.post("/api", &serde_json::json!({})).await.unwrap_err().to_string().starts_with("not signed in or the session expired:"));
    assert_eq!(f.calls.lock().unwrap().iter().filter(|c| c.path == "/api").count(), 1);
}
