// The OpenCode Go driver: OpenAI-compatible Chat Completions behind a cloud
// subscription. The only non-generic contract is session affinity: the
// upstream refuses any request without `x-opencode-session` (400
// MissingSessionID), so the router's conversation id is forwarded as that
// header. A 429 with `GoUsageLimitError` is the plan's monthly allowance:
// quota exhaustion, banned for the configured duration (the message carries
// a human reset like "19d 16h", not a machine-readable timestamp). The plan's
// meters (`rolling` 5h, `weekly`, `monthly`, as percent used) come from
// `GET {base}/v1/usage`; per-request cost stays in `usage.opencode`.

use crate::config::HttpTimeouts;
use crate::provider::driver::{
    BoxFuture, CatalogMode, DiscoveredModel, Driver, Indicator, InferenceRequest, LocalState,
    UpstreamResponse,
};
use crate::provider::drivers::kimi::rfc3339_to_unix;
use crate::provider::drivers::openai::{
    AuthKind, ChatCompletionsTransport, TransportFailure, parse_openai_models,
};
use crate::routing::classify::{DriverError, FailureClass};

/// Reason string cap for history: enough to diagnose, never a body dump.
const MESSAGE_LIMIT: usize = 200;

/// The plan's meters live beside the API variants (`/openai/v1`), not under
/// them: `{go}/v1/usage` whatever chat API base the config names.
fn usage_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let root = ["/openai/v1", "/anthropic/v1", "/google/v1", "/v1"]
        .iter()
        .find_map(|suffix| base.strip_suffix(suffix))
        .unwrap_or(base);
    format!("{root}/v1/usage")
}

/// `{usage: {rolling|weekly|monthly: {status, percent, resetsAt}}}` → one
/// ratio indicator per meter, the shape kimi's plan meters already use.
fn parse_usage(value: &serde_json::Value) -> Result<Vec<Indicator>, String> {
    let meters = value
        .get("usage")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "no usage object".to_owned())?;
    let indicators: Vec<Indicator> = [
        ("rolling", "5h"),
        ("weekly", "weekly"),
        ("monthly", "monthly"),
    ]
    .iter()
    .filter_map(|(meter, window)| {
        let percent = meters.get(*meter)?.get("percent")?.as_f64()?;
        Some(Indicator {
            resource: "go-plan".into(),
            metric: "ratio".into(),
            unit: None,
            limit: None,
            usage: Some(format!("{:.4}", percent / 100.0)),
            remaining: None,
            window: Some((*window).into()),
            resets_at_unix: meters
                .get(*meter)?
                .get("resetsAt")
                .and_then(serde_json::Value::as_str)
                .and_then(rfc3339_to_unix),
        })
    })
    .collect();
    if indicators.is_empty() {
        return Err("no meter with a percent".to_owned());
    }
    Ok(indicators)
}
pub struct OpenCodeDriver {
    transport: ChatCompletionsTransport,
}

impl OpenCodeDriver {
    pub fn new(base_url: &str, api_key: &str, timeouts: HttpTimeouts) -> Self {
        OpenCodeDriver {
            transport: ChatCompletionsTransport::new(base_url, Some(api_key), timeouts),
        }
    }
}

impl Driver for OpenCodeDriver {
    fn catalog_mode(&self) -> CatalogMode {
        CatalogMode::Dynamic
    }

    fn fetch_catalog(&self) -> BoxFuture<'_, Result<Vec<DiscoveredModel>, DriverError>> {
        Box::pin(async {
            let value = self
                .transport
                .get_models()
                .await
                .map_err(|failure| classify(failure, now_unix()))?;
            parse_openai_models(&value).map_err(|reason| DriverError {
                class: FailureClass::Transient,
                message: format!("opencode catalog: {reason}"),
            })
        })
    }

    fn fetch_observations(&self) -> BoxFuture<'_, Result<Option<Vec<Indicator>>, DriverError>> {
        Box::pin(async {
            let url = usage_url(&self.transport.base_url);
            let value = self
                .transport
                .get_json(&url, self.transport.timeouts.catalog, AuthKind::Bearer)
                .await
                .map_err(|failure| classify(failure, now_unix()))?;
            // A bad envelope is upstream trouble, never an empty plan: the
            // last good observations stay in force.
            parse_usage(&value).map(Some).map_err(|reason| DriverError {
                class: FailureClass::Transient,
                message: format!("opencode usage: {reason}"),
            })
        })
    }

    fn fetch_local_state(&self) -> BoxFuture<'_, Result<Option<LocalState>, DriverError>> {
        Box::pin(async { Ok(None) })
    }

    fn execute<'a>(
        &'a self,
        model: &'a str,
        request: &'a InferenceRequest,
    ) -> BoxFuture<'a, Result<UpstreamResponse, DriverError>> {
        Box::pin(async {
            self.transport
                .execute_with_headers(
                    model,
                    request,
                    &[("x-opencode-session", request.session_id.as_str())],
                )
                .await
                .map_err(|failure| classify(failure, now_unix()))
        })
    }
}

