use crate::cache;
use crate::model::{
    format_age, LocalTokenStats, ProviderId, ProviderSnapshot, ProviderStatus, QuotaBucket,
};
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const OAUTH_SOURCE: &str = "claude oauth api";
const HOOK_SOURCE: &str = "claude statusLine cache";
const FALLBACK_SOURCE: &str = "~/.claude JSONL logs";
const OAUTH_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// Minimum seconds between automatic background OAuth API polls to avoid 429s.
/// Set just under 60s so 1-minute menu intervals refresh cleanly while rapid CLI calls stay cached.
const OAUTH_COOLDOWN_SECS: i64 = 55;
/// Backoff duration after an HTTP 429 from Anthropic's OAuth usage endpoint.
const OAUTH_429_BACKOFF_SECS: i64 = 600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeHookCache {
    pub captured_at: DateTime<Utc>,
    #[serde(default)]
    pub model_name: Option<String>,
    #[serde(default)]
    pub context_used_pct: Option<f64>,
    #[serde(default)]
    pub session_cost_usd: Option<f64>,
    #[serde(default)]
    pub five_hour: Option<ClaudeWindowRecord>,
    #[serde(default)]
    pub seven_day: Option<ClaudeWindowRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeWindowRecord {
    pub used_percentage: f64,
    #[serde(default)]
    pub resets_at: Option<i64>,
}

/// Cached quota result from `/api/oauth/usage` (stores ONLY quota numbers — never tokens).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeOAuthCache {
    pub fetched_at: DateTime<Utc>,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub buckets: Vec<QuotaBucket>,
    #[serde(default)]
    pub extra_note: Option<String>,
    #[serde(default)]
    pub backoff_until: Option<DateTime<Utc>>,
}

