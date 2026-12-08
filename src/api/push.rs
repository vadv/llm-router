//! Management API for web push: which browsers are registered, what each
//! wants to hear, and a test push. Every handler is authorized like the rest
//! of the management API, and a subscription never hands its endpoint or
//! keys back out — those are transport details between the router and the
//! push service.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::api::management::authorize;
use crate::api::{ApiState, api_error};
use crate::push::rules;

/// No endpoint or keys in any response: they are the router's business.
fn subscription_json(sub: &crate::storage::push::Subscription) -> serde_json::Value {
    json!({
        "id": sub.id,
        "label": sub.label,
        "events": sub.events,
        "enabled": sub.enabled,
        "created_at": sub.created_at,
        "last_accepted_at": sub.last_accepted_at,
        "last_error": sub.last_error,
        "consecutive_failures": sub.consecutive_failures,
        "key_alias": sub.key_alias,
    })
}

fn ok_json(value: serde_json::Value) -> Response {
    (StatusCode::OK, Json(value)).into_response()
}

pub async fn list_push(State(state): State<Arc<ApiState>>, headers: HeaderMap) -> Response {
    if let Some(reject) = authorize(&state, &headers) {
        return reject;
    }
    let subscriptions = match state.push.lock().unwrap().list() {
        Ok(subs) => subs,
        Err(e) => return internal(&e.0),
    };
    ok_json(json!({
        "vapid_public_key": state.push_keys.public_b64(),
        "events": rules::catalog()
            .iter()
            .map(|(id, severity, description)| json!({
                "id": id,
                "severity": severity,
                "description": description,
            }))
            .collect::<Vec<_>>(),
        "default_events": rules::default_events(),
        "subscriptions": subscriptions.iter().map(subscription_json).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
pub struct SubscriptionKeys {
    p256dh: String,
    auth: String,
}

#[derive(Deserialize)]
pub struct SubscriptionBody {
    endpoint: String,
    keys: SubscriptionKeys,
    #[serde(default)]
    label: String,
    #[serde(default)]
    events: Vec<String>,
}

pub async fn post_subscription(
    State(state): State<Arc<ApiState>>,
    headers: HeaderMap,
    Json(body): Json<SubscriptionBody>,
) -> Response {
    if let Some(reject) = authorize(&state, &headers) {
        return reject;
    }
    // The endpoint is client-supplied and the router will POST to it: only
    // known push services, over https (SSRF).
    if body.endpoint.len() > 2048 || !crate::push::endpoint_allowed(&body.endpoint) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_endpoint",
            "endpoint must be an https URL of a known push service",
        );
    }
    let decoded = crate::push::ece::decode_subscription_keys(&body.keys.p256dh, &body.keys.auth);
    if let Ok((ref ua_public, ref auth)) = decoded
        && (ua_public.len() != 65 || auth.len() != 16)
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_keys",
            "p256dh must be 65 bytes and auth 16 bytes after decoding",
        );
    }
    if let Err(e) = decoded {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_keys",
            &format!("push keys do not decode: {e}"),
        );
    }
    if body.label.len() > 64 {
        return api_error(StatusCode::BAD_REQUEST, "invalid_label", "label too long");
    }
    let known: Vec<&str> = rules::catalog().iter().map(|(id, _, _)| *id).collect();
    if body.events.iter().any(|e| !known.contains(&e.as_str())) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_events",
            "events must name known rule ids",
        );
    }
    let now = crate::schedule::now_unix();
    let alias = crate::api::bearer_secret(&headers)
        .and_then(|secret| state.keys.authenticate(&secret))
        .unwrap_or_default();
    let keys = crate::storage::push::SubscriptionKeys {
        p256dh: body.keys.p256dh.clone(),
        auth: body.keys.auth.clone(),
        label: body.label.clone(),
        events: body.events.clone(),
    };
    match state
        .push
        .lock()
        .unwrap()
        .upsert_subscription(&body.endpoint, &keys, alias, now)
    {
        Ok(id) => (StatusCode::CREATED, Json(json!({ "id": id }))).into_response(),
        Err(e) => internal(&e.0),
    }
}