fn classify(failure: TransportFailure, now_unix: i64) -> DriverError {
    let class = match &failure {
        TransportFailure::MalformedBody => FailureClass::InvalidRequest,
        TransportFailure::Network(_)
        | TransportFailure::FirstByteTimeout
        | TransportFailure::AttemptTimeout => FailureClass::Transient,
        TransportFailure::Http {
            status,
            retry_after,
            body,
        } => classify_http(status.as_u16(), body, retry_after.as_deref(), now_unix),
    };
    let message = match &failure {
        TransportFailure::Http { status, body, .. } => {
            format!("opencode upstream {}: {}", status.as_u16(), excerpt(body))
        }
        TransportFailure::MalformedBody => "request body is not a JSON object".into(),
        TransportFailure::Network(err) => format!("opencode network: {err}"),
        TransportFailure::FirstByteTimeout => "opencode first byte timeout".into(),
        TransportFailure::AttemptTimeout => "opencode attempt budget exhausted".into(),
    };
    DriverError { class, message }
}

/// OpenCode error meaning by status. The plan's exhausted monthly allowance
/// (`GoUsageLimitError`) is quota: banned for the default duration; no
/// machine-readable reset time exists to honor instead.
fn classify_http(
    status: u16,
    body: &str,
    retry_after: Option<&str>,
    now_unix: i64,
) -> FailureClass {
    match status {
        429 if is_usage_limit(body) => FailureClass::QuotaExhausted {
            reset_at_unix: None,
        },
        429 => rate_limited(retry_after, now_unix),
        400 => FailureClass::UpstreamBadRequest,
        404 => FailureClass::InvalidRequest,
        401 | 403 => FailureClass::InvalidBackend,
        500..=599 => FailureClass::Transient,
        _ => FailureClass::Unknown,
    }
}

/// Whether a 429 body names `GoUsageLimitError` — the subscription's spent
/// allowance, as opposed to ordinary rate limiting.
fn is_usage_limit(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/type")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .as_deref()
        == Some("GoUsageLimitError")
}

fn rate_limited(retry_after: Option<&str>, now_unix: i64) -> FailureClass {
    let retry_after_unix = retry_after
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .filter(|secs| *secs > 0)
        .map(|secs| now_unix + secs);
    FailureClass::RateLimited { retry_after_unix }
}

