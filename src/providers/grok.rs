use crate::model::{ProviderId, ProviderSnapshot, ProviderStatus, QuotaBucket};
use crate::providers::{enriched_path_env, find_binary};
use anyhow::{anyhow, Result};
use chrono::{DateTime, TimeZone, Utc};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const SOURCE: &str = "grok agent (_x.ai/billing)";

pub fn collect() -> ProviderSnapshot {
    let Some(bin) = find_binary("grok", "GROK_CLI_PATH") else {
        return ProviderSnapshot::not_configured(
            ProviderId::Grok,
            SOURCE,
            "grok CLI not found (set GROK_CLI_PATH or install Grok Build)",
        );
    };

    match query_acp_billing(&bin, Duration::from_secs(15)) {
        Ok(snap) => snap,
        Err(GrokRpcError::AuthRequired) => ProviderSnapshot::not_configured(
            ProviderId::Grok,
            SOURCE,
            "Run `grok login` to authenticate Grok",
        ),
        Err(GrokRpcError::Other(err)) => ProviderSnapshot::error(
            ProviderId::Grok,
            SOURCE,
            format!("grok ACP billing failed: {err}"),
        ),
    }
}

enum GrokRpcError {
    AuthRequired,
    Other(String),
}

fn query_acp_billing(bin: &Path, timeout: Duration) -> std::result::Result<ProviderSnapshot, GrokRpcError> {
    let mut cmd = Command::new(bin);
    cmd.args(["agent", "--no-leader", "stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(path) = enriched_path_env() {
        cmd.env("PATH", path);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| GrokRpcError::Other(format!("failed to spawn grok agent: {e}")))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| GrokRpcError::Other("failed to open stdin".to_string()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| GrokRpcError::Other("failed to open stdout".to_string()))?;
    let stderr = child.stderr.take();

    let stderr_handle = thread::spawn(move || {
        let mut last_line = String::new();
        if let Some(err) = stderr {
            let reader = BufReader::new(err);
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    last_line = trimmed.to_string();
                }
            }
        }
        last_line
    });

    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1,"clientCapabilities":{{}}}}}}"#
    )
    .map_err(|e| GrokRpcError::Other(e.to_string()))?;
    stdin
        .flush()
        .map_err(|e| GrokRpcError::Other(e.to_string()))?;

    let mut initialized = false;
    let mut billing_result: Option<Value> = None;
    let mut rpc_err: Option<GrokRpcError> = None;
    let deadline = Instant::now() + timeout;

    while billing_result.is_none() && rpc_err.is_none() && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
            Ok(line) => {
                let Ok(val) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let Some(id) = val.get("id").and_then(Value::as_i64) else {
                    continue;
                };
                if let Some(err) = val.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let data = err.get("data").and_then(Value::as_str).unwrap_or_default();
                    if is_auth_required(msg) || is_auth_required(data) {
                        rpc_err = Some(GrokRpcError::AuthRequired);
                    } else {
                        rpc_err = Some(GrokRpcError::Other(format!("{msg} {data}").trim().to_string()));
                    }
                    break;
                }
                match id {
                    1 if !initialized => {
                        initialized = true;
                        let _ = writeln!(
                            stdin,
                            r#"{{"jsonrpc":"2.0","id":2,"method":"_x.ai/billing","params":{{}}}}"#
                        );
                        let _ = stdin.flush();
                    }
                    2 => {
                        billing_result = val.get("result").cloned();
                    }
                    _ => {}
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let stderr_tail = stderr_handle.join().unwrap_or_default();

    if let Some(err) = rpc_err {
        return Err(err);
    }
    let result_val = billing_result.ok_or_else(|| {
        if stderr_tail.is_empty() {
            GrokRpcError::Other("timed out waiting for _x.ai/billing".to_string())
        } else {
            GrokRpcError::Other(format!("timed out waiting for _x.ai/billing ({stderr_tail})"))
        }
    })?;

    parse_billing_result(&result_val, Utc::now()).map_err(|e| GrokRpcError::Other(e.to_string()))
}

