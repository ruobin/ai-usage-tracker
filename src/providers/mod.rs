pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod grok;

use crate::cache;
use crate::model::{format_age, ProviderSnapshot, ProviderStatus, UsageReport};
use chrono::Utc;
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

    // Preserve last known good buckets on transient errors instead of blanking the menu bar.
    if let Some(prev_report) = previous {
        let now = Utc::now();
        for snap in &mut snapshots {
            if snap.status == ProviderStatus::Error && snap.buckets.is_empty() {
                if let Some(prev) = prev_report
                    .providers
                    .iter()
                    .find(|p| p.provider == snap.provider && !p.buckets.is_empty())
                {
                    let err_msg = snap
                        .error
                        .clone()
                        .unwrap_or_else(|| "refresh failed".to_string());
                    let age = format_age(prev.observed_at.unwrap_or(prev.fetched_at), now);
                    snap.status = ProviderStatus::Fallback;
                    snap.plan = prev.plan.clone();
                    snap.buckets = prev.buckets.clone();
                    snap.observed_at = prev.observed_at.or(Some(prev.fetched_at));
                    snap.note = Some(format!("cached {age} · last error: {err_msg}"));
                    snap.error = None;
                }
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
