// Mistral uses two HTTP surfaces: the native `/v1` API for the model catalog
// and billing, and the OpenAI-compatible `/openai/v1` API for chat completions.
// Keep those URLs separate instead of sending an OpenAI-shaped request to the
// native endpoint.

use serde_json::Value;

use super::error_excerpt;
use crate::config::HttpTimeouts;
use crate::provider::driver::{
    BoxFuture, CatalogMode, DiscoveredModel, Driver, Indicator, InferenceRequest, LocalState,
    UpstreamResponse,
};
use crate::provider::drivers::openai::{
    AuthKind, ChatCompletionsTransport, TransportFailure, parse_openai_models,
};
use crate::provider::drivers::openrouter::parse_rfc3339_utc;
use crate::routing::classify::{DriverError, FailureClass};

const MESSAGE_LIMIT: usize = 200;

pub struct MistralDriver {
    /// OpenAI-compatible base used only by `execute`.
    transport: ChatCompletionsTransport,
    /// Native API base used by the catalog and billing endpoints.
    billing_base: String,
    catalog_url: String,
    timeouts: HttpTimeouts,
}

impl MistralDriver {
    /// Accept either Mistral's native `/v1` base or the OpenAI-compatible
    /// `/openai/v1` base. Catalog and billing always use the native API.
    pub fn new(base_url: &str, api_key: &str, timeouts: HttpTimeouts) -> Self {
        let (inference_base, billing_base) = api_bases(base_url);
        Self {
            transport: ChatCompletionsTransport::new(&inference_base, Some(api_key), timeouts),
            catalog_url: format!("{billing_base}/models"),
            billing_base,
            timeouts,
        }
    }
}

/// Return `(inference_base, native_api_base)` for the two Mistral surfaces.
fn api_bases(base_url: &str) -> (String, String) {
    let base = base_url.trim_end_matches('/');
    if let Some(root) = base.strip_suffix("/openai/v1") {
        (base.to_owned(), format!("{root}/v1"))
    } else if let Some(root) = base.strip_suffix("/v1") {
        (format!("{root}/openai/v1"), base.to_owned())
    } else {
        (format!("{base}/openai/v1"), format!("{base}/v1"))
    }
}

impl Driver for MistralDriver {
    fn catalog_mode(&self) -> CatalogMode {
        CatalogMode::Dynamic
    }

    fn fetch_catalog(&self) -> BoxFuture<'_, Result<Vec<DiscoveredModel>, DriverError>> {
        Box::pin(async {
            let value = self
                .transport
                .get_json(&self.catalog_url, self.timeouts.catalog, AuthKind::Bearer)
                .await
                .map_err(|failure| classify(failure, now_unix()))?;
            parse_openai_models(&value).map_err(|reason| schema_error("catalog", reason))
        })
    }

    fn fetch_observations(&self) -> BoxFuture<'_, Result<Option<Vec<Indicator>>, DriverError>> {
        Box::pin(async {
            // Subscription has no numeric Indicator field. Fetch it as a
            // billing health check; budget and limits carry the observations.
            let subscription = self
                .transport
                .get_json(
                    &format!("{}/billing/subscription", self.billing_base),
                    self.timeouts.catalog,
                    AuthKind::Bearer,
                )
                .await
                .map_err(|failure| classify(failure, now_unix()))?;
            validate_subscription(&subscription)
                .map_err(|reason| schema_error("subscription", reason))?;

            let budget = self
                .transport
                .get_json(
                    &format!("{}/billing/budget", self.billing_base),
                    self.timeouts.catalog,
                    AuthKind::Bearer,
                )
                .await
                .map_err(|failure| classify(failure, now_unix()))?;
            let mut indicators =
                parse_budget(&budget).map_err(|reason| schema_error("budget", reason))?;

            let limits = self
                .transport
                .get_json(
                    &format!("{}/billing/spending-limits/me", self.billing_base),
                    self.timeouts.catalog,
                    AuthKind::Bearer,
                )
                .await
                .map_err(|failure| classify(failure, now_unix()))?;
            indicators.extend(
                parse_spending_limits(&limits)
                    .map_err(|reason| schema_error("spending-limits", reason))?,
            );
            Ok(Some(indicators))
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
                .execute(model, request)
                .await
                .map_err(|failure| classify(failure, now_unix()))
        })
    }
}

fn schema_error(context: &str, reason: String) -> DriverError {
    DriverError {
        class: FailureClass::Transient,
        message: format!("mistral {context}: {reason}"),
    }
}

fn validate_subscription(value: &Value) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| "subscription is not an object".to_owned())?;
    for key in [
        "plan_name",
        "payg_enabled",
        "vibe_payg_enabled",
        "enterprise",
    ] {
        if !object.contains_key(key) {
            return Err(format!("missing {key}"));
        }
    }
    Ok(())
}

