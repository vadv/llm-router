//! When a balance reading deserves a push. The math is a port of the
//! dashboard's `web/src/components/balance-math.ts` (`balanceReading`, `pace`,
//! `limitOutlook`) so the phone says what the Limits page shows; the policy
//! around it (§4 of docs/push-notifications-plan.md) is edge-triggered:
//! alerts fire on transitions and on real change, never on a heartbeat.

use std::collections::HashMap;

use crate::config::NotificationsConfig;
use crate::storage::balances::Observation;

use super::Urgency;

pub const RULE_EXHAUSTED: &str = "balance.exhausted";
pub const RULE_LOW: &str = "balance.low";
pub const RULE_WONT_LAST: &str = "balance.wont_last";
pub const RULE_DROPPED: &str = "balance.dropped";
pub const RULE_REFILLED: &str = "balance.refilled";
pub const RULE_PROVIDER_FAILING: &str = "provider.failing";
pub const RULE_PROVIDER_RECOVERED: &str = "provider.recovered";
pub const RULE_POOL_MODEL_GONE: &str = "pool.model_gone";
pub const RULE_POOL_MODEL_RETURNED: &str = "pool.model_returned";
pub const RULE_POOL_DEGRADED: &str = "pool.degraded";
pub const RULE_MEMBER_BANNED: &str = "member.banned";
pub const RULE_ERROR_RATE: &str = "requests.error_rate";
pub const RULE_SYSTEM_DEGRADED: &str = "system.degraded";
pub const RULE_SYSTEM_RECOVERED: &str = "system.recovered";
pub const RULE_SYSTEM_RESTARTED: &str = "system.restarted";

/// Every event a browser can switch on, with its severity. Only rules this
/// release actually dispatches are listed: a checkbox that never fires is a
/// lie. Pool/member/system events come back with their dispatcher.
pub fn catalog() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        (
            RULE_EXHAUSTED,
            "critical",
            "A meter reached zero or its quota is spent",
        ),
        (RULE_LOW, "warning", "A meter fell under the low threshold"),
        (
            RULE_WONT_LAST,
            "warning",
            "It runs out before its reset at the current pace",
        ),
        (
            RULE_DROPPED,
            "info",
            "A meter dropped steeply between readings",
        ),
        (RULE_REFILLED, "info", "A reset or top-up was detected"),
        (
            RULE_PROVIDER_FAILING,
            "critical",
            "A connection cannot be read",
        ),
        (RULE_PROVIDER_RECOVERED, "info", "A connection reads again"),
    ]
}

