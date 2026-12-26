use crate::model::{ProviderId, ProviderSnapshot, ProviderStatus, QuotaBucket};
use crate::providers::{find_binary, run_command_with_timeout};
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::time::Duration;

const SOURCE: &str = "agy usage --json";

#[derive(Debug, Deserialize)]
struct AgyEnvelope {
    status: Option<String>,
    command: Option<AgyCommand>,
}

#[derive(Debug, Deserialize)]
struct AgyCommand {
    data: Option<AgyUsageData>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageData {
    #[serde(default)]
    groups: Vec<AgyGroup>,
}

#[derive(Debug, Deserialize)]
struct AgyGroup {
    name: String,
    #[serde(default)]
    buckets: Vec<AgyBucket>,
}

#[derive(Debug, Deserialize)]
struct AgyBucket {
    id: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    window: String,
    remaining_fraction: f64,
    #[serde(default)]
    reset_time: Option<String>,
}

pub fn collect() -> ProviderSnapshot {
    let Some(bin) = find_binary("agy", "ANTIGRAVITY_CLI_PATH") else {
        return ProviderSnapshot::unavailable(
            ProviderId::Antigravity,
            SOURCE,
            "agy CLI not found (set ANTIGRAVITY_CLI_PATH or install agy)",
        );
    };

    let output = match run_command_with_timeout(&bin, &["usage", "--json"], Duration::from_secs(35))
    {
        Ok(out) => out,
        Err(err) => {
            return ProviderSnapshot::error(
                ProviderId::Antigravity,
                SOURCE,
                format!("failed running agy usage --json: {err}"),
            );
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() && stdout.trim().is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("non-zero exit status");
        return ProviderSnapshot::error(ProviderId::Antigravity, SOURCE, msg.trim().to_string());
    }

    match parse_usage_json(&stdout, Utc::now()) {
        Ok(snap) => snap,
        Err(err) => ProviderSnapshot::error(
            ProviderId::Antigravity,
            SOURCE,
            format!("could not parse agy output: {err}"),
        ),
    }
}

pub fn parse_usage_json(raw: &str, now: DateTime<Utc>) -> Result<ProviderSnapshot> {
    // agy occasionally writes startup logs before/around JSON; locate the JSON object line.
    let json_line = raw
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with('{') && line.ends_with('}'))
        .unwrap_or_else(|| raw.trim());

    let env: AgyEnvelope =
        serde_json::from_str(json_line).context("invalid JSON from agy usage")?;

    if let Some(status) = env.status.as_deref() {
        if !status.eq_ignore_ascii_case("SUCCESS") {
            return Err(anyhow!("agy reported status={status}"));
        }
    }

    let groups = env
        .command
        .and_then(|c| c.data)
        .map(|d| d.groups)
        .unwrap_or_default();

    let mut buckets = Vec::new();
    for (idx, group) in groups.into_iter().enumerate() {
        let is_primary =
            group.name.to_ascii_lowercase().contains("gemini") || (idx == 0 && !group.name.to_ascii_lowercase().contains("claude"));

        let mut group_buckets: Vec<QuotaBucket> = group
            .buckets
            .into_iter()
            .map(|b| {
                let resets_at = b
                    .reset_time
                    .as_deref()
                    .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
                    .map(|dt| dt.with_timezone(&Utc));
                let window = normalize_window(&b.window);
                let label = format!("{} Limit", window_display_label(&window, &b.name));
                QuotaBucket {
                    id: b.id,
                    group: Some(group.name.clone()),
                    label,
                    window,
                    used_pct: ((1.0 - b.remaining_fraction) * 100.0).clamp(0.0, 100.0),
                    resets_at,
                    is_primary_group: is_primary,
                    detail: b.description,
                }
            })
            .collect();

        // Show shorter rolling window (5h) before weekly for quick scanning.
        group_buckets.sort_by_key(|b| window_sort_rank(&b.window));
        buckets.extend(group_buckets);
    }

    Ok(ProviderSnapshot {
        provider: ProviderId::Antigravity,
        status: if buckets.is_empty() {
            ProviderStatus::Unavailable
        } else {
            ProviderStatus::Ok
        },
        source: SOURCE.to_string(),
        plan: None,
        buckets,
        local_stats: None,
        observed_at: Some(now),
        fetched_at: now,
        note: None,
        error: None,
    })
}

fn normalize_window(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "weekly" | "7d" => "7d".to_string(),
        "5h" | "five_hour" => "5h".to_string(),
        other => other.to_string(),
    }
}

fn window_display_label(window: &str, fallback_name: &str) -> String {
    match window {
        "5h" => "5h".to_string(),
        "7d" => "Weekly".to_string(),
        _ => fallback_name.replace(" Limit Remaining", ""),
    }
}

fn window_sort_rank(window: &str) -> u8 {
    match window {
        "5h" => 0,
        "7d" => 1,
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_agy_usage_json() {
        let sample = r#"{"conversation_id":"","status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.7379,"reset_time":"2026-12-26T21:52:17Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.9681,"reset_time":"2026-12-26T23:49:02Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.5,"reset_time":"2027-01-02T15:03:00Z"},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.0,"reset_time":"2026-12-26T20:03:00Z"}]}]}}}"#;

        let snap = parse_usage_json(sample, Utc::now()).expect("should parse");
        assert_eq!(snap.status, ProviderStatus::Ok);
        assert_eq!(snap.buckets.len(), 4);
        // Gemini 5h sorted before Gemini weekly
        assert_eq!(snap.buckets[0].id, "gemini-5h");
        assert!(snap.buckets[0].is_primary_group);
        assert!((snap.buckets[0].used_pct - 3.19).abs() < 0.01);
        assert_eq!(snap.buckets[1].id, "gemini-weekly");
        assert!((snap.buckets[1].used_pct - 26.21).abs() < 0.01);
        // 3P group marked non-primary
        assert_eq!(snap.buckets[2].id, "3p-5h");
        assert!(!snap.buckets[2].is_primary_group);
        assert_eq!(snap.buckets[2].used_pct, 100.0);
        // Headline picks primary group maximum used (26.21%), secondary picks 100.0%
        assert!((snap.headline_used_pct().unwrap() - 26.21).abs() < 0.01);
        assert_eq!(snap.secondary_group_used_pct().unwrap(), 100.0);
        assert_eq!(snap.menubar_segment(false), "AG 26%");
        assert_eq!(snap.menubar_segment(true), "AG 26%/100%");
    }
}