struct KeychainOAuthCreds {
    access_token: String,
    plan_label: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct JsonlIndexCache {
    files: HashMap<String, CachedJsonlFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedJsonlFile {
    mtime_secs: u64,
    byte_len: u64,
    entries: Vec<JsonlUsageEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JsonlUsageEntry {
    ts: i64,
    tokens: u64,
    #[serde(default)]
    model: Option<String>,
}

pub fn collect(force_live: bool) -> ProviderSnapshot {
    let now = Utc::now();
    let local_stats = scan_local_jsonl_stats_cached(now).ok();
    let hook_cache = cache::read_json::<ClaudeHookCache>(&cache::claude_hook_cache_path())
        .ok()
        .flatten();
    let oauth_cache = cache::read_json::<ClaudeOAuthCache>(&cache::claude_oauth_cache_path())
        .ok()
        .flatten();

    // 1. Live OAuth usage API (with cooldown + 429 backoff protection, preferring fresher hook data).
    if let Some(snap) = try_oauth_snapshot(
        oauth_cache.as_ref(),
        hook_cache.as_ref(),
        local_stats.clone(),
        force_live,
        now,
    ) {
        return snap;
    }

    // 2. Fallback to official Claude Code statusLine hook cache or local JSONL logs.
    build_hook_or_fallback_snapshot(
        hook_cache.as_ref(),
        local_stats,
        is_claude_hook_installed(),
        now,
    )
}

fn try_oauth_snapshot(
    existing_cache: Option<&ClaudeOAuthCache>,
    hook_cache: Option<&ClaudeHookCache>,
    local_stats: Option<LocalTokenStats>,
    force_live: bool,
    now: DateTime<Utc>,
) -> Option<ProviderSnapshot> {
    // Respect 429 backoff and short cooldown unless user explicitly clicked Refresh Now / --force.
    if let Some(cached) = existing_cache {
        if !force_live {
            if let Some(until) = cached.backoff_until {
                if now < until {
                    if let Some(snap) =
                        prefer_fresher_hook(cached, hook_cache, local_stats.clone(), now)
                    {
                        return Some(snap);
                    }
                    if !cached.buckets.is_empty() {
                        let age = format_age(cached.fetched_at, now);
                        let mut note = format!("cached {age} (OAuth rate-limit backoff)");
                        if let Some(extra) = &cached.extra_note {
                            note.push_str(&format!(" · {extra}"));
                        }
                        return Some(stale_oauth_snapshot(cached, local_stats, now, note));
                    }
                }
            }

            let within_cooldown = (now - cached.fetched_at).num_seconds() < OAUTH_COOLDOWN_SECS;
            let reset_just_elapsed = any_reset_elapsed(&cached.buckets, now);
            if within_cooldown && !reset_just_elapsed && !cached.buckets.is_empty() {
                if let Some(snap) =
                    prefer_fresher_hook(cached, hook_cache, local_stats.clone(), now)
                {
                    return Some(snap);
                }
                let age = format_age(cached.fetched_at, now);
                let mut note = format!("synced {age}");
                if let Some(extra) = &cached.extra_note {
                    note.push_str(&format!(" · {extra}"));
                }
                return Some(oauth_cache_to_snapshot(cached, local_stats, now, Some(note)));
            }
        }
    }

    let creds = read_claude_oauth_creds().ok()?;
    match fetch_oauth_usage(&creds, now) {
        Ok(fresh) => {
            let _ = cache::write_json_atomic(&cache::claude_oauth_cache_path(), &fresh);
            let note = fresh.extra_note.clone();
            Some(oauth_cache_to_snapshot(&fresh, local_stats, now, note))
        }
        Err(OAuthFetchError::RateLimited) => {
            // Persist backoff window so background ticks stop hitting 429.
            if let Some(prev) = existing_cache {
                let mut updated = prev.clone();
                updated.backoff_until = Some(now + ChronoDuration::seconds(OAUTH_429_BACKOFF_SECS));
                let _ = cache::write_json_atomic(&cache::claude_oauth_cache_path(), &updated);
                if let Some(snap) =
                    prefer_fresher_hook(&updated, hook_cache, local_stats.clone(), now)
                {
                    return Some(snap);
                }
                if !updated.buckets.is_empty() {
                    let age = format_age(updated.fetched_at, now);
                    return Some(stale_oauth_snapshot(
                        &updated,
                        local_stats,
                        now,
                        format!("cached {age} · OAuth 429 (backing off 10m)"),
                    ));
                }
            } else {
                let empty_backoff = ClaudeOAuthCache {
                    fetched_at: now,
                    plan: creds.plan_label.clone(),
                    buckets: Vec::new(),
                    extra_note: None,
                    backoff_until: Some(now + ChronoDuration::seconds(OAUTH_429_BACKOFF_SECS)),
                };
                let _ = cache::write_json_atomic(&cache::claude_oauth_cache_path(), &empty_backoff);
                if let Some(snap) =
                    prefer_fresher_hook(&empty_backoff, hook_cache, local_stats.clone(), now)
                {
                    return Some(snap);
                }
            }
            None
        }
        Err(OAuthFetchError::Other(msg)) => {
            if let Some(prev) = existing_cache {
                if let Some(snap) =
                    prefer_fresher_hook(prev, hook_cache, local_stats.clone(), now)
                {
                    return Some(snap);
                }
                if !prev.buckets.is_empty() {
                    let age = format_age(prev.fetched_at, now);
                    return Some(stale_oauth_snapshot(
                        prev,
                        local_stats,
                        now,
                        format!("cached {age} · OAuth fallback ({msg})"),
                    ));
                }
            }
            None
        }
    }
}

/// If `claude-status.json` (written live by Claude Code's `statusLine` hook on every turn)
/// was captured more recently than the cached OAuth snapshot and contains rate-limit windows,
/// overlay those fresher 5h/7d values onto the OAuth snapshot (keeping plan & secondary pools).
fn prefer_fresher_hook(
    oauth_cache: &ClaudeOAuthCache,
    hook_cache: Option<&ClaudeHookCache>,
    local_stats: Option<LocalTokenStats>,
    now: DateTime<Utc>,
) -> Option<ProviderSnapshot> {
    let hook = hook_cache?;
    if hook.five_hour.is_none() && hook.seven_day.is_none() {
        return None;
    }
    if !oauth_cache.buckets.is_empty() && hook.captured_at <= oauth_cache.fetched_at {
        return None;
    }

    let mut buckets = oauth_cache.buckets.clone();
    if let Some(w5) = &hook.five_hour {
        upsert_bucket(
            &mut buckets,
            make_hook_bucket("claude-5h", "5h Limit", "5h", w5, now),
            0,
        );
    }
    if let Some(w7) = &hook.seven_day {
        let insert_idx = usize::from(buckets.iter().any(|b| b.id == "claude-5h"));
        upsert_bucket(
            &mut buckets,
            make_hook_bucket("claude-7d", "Weekly Limit", "7d", w7, now),
            insert_idx,
        );
    }

    let age = format_age(hook.captured_at, now);
    let mut note_parts = vec![format!("captured {age}")];
    if let Some(model) = &hook.model_name {
        note_parts.push(model.clone());
    }
    if let Some(extra) = &oauth_cache.extra_note {
        note_parts.push(extra.clone());
    }

    Some(ProviderSnapshot {
        provider: ProviderId::Claude,
        status: ProviderStatus::Ok,
        source: HOOK_SOURCE.to_string(),
        plan: oauth_cache.plan.clone(),
        buckets,
        local_stats,
        observed_at: Some(hook.captured_at),
        fetched_at: now,
        note: Some(note_parts.join(" · ")),
        error: None,
    })
}

fn upsert_bucket(buckets: &mut Vec<QuotaBucket>, incoming: QuotaBucket, insert_at: usize) {
    if let Some(existing) = buckets.iter_mut().find(|b| b.id == incoming.id) {
        *existing = incoming;
    } else {
        let pos = insert_at.min(buckets.len());
        buckets.insert(pos, incoming);
    }
}

fn any_reset_elapsed(buckets: &[QuotaBucket], now: DateTime<Utc>) -> bool {
    buckets
        .iter()
        .any(|b| b.resets_at.is_some_and(|reset| reset <= now))
}

fn oauth_cache_to_snapshot(
    cached: &ClaudeOAuthCache,
    local_stats: Option<LocalTokenStats>,
    now: DateTime<Utc>,
    note: Option<String>,
) -> ProviderSnapshot {
    ProviderSnapshot {
        provider: ProviderId::Claude,
        status: ProviderStatus::Ok,
        source: OAUTH_SOURCE.to_string(),
        plan: cached.plan.clone(),
        buckets: cached.buckets.clone(),
        local_stats,
        observed_at: Some(cached.fetched_at),
        fetched_at: now,
        note,
        error: None,
    }
}

/// Cached quota shown because a live refresh was refused or failed.
fn stale_oauth_snapshot(
    cached: &ClaudeOAuthCache,
    local_stats: Option<LocalTokenStats>,
    now: DateTime<Utc>,
    note: String,
) -> ProviderSnapshot {
    ProviderSnapshot {
        status: ProviderStatus::Fallback,
        ..oauth_cache_to_snapshot(cached, local_stats, now, Some(note))
    }
}

enum OAuthFetchError {
    RateLimited,
    Other(String),
}

fn fetch_oauth_usage(
    creds: &KeychainOAuthCreds,
    now: DateTime<Utc>,
) -> std::result::Result<ClaudeOAuthCache, OAuthFetchError> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .build()
        .new_agent();

    let mut resp = agent
        .get(OAUTH_USAGE_URL)
        .header("Authorization", &format!("Bearer {}", creds.access_token))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("Accept", "application/json")
        .header("User-Agent", "claude-code/2.1.0")
        .call()
        .map_err(|e| OAuthFetchError::Other(e.to_string()))?;

    let status = resp.status().as_u16();
    if status == 429 {
        return Err(OAuthFetchError::RateLimited);
    }
    if status != 200 {
        return Err(OAuthFetchError::Other(format!("HTTP {status}")));
    }

    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| OAuthFetchError::Other(e.to_string()))?;

    parse_oauth_usage_json(&body, creds.plan_label.clone(), now)
        .map_err(|e| OAuthFetchError::Other(e.to_string()))
}

pub fn parse_oauth_usage_json(
    raw: &str,
    plan_label: Option<String>,
    now: DateTime<Utc>,
) -> Result<ClaudeOAuthCache> {
    let val: Value = serde_json::from_str(raw).context("invalid JSON from Claude OAuth API")?;

    let mut buckets = Vec::new();
    if let Some(b) = parse_oauth_bucket(val.get("five_hour"), "claude-5h", "5h Limit", "5h", true) {
        buckets.push(b);
    }
    if let Some(b) =
        parse_oauth_bucket(val.get("seven_day"), "claude-7d", "Weekly Limit", "7d", true)
    {
        buckets.push(b);
    }
    if let Some(b) = parse_oauth_bucket(
        val.get("seven_day_opus"),
        "claude-7d-opus",
        "Opus Weekly",
        "7d",
        false,
    ) {
        buckets.push(b);
    }
    if let Some(b) = parse_oauth_bucket(
        val.get("seven_day_sonnet"),
        "claude-7d-sonnet",
        "Sonnet Weekly",
        "7d",
        false,
    ) {
        buckets.push(b);
    }

    if buckets.is_empty() {
        return Err(anyhow!("no quota buckets present in OAuth usage payload"));
    }

    let extra_note = val.get("extra_usage").and_then(|eu| {
        if eu.get("is_enabled").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let used = eu.get("used_credits").and_then(Value::as_f64);
        let limit = eu.get("monthly_limit").and_then(Value::as_f64);
        match (used, limit) {
            (Some(u), Some(l)) if l > 0.0 => Some(format!("Extra usage: {u:.2}/{l:.2}")),
            (Some(u), _) => Some(format!("Extra usage: {u:.2}")),
            _ => Some("Extra usage enabled".to_string()),
        }
    });

    Ok(ClaudeOAuthCache {
        fetched_at: now,
        plan: plan_label,
        buckets,
        extra_note,
        backoff_until: None,
    })
}

fn parse_oauth_bucket(
    val: Option<&Value>,
    id: &str,
    label: &str,
    window: &str,
    is_primary_group: bool,
) -> Option<QuotaBucket> {
    let obj = val?.as_object()?;
    let used_pct = obj
        .get("utilization_precise")
        .and_then(Value::as_f64)
        .or_else(|| obj.get("utilization").and_then(Value::as_f64))?;

    let resets_at = obj
        .get("resets_at")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let detail = obj
        .get("locked_reason")
        .and_then(Value::as_str)
        .map(ToString::to_string);

    Some(QuotaBucket {
        id: id.to_string(),
        group: None,
        label: label.to_string(),
        window: window.to_string(),
        used_pct: used_pct.clamp(0.0, 100.0),
        resets_at,
        is_primary_group,
        detail,
    })
}

/// Read Claude Code OAuth access token strictly in memory from macOS Keychain
/// (or `~/.claude/.credentials.json` on Linux). Never printed or persisted.
fn read_claude_oauth_creds() -> Result<KeychainOAuthCreds> {
    #[cfg(target_os = "macos")]
    let raw = {
        let out = Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-s",
                "Claude Code-credentials",
                "-w",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .context("failed to query macOS Keychain for Claude credentials")?;
        if !out.status.success() {
            anyhow::bail!("Claude Code-credentials not found in Keychain");
        }
        String::from_utf8(out.stdout).context("invalid UTF-8 from Keychain")?
    };

    #[cfg(not(target_os = "macos"))]
    let raw = {
        let path = dirs::home_dir()
            .ok_or_else(|| anyhow!("cannot find home dir"))?
            .join(".claude/.credentials.json");
        fs::read_to_string(path)?
    };

    let val: Value = serde_json::from_str(raw.trim()).context("invalid Claude credentials JSON")?;
    let oauth = val
        .get("claudeAiOauth")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("claudeAiOauth section missing"))?;