/// Matches only explicit signed-out replies. This status hides Grok, so a looser match (any
/// "auth" substring) would also hide failures such as a network error during token refresh.
fn is_auth_required(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "authentication required",
        "not authenticated",
        "unauthenticated",
        "unauthorized",
        "not logged in",
        "grok login",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Flexible parser for Grok Build `_x.ai/billing` ACP responses.
/// Supports both nested (`billing`, `usage`, `quota`, `windows`, `periods`) and flat layouts.
pub fn parse_billing_result(val: &Value, now: DateTime<Utc>) -> Result<ProviderSnapshot> {
    let root = val.get("billing").unwrap_or(val);
    let obj = root
        .as_object()
        .ok_or_else(|| anyhow!("_x.ai/billing result is not a JSON object"))?;

    let plan = first_str(
        obj,
        &[
            "subscription_tier",
            "subscriptionTier",
            "plan_name",
            "planName",
            "plan",
            "tier",
        ],
    )
    .map(format_plan_name);

    let mut buckets = Vec::new();
    let mut notes = Vec::new();

    // 1. Named rolling windows if present (5h/session, weekly/7d, monthly).
    for (keys, id, label, window) in [
        (
            &["five_hour", "fiveHour", "session", "primary"][..],
            "grok-5h",
            "5h Limit",
            "5h",
        ),
        (
            &["seven_day", "sevenDay", "weekly", "secondary"][..],
            "grok-7d",
            "Weekly Limit",
            "7d",
        ),
        (&["monthly"][..], "grok-30d", "Monthly Limit", "30d"),
    ] {
        for key in keys {
            if let Some(w_val) = obj.get(*key).or_else(|| root.pointer(&format!("/quota/{key}"))) {
                if let Some(bucket) = parse_window_object(w_val, id, label, window, true) {
                    buckets.push(bucket);
                    break;
                }
            }
        }
    }

    // 2. Explicit arrays of windows/buckets/limits if provided.
    for arr_key in ["windows", "buckets", "limits", "rateLimits", "rate_limits"] {
        if let Some(arr) = obj.get(arr_key).and_then(Value::as_array) {
            for (idx, item) in arr.iter().enumerate() {
                let id = item
                    .get("id")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .map(|s| format!("grok-{s}"))
                    .unwrap_or_else(|| format!("grok-limit-{idx}"));
                let label = item
                    .get("label")
                    .or_else(|| item.get("name"))
                    .or_else(|| item.get("kind"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "Quota Limit".to_string());
                let window = item
                    .get("window")
                    .or_else(|| item.get("period"))
                    .and_then(Value::as_str)
                    .unwrap_or("quota");
                if let Some(bucket) = parse_window_object(item, &id, &label, window, true) {
                    if !buckets.iter().any(|b| b.id == bucket.id) {
                        buckets.push(bucket);
                    }
                }
            }
        }
    }

    // 3. Top-level `usage` / `quota` summary object (e.g. `totalUsed` + `monthlyLimit` or `quotaPercentage`).
    if buckets.is_empty() {
        let cycle = first_str(obj, &["billing_cycle", "billingCycle", "refresh_period", "refreshPeriod"])
            .or_else(|| root.pointer("/quota/refresh_period").and_then(Value::as_str))
            .unwrap_or("monthly");
        let (window, label) = if cycle.to_ascii_lowercase().contains("week") {
            ("7d", "Weekly Limit")
        } else if cycle.to_ascii_lowercase().contains("5h") {
            ("5h", "5h Limit")
        } else {
            ("30d", "Monthly Limit")
        };

        let period_reset = obj
            .get("periods")
            .and_then(Value::as_array)
            .and_then(|arr| arr.last())
            .and_then(|p| parse_timestamp_from_obj(p));

        for candidate in [obj.get("usage"), obj.get("quota"), Some(root)] {
            if let Some(c) = candidate {
                if let Some(mut bucket) = parse_window_object(c, "grok-usage", label, window, true) {
                    if bucket.resets_at.is_none() {
                        bucket.resets_at = period_reset.or_else(|| parse_timestamp_from_obj(root));
                    }
                    buckets.push(bucket);
                    break;
                }
            }
        }
    }

    // 4. Prepaid / extra credit balance note if present.
    if let Some(bal_note) = parse_prepaid_balance(root) {
        notes.push(bal_note);
    }

    // 5. Usage dollar summary note if `totalUsed` / `monthlyLimit` exist.
    if let Some(usage_obj) = obj.get("usage").and_then(Value::as_object) {
        let used = first_f64(usage_obj, &["totalUsed", "total_used", "consumed", "used"]);
        let limit = first_f64(usage_obj, &["monthlyLimit", "monthly_limit", "limit", "cap"]);
        if let (Some(u), Some(l)) = (used, limit) {
            if l > 0.0 {
                notes.push(format!("Spend: ${u:.2} / ${l:.2}"));
            }
        }
    }

    let status = if !buckets.is_empty() || !notes.is_empty() {
        ProviderStatus::Ok
    } else {
        ProviderStatus::Unavailable
    };

    if status == ProviderStatus::Unavailable && notes.is_empty() {
        notes.push("No active quota buckets returned by Grok".to_string());
    }

    Ok(ProviderSnapshot {
        provider: ProviderId::Grok,
        status,
        source: SOURCE.to_string(),
        plan,
        buckets,
        local_stats: None,
        observed_at: Some(now),
        fetched_at: now,
        note: if notes.is_empty() {
            None
        } else {
            Some(notes.join(" · "))
        },
        error: None,
    })
}

fn parse_window_object(
    val: &Value,
    id: &str,
    label: &str,
    window: &str,
    is_primary_group: bool,
) -> Option<QuotaBucket> {
    let obj = val.as_object()?;

    let used_pct = first_f64(
        obj,
        &[
            "used_pct",
            "usedPct",
            "used_percentage",
            "usedPercentage",
            "usedPercent",
            "quotaPercentage",
            "quota_percentage",
            "percent_used",
            "percentUsed",
            "utilization_precise",
            "utilization",
            "percent",
        ],
    )
    .or_else(|| {
        first_f64(obj, &["remaining_percentage", "remainingPercentage", "remainingPercent"])
            .map(|rem| 100.0 - rem)
    })
    .or_else(|| {
        first_f64(obj, &["remaining_fraction", "remainingFraction"])
            .map(|frac| (1.0 - frac) * 100.0)
    })
    .or_else(|| {
        let used = first_f64(obj, &["totalUsed", "total_used", "consumed", "used"])?;
        let limit = first_f64(
            obj,
            &["monthlyLimit", "monthly_limit", "weeklyLimit", "weekly_limit", "limit", "cap", "allowance"],
        )?;
        if limit > 0.0 {
            Some((used / limit) * 100.0)
        } else {
            None
        }
    })?;

    Some(QuotaBucket {
        id: id.to_string(),
        group: None,
        label: label.to_string(),
        window: window.to_string(),
        used_pct: used_pct.clamp(0.0, 100.0),
        resets_at: parse_timestamp_from_obj(val),
        is_primary_group,
        detail: None,
    })
}

fn parse_prepaid_balance(root: &Value) -> Option<String> {
    let bal_val = root
        .get("prepaid_balance")
        .or_else(|| root.get("prepaidBalance"))
        .or_else(|| root.get("credits"))?;

    if let Some(num) = bal_val.as_f64() {
        return Some(format!("Prepaid balance: ${num:.2}"));
    }
    let obj = bal_val.as_object()?;
    let amount = first_f64(obj, &["amount", "balance", "remaining", "value"])?;
    let currency = first_str(obj, &["currency"]).unwrap_or("USD");
    if currency.eq_ignore_ascii_case("USD") {
        Some(format!("Prepaid balance: ${amount:.2}"))
    } else {
        Some(format!("Prepaid balance: {amount:.2} {currency}"))
    }
}

fn parse_timestamp_from_obj(val: &Value) -> Option<DateTime<Utc>> {
    let obj = val.as_object()?;
    for key in [
        "resets_at",
        "resetsAt",
        "reset_time",
        "resetTime",
        "period_end",
        "periodEnd",
        "end",
        "next_reset",
        "nextReset",
    ] {
        let Some(v) = obj.get(key) else { continue };
        if let Some(s) = v.as_str() {
            if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                return Some(dt.with_timezone(&Utc));
            }
        } else if let Some(ts) = v.as_i64() {
            // Support both Unix seconds and Unix milliseconds.
            let secs = if ts > 10_000_000_000 { ts / 1000 } else { ts };
            if let Some(dt) = Utc.timestamp_opt(secs, 0).single() {
                return Some(dt);
            }
        }
    }
    None
}

fn first_str<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn first_f64(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|k| {
        obj.get(*k).and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        })
    })
}