fn parse_budget(value: &Value) -> Result<Vec<Indicator>, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "budget response is not an object".to_owned())?;
    let mut indicators = Vec::new();
    for (key, resource) in [("api_budget", "api_budget"), ("vibe_budget", "vibe_budget")] {
        let budget = object.get(key).ok_or_else(|| format!("missing {key}"))?;
        indicators.extend(parse_budget_detail(budget, resource)?);
    }
    Ok(indicators)
}

fn parse_budget_detail(value: &Value, resource: &str) -> Result<Vec<Indicator>, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "budget is not an object".to_owned())?;
    let currency = object
        .get("currency")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let reset_at = timestamp(object.get("reset_at"));
    let windows = match object.get("windows") {
        None | Some(Value::Null) => None,
        Some(Value::Array(windows)) => Some(windows),
        _ => return Err("windows is not an array".to_owned()),
    };

    if let Some(windows) = windows.filter(|windows| !windows.is_empty()) {
        return windows
            .iter()
            .map(|window| parse_budget_window(window, resource, currency.clone()))
            .collect();
    }

    // The top-level budget has a percentage but no `used` amount. A ratio is
    // the only non-invented representation when `windows` is absent/empty.
    let usage = ratio(object.get("usage_percentage"))
        .ok_or_else(|| "missing or invalid usage_percentage".to_owned())?;
    Ok(vec![Indicator {
        resource: resource.to_owned(),
        metric: "ratio".into(),
        unit: None,
        limit: None,
        usage: Some(usage),
        remaining: None,
        window: Some("month".into()),
        resets_at_unix: reset_at,
    }])
}

fn parse_budget_window(
    value: &Value,
    resource: &str,
    currency: Option<String>,
) -> Result<Indicator, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "budget window is not an object".to_owned())?;
    let name = required_str(object, "name")?;
    Ok(Indicator {
        resource: resource.to_owned(),
        metric: "money".into(),
        unit: currency,
        limit: number_string(object.get("amount")),
        usage: number_string(object.get("used")),
        // The UI derives the remainder from limit and usage. Null amounts
        // remain unknown rather than becoming a fabricated zero.
        remaining: None,
        window: Some(name.to_owned()),
        resets_at_unix: timestamp(object.get("resets_at")),
    })
}

fn parse_spending_limits(value: &Value) -> Result<Vec<Indicator>, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "spending-limits response is not an object".to_owned())?;
    let mut indicators = Vec::new();

    let user = object
        .get("user")
        .ok_or_else(|| "missing user".to_owned())?;
    if !user.is_null() {
        let limits = user
            .get("limits")
            .and_then(Value::as_array)
            .ok_or_else(|| "user.limits is not an array".to_owned())?;
        for limit in limits {
            indicators.push(parse_spending_limit(limit)?);
        }
    }

    let api_keys = object
        .get("api_keys")
        .and_then(Value::as_array)
        .ok_or_else(|| "api_keys is not an array".to_owned())?;
    for api_key in api_keys {
        let limits = api_key
            .get("limits")
            .and_then(Value::as_array)
            .ok_or_else(|| "api_key.limits is not an array".to_owned())?;
        for limit in limits {
            indicators.push(parse_spending_limit(limit)?);
        }
    }
    Ok(indicators)
}

fn parse_spending_limit(value: &Value) -> Result<Indicator, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "spending limit is not an object".to_owned())?;
    let period = required_str(object, "period")?;
    let period_count = object
        .get("period_count")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let window = if period_count > 1 {
        format!("{period}:{period_count}")
    } else {
        period.to_owned()
    };
    Ok(Indicator {
        resource: "spending-limit".into(),
        metric: "money".into(),
        unit: object
            .get("currency")
            .and_then(Value::as_str)
            .map(str::to_owned),
        limit: number_string(object.get("amount")),
        usage: number_string(object.get("used")),
        remaining: None,
        window: Some(window),
        resets_at_unix: timestamp(object.get("resets_at")),
    })
}

fn required_str<'a>(
    object: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<&'a str, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing or invalid {key}"))
}

/// Accept JSON numbers and numeric strings, but never turn a missing/null
/// value into zero. Amounts remain in the upstream's representation.
fn number_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    }
}

fn ratio(value: Option<&Value>) -> Option<String> {
    let percentage = number_string(value)?.parse::<f64>().ok()?;
    if !percentage.is_finite() {
        return None;
    }
    Some((percentage / 100.0).to_string())
}

fn timestamp(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_str).and_then(parse_rfc3339_utc)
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
            format!("mistral upstream {}: {}", status.as_u16(), excerpt(body))
        }
        TransportFailure::MalformedBody => "request body is not a JSON object".into(),
        TransportFailure::Network(err) => format!("mistral network: {err}"),
        TransportFailure::FirstByteTimeout => "mistral first byte timeout".into(),
        TransportFailure::AttemptTimeout => "mistral attempt budget exhausted".into(),
    };
    DriverError { class, message }
}