    let access_token = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("accessToken missing"))?
        .to_string();

    let sub = oauth.get("subscriptionType").and_then(Value::as_str);
    let tier = oauth.get("rateLimitTier").and_then(Value::as_str);
    let plan_label = format_claude_plan(sub, tier);

    Ok(KeychainOAuthCreds {
        access_token,
        plan_label,
    })
}

fn format_claude_plan(subscription_type: Option<&str>, rate_limit_tier: Option<&str>) -> Option<String> {
    if let Some(tier) = rate_limit_tier {
        let lower = tier.to_ascii_lowercase();
        if lower.contains("max_20x") {
            return Some("Claude Max 20x".to_string());
        }
        if lower.contains("max_5x") {
            return Some("Claude Max 5x".to_string());
        }
    }
    match subscription_type.map(str::to_ascii_lowercase).as_deref() {
        Some("max") => Some("Claude Max".to_string()),
        Some("pro") => Some("Claude Pro".to_string()),
        Some("team") => Some("Claude Team".to_string()),
        Some("enterprise") => Some("Claude Enterprise".to_string()),
        Some(other) if !other.is_empty() => Some(format!("Claude {other}")),
        _ => None,
    }
}

pub fn build_hook_or_fallback_snapshot(
    cached: Option<&ClaudeHookCache>,
    local_stats: Option<LocalTokenStats>,
    hook_installed: bool,
    now: DateTime<Utc>,
) -> ProviderSnapshot {
    if let Some(hook) = cached {
        let mut buckets = Vec::new();
        if let Some(w5) = &hook.five_hour {
            buckets.push(make_hook_bucket("claude-5h", "5h Limit", "5h", w5, now));
        }
        if let Some(w7) = &hook.seven_day {
            buckets.push(make_hook_bucket("claude-7d", "Weekly Limit", "7d", w7, now));
        }

        if !buckets.is_empty() {
            let age = format_age(hook.captured_at, now);
            let mut note_parts = vec![format!("captured {age}")];
            if let Some(model) = &hook.model_name {
                note_parts.push(model.clone());
            }
            if let Some(cost) = hook.session_cost_usd {
                if cost > 0.0 {
                    note_parts.push(format!("session ${cost:.2}"));
                }
            }
            return ProviderSnapshot {
                provider: ProviderId::Claude,
                status: ProviderStatus::Ok,
                source: HOOK_SOURCE.to_string(),
                plan: None,
                buckets,
                local_stats,
                observed_at: Some(hook.captured_at),
                fetched_at: now,
                note: Some(note_parts.join(" · ")),
                error: None,
            };
        }
    }

    let note = if hook_installed {
        "Hook installed — send one Claude Code turn to populate exact 5h/7d %".to_string()
    } else {
        "Run `ai-usage install-claude-hook` for exact 5h/7d % (showing local JSONL activity)"
            .to_string()
    };

    ProviderSnapshot {
        provider: ProviderId::Claude,
        status: if local_stats.is_some() {
            ProviderStatus::Fallback
        } else {
            ProviderStatus::Unavailable
        },
        source: FALLBACK_SOURCE.to_string(),
        plan: None,
        buckets: Vec::new(),
        local_stats,
        observed_at: None,
        fetched_at: now,
        note: Some(note),
        error: None,
    }
}