fn format_plan_name(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "supergrok" | "super_grok" | "super" => "SuperGrok".to_string(),
        "supergrok_heavy" | "heavy" | "ultra" => "SuperGrok Heavy".to_string(),
        "premium" | "premium_plus" => "X Premium".to_string(),
        "team" => "Grok Team".to_string(),
        "free" => "Grok Free".to_string(),
        _ => raw.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_only_explicit_signed_out_replies() {
        assert!(is_auth_required("Authentication required"));
        assert!(is_auth_required("Authentication required to fetch billing data"));
        assert!(!is_auth_required("connection to auth.x.ai timed out"));
        assert!(!is_auth_required(""));
    }

    #[test]
    fn parses_usage_and_prepaid_billing_payload() {
        let payload: Value = serde_json::from_str(
            r#"{
              "subscription_tier": "supergrok",
              "prepaid_balance": {"amount": 45.50, "currency": "USD"},
              "usage": {"totalUsed": 18.0, "monthlyLimit": 50.0, "quotaPercentage": 36.0},
              "periods": [{"start": "2026-12-01T00:00:00Z", "end": "2026-12-31T23:59:59Z", "consumed": 18.0}]
            }"#,
        )
        .unwrap();

        let snap = parse_billing_result(&payload, Utc::now()).unwrap();
        assert_eq!(snap.status, ProviderStatus::Ok);
        assert_eq!(snap.plan.as_deref(), Some("SuperGrok"));
        assert_eq!(snap.buckets.len(), 1);
        assert_eq!(snap.buckets[0].used_pct, 36.0);
        assert!(snap.buckets[0].resets_at.is_some());
        assert_eq!(snap.menubar_segment(false), "GK 36%");
        assert!(snap.note.as_deref().unwrap().contains("$45.50"));
    }

    #[test]
    fn parses_weekly_window_payload() {
        let payload: Value = serde_json::from_str(
            r#"{
              "plan": "team",
              "weekly": {"used_percentage": 64.5, "resets_at": "2027-01-01T00:00:00Z"}
            }"#,
        )
        .unwrap();

        let snap = parse_billing_result(&payload, Utc::now()).unwrap();
        assert_eq!(snap.plan.as_deref(), Some("Grok Team"));
        assert_eq!(snap.buckets.len(), 1);
        assert_eq!(snap.buckets[0].window, "7d");
        assert!((snap.buckets[0].used_pct - 64.5).abs() < 0.01);
        assert_eq!(snap.menubar_segment(false), "GK 65%");
    }
}
