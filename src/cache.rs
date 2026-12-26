use anyhow::{Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub fn cache_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("AI_USAGE_TRACKER_CACHE_DIR") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    if let Some(base) = dirs::cache_dir() {
        return base.join("ai-usage-tracker");
    }
    if let Some(home) = dirs::home_dir() {
        return home.join(".cache").join("ai-usage-tracker");
    }
    PathBuf::from("/tmp/ai-usage-tracker")
}

pub fn claude_hook_cache_path() -> PathBuf {
    cache_dir().join("claude-status.json")
}

pub fn claude_oauth_cache_path() -> PathBuf {
    cache_dir().join("claude-oauth.json")
}

pub fn claude_jsonl_cache_path() -> PathBuf {
    cache_dir().join("claude-jsonl-index.json")
}

pub fn last_report_cache_path() -> PathBuf {
    cache_dir().join("last-report.json")
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create cache dir {}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(value)?;
    let tmp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
    fs::write(&tmp_path, bytes)
        .with_context(|| format!("failed to write temp cache file {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to replace cache file {}", path.display()))?;
    Ok(())
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let parsed = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse JSON in {}", path.display()))?;
    Ok(Some(parsed))
}