fn make_hook_bucket(
    id: &str,
    label: &str,
    window: &str,
    rec: &ClaudeWindowRecord,
    now: DateTime<Utc>,
) -> QuotaBucket {
    let resets_at = rec
        .resets_at
        .and_then(|ts| Utc.timestamp_opt(ts, 0).single());
    let elapsed_reset = resets_at.is_some_and(|r| r <= now);
    let detail = if elapsed_reset {
        Some("Window reset time passed; awaiting next Claude turn".to_string())
    } else {
        None
    };

    QuotaBucket {
        id: id.to_string(),
        group: None,
        label: label.to_string(),
        window: window.to_string(),
        used_pct: rec.used_percentage.clamp(0.0, 100.0),
        resets_at,
        is_primary_group: true,
        detail,
    }
}

/// Entry point for `ai-usage claude-hook` invoked by Claude Code's `statusLine` config.
pub fn run_claude_hook(chain_command: Option<&str>) -> Result<()> {
    let mut raw = String::new();
    io::stdin()
        .read_to_string(&mut raw)
        .context("failed to read Claude statusLine stdin")?;

    let parsed = parse_statusline_payload(&raw, Utc::now()).ok();
    if let Some(ref record) = parsed {
        let merged = merge_with_existing_cache(record);
        let _ = cache::write_json_atomic(&cache::claude_hook_cache_path(), &merged);
    }

    if let Some(cmd_str) = chain_command {
        if let Ok(output) = run_chained_statusline(cmd_str, &raw) {
            print!("{output}");
            return Ok(());
        }
    }

    if let Some(record) = parsed {
        println!("{}", format_terminal_statusline(&record));
    }
    Ok(())
}

