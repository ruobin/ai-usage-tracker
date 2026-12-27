pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod grok;

use crate::cache;
use crate::model::{format_age, ProviderSnapshot, ProviderStatus, UsageReport};
use chrono::{DateTime, Utc};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Collect snapshots from Claude Code, Codex, Antigravity, and Grok in parallel.
/// If `force_live` is true (e.g., manual Refresh Now or `--force`), bypasses OAuth cooldown caches.
pub fn collect_all(force_live: bool) -> UsageReport {
    let previous = cache::read_json::<UsageReport>(&cache::last_report_cache_path())
        .ok()
        .flatten();

    let claude_handle = thread::spawn(move || claude::collect(force_live));
    let codex_handle = thread::spawn(codex::collect);
    let agy_handle = thread::spawn(antigravity::collect);
    let grok_handle = thread::spawn(grok::collect);

    let mut snapshots = vec![
        claude_handle.join().unwrap_or_else(|_| {
            ProviderSnapshot::error(
                crate::model::ProviderId::Claude,
                "claude",
                "collector thread panicked",
            )
        }),
        codex_handle.join().unwrap_or_else(|_| {
            ProviderSnapshot::error(
                crate::model::ProviderId::Codex,
                "codex",
                "collector thread panicked",
            )
        }),
        agy_handle.join().unwrap_or_else(|_| {
            ProviderSnapshot::error(
                crate::model::ProviderId::Antigravity,
                "agy",
                "collector thread panicked",
            )
        }),
        grok_handle.join().unwrap_or_else(|_| {
            ProviderSnapshot::error(
                crate::model::ProviderId::Grok,
                "grok",
                "collector thread panicked",
            )
        }),
    ];

    if let Some(prev_report) = previous {
        let now = Utc::now();
        for snap in &mut snapshots {
            if let Some(prev) = prev_report
                .providers
                .iter()
                .find(|p| p.provider == snap.provider)
            {
                carry_over_previous(snap, prev, now);
            }
        }
    }

    let report = UsageReport {
        generated_at: Utc::now(),
        providers: snapshots,
    };

    let _ = cache::write_json_atomic(&cache::last_report_cache_path(), &report);
    report
}

/// On a transient error, keep the previous state instead of blanking the menu bar: the last known
/// buckets, or "not configured" (so a signed-out provider doesn't pop up as an error when offline).
fn carry_over_previous(snap: &mut ProviderSnapshot, prev: &ProviderSnapshot, now: DateTime<Utc>) {
    if snap.status != ProviderStatus::Error || !snap.buckets.is_empty() {
        return;
    }
    let err_msg = snap.error.as_deref().unwrap_or("refresh failed");
    // Display order depends on the plan, so keep it even when there are no buckets to restore.
    snap.plan = snap.plan.take().or_else(|| prev.plan.clone());

    if !prev.buckets.is_empty() {
        let observed_at = prev.observed_at.unwrap_or(prev.fetched_at);
        let age = format_age(observed_at, now);
        snap.note = Some(format!("cached {age} · last error: {err_msg}"));
        snap.status = ProviderStatus::Fallback;
        snap.buckets = prev.buckets.clone();
        snap.observed_at = Some(observed_at);
        snap.error = None;
    } else if prev.status == ProviderStatus::NotConfigured {
        // `error` keeps the latest failure for `--json`; `note` keeps the setup hint.
        snap.status = ProviderStatus::NotConfigured;
        snap.note = prev.note.clone();
    }
}

/// Find a CLI binary in env override, PATH, or common macOS install directories.
/// Needed because LaunchAgents / GUI apps on macOS often inherit a minimal PATH.
pub fn find_binary(name: &str, env_override: &str) -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var(env_override) {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let mut fallbacks = vec![
        PathBuf::from("/opt/homebrew/bin").join(name),
        PathBuf::from("/usr/local/bin").join(name),
    ];
    if let Some(home) = dirs::home_dir() {
        fallbacks.insert(0, home.join(".local/bin").join(name));
        fallbacks.push(home.join(".grok/bin").join(name));
        fallbacks.push(home.join(".cargo/bin").join(name));
    }

    fallbacks.into_iter().find(|p| p.is_file())
}

/// Run a CLI command and capture stdout/stderr with concurrent pipe draining and a hard timeout.
/// Draining pipes on dedicated threads avoids deadlocking on the 64KB OS pipe buffer.
pub fn run_command_with_timeout(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
) -> anyhow::Result<Output> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(enriched_path) = enriched_path_env() {
        cmd.env("PATH", enriched_path);
    }

    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let status = wait_with_timeout(&mut child, timeout)?;
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();

    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

pub fn enriched_path_env() -> Option<String> {
    let mut parts: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        parts.push(home.join(".local/bin"));
        parts.push(home.join(".grok/bin"));
    }
    parts.push(PathBuf::from("/opt/homebrew/bin"));
    parts.push(PathBuf::from("/usr/local/bin"));
    parts.push(PathBuf::from("/usr/bin"));
    parts.push(PathBuf::from("/bin"));

    if let Some(existing) = std::env::var_os("PATH") {
        for p in std::env::split_paths(&existing) {
            if !parts.contains(&p) {
                parts.push(p);
            }
        }
    }
    std::env::join_paths(parts)
        .ok()
        .and_then(|os| os.into_string().ok())
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> anyhow::Result<ExitStatus> {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("timed out after {}s", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ProviderId;

    #[test]
    fn transient_error_keeps_signed_out_grok_hidden() {
        let prev = ProviderSnapshot::not_configured(ProviderId::Grok, "grok", "Run `grok login`");
        let mut snap = ProviderSnapshot::error(ProviderId::Grok, "grok", "timed out");
        carry_over_previous(&mut snap, &prev, Utc::now());
        assert!(!snap.is_visible());
        assert_eq!(snap.error.as_deref(), Some("timed out"));
    }

    #[test]
    fn transient_error_keeps_plan_without_buckets() {
        let mut prev = ProviderSnapshot::unavailable(ProviderId::Codex, "codex", "no limits");
        prev.plan = Some("ChatGPT Free".into());
        let mut snap = ProviderSnapshot::error(ProviderId::Codex, "codex", "timed out");
        carry_over_previous(&mut snap, &prev, Utc::now());
        assert_eq!(snap.status, ProviderStatus::Error);
        assert!(snap.is_free_plan());
    }

    #[test]
    fn signing_out_hides_grok_despite_cached_buckets() {
        let mut prev = ProviderSnapshot::unavailable(ProviderId::Grok, "grok", "");
        prev.status = ProviderStatus::Ok;
        prev.buckets.push(crate::model::QuotaBucket {
            id: "grok-7d".into(),
            group: None,
            label: "Weekly Limit".into(),
            window: "7d".into(),
            used_pct: 40.0,
            resets_at: None,
            is_primary_group: true,
            detail: None,
        });

        let mut signed_out = ProviderSnapshot::not_configured(ProviderId::Grok, "grok", "");
        carry_over_previous(&mut signed_out, &prev, Utc::now());
        assert!(!signed_out.is_visible());

        let mut failed = ProviderSnapshot::error(ProviderId::Grok, "grok", "timed out");
        carry_over_previous(&mut failed, &prev, Utc::now());
        assert_eq!(failed.status, ProviderStatus::Fallback);
        assert_eq!(failed.headline_used_pct(), Some(40.0));
    }
}
