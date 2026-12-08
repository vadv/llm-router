//! One push request over the wire: encrypt for the subscription, sign with
//! VAPID, POST to the endpoint, and say honestly what the push service
//! answered. Retries live with the sender task, not here.

use super::{PushJob, ece, vapid};

pub enum SendOutcome {
    /// The push service accepted the message. Not "delivered", not "shown".
    Accepted,
    /// `404`/`410`: the subscription is dead, drop it.
    Gone,
    /// `400`: our protocol mistake; the subscription itself may be fine.
    BadRequest(String),
    /// `401`/`403`: VAPID, keys or the router clock.
    Auth,
    /// `413`: payload too large for the push service.
    TooLarge,
    /// `429`/`503`: try again after the given seconds.
    RetryAfter(i64),
    /// Anything else.
    Error(String),
}

pub struct PushMessage<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub topic: &'a str,
    pub url: &'a str,
    pub urgency: &'a str,
    pub ttl_secs: u32,
}

/// The versioned notification the service worker reads. Amounts stay out of
/// it unless the operator asks for them in the config — the payload lands on
/// a lock screen.
pub fn payload_json(msg: &PushMessage<'_>, show_amounts: bool) -> String {
    let mut payload = serde_json::json!({
        "v": 1,
        "title": msg.title,
        "body": msg.body,
        "topic": msg.topic,
        "url": msg.url,
    });
    if !show_amounts {
        payload["hide_amounts"] = serde_json::Value::Bool(true);
    }
    payload.to_string()
}

/// One subscription's transport coordinates.
pub struct Target<'a> {
    pub endpoint: &'a str,
    pub p256dh: &'a str,
    pub auth: &'a str,
}

/// What goes over the wire: the plaintext and its delivery hints.
pub struct Wire<'a> {
    pub plaintext: &'a str,
    pub ttl_secs: u32,
    pub urgency: &'a str,
    pub topic: &'a str,
}

pub async fn send(
    http: &reqwest::Client,
    keys: &vapid::VapidKeys,
    target: &Target<'_>,
    wire: &Wire<'_>,
    now_unix: i64,
) -> SendOutcome {
    let (endpoint, p256dh_b64, auth_b64) = (target.endpoint, target.p256dh, target.auth);
    let (plaintext, ttl_secs, urgency, topic) =
        (wire.plaintext, wire.ttl_secs, wire.urgency, wire.topic);
    let (ua_public, auth_secret) = match ece::decode_subscription_keys(p256dh_b64, auth_b64) {
        Ok(keys) => keys,
        Err(e) => return SendOutcome::Error(e.0),
    };
    let body = match ece::encrypt(plaintext.as_bytes(), &ua_public, &auth_secret) {
        Ok(body) => body,
        Err(e) => return SendOutcome::Error(e.0),
    };
    let origin = match endpoint_origin(endpoint) {
        Some(origin) => origin,
        None => return SendOutcome::Error("endpoint has no origin".into()),
    };
    let authorization = match keys.authorization(&origin, now_unix) {
        Ok(token) => token,
        Err(e) => return SendOutcome::Error(e.0),
    };
    // Debug only: the public part of the JWT the router really sends, not
    // the one the Mac produced. Endpoint, keys and signature stay out.
    eprintln!(
        "[push-debug] {}",
        authorization.split(", k=").next().unwrap_or("")
    );
    let response = http
        .post(endpoint)
        .header("authorization", authorization)
        .header("content-type", "application/octet-stream")
        .header("content-encoding", "aes128gcm")
        .header("ttl", ttl_secs.to_string())
        .header("urgency", urgency)
        .header("topic", topic)
        .body(body)
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(e) => {
            let chain = {
                use std::error::Error as _;
                let mut out = Vec::new();
                let mut current = e.source().map(|s| s.to_string());
                while let Some(text) = current {
                    out.push(text);
                    current = None;
                }
                out.join("; ")
            };
            return SendOutcome::Error(format!("push transport: {e}: {chain}"));
        }
    };
    match response.status().as_u16() {
        200..=202 => SendOutcome::Accepted,
        404 | 410 => SendOutcome::Gone,
        400 => SendOutcome::BadRequest(
            response
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect(),
        ),
        413 => SendOutcome::TooLarge,
        401 | 403 => {
            let excerpt = response
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect::<String>();
            // Apple names the reason: BadJwtToken, VapidPkHashMismatch, …
            if excerpt.is_empty() {
                SendOutcome::Auth
            } else {
                SendOutcome::Error(format!("push auth rejected: {excerpt}"))
            }
        }
        429 | 503 => SendOutcome::RetryAfter(retry_after(&response)),
        other => SendOutcome::Error(format!("push service answered {other}")),
    }
}

fn retry_after(response: &reqwest::Response) -> i64 {
    response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i64>().ok())
        .map(|secs| secs.clamp(1, 3600))
        .unwrap_or(60)
}

/// The exact origin for the VAPID `aud` claim — scheme, host and, when
/// present, the port.
fn endpoint_origin(endpoint: &str) -> Option<String> {
    let url = url::Url::parse(endpoint).ok()?;
    let mut origin = format!("{}://{}", url.scheme(), url.host_str()?);
    if let Some(port) = url.port() {
        origin.push_str(&format!(":{port}"));
    }
    Some(origin)
}

/// Fill a `PushJob` into the plaintext the service worker reads.
pub fn job_plaintext(job: &PushJob, show_amounts: bool) -> String {
    let msg = PushMessage {
        title: &job.title,
        body: &job.body,
        topic: &job.topic,
        url: &job.url,
        urgency: job.urgency.as_str(),
        ttl_secs: job.ttl_secs,
    };
    payload_json(&msg, show_amounts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_origin_is_the_endpoint_origin_not_its_path() {
        assert_eq!(
            endpoint_origin("https://web.push.apple.com/abc?x=1").unwrap(),
            "https://web.push.apple.com"
        );
        assert_eq!(
            endpoint_origin("http://127.0.0.1:8090/push").unwrap(),
            "http://127.0.0.1:8090"
        );
    }

    #[test]
    fn the_payload_names_the_alert_without_leaking_secrets() {
        let msg = PushMessage {
            title: "kimi: 5h quota is exhausted",
            body: "monthly quota resets Dec 18",
            topic: "exhausted.kimi.coding-plan",
            url: "#/balances?provider=kimi",
            urgency: "high",
            ttl_secs: 3600,
        };
        let payload: serde_json::Value = serde_json::from_str(&payload_json(&msg, false)).unwrap();
        assert_eq!(payload["v"], 1);
        assert_eq!(payload["url"], "#/balances?provider=kimi");
        assert_eq!(payload["hide_amounts"], true);
    }
}
