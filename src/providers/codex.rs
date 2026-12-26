use crate::model::{
    format_window_minutes, ProviderId, ProviderSnapshot, ProviderStatus, QuotaBucket,
};
use crate::providers::{enriched_path_env, find_binary};
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const SOURCE: &str = "codex app-server";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountReadResult {
    account: Option<CodexAccount>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexAccount {
    #[serde(rename = "type")]
    account_type: Option<String>,
    plan_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitsResult {
    rate_limits: Option<CodexRateLimitEntry>,
    #[serde(default)]
    rate_limits_by_limit_id: BTreeMap<String, CodexRateLimitEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexRateLimitEntry {
    limit_id: Option<String>,
    limit_name: Option<String>,
    primary: Option<CodexWindow>,
    secondary: Option<CodexWindow>,
    credits: Option<CodexCredits>,
    plan_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexWindow {
    used_percent: f64,
    #[serde(default)]
    window_duration_mins: Option<i64>,
    #[serde(default)]
    resets_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexCredits {
    #[serde(default)]
    has_credits: bool,
    #[serde(default)]
    unlimited: bool,
    balance: Option<Value>,
}

pub fn collect() -> ProviderSnapshot {
    let Some(bin) = find_binary("codex", "CODEX_CLI_PATH") else {
        return ProviderSnapshot::unavailable(
            ProviderId::Codex,
            SOURCE,
            "codex CLI not found (set CODEX_CLI_PATH or install codex)",
        );
    };

    match query_app_server(&bin, Duration::from_secs(20)) {
        Ok(snap) => snap,
        Err(err) => ProviderSnapshot::error(
            ProviderId::Codex,
            SOURCE,
            format!("codex app-server failed: {err}"),
        ),
    }
}

fn query_app_server(bin: &std::path::Path, timeout: Duration) -> Result<ProviderSnapshot> {
    let mut cmd = Command::new(bin);
    cmd.args(["-s", "read-only", "-a", "never", "app-server"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(path) = enriched_path_env() {
        cmd.env("PATH", path);
    }

    let mut child = cmd.spawn().context("failed to spawn codex app-server")?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("failed to open stdin for codex app-server"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("failed to open stdout for codex app-server"))?;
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

    // Read JSON-RPC lines on a helper thread so we can enforce a clean timeout.
    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    // Step 1: Send initialize and wait for its ack before issuing account/rateLimits queries.
    writeln!(
        stdin,
        r#"{{"id":1,"method":"initialize","params":{{"clientInfo":{{"name":"ai-usage-tracker","version":"0.1.0"}}}}}}"#
    )?;
    stdin.flush()?;

    let mut initialized = false;
    let mut account_res: Option<Value> = None;
    let mut limits_res: Option<Value> = None;
    let mut rpc_error: Option<String> = None;
    let deadline = Instant::now() + timeout;

    while (account_res.is_none() || limits_res.is_none()) && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining.min(Duration::from_millis(250))) {
            Ok(line) => {
                let Ok(val) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let Some(id) = val.get("id").and_then(Value::as_i64) else {
                    continue;
                };
                if let Some(err) = val.get("error") {
                    if id == 1 || id == 3 {
                        rpc_error = Some(err.to_string());
                        break;
                    }
                    continue;
                }
                match id {
                    1 if !initialized => {
                        initialized = true;
                        let _ = writeln!(stdin, r#"{{"method":"initialized"}}"#);
                        let _ = writeln!(
                            stdin,
                            r#"{{"id":2,"method":"account/read","params":{{"refreshToken":false}}}}"#
                        );
                        let _ = writeln!(stdin, r#"{{"id":3,"method":"account/rateLimits/read"}}"#);
                        let _ = stdin.flush();
                    }
                    2 => account_res = val.get("result").cloned(),
                    3 => limits_res = val.get("result").cloned(),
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

    if let Some(err) = rpc_error {
        return Err(anyhow!("JSON-RPC error: {err}"));
    }
    let limits_val = limits_res.ok_or_else(|| {
        if stderr_tail.is_empty() {
            anyhow!("timed out waiting for rateLimits/read")
        } else {
            anyhow!("timed out waiting for rateLimits/read ({stderr_tail})")
        }
    })?;
    parse_rpc_results(account_res.as_ref(), &limits_val, Utc::now())
}

pub fn parse_rpc_results(
    account_val: Option<&Value>,
    limits_val: &Value,
    now: DateTime<Utc>,
) -> Result<ProviderSnapshot> {
    let account_parsed: Option<AccountReadResult> = account_val
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let limits_parsed: RateLimitsResult =
        serde_json::from_value(limits_val.clone()).context("invalid rateLimits/read payload")?;

    let mut plan = account_parsed
        .as_ref()
        .and_then(|a| a.account.as_ref())
        .and_then(|acc| {
            let p = acc.plan_type.as_deref()?;
            match acc.account_type.as_deref() {
                Some("chatgpt") => Some(format!("ChatGPT {}", capitalize(p))),
                Some(other) => Some(format!("{other} {}", capitalize(p))),
                None => Some(capitalize(p)),
            }
        });

    let mut entries: Vec<(String, CodexRateLimitEntry, bool)> = Vec::new();
    if let Some(primary_entry) = limits_parsed.rate_limits.clone() {
        let key = primary_entry
            .limit_id
            .clone()
            .unwrap_or_else(|| "codex".to_string());
        if plan.is_none() {
            plan = primary_entry.plan_type.as_deref().map(capitalize);
        }
        entries.push((key, primary_entry, true));
    }

    for (key, entry) in limits_parsed.rate_limits_by_limit_id {
        if entries.iter().any(|(existing, _, _)| existing == &key) {
            continue;
        }
        let is_primary = entries.is_empty() || key == "codex";
        entries.push((key, entry, is_primary));
    }

    let mut buckets = Vec::new();
    let mut notes = Vec::new();

    for (key, entry, is_primary) in entries {
        let group_name = entry
            .limit_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| if key != "codex" { Some(key.clone()) } else { None });

        if let Some(primary) = entry.primary {
            buckets.push(window_to_bucket(
                &format!("{key}-primary"),
                group_name.clone(),
                &primary,
                is_primary,
                "Primary",
            ));
        }
        if let Some(secondary) = entry.secondary {
            buckets.push(window_to_bucket(
                &format!("{key}-secondary"),
                group_name,
                &secondary,
                is_primary,
                "Secondary",
            ));
        }

        if let Some(credits) = entry.credits {
            if credits.unlimited {
                notes.push("Credits: unlimited".to_string());
            } else if credits.has_credits {
                if let Some(bal) = credits.balance {
                    notes.push(format!("Credits balance: {bal}"));
                }
            }
        }
    }

    Ok(ProviderSnapshot {
        provider: ProviderId::Codex,
        status: if buckets.is_empty() {
            ProviderStatus::Unavailable
        } else {
            ProviderStatus::Ok
        },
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

fn window_to_bucket(
    id: &str,
    group: Option<String>,
    w: &CodexWindow,
    is_primary_group: bool,
    fallback_label: &str,
) -> QuotaBucket {
    let window = w
        .window_duration_mins
        .map(format_window_minutes)
        .unwrap_or_else(|| fallback_label.to_ascii_lowercase());
    let label = match window.as_str() {
        "7d" => "Weekly Limit".to_string(),
        other if w.window_duration_mins.is_some() => format!("{other} Limit"),
        _ => format!("{fallback_label} Limit"),
    };
    let resets_at = w
        .resets_at
        .and_then(|ts| Utc.timestamp_opt(ts, 0).single());

    QuotaBucket {
        id: id.to_string(),
        group,
        label,
        window,
        used_pct: w.used_percent.clamp(0.0, 100.0),
        resets_at,
        is_primary_group,
        detail: None,
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_codex_rpc_payload() {
        let account: Value = serde_json::from_str(
            r#"{"account":{"type":"chatgpt","planType":"free"}}"#,
        )
        .unwrap();
        let limits: Value = serde_json::from_str(
            r#"{
              "rateLimits": {
                "limitId": "codex",
                "limitName": null,
                "primary": {"usedPercent": 27, "windowDurationMins": 43200, "resetsAt": 1799290568},
                "secondary": null,
                "credits": {"hasCredits": false, "unlimited": false, "balance": null},
                "planType": "free"
              },
              "rateLimitsByLimitId": {
                "codex": {
                  "limitId": "codex",
                  "primary": {"usedPercent": 27, "windowDurationMins": 43200, "resetsAt": 1799290568}
                }
              }
            }"#,
        )
        .unwrap();

        let snap = parse_rpc_results(Some(&account), &limits, Utc::now()).unwrap();
        assert_eq!(snap.status, ProviderStatus::Ok);
        assert_eq!(snap.plan.as_deref(), Some("ChatGPT Free"));
        assert_eq!(snap.buckets.len(), 1);
        assert_eq!(snap.buckets[0].window, "30d");
        assert_eq!(snap.buckets[0].label, "30d Limit");
        assert_eq!(snap.buckets[0].used_pct, 27.0);
        assert_eq!(snap.menubar_segment(false), "CX 27%");
    }

    #[test]
    fn parses_dual_window_plus_plan() {
        let limits: Value = serde_json::from_str(
            r#"{
              "rateLimits": {
                "limitId": "codex",
                "primary": {"usedPercent": 18.5, "windowDurationMins": 300, "resetsAt": 1799000000},
                "secondary": {"usedPercent": 42.0, "windowDurationMins": 10080, "resetsAt": 1799500000},
                "planType": "plus"
              }
            }"#,
        )
        .unwrap();

        let snap = parse_rpc_results(None, &limits, Utc::now()).unwrap();
        assert_eq!(snap.buckets.len(), 2);
        assert_eq!(snap.buckets[0].window, "5h");
        assert_eq!(snap.buckets[0].used_pct, 18.5);
        assert_eq!(snap.buckets[1].window, "7d");
        assert_eq!(snap.buckets[1].used_pct, 42.0);
        assert_eq!(snap.headline_used_pct().unwrap(), 42.0);
    }
}