#[derive(Deserialize)]
pub struct SubscriptionPatch {
    enabled: Option<bool>,
    events: Option<Vec<String>>,
}

pub async fn patch_subscription(
    State(state): State<Arc<ApiState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<SubscriptionPatch>,
) -> Response {
    if let Some(reject) = authorize(&state, &headers) {
        return reject;
    }
    let store = state.push.lock().unwrap();
    if store.get(&id).unwrap_or(None).is_none() {
        return not_found("no such subscription");
    }
    let mut changed = false;
    if let Some(enabled) = body.enabled {
        changed |= store.set_enabled(&id, enabled).unwrap_or(false);
    }
    if let Some(events) = body.events {
        let known: Vec<&str> = rules::catalog().iter().map(|(id, _, _)| *id).collect();
        if events.iter().any(|e| !known.contains(&e.as_str())) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_events",
                "events must name known rule ids",
            );
        }
        changed |= store.set_events(&id, &events).unwrap_or(false);
    }
    ok_json(json!({ "id": id, "updated": changed }))
}

pub async fn delete_subscription(
    State(state): State<Arc<ApiState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(reject) = authorize(&state, &headers) {
        return reject;
    }
    match state.push.lock().unwrap().delete(&id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => not_found("no such subscription"),
        Err(e) => internal(&e.0),
    }
}

/// Queue one visible push for this browser. The answer is "queued", not
/// "delivered": only the push service knows the rest.
pub async fn post_test(
    State(state): State<Arc<ApiState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(reject) = authorize(&state, &headers) {
        return reject;
    }
    if state
        .push
        .lock()
        .unwrap()
        .get(&id)
        .unwrap_or(None)
        .is_none()
    {
        return not_found("no such subscription");
    }
    let queued = state
        .notify
        .jobs
        .try_send(crate::push::PushJob {
            rule: "test".into(),
            title: "llm-router: test notification".into(),
            body: "If you can read this, the channel works.".into(),
            // web.push.apple.com rejects topics whose length % 4 == 1;
            // topic_hash keeps 8 hex chars like every other sender.
            topic: crate::push::rules::topic_hash(&format!("test|{id}")),
            url: "#/notifications".into(),
            urgency: crate::push::Urgency::Normal,
            ttl_secs: 300,
            only_subscription: Some(id.clone()),
        })
        .is_ok();
    if !queued {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "queue_full",
            "the push queue is busy, try again",
        );
    }
    (
        StatusCode::ACCEPTED,
        Json(json!({ "id": id, "queued": true })),
    )
        .into_response()
}

fn not_found(message: &str) -> Response {
    api_error(StatusCode::NOT_FOUND, "not_found", message)
}