fn merge_with_existing_cache(incoming: &ClaudeHookCache) -> ClaudeHookCache {
    if incoming.five_hour.is_some() || incoming.seven_day.is_some() {
        return incoming.clone();
    }
    if let Ok(Some(prev)) = cache::read_json::<ClaudeHookCache>(&cache::claude_hook_cache_path()) {
        return ClaudeHookCache {
            captured_at: prev.captured_at,
            model_name: incoming.model_name.clone().or(prev.model_name),
            context_used_pct: incoming.context_used_pct.or(prev.context_used_pct),
            session_cost_usd: incoming.session_cost_usd.or(prev.session_cost_usd),
            five_hour: prev.five_hour,
            seven_day: prev.seven_day,
        };
    }
    incoming.clone()
}

fn run_chained_statusline(cmd_str: &str, stdin_payload: &str) -> Result<String> {
    let mut child = Command::new("/bin/sh")
        .args(["-c", cmd_str])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_payload.as_bytes());
    }
    let out = child.wait_with_output()?;
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

pub fn parse_statusline_payload(raw: &str, now: DateTime<Utc>) -> Result<ClaudeHookCache> {
    let val: Value = serde_json::from_str(raw).context("invalid JSON on Claude statusLine stdin")?;

    let model_name = val
        .pointer("/model/display_name")
        .or_else(|| val.pointer("/model/id"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let context_used_pct = val
        .pointer("/context_window/used_percentage")
        .and_then(Value::as_f64);

    let session_cost_usd = val
        .pointer("/cost/total_cost_usd")
        .and_then(Value::as_f64);

    let five_hour = parse_hook_window(val.pointer("/rate_limits/five_hour"));
    let seven_day = parse_hook_window(val.pointer("/rate_limits/seven_day"));

    Ok(ClaudeHookCache {
        captured_at: now,
        model_name,
        context_used_pct,
        session_cost_usd,
        five_hour,
        seven_day,
    })
}

fn parse_hook_window(v: Option<&Value>) -> Option<ClaudeWindowRecord> {
    let obj = v?.as_object()?;
    let used_percentage = obj.get("used_percentage")?.as_f64()?;
    let resets_at = obj.get("resets_at").and_then(Value::as_i64);
    Some(ClaudeWindowRecord {
        used_percentage,
        resets_at,
    })
}

fn format_terminal_statusline(record: &ClaudeHookCache) -> String {
    let mut parts = Vec::new();
    if let Some(model) = &record.model_name {
        parts.push(model.clone());
    }
    if let Some(w5) = &record.five_hour {
        let used = w5.used_percentage.clamp(0.0, 100.0).round() as i64;
        parts.push(format!("5h {used}% used"));
    }
    if let Some(w7) = &record.seven_day {
        let used = w7.used_percentage.clamp(0.0, 100.0).round() as i64;
        parts.push(format!("7d {used}% used"));
    }
    if let Some(ctx) = record.context_used_pct {
        parts.push(format!("ctx {}%", ctx.round() as i64));
    }
    if parts.is_empty() {
        "Claude".to_string()
    } else {
        parts.join(" · ")
    }
}

pub fn claude_settings_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".claude").join("settings.json"))
}