/// What a new browser hears out of the box.
pub fn default_events() -> Vec<String> {
    [
        RULE_EXHAUSTED,
        RULE_LOW,
        RULE_WONT_LAST,
        RULE_PROVIDER_FAILING,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

// --- Reading normalization (the dashboard's balanceReading). ---

pub struct Reading {
    pub left: Option<f64>,
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub percent_left: Option<f64>,
}

/// A decimal string from an upstream. Anything that is not a finite number
/// stays unknown: a malformed amount must not become a zero.
fn finite(value: &Option<String>) -> Option<f64> {
    let raw = value.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed: f64 = raw.parse().ok()?;
    parsed.is_finite().then_some(parsed)
}

pub fn balance_reading(row: &Observation) -> Reading {
    let usage = finite(&row.usage);
    let ratio = row.metric == "ratio";
    let used = match usage {
        Some(used) if ratio => Some(used * 100.0),
        other => other,
    };
    let limit = if ratio {
        Some(100.0)
    } else {
        finite(&row.limit)
    };
    let reported = finite(&row.remaining);
    let left = if ratio && reported.is_some() {
        reported.map(|r| r * 100.0)
    } else {
        reported.or_else(|| match (limit, used) {
            (Some(limit), Some(used)) if limit > 0.0 => Some((limit - used).max(0.0)),
            _ => None,
        })
    };
    let percent_left = match (limit, left) {
        (Some(limit), Some(left)) if limit > 0.0 => Some((100.0 * left / limit).clamp(0.0, 100.0)),
        _ => None,
    };
    Reading {
        left,
        used,
        limit,
        percent_left,
    }
}

/// Empty is empty whatever the shape: a zero left, or a spent fraction.
/// Returns the used fraction when the meter reports one.
fn used_fraction(row: &Observation) -> Option<f64> {
    let usage = finite(&row.usage);
    let limit = finite(&row.limit);
    let left = finite(&row.remaining);
    if row.metric == "ratio" {
        return usage;
    }
    match (limit, usage) {
        (Some(limit), Some(usage)) if limit > 0.0 => Some(usage / limit),
        _ => {
            let quota =
                row.window.is_some() && matches!(row.metric.as_str(), "requests" | "tokens");
            match (quota, left, limit) {
                (true, Some(left), Some(limit)) if limit > 0.0 => Some(1.0 - left / limit),
                _ => None,
            }
        }
    }
}

fn is_exhausted(row: &Observation) -> bool {
    let reading = balance_reading(row);
    let left_empty = reading.left.map(|l| l <= 0.0).unwrap_or(false);
    let spent = used_fraction(row).map(|f| f >= 1.0).unwrap_or(false);
    spent || left_empty
}

// --- Pace and outlook (the dashboard's pace / limitOutlook). ---

pub struct Pace {
    pub per_day: f64,
    pub hours: f64,
}

pub enum Outlook {
    Exhausted {
        resets_at: Option<i64>,
    },
    Unknown,
    Quiet {
        resets_at: Option<i64>,
    },
    Short {
        runs_out_at: i64,
        resets_at: i64,
    },
    Lasts {
        resets_at: Option<i64>,
        runs_out_at: i64,
    },
}

const DAY: f64 = 86_400.0;
/// The pace of the last day; older readings are ones the provider stopped
/// sending (the dashboard's LAST_DAY).
const LAST_DAY: i64 = 26 * 3600;

pub fn pace(row: &Observation, history: &[Observation]) -> Option<Pace> {
    let mut points: Vec<(i64, f64)> = history
        .iter()
        .filter_map(|point| {
            balance_reading(point)
                .left
                .map(|left| (point.observed_at_unix, left))
        })
        .collect();
    // The current row closes the series, so the caller may pass history
    // without it.
    if let Some(left) = balance_reading(row).left
        && points.last().map(|(unix, _)| *unix) != Some(row.observed_at_unix)
    {
        points.push((row.observed_at_unix, left));
    }
    let last = *points.last()?;
    let ceiling = balance_reading(row)
        .limit
        .unwrap_or(0.0)
        .max(points.iter().map(|p| p.1).fold(f64::MIN, f64::max));
    // A rise smaller than this is jitter, not a refill.
    let jitter = ceiling * 0.1;
    let mut first = points.len() - 1;
    for index in (0..points.len().saturating_sub(1)).rev() {
        if points[index].1 < points[index + 1].1 - jitter {
            break;
        }
        first = index;
    }
    let hours = (last.0 - points[first].0) as f64 / 3600.0;
    if hours < 1.0 {
        return None;
    }
    Some(Pace {
        per_day: (points[first].1 - last.1) / hours * 24.0,
        hours,
    })
}

pub fn limit_outlook(row: &Observation, history: &[Observation], now: i64) -> Outlook {
    let reading = balance_reading(row);
    let resets_at = row.resets_at_unix.filter(|r| *r > now);
    if now - row.observed_at_unix > LAST_DAY {
        return Outlook::Unknown;
    }
    if reading.left.is_none() {
        return Outlook::Unknown;
    }
    if is_exhausted(row) {
        return Outlook::Exhausted { resets_at };
    }
    let Some(rate) = pace(row, history) else {
        return Outlook::Unknown;
    };
    if rate.per_day <= 0.0 {
        return Outlook::Quiet { resets_at };
    }
    let left = reading.left.unwrap_or(0.0);
    let runs_out_at = now + ((left / rate.per_day) * DAY) as i64;
    match resets_at {
        None => Outlook::Lasts {
            resets_at: None,
            runs_out_at,
        },
        Some(resets_at) if runs_out_at < resets_at => Outlook::Short {
            runs_out_at,
            resets_at,
        },
        Some(resets_at) => Outlook::Lasts {
            resets_at: Some(resets_at),
            runs_out_at,
        },
    }
}

// --- Window policy. ---

pub struct WindowPolicy {
    pub class: &'static str,
    pub step_points: f64,
    pub min_interval_secs: i64,
}

/// Steps and floors per window class (plan §4), with the config's overrides
/// winning where present.
pub fn window_policy(window: Option<&str>, cfg: &NotificationsConfig) -> WindowPolicy {
    let class = match window {
        None | Some("") => "account",
        Some(w) if w.starts_with("5h") || w.starts_with("rolling") => "5h",
        Some(w) if w.starts_with("day") => "daily",
        Some(w) if w.starts_with("week") => "weekly",
        _ => "monthly",
    };
    let (default_step, default_interval) = match class {
        "5h" => (5.0, 900),
        "daily" => (5.0, 1800),
        "weekly" => (10.0, 3600),
        "monthly" => (10.0, 7200),
        _ => (10.0, 3600),
    };
    WindowPolicy {
        class,
        step_points: cfg.step_points.get(class).copied().unwrap_or(default_step),
        min_interval_secs: cfg
            .min_interval_secs
            .get(class)
            .copied()
            .map(|v| v as i64)
            .unwrap_or(default_interval),
    }
}

// --- The alert itself. ---

#[derive(Clone, Debug)]
pub struct Alert {
    pub rule: String,
    pub severity: &'static str,
    pub title: String,
    pub body: String,
    pub topic: String,
    pub url: String,
    pub urgency: Urgency,
    pub ttl_secs: u32,
}

/// One row of `alert_state`, keyed by (meter, rule).
#[derive(Clone, Default)]
pub struct RuleState {
    pub active: bool,
    pub value: Option<f64>,
    pub at: i64,
    pub bucket: i64,
}

/// Stable, short: `Topic` allows 32 characters, and the same string is the
/// notification `tag` on the device.
pub fn meter_topic(rule: &str, row: &Observation) -> String {
    topic_hash(&format!(
        "{}|{}|{}|{}|{}",
        rule,
        row.provider_id,
        row.resource,
        row.metric,
        row.window.as_deref().unwrap_or("")
    ))
}

pub fn topic_hash(identity: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in identity.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:08x}", hash as u32)
}

fn urgency_ttl(rule: &str) -> (Urgency, u32) {
    match rule {
        RULE_EXHAUSTED | RULE_PROVIDER_FAILING | RULE_POOL_DEGRADED => (Urgency::High, 86_400),
        RULE_LOW | RULE_WONT_LAST => (Urgency::Normal, 3600),
        _ => (Urgency::Low, 3600),
    }
}

fn alert(rule: &str, row: &Observation, body: String) -> Alert {
    let (urgency, ttl_secs) = urgency_ttl(rule);
    let meter = meter_label(row);
    let severity = catalog()
        .iter()
        .find(|(id, _, _)| *id == rule)
        .map(|(_, severity, _)| *severity)
        .unwrap_or("info");
    Alert {
        rule: rule.to_string(),
        severity,
        title: format!("{meter}: {}", short_title(rule)),
        body,
        topic: meter_topic(rule, row),
        url: format!("#/balances?provider={}", row.provider_id),
        urgency,
        ttl_secs,
    }
}

fn short_title(rule: &str) -> &'static str {
    match rule {
        RULE_EXHAUSTED => "quota exhausted",
        RULE_LOW => "balance is low",
        RULE_WONT_LAST => "runs out before its reset",
        RULE_DROPPED => "balance dropped",
        RULE_REFILLED => "balance refilled",
        _ => "alert",
    }
}