fn internal(message: &str) -> Response {
    api_error(StatusCode::INTERNAL_SERVER_ERROR, "storage_error", message)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use crate::api::ApiState;
    use crate::api::tests_support::test_state;

    async fn serve(st: &Arc<ApiState>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = crate::api::routes(Arc::clone(st));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("http://{addr}")
    }

    async fn call(
        base: &str,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> (reqwest::StatusCode, serde_json::Value) {
        let client = reqwest::Client::new();
        let request = match method {
            "GET" => client.get(format!("{base}{path}")),
            "POST" => client.post(format!("{base}{path}")),
            "PATCH" => client.patch(format!("{base}{path}")),
            _ => client.delete(format!("{base}{path}")),
        };
        let request = request.header("authorization", "Bearer secret-one");
        let request = match body {
            Some(body) => request.json(&body),
            None => request,
        };
        let response = request.send().await.unwrap();
        let status = response.status();
        let value = response.json().await.unwrap_or(json!(null));
        (status, value)
    }

    fn valid_body() -> serde_json::Value {
        // A subscription key pair's shape: 65-byte p256dh and 16-byte auth.
        use ring::rand::{SecureRandom, SystemRandom};
        let rng = SystemRandom::new();
        let mut p256dh = vec![0x04];
        let mut tail = [0u8; 64];
        rng.fill(&mut tail).unwrap();
        p256dh.extend_from_slice(&tail);
        let mut auth = [0u8; 16];
        rng.fill(&mut auth).unwrap();
        json!({
            "endpoint": "https://fcm.googleapis.com/fcm/send/abc",
            "keys": {
                "p256dh": crate::push::b64::encode(&p256dh),
                "auth": crate::push::b64::encode(&auth),
            },
            "label": "test browser",
            "events": ["balance.exhausted", "balance.low"],
        })
    }

    #[tokio::test]
    async fn a_subscription_round_trips_without_exposing_its_keys() {
        let st = Arc::new(test_state());
        let base = serve(&st).await;
        let (status, created) = call(
            &base,
            "POST",
            "/v1/management/push/subscriptions",
            Some(valid_body()),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::CREATED, "{created}");
        let id = created["id"].as_str().unwrap().to_owned();

        let (status, listed) = call(&base, "GET", "/v1/management/push", None).await;
        assert_eq!(status, reqwest::StatusCode::OK);
        assert!(listed["vapid_public_key"].as_str().unwrap().len() > 20);
        let sub = &listed["subscriptions"][0];
        assert_eq!(sub["id"], id);
        assert_eq!(sub["events"][0], "balance.exhausted");
        let dump = listed.to_string();
        assert!(
            !dump.contains("fcm.googleapis.com"),
            "no endpoint leaks: {dump}"
        );
        assert!(!dump.contains("p256dh"), "no keys leak");

        // The same endpoint upserts: one browser is one row.
        let (status, again) = call(
            &base,
            "POST",
            "/v1/management/push/subscriptions",
            Some(valid_body()),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::CREATED);
        assert_eq!(again["id"], id);
    }

    #[tokio::test]
    async fn an_unknown_push_service_is_refused() {
        let st = Arc::new(test_state());
        let base = serve(&st).await;
        let mut body = valid_body();
        body["endpoint"] = json!("https://evil.example/collect");
        let (status, _) = call(
            &base,
            "POST",
            "/v1/management/push/subscriptions",
            Some(body),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn enable_events_and_delete_manage_one_subscription() {
        let st = Arc::new(test_state());
        let base = serve(&st).await;
        let (_, created) = call(
            &base,
            "POST",
            "/v1/management/push/subscriptions",
            Some(valid_body()),
        )
        .await;
        let id = created["id"].as_str().unwrap();

        let (status, _) = call(
            &base,
            "PATCH",
            &format!("/v1/management/push/subscriptions/{id}"),
            Some(json!({"enabled": false, "events": ["balance.exhausted"]})),
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::OK);
        let (_, listed) = call(&base, "GET", "/v1/management/push", None).await;
        assert_eq!(listed["subscriptions"][0]["enabled"], false);
        assert_eq!(
            listed["subscriptions"][0]["events"],
            json!(["balance.exhausted"])
        );

        let (status, _) = call(
            &base,
            "DELETE",
            &format!("/v1/management/push/subscriptions/{id}"),
            None,
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::NO_CONTENT);
        let (_, listed) = call(&base, "GET", "/v1/management/push", None).await;
        assert!(listed["subscriptions"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_test_push_queues_for_one_browser() {
        let st = Arc::new(test_state());
        let base = serve(&st).await;
        let (_, created) = call(
            &base,
            "POST",
            "/v1/management/push/subscriptions",
            Some(valid_body()),
        )
        .await;
        let id = created["id"].as_str().unwrap();
        let (status, body) = call(
            &base,
            "POST",
            &format!("/v1/management/push/test/{id}"),
            None,
        )
        .await;
        assert_eq!(status, reqwest::StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["queued"], true);
    }
}