pub fn is_claude_hook_installed() -> bool {
    let Some(path) = claude_settings_path() else {
        return false;
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    val.pointer("/statusLine/command")
        .and_then(Value::as_str)
        .is_some_and(|cmd| crate::setup::runs_hook(cmd))
}

/// Incremental cached scan of `~/.claude/projects/*/*.jsonl` modified within the last 7 days.
/// Unchanged files (same mtime + byte_len) are reused from `claude-jsonl-index.json` in milliseconds.
fn scan_local_jsonl_stats_cached(now: DateTime<Utc>) -> Result<LocalTokenStats> {
    let projects_dir = dirs::home_dir()
        .ok_or_else(|| anyhow!("cannot determine home directory"))?
        .join(".claude")
        .join("projects");
    if !projects_dir.is_dir() {
        anyhow::bail!("~/.claude/projects not found");
    }

    let cutoff_7d_ts = (now - ChronoDuration::days(7)).timestamp();
    let cutoff_5h_ts = (now - ChronoDuration::hours(5)).timestamp();
    let mtime_cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(7 * 86_400 + 3_600))
        .unwrap_or(UNIX_EPOCH);

    let mut index = cache::read_json::<JsonlIndexCache>(&cache::claude_jsonl_cache_path())
        .ok()
        .flatten()
        .unwrap_or_default();

    let mut recent_files: Vec<(PathBuf, u64, u64)> = Vec::new();
    collect_recent_jsonl(&projects_dir, mtime_cutoff, &mut recent_files);

    let mut dirty = false;
    let mut live_keys = HashMap::with_capacity(recent_files.len());
    for (path, mtime_secs, byte_len) in recent_files {
        let key = path.to_string_lossy().to_string();
        live_keys.insert(key.clone(), ());

        let needs_parse = index
            .files
            .get(&key)
            .is_none_or(|c| c.mtime_secs != mtime_secs || c.byte_len != byte_len);

        if needs_parse {
            let entries = parse_jsonl_file(&path, cutoff_7d_ts);
            index.files.insert(
                key,
                CachedJsonlFile {
                    mtime_secs,
                    byte_len,
                    entries,
                },
            );
            dirty = true;
        }
    }

    let prev_len = index.files.len();
    index.files.retain(|k, _| live_keys.contains_key(k));
    if index.files.len() != prev_len {
        dirty = true;
    }

    if dirty {
        let _ = cache::write_json_atomic(&cache::claude_jsonl_cache_path(), &index);
    }

    let mut stats = LocalTokenStats::default();
    let mut latest_ts: Option<i64> = None;

    for cached_file in index.files.values() {
        for e in &cached_file.entries {
            if e.ts < cutoff_7d_ts {
                continue;
            }
            stats.window_7d_messages += 1;
            stats.window_7d_tokens += e.tokens;
            if e.ts >= cutoff_5h_ts {
                stats.window_5h_messages += 1;
                stats.window_5h_tokens += e.tokens;
            }
            if latest_ts.is_none_or(|prev| e.ts > prev) {
                latest_ts = Some(e.ts);
                stats.latest_activity_at = Utc.timestamp_opt(e.ts, 0).single();
                if e.model.is_some() {
                    stats.latest_model = e.model.clone();
                }
            }
        }
    }

    Ok(stats)
}