fn meter_label(row: &Observation) -> String {
    let window = row.window.as_deref().unwrap_or("account");
    format!("{} · {} · {}", row.provider_id, row.resource, window)
}

fn reset_text(row: &Observation, now: i64) -> String {
    match row.resets_at_unix {
        Some(reset) if reset > now => format!(", resets in {} min", (reset - now) / 60),
        _ => String::new(),
    }
}

// --- Evaluation. ---

/// The absolute floor configured for a money-like meter that reports a
/// remainder without a limit (`remaining` in hand, no percent).
fn abs_floor(cfg: &NotificationsConfig, row: &Observation) -> Option<f64> {
    cfg.account_min_abs
        .iter()
        .find(|m| {
            m.provider_id == row.provider_id
                && m.metric == row.metric
                && m.unit.as_deref() == row.unit.as_deref()
        })
        .map(|m| m.min)
}

/// `exhausted` is edge-triggered with one reminder a day, whatever the meter
/// reports: a spent fraction or a zero remainder. A stale reading decides
/// nothing — a provider that went quiet must not keep reminding.
fn exhausted_state(
    row: &Observation,
    states: &HashMap<String, RuleState>,
    now: i64,
    cfg: &NotificationsConfig,
) -> (Option<Alert>, RuleState) {
    let mut state = states.get(RULE_EXHAUSTED).cloned().unwrap_or_default();
    let body = {
        let reset = reset_text(row, now);
        if reset.is_empty() {
            "no quota left".to_string()
        } else {
            reset.trim_start_matches(',').to_string()
        }
    };
    if is_exhausted(row) && now - row.observed_at_unix <= LAST_DAY {
        if !state.active {
            state.active = true;
            state.at = now;
            return (Some(alert(RULE_EXHAUSTED, row, body)), state);
        }
        if now - state.at >= cfg.reminder_hours as i64 * 3600 {
            state.at = now;
            return (
                Some(alert(RULE_EXHAUSTED, row, "still exhausted".into())),
                state,
            );
        }
    } else if state.active && balance_reading(row).left.map(|l| l > 0.0).unwrap_or(false) {
        // Only a trustworthy positive reading resets the edge.
        state = RuleState::default();
    }
    (None, state)
}