/// First line of the body, capped: diagnostic text, not a payload copy.
fn excerpt(body: &str) -> String {
    super::error_excerpt(body, MESSAGE_LIMIT)
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HttpTimeouts;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn timeouts() -> HttpTimeouts {
        HttpTimeouts {
            connect: std::time::Duration::from_secs(5),
            first_byte: std::time::Duration::from_secs(5),
            total_attempt: std::time::Duration::from_secs(10),
            catalog: std::time::Duration::from_secs(5),
            catalog_connect: std::time::Duration::from_secs(5),
            local_state: std::time::Duration::from_secs(2),
        }
    }

    fn request() -> InferenceRequest {
        InferenceRequest {
            body: json!({"model": "meta", "messages": []}),
            session_id: "conversation-7".into(),
        }
    }

    fn must_fail<T>(result: Result<T, DriverError>) -> DriverError {
        match result {
            Err(err) => err,
            Ok(_) => panic!("the upstream call must fail"),
        }
    }

    #[tokio::test]
    async fn catalog_reads_ids_and_limit_context() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header(
                "user-agent",
                crate::provider::drivers::openai::USER_AGENT,
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": [
                    {"id": "beam-free", "limit": {"context": 200000, "output": 32000}},
                    {"id": "glm-5.3-flash", "limit": {"context": 1000000}}
                ]
            })))
            .mount(&server)
            .await;
        let driver = OpenCodeDriver::new(&server.uri(), "k", timeouts());
        let catalog = driver.fetch_catalog().await.unwrap();
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog[0].upstream_id, "beam-free");
        assert_eq!(catalog[0].context_tokens, Some(200_000));
        assert_eq!(catalog[1].upstream_id, "glm-5.3-flash");
        assert_eq!(catalog[1].context_tokens, Some(1_000_000));
    }

    #[tokio::test]
    async fn execute_sends_the_conversation_as_session_affinity() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(header("x-opencode-session", "conversation-7"))
            .and(header(
                "user-agent",
                crate::provider::drivers::openai::USER_AGENT,
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "c1", "object": "chat.completion",
                "choices": [{"index": 0, "finish_reason": "stop",
                             "message": {"role": "assistant", "content": "hi"}}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let driver = OpenCodeDriver::new(&server.uri(), "k", timeouts());
        match driver.execute("beam-free", &request()).await.unwrap() {
            UpstreamResponse::Complete(value) => {
                assert_eq!(
                    value.pointer("/choices/0/message/content"),
                    Some(&json!("hi"))
                )
            }
            UpstreamResponse::Stream(_) => panic!("fixture is non-streaming"),
        }
    }

    #[tokio::test]
    async fn a_spent_monthly_allowance_is_quota_exhaustion() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(429).set_body_json(json!({
                "type": "error",
                "error": {"type": "GoUsageLimitError",
                          "message": "OpenCode Go usage limit reached (monthly, resets in 19d 16h)."},
                "metadata": {"workspace": "org_1", "limitName": "monthly"}
            })))
            .mount(&server)
            .await;
        let driver = OpenCodeDriver::new(&server.uri(), "k", timeouts());
        let err = must_fail(driver.execute("glm-5.3-flash", &request()).await);
        assert_eq!(
            err.class,
            FailureClass::QuotaExhausted {
                reset_at_unix: None
            }
        );
        assert!(err.message.contains("GoUsageLimitError"), "{}", err.message);
    }

    #[tokio::test]
    async fn a_model_outside_the_plan_rejects_only_this_member() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": {"type": "server_error",
                          "message": "Model no-such-model isn't included in OpenCode Go."}
            })))
            .mount(&server)
            .await;
        let driver = OpenCodeDriver::new(&server.uri(), "k", timeouts());
        let err = must_fail(driver.execute("no-such-model", &request()).await);
        assert_eq!(err.class, FailureClass::UpstreamBadRequest);
    }

    #[tokio::test]
    async fn an_unknown_429_is_rate_limiting_not_quota() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "7")
                    .set_body_json(json!({"error": {"type": "rate", "message": "slow down"}})),
            )
            .mount(&server)
            .await;
        let driver = OpenCodeDriver::new(&server.uri(), "k", timeouts());
        let err = must_fail(driver.execute("beam-free", &request()).await);
        match err.class {
            FailureClass::RateLimited { retry_after_unix } => {
                assert!(retry_after_unix.unwrap_or(0) > now_unix());
            }
            other => panic!("expected rate limiting, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_invalid_credential_is_a_backend_problem() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": {"type": "authentication_error", "message": "Invalid credential"}
            })))
            .mount(&server)
            .await;
        let driver = OpenCodeDriver::new(&server.uri(), "k", timeouts());
        let err = must_fail(driver.execute("beam-free", &request()).await);
        assert_eq!(err.class, FailureClass::InvalidBackend);
    }

    #[tokio::test]
    async fn observations_are_the_plan_meters_as_ratios() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "usage": {
                    "rolling": {"status": "ok", "percent": 0, "resetsAt": "2026-12-07T10:55:50.983Z"},
                    "weekly": {"status": "ok", "percent": 12.5, "resetsAt": "2026-12-14T00:00:00.000Z"},
                    "monthly": {"status": "rate-limited", "percent": 100, "resetsAt": "2026-12-07T13:37:11.000Z"}
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        // The configured base is the OpenAI-compatible variant; the meters
        // live beside it.
        let driver = OpenCodeDriver::new(&format!("{}/openai/v1", server.uri()), "k", timeouts());
        let indicators = driver.fetch_observations().await.unwrap().unwrap();
        assert_eq!(indicators.len(), 3);
        assert_eq!(indicators[0].window.as_deref(), Some("5h"));
        assert_eq!(indicators[0].usage.as_deref(), Some("0.0000"));
        assert_eq!(indicators[1].usage.as_deref(), Some("0.1250"));
        assert_eq!(indicators[2].usage.as_deref(), Some("1.0000"));
        assert_eq!(indicators[2].resets_at_unix, Some(1_796_650_631));
        assert!(indicators.iter().all(|i| i.resource == "go-plan"));
    }

    #[tokio::test]
    async fn a_usage_envelope_without_meters_is_upstream_trouble() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"usage": {}})))
            .mount(&server)
            .await;
        let driver = OpenCodeDriver::new(&server.uri(), "k", timeouts());
        let err = must_fail(driver.fetch_observations().await);
        assert_eq!(err.class, FailureClass::Transient);
    }
}