fn parse_jsonl_file(path: &Path, cutoff_7d_ts: i64) -> Vec<JsonlUsageEntry> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut entries = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        if !line.contains("\"usage\"") || !line.contains("\"assistant\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(ts_str) = val.get("timestamp").and_then(Value::as_str) else {
            continue;
        };
        let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) else {
            continue;
        };
        let ts_secs = ts.timestamp();
        if ts_secs < cutoff_7d_ts {
            continue;
        }
        let Some(usage) = val.pointer("/message/usage") else {
            continue;
        };
        entries.push(JsonlUsageEntry {
            ts: ts_secs,
            tokens: usage_total_tokens(usage),
            model: val
                .pointer("/message/model")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        });
    }
    entries
}

fn collect_recent_jsonl(
    dir: &Path,
    mtime_cutoff: SystemTime,
    out: &mut Vec<(PathBuf, u64, u64)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_recent_jsonl(&path, mtime_cutoff, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            if modified >= mtime_cutoff {
                let mtime_secs = modified
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                out.push((path, mtime_secs, meta.len()));
            }
        }
    }
}

fn usage_total_tokens(usage: &Value) -> u64 {
    let input = usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let output = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_create = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    input + output + cache_create + cache_read
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_oauth_usage_payload() {
        let payload = r#"{
            "five_hour": {"utilization": 28.0, "utilization_precise": 27.9, "resets_at": "2026-12-26T19:50:00+00:00"},
            "seven_day": {"utilization": 20.0, "utilization_precise": 19.3, "resets_at": "2026-12-29T12:00:00+00:00"},
            "seven_day_opus": null,
            "extra_usage": {"is_enabled": false}
        }"#;
        let now = Utc::now();
        let parsed =
            parse_oauth_usage_json(payload, Some("Claude Max 5x".to_string()), now).unwrap();
        assert_eq!(parsed.plan.as_deref(), Some("Claude Max 5x"));
        assert_eq!(parsed.buckets.len(), 2);
        assert!((parsed.buckets[0].used_pct - 27.9).abs() < 0.01);
        assert!((parsed.buckets[1].used_pct - 19.3).abs() < 0.01);
        let snap = oauth_cache_to_snapshot(&parsed, None, now, None);
        assert_eq!(snap.menubar_segment(false), "CL 28%");
    }

    #[test]
    fn parses_statusline_json_and_computes_used() {
        let payload = r#"{
            "model": {"display_name": "Claude Opus 5.6"},
            "context_window": {"used_percentage": 28.4},
            "cost": {"total_cost_usd": 1.24},
            "rate_limits": {
                "five_hour": {"used_percentage": 23.5, "resets_at": 1799000000},
                "seven_day": {"used_percentage": 61.2, "resets_at": 1799500000}
            }
        }"#;
        let now = Utc.timestamp_opt(1798990000, 0).unwrap();
        let hook = parse_statusline_payload(payload, now).unwrap();
        assert_eq!(hook.model_name.as_deref(), Some("Claude Opus 5.6"));
        assert_eq!(
            format_terminal_statusline(&hook),
            "Claude Opus 5.6 · 5h 24% used · 7d 61% used · ctx 28%"
        );

        let snap = build_hook_or_fallback_snapshot(Some(&hook), None, true, now);
        assert_eq!(snap.status, ProviderStatus::Ok);
        assert_eq!(snap.buckets.len(), 2);
        assert!((snap.buckets[0].used_pct - 23.5).abs() < 0.01);
        assert!((snap.buckets[1].used_pct - 61.2).abs() < 0.01);
        assert_eq!(snap.menubar_segment(false), "CL 61%");
    }

    #[test]
    fn formats_plan_tiers() {
        assert_eq!(
            format_claude_plan(Some("max"), Some("default_claude_max_5x")).as_deref(),
            Some("Claude Max 5x")
        );
        assert_eq!(
            format_claude_plan(Some("max"), Some("default_claude_max_20x")).as_deref(),
            Some("Claude Max 20x")
        );
        assert_eq!(
            format_claude_plan(Some("pro"), None).as_deref(),
            Some("Claude Pro")
        );
    }

    #[test]
    fn falls_back_cleanly_without_hook() {
        let now = Utc::now();
        let stats = LocalTokenStats {
            window_5h_messages: 12,
            window_5h_tokens: 1_450_000,
            window_7d_messages: 84,
            window_7d_tokens: 18_200_000,
            latest_model: Some("claude-opus-5-6".to_string()),
            latest_activity_at: Some(now),
        };
        let snap = build_hook_or_fallback_snapshot(None, Some(stats), false, now);
        assert_eq!(snap.status, ProviderStatus::Fallback);
        assert_eq!(snap.menubar_segment(false), "CL ~1.4M");
    }

    #[test]
    fn prefers_fresher_hook_over_cached_oauth_and_keeps_plan() {
        let oauth_time = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
        let hook_time = oauth_time + ChronoDuration::seconds(30);
        let now = hook_time + ChronoDuration::seconds(5);

        let oauth = ClaudeOAuthCache {
            fetched_at: oauth_time,
            plan: Some("Claude Max 5x".to_string()),
            buckets: vec![
                QuotaBucket {
                    id: "claude-5h".to_string(),
                    group: None,
                    label: "5h Limit".to_string(),
                    window: "5h".to_string(),
                    used_pct: 12.0,
                    resets_at: Some(now + ChronoDuration::hours(3)),
                    is_primary_group: true,
                    detail: None,
                },
                QuotaBucket {
                    id: "claude-7d".to_string(),
                    group: None,
                    label: "Weekly Limit".to_string(),
                    window: "7d".to_string(),
                    used_pct: 58.0,
                    resets_at: Some(now + ChronoDuration::days(2)),
                    is_primary_group: true,
                    detail: None,
                },
                QuotaBucket {
                    id: "claude-7d-opus".to_string(),
                    group: None,
                    label: "Opus Weekly".to_string(),
                    window: "7d".to_string(),
                    used_pct: 25.0,
                    resets_at: Some(now + ChronoDuration::days(2)),
                    is_primary_group: false,
                    detail: None,
                },
            ],
            extra_note: None,
            backoff_until: Some(now + ChronoDuration::minutes(8)),
        };

        let hook = ClaudeHookCache {
            captured_at: hook_time,
            model_name: Some("Opus 5.6".to_string()),
            context_used_pct: Some(30.0),
            session_cost_usd: None,
            five_hour: Some(ClaudeWindowRecord {
                used_percentage: 27.0,
                resets_at: Some((now + ChronoDuration::hours(3)).timestamp()),
            }),
            seven_day: Some(ClaudeWindowRecord {
                used_percentage: 60.0,
                resets_at: Some((now + ChronoDuration::days(2)).timestamp()),
            }),
        };

        let snap = prefer_fresher_hook(&oauth, Some(&hook), None, now)
            .expect("fresher hook should win");
        assert_eq!(snap.status, ProviderStatus::Ok);
        assert_eq!(snap.source, HOOK_SOURCE);
        assert_eq!(snap.plan.as_deref(), Some("Claude Max 5x"));
        assert_eq!(snap.buckets.len(), 3);
        assert_eq!(snap.buckets[0].used_pct, 27.0);
        assert_eq!(snap.buckets[1].used_pct, 60.0);
        // Preserves secondary OAuth bucket
        assert_eq!(snap.buckets[2].id, "claude-7d-opus");
    }

    #[test]
    fn ignores_older_hook_and_detects_elapsed_reset() {
        let now = Utc.timestamp_opt(1_800_000_100, 0).unwrap();
        let oauth = ClaudeOAuthCache {
            fetched_at: now - ChronoDuration::seconds(20),
            plan: Some("Claude Max 5x".to_string()),
            buckets: vec![QuotaBucket {
                id: "claude-5h".to_string(),
                group: None,
                label: "5h Limit".to_string(),
                window: "5h".to_string(),
                used_pct: 40.0,
                resets_at: Some(now - ChronoDuration::seconds(5)),
                is_primary_group: true,
                detail: None,
            }],
            extra_note: None,
            backoff_until: None,
        };
        let older_hook = ClaudeHookCache {
            captured_at: now - ChronoDuration::seconds(40),
            model_name: None,
            context_used_pct: None,
            session_cost_usd: None,
            five_hour: Some(ClaudeWindowRecord {
                used_percentage: 35.0,
                resets_at: None,
            }),
            seven_day: None,
        };

        assert!(prefer_fresher_hook(&oauth, Some(&older_hook), None, now).is_none());
        assert!(any_reset_elapsed(&oauth.buckets, now));
    }
}