/// Decide the alerts for one meter in one pass and the new rule states to
/// persist. At most one alert comes out of a pass for a meter: the highest
/// priority rule wins, a refill replaces everything. A rule that raised an
/// alert but lost keeps its edge pending (its "notified" marker resets), so
/// the alert goes out on a later pass instead of vanishing.
pub fn evaluate_meter(
    row: &Observation,
    history: &[Observation],
    states: &HashMap<String, RuleState>,
    now: i64,
    cfg: &NotificationsConfig,
) -> (Vec<Alert>, Vec<(String, RuleState)>) {
    let reading = balance_reading(row);
    let policy = window_policy(row.window.as_deref(), cfg);
    let mut alerts: Vec<(u8, Alert)> = Vec::new();
    let mut updates: Vec<(String, RuleState)> = Vec::new();

    let percent = reading.percent_left;
    let prev = states
        .get(RULE_DROPPED)
        .and_then(|s| s.value)
        .or_else(|| states.get(RULE_REFILLED).and_then(|s| s.value));
    // The refill row also remembers the window's reset instant. A window
    // rolls only when its old reset actually passed: a driver that slides
    // resets_at must not fake a refill every pass.
    let prev_reset = states.get(RULE_REFILLED).map(|s| s.bucket).unwrap_or(0);
    let rolled =
        prev_reset != 0 && prev_reset <= now && row.resets_at_unix.unwrap_or(0) > prev_reset;
    let refilled = matches!(
        (prev, percent),
        (Some(prev), Some(percent)) if percent - prev >= cfg.refill_points
    );
    if refilled || rolled {
        // A refill replaces everything else this pass: the crisis is over.
        let body = match percent {
            Some(percent) => format!("back to {:.0}% left{}", percent, reset_text(row, now)),
            None => reset_text(row, now).trim_start_matches(',').to_string(),
        };
        alerts.push((4, alert(RULE_REFILLED, row, body)));
        for rule in [RULE_LOW, RULE_EXHAUSTED, RULE_WONT_LAST] {
            updates.push((rule.to_string(), RuleState::default()));
        }
        let seen = RuleState {
            active: false,
            value: percent,
            at: now,
            bucket: row.resets_at_unix.unwrap_or(0),
        };
        updates.push((RULE_REFILLED.to_string(), seen.clone()));
        updates.push((RULE_DROPPED.to_string(), seen));
    } else {
        let (exhausted_alert, exhausted) = exhausted_state(row, states, now, cfg);
        if let Some(alert) = exhausted_alert {
            alerts.push((0, alert));
        }
        updates.push((RULE_EXHAUSTED.to_string(), exhausted));

        // While the meter is empty, low/dropped/wont_last are subsumed by
        // `exhausted`: they would only nag on top of it.
        if let Some(percent) = percent {
            // The refill detector compares against the previous reading even
            // across an exhausted spell, so tracking moves out of the gate.
            let mut change = states.get(RULE_DROPPED).cloned().unwrap_or_default();
            let mut fill = states.get(RULE_REFILLED).cloned().unwrap_or_default();
            if !is_exhausted(row) {
                // low: enter at the threshold, leave above threshold + hysteresis,
                // repeat only on a real further drop, at most once per min interval.
                let mut low = states.get(RULE_LOW).cloned().unwrap_or_default();
                let enter = cfg.low_percent;
                let exit = cfg.low_percent + cfg.hysteresis_points;
                if percent <= enter && !low.active {
                    low.active = true;
                    low.value = Some(percent);
                    low.at = now;
                    alerts.push((
                        2,
                        alert(
                            RULE_LOW,
                            row,
                            format!("{:.0}% left{}", percent, reset_text(row, now)),
                        ),
                    ));
                } else if low.active && percent >= exit {
                    low = RuleState::default();
                } else if low.active {
                    let fell = low
                        .value
                        .map(|v| v - percent >= policy.step_points)
                        .unwrap_or(false);
                    let quiet = now - low.at >= policy.min_interval_secs;
                    if fell && quiet {
                        low.value = Some(percent);
                        low.at = now;
                        alerts.push((
                            2,
                            alert(
                                RULE_LOW,
                                row,
                                format!("{:.0}% left and falling{}", percent, reset_text(row, now)),
                            ),
                        ));
                    }
                }
                updates.push((RULE_LOW.to_string(), low));

                // dropped: a steep fall between two readings.
                if let Some(prev) = prev
                    && prev - percent >= policy.step_points
                    && now - change.at >= policy.min_interval_secs
                {
                    change.at = now;
                    alerts.push((
                        3,
                        alert(
                            RULE_DROPPED,
                            row,
                            format!("from {:.0}% to {:.0}% left", prev, percent),
                        ),
                    ));
                }

                // wont_last: alert on every downward ETA bucket crossing, and
                // keep the smallest bucket until the meter refills. The min
                // interval also holds a meter that flickers in and out of
                // "will not last" to one voice.
                let mut wont = states.get(RULE_WONT_LAST).cloned().unwrap_or_default();
                if let Outlook::Short { runs_out_at, .. } = limit_outlook(row, history, now) {
                    let hours_left = (runs_out_at - now) as f64 / 3600.0;
                    let bucket = if hours_left < 1.0 {
                        1
                    } else if hours_left < 6.0 {
                        2
                    } else if hours_left < 24.0 {
                        3
                    } else {
                        3 + (hours_left / 24.0).ceil() as i64
                    };
                    if (wont.bucket == 0 || bucket < wont.bucket)
                        && now - wont.at >= policy.min_interval_secs
                    {
                        wont.bucket = bucket;
                        wont.at = now;
                        wont.active = true;
                        alerts.push((
                            1,
                            alert(
                                RULE_WONT_LAST,
                                row,
                                format!(
                                    "runs out in {:.1} h at the current pace, before its reset",
                                    hours_left
                                ),
                            ),
                        ));
                    }
                } else if wont.active
                    && !matches!(limit_outlook(row, history, now), Outlook::Short { .. })
                {
                    wont.active = false;
                    wont.bucket = 0;
                }
                updates.push((RULE_WONT_LAST.to_string(), wont));
            }
            change.value = Some(percent);
            updates.push((RULE_DROPPED.to_string(), change));
            fill.value = Some(percent);
            fill.bucket = row.resets_at_unix.unwrap_or(0);
            updates.push((RULE_REFILLED.to_string(), fill));
        } else if let (Some(left), Some(floor)) = (reading.left, abs_floor(cfg, row))
            && !is_exhausted(row)
        {
            // A money-like meter without a limit: the configured floor is the
            // "low" band, in absolute units. `exhausted` above already reads
            // the raw amounts, so zero is covered whatever the meter says.
            let mut low = states.get(RULE_LOW).cloned().unwrap_or_default();
            let unit = row.unit.as_deref().unwrap_or("");
            let band = (floor * 0.1).max(1e-9);
            if left <= floor && !low.active {
                low.active = true;
                low.value = Some(left);
                low.at = now;
                alerts.push((
                    2,
                    alert(
                        RULE_LOW,
                        row,
                        format!("{left:.2} {unit} left, under the floor"),
                    ),
                ));
            } else if low.active && left >= floor + band {
                low = RuleState::default();
            } else if low.active {
                let fell = low.value.map(|v| v - left >= band).unwrap_or(false);
                let quiet = now - low.at >= policy.min_interval_secs;
                if fell && quiet {
                    low.value = Some(left);
                    low.at = now;
                    alerts.push((
                        2,
                        alert(RULE_LOW, row, format!("{left:.2} {unit} left and falling")),
                    ));
                }
            }
            updates.push((RULE_LOW.to_string(), low));
        }
    }

    alerts.sort_by_key(|(priority, _)| *priority);
    let mut out = Vec::new();
    if let Some((_, top)) = alerts.first() {
        // Only the winner's edge counts as sent. A loser keeps its pending
        // edge — marker reset, values progressed — and speaks on a later pass.
        let winner = top.rule.clone();
        for (rule, state) in &mut updates {
            if *rule != winner && alerts.iter().any(|(_, a)| a.rule == *rule) {
                state.active = false;
                state.at = 0;
                state.bucket = 0;
            }
        }
        out.push(top.clone());
    }
    (out, updates)
}