fn classify_http(
    status: u16,
    body: &str,
    retry_after: Option<&str>,
    now_unix: i64,
) -> FailureClass {
    let code = error_code(body);
    match status {
        // Mistral reserves 402 for billing conditions. The structured code
        // distinguishes the cause in the message, not the routing class.
        402 => FailureClass::QuotaExhausted {
            reset_at_unix: None,
        },
        401 | 403 => FailureClass::InvalidBackend,
        400 => FailureClass::UpstreamBadRequest,
        404 | 413 | 422 => FailureClass::InvalidRequest,
        // Capacity errors also use 429, but are transient rather than a
        // customer rate limit. Code 1300 is the ordinary rate limit.
        429 if matches!(code, Some(3505) | Some(3801)) => FailureClass::Transient,
        429 => rate_limited(retry_after, now_unix),
        500..=599 => FailureClass::Transient,
        _ => FailureClass::Unknown,
    }
}

/// Read Mistral's numeric `code` from either the native root object or the
/// OpenAI-compatible `error` wrapper. Some endpoints stringify the number.
fn error_code(body: &str) -> Option<u16> {
    let value = serde_json::from_str::<Value>(body).ok()?;
    let code = value
        .get("code")
        .or_else(|| value.get("error").and_then(|error| error.get("code")))?;
    match code {
        Value::Number(number) => number.as_u64().and_then(|code| u16::try_from(code).ok()),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn rate_limited(retry_after: Option<&str>, now_unix: i64) -> FailureClass {
    let retry_after_unix = retry_after
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(|seconds| now_unix + seconds);
    FailureClass::RateLimited { retry_after_unix }
}

fn excerpt(body: &str) -> String {
    error_excerpt(body, MESSAGE_LIMIT)
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path};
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
            body: json!({"model": "client-model", "messages": []}),
            session_id: "conversation-1".into(),
        }
    }

    fn http(status: u16, body: &str, retry_after: Option<&str>) -> TransportFailure {
        TransportFailure::Http {
            status: reqwest::StatusCode::from_u16(status).unwrap(),
            retry_after: retry_after.map(str::to_owned),
            body: body.to_owned(),
        }
    }

    fn budget_fixture() -> Value {
        json!({
            "api_budget": {
                "usage_percentage": 25.0,
                "initial_budget": 100.0,
                "currency": "EUR",
                "reset_at": "2026-12-01T00:00:00Z",
                "windows": [
                    {
                        "name": "month", "counts_for": "customer",
                        "amount": 100.0, "used": 25.0,
                        "usage_percentage": 25.0,
                        "resets_at": "2026-12-01T00:00:00Z"
                    },
                    {
                        "name": "5h", "counts_for": "user",
                        "amount": 10.0, "used": 2.5,
                        "usage_percentage": 25.0, "resets_at": null
                    }
                ]
            },
            "vibe_budget": {
                "usage_percentage": 50.0,
                "initial_budget": 20.0,
                "currency": "EUR",
                "reset_at": "2026-12-01T00:00:00Z",
                "windows": []
            }
        })
    }

    fn limit_fixture(period: &str, period_count: i64) -> Value {
        json!({
            "id": "limit-1", "source": "default", "product": "api",
            "period": period, "period_count": period_count, "anchor": "calendar",
            "amount": 100, "currency": "EUR", "used": 42.17,
            "resets_at": "2026-12-01T00:00:00Z", "reached": false,
            "user_group_id": null, "locked": false, "products": ["api"]
        })
    }

    #[test]
    fn native_and_compatible_bases_are_kept_separate() {
        assert_eq!(
            api_bases("https://api.mistral.ai/v1"),
            (
                "https://api.mistral.ai/openai/v1".to_owned(),
                "https://api.mistral.ai/v1".to_owned()
            )
        );
        assert_eq!(
            api_bases("https://api.mistral.ai/openai/v1/"),
            (
                "https://api.mistral.ai/openai/v1".to_owned(),
                "https://api.mistral.ai/v1".to_owned()
            )
        );
    }

    #[test]
    fn budget_windows_and_ratio_fallback_are_mapped() {
        let indicators = parse_budget(&budget_fixture()).unwrap();
        assert_eq!(indicators.len(), 3);
        assert_eq!(indicators[0].resource, "api_budget");
        assert_eq!(indicators[0].metric, "money");
        assert_eq!(indicators[0].limit.as_deref(), Some("100.0"));
        assert_eq!(indicators[0].usage.as_deref(), Some("25.0"));
        assert_eq!(indicators[0].remaining, None);
        assert_eq!(indicators[0].resets_at_unix, Some(1_796_083_200));
        assert_eq!(indicators[1].window.as_deref(), Some("5h"));
        assert_eq!(indicators[1].resets_at_unix, None);
        assert_eq!(indicators[2].resource, "vibe_budget");
        assert_eq!(indicators[2].metric, "ratio");
        assert_eq!(indicators[2].usage.as_deref(), Some("0.5"));
    }

    #[test]
    fn spending_limits_keep_amounts_and_periods() {
        let value = json!({
            "user": {"exempt": false, "limits": [limit_fixture("month", 1)]},
            "api_keys": [{"api_key_id": "key-1", "limits": [limit_fixture("hour", 6)]}],
            "blocked": {}
        });
        let indicators = parse_spending_limits(&value).unwrap();
        assert_eq!(indicators.len(), 2);
        assert_eq!(indicators[0].resource, "spending-limit");
        assert_eq!(indicators[0].limit.as_deref(), Some("100"));
        assert_eq!(indicators[0].usage.as_deref(), Some("42.17"));
        assert_eq!(indicators[0].window.as_deref(), Some("month"));
        assert_eq!(indicators[1].window.as_deref(), Some("hour:6"));
        assert!(parse_budget(&json!({})).is_err());
        assert!(
            parse_spending_limits(&json!({"user": null, "api_keys": []}))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn billing_and_rate_limit_errors_have_distinct_classes() {
        for (status, body, expected) in [
            (
                402,
                r#"{"code":2308}"#,
                FailureClass::QuotaExhausted {
                    reset_at_unix: None,
                },
            ),
            (
                402,
                r#"{"error":{"code":"2303"}}"#,
                FailureClass::QuotaExhausted {
                    reset_at_unix: None,
                },
            ),
            (403, r#"{"code":2305}"#, FailureClass::InvalidBackend),
            (
                401,
                r#"{"detail":"Invalid API Key"}"#,
                FailureClass::InvalidBackend,
            ),
            (400, r#"{"code":1500}"#, FailureClass::UpstreamBadRequest),
            (
                404,
                r#"{"message":"not found"}"#,
                FailureClass::InvalidRequest,
            ),
            (500, r#"{"code":1000}"#, FailureClass::Transient),
        ] {
            assert_eq!(classify(http(status, body, None), 1_000).class, expected);
        }

        assert_eq!(
            classify(http(429, r#"{"code":1300}"#, Some("30")), 1_000).class,
            FailureClass::RateLimited {
                retry_after_unix: Some(1_030)
            }
        );
        assert_eq!(
            classify(http(429, r#"{"code":3505}"#, Some("30")), 1_000).class,
            FailureClass::Transient
        );
    }

    #[tokio::test]
    async fn catalog_and_chat_use_their_documented_endpoints() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "mistral-5-nano",
                    "max_context_length": 1_000_000,
                    "capabilities": {"vision": true}
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/openai/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"role": "assistant", "content": "ok"}}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let driver = MistralDriver::new(&format!("{}/v1", server.uri()), "k", timeouts());
        let catalog = driver.fetch_catalog().await.unwrap();
        assert_eq!(catalog[0].upstream_id, "mistral-5-nano");
        assert_eq!(catalog[0].context_tokens, Some(1_000_000));
        assert_eq!(
            catalog[0].input_modalities,
            Some(vec!["text".to_owned(), "image".to_owned()])
        );
        assert!(matches!(
            driver.execute("mistral-5-nano", &request()).await.unwrap(),
            UpstreamResponse::Complete(_)
        ));
    }

    #[tokio::test]
    async fn observations_read_all_billing_endpoints() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/subscription"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "plan_name": "INDIVIDUAL", "payg_enabled": true,
                "vibe_payg_enabled": true, "enterprise": false
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/budget"))
            .respond_with(ResponseTemplate::new(200).set_body_json(budget_fixture()))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/spending-limits/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "user": {"exempt": false, "limits": [limit_fixture("month", 1)]},
                "api_keys": [], "blocked": {}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let driver = MistralDriver::new(&format!("{}/v1", server.uri()), "k", timeouts());
        let indicators = driver.fetch_observations().await.unwrap().unwrap();
        assert_eq!(indicators.len(), 4);
    }

    #[tokio::test]
    async fn malformed_billing_is_an_error_not_a_zero_balance() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/subscription"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "plan_name": "FREE", "payg_enabled": false,
                "vibe_payg_enabled": false, "enterprise": false
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/budget"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;

        let driver = MistralDriver::new(&format!("{}/v1", server.uri()), "k", timeouts());
        let error = driver.fetch_observations().await.unwrap_err();
        assert_eq!(error.class, FailureClass::Transient);
        assert!(error.message.contains("budget"));
    }
}