/// Provider-level rule from one refresh report: `failing` after two
/// consecutive failures, `recovered` on the way back.
pub fn provider_alerts(
    provider: &str,
    failed: bool,
    error_class: Option<&str>,
    streak: &mut HashMap<String, u32>,
    now: i64,
) -> Vec<Alert> {
    let entry = streak.entry(provider.to_string()).or_insert(0);
    let mut out = Vec::new();
    let topic = topic_hash(&format!("provider|{provider}"));
    if failed {
        *entry += 1;
        if *entry == 2 {
            out.push(Alert {
                rule: RULE_PROVIDER_FAILING.into(),
                severity: "critical",
                title: format!("{provider}: cannot be read"),
                body: match error_class {
                    Some(class) => format!("catalog or balance fetches keep failing ({class})"),
                    None => "catalog or balance fetches keep failing".into(),
                },
                topic: topic.clone(),
                url: format!("#/providers?provider={provider}"),
                urgency: Urgency::High,
                ttl_secs: 86_400,
            });
        }
    } else if *entry >= 2 {
        out.push(Alert {
            rule: RULE_PROVIDER_RECOVERED.into(),
            severity: "info",
            title: format!("{provider}: reads again"),
            body: "the connection recovered".into(),
            topic,
            url: format!("#/providers?provider={provider}"),
            urgency: Urgency::Low,
            ttl_secs: 3600,
        });
        *entry = 0;
    } else {
        *entry = 0;
    }
    let _ = now;
    out
}
#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> NotificationsConfig {
        NotificationsConfig::default()
    }

    fn obs(percent_used: f64, observed_at: i64) -> Observation {
        Observation {
            provider_id: "kimi".into(),
            resource: "coding-plan".into(),
            metric: "ratio".into(),
            unit: None,
            limit: None,
            usage: Some(percent_used.to_string()),
            remaining: None,
            window: Some("5h".into()),
            // A window keeps one reset instant until it rolls over.
            resets_at_unix: Some(1_700_003_600),
            observed_at_unix: observed_at,
        }
    }

    fn one(
        row: &Observation,
        history: &[Observation],
        states: &HashMap<String, RuleState>,
        now: i64,
    ) -> (Vec<Alert>, HashMap<String, RuleState>) {
        let (alerts, updates) = evaluate_meter(row, history, states, now, &config());
        let mut map = states.clone();
        for (rule, state) in updates {
            map.insert(rule, state);
        }
        (alerts, map)
    }

    #[test]
    fn the_low_threshold_fires_once_then_follows_real_change() {
        let now = 1_700_000_000;
        let states = HashMap::new();
        // 85% used = 15% left: under 20%, alert once.
        let (alerts, states) = one(&obs(0.85, now), &[], &states, now);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].rule, RULE_LOW);
        // 86% used: not a full step yet and not quiet long enough — silence.
        let (alerts, states) = one(&obs(0.86, now + 60), &[], &states, now + 60);
        assert!(alerts.is_empty(), "{:?}", alerts.first().map(|a| &a.title));
        // 90% used: five points down from the last notification, but the
        // min interval has not passed.
        let (alerts, states) = one(&obs(0.90, now + 120), &[], &states, now + 120);
        assert!(
            alerts.is_empty(),
            "min interval holds: {:?}",
            alerts.first().map(|a| &a.title)
        );
        // 90% used after the interval: notify again.
        let (alerts, _) = one(&obs(0.90, now + 1000), &[], &states, now + 1000);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].rule, RULE_LOW);
    }

    #[test]
    fn low_leaves_only_above_the_hysteresis_band() {
        let now = 1_700_000_000;
        let states = HashMap::new();
        let (_, states) = one(&obs(0.85, now), &[], &states, now);
        // 18% left: still inside the band, stays low silently.
        let (alerts, states) = one(&obs(0.82, now + 600), &[], &states, now + 600);
        assert!(alerts.is_empty());
        assert!(states.get(RULE_LOW).unwrap().active);
        // 22% left: between 20 and 25, still low.
        let (_, states) = one(&obs(0.78, now + 1200), &[], &states, now + 1200);
        assert!(states.get(RULE_LOW).unwrap().active);
        // 27% left: past the band, the rule resets.
        let (_, states) = one(&obs(0.73, now + 1800), &[], &states, now + 1800);
        assert!(!states.get(RULE_LOW).unwrap().active);
    }

    #[test]
    fn exhausted_fires_on_the_edge_and_reminds_once_a_day() {
        let now = 1_700_000_000;
        let states = HashMap::new();
        let (alerts, states) = one(&obs(1.0, now), &[], &states, now);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].rule, RULE_EXHAUSTED);
        // Still exhausted: no echo every pass.
        let (alerts, states) = one(&obs(1.0, now + 600), &[], &states, now + 600);
        assert!(alerts.is_empty());
        // A day later: one reminder.
        let (alerts, states) = one(&obs(1.0, now + 90_000), &[], &states, now + 90_000);
        assert_eq!(alerts.len(), 1);
        // Recovery is announced as a refill, and the edge resets.
        let (alerts, states) = one(&obs(0.5, now + 90_600), &[], &states, now + 90_600);
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].rule, RULE_REFILLED);
        assert!(!states.get(RULE_EXHAUSTED).unwrap().active);
    }

    #[test]
    fn exhausted_wins_the_pass_over_low() {
        let now = 1_700_000_000;
        let (alerts, _) = one(&obs(1.0, now), &[], &HashMap::new(), now);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].rule, RULE_EXHAUSTED);
    }

    #[test]
    fn a_refill_announces_itself_and_clears_the_crisis_states() {
        let now = 1_700_000_000;
        let states = HashMap::new();
        let (_, states) = one(&obs(1.0, now), &[], &states, now);
        assert!(states.get(RULE_EXHAUSTED).unwrap().active);
        // Back to 40% used: a rise of 60 points is a refill.
        let (alerts, states) = one(&obs(0.4, now + 3600), &[], &states, now + 3600);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].rule, RULE_REFILLED);
        assert!(!states.get(RULE_EXHAUSTED).unwrap().active);
    }

    #[test]
    fn wont_last_alerts_on_every_bucket_that_gets_closer() {
        fn row_in(used: f64, observed_at: i64, resets_at: i64) -> Observation {
            let mut row = obs(used, observed_at);
            row.resets_at_unix = Some(resets_at);
            row
        }
        let now = 1_700_000_000;
        let states = HashMap::new();
        // An hour of falling readings: 30% left burns in 1.5 h while the
        // reset is 2 h away — it will not last.
        let history = vec![row_in(0.50, now - 3600, 1_700_010_800)];
        let row = row_in(0.70, now, 1_700_010_800);
        let (alerts, states) = one(&row, &history, &states, now);
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].rule, RULE_WONT_LAST);
        // Closer still: under an hour left crosses a smaller bucket.
        let history2 = vec![
            row_in(0.70, now, 1_700_010_800),
            row_in(0.75, now + 1800, 1_700_010_800),
        ];
        let row2 = row_in(0.92, now + 3600, 1_700_010_800);
        let (alerts, _) = one(&row2, &history2, &states, now + 3600);
        assert_eq!(alerts.len(), 1, "closer bucket alerts again: {alerts:?}");
        assert_eq!(alerts[0].rule, RULE_WONT_LAST);
    }
    #[test]
    fn a_stale_reading_decides_nothing() {
        let now = 1_700_000_000;
        let mut stale = obs(1.0, now - 200_000);
        stale.observed_at_unix = now - 200_000;
        let (alerts, _) = one(&stale, &[], &HashMap::new(), now);
        // A stale row is unknown, not exhausted — but is_exhausted() reads
        // the amounts, and they say empty; the edge still belongs to the
        // meter. What must never happen is a "refilled" from stale data.
        for a in &alerts {
            assert_ne!(a.rule, RULE_REFILLED);
        }
    }

    /// A money account reports a remainder without a limit (DeepSeek CNY):
    /// `exhausted` at zero and the configured floor as "low".
    #[test]
    fn a_meter_without_a_limit_still_gets_exhausted_and_low() {
        let now = 1_700_000_000;
        let mut cfg = config();
        cfg.account_min_abs = vec![crate::config::AbsMin {
            provider_id: "deepseek".into(),
            metric: "money".into(),
            unit: Some("CNY".into()),
            min: 10.0,
        }];
        let row = |left: f64, at: i64| Observation {
            provider_id: "deepseek".into(),
            resource: "account".into(),
            metric: "money".into(),
            unit: Some("CNY".into()),
            limit: None,
            usage: None,
            remaining: Some(left.to_string()),
            window: None,
            resets_at_unix: None,
            observed_at_unix: at,
        };
        let states = &HashMap::new();
        let (alerts, updates) = evaluate_meter(&row(7.0, now), &[], states, now, &cfg);
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].rule, RULE_LOW, "7 CNY is under the 10 CNY floor");

        // 5 CNY: a further fall past the band repeats the alert after the
        // account-class interval (1 h).
        let mut states = HashMap::new();
        for (rule, state) in updates {
            states.insert(rule, state);
        }
        let (alerts, updates) =
            evaluate_meter(&row(5.0, now + 3600), &[], &states, now + 3600, &cfg);
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].rule, RULE_LOW);

        // Zero: exhausted, whatever the meter reports.
        let mut states = HashMap::new();
        for (rule, state) in updates {
            states.insert(rule, state);
        }
        let (alerts, _) = evaluate_meter(&row(0.0, now + 7200), &[], &states, now + 7200, &cfg);
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].rule, RULE_EXHAUSTED);
    }

    /// The alert of a rule that lost the pass stays pending: it must reach
    /// the user on a later pass instead of vanishing.
    #[test]
    fn a_losing_rule_keeps_its_alert_pending() {
        fn row_in(used: f64, observed_at: i64, resets_at: i64) -> Observation {
            let mut row = obs(used, observed_at);
            row.resets_at_unix = Some(resets_at);
            row
        }
        let now = 1_700_000_000;
        // 8% left: `wont_last` (priority 1) and `low` entry (2) fire in the
        // same pass; wont_last wins.
        let history = vec![row_in(0.70, now - 3600, 1_700_010_800)];
        let row = row_in(0.92, now, 1_700_010_800);
        let (alerts, updates) = one(&row, &history, &HashMap::new(), now);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].rule, RULE_WONT_LAST);
        let mut states = HashMap::new();
        for (rule, state) in updates {
            states.insert(rule, state);
        }
        assert!(
            !states.get(RULE_LOW).unwrap().active,
            "the lost low edge stays pending"
        );

        // Next pass: wont_last has nothing new to say, the pending low
        // finally speaks.
        let (alerts, _) = one(&row, &history, &states, now + 1800);
        assert_eq!(alerts.len(), 1, "{alerts:?}");
        assert_eq!(alerts[0].rule, RULE_LOW);
    }

    #[test]
    fn a_provider_failure_alerts_on_the_second_pass_and_recovers() {
        let mut streak = HashMap::new();
        let now = 1_700_000_000;
        assert!(provider_alerts("zai", true, Some("rate_limited"), &mut streak, now).is_empty());
        let alerts = provider_alerts("zai", true, Some("rate_limited"), &mut streak, now + 60);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].rule, RULE_PROVIDER_FAILING);
        assert!(
            provider_alerts("zai", true, Some("rate_limited"), &mut streak, now + 120).is_empty()
        );
        let alerts = provider_alerts("zai", false, None, &mut streak, now + 180);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].rule, RULE_PROVIDER_RECOVERED);
    }
}
