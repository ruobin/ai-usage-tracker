use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    Claude,
    Codex,
    Antigravity,
    Grok,
}

impl ProviderId {
    pub fn display_name(self) -> &'static str {
        match self {
            ProviderId::Claude => "Claude Code",
            ProviderId::Codex => "Codex",
            ProviderId::Antigravity => "Antigravity",
            ProviderId::Grok => "Grok",
        }
    }

    pub fn short_code(self) -> &'static str {
        match self {
            ProviderId::Claude => "CL",
            ProviderId::Codex => "CX",
            ProviderId::Antigravity => "AG",
            ProviderId::Grok => "GK",
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageSeverity {
    /// Healthy: < 50% used (green).
    Low,
    /// Caution: 50%..80% used (yellow).
    Medium,
    /// High / Exhausted: >= 80% used (red).
    High,
}

impl UsageSeverity {
    pub fn from_used_pct(used_pct: f64) -> Self {
        if used_pct >= 80.0 {
            Self::High
        } else if used_pct >= 50.0 {
            Self::Medium
        } else {
            Self::Low
        }
    }

    pub fn dot(self) -> &'static str {
        match self {
            Self::Low => "🟢",
            Self::Medium => "🟡",
            Self::High => "🔴",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderStatus {
    Ok,
    Fallback,
    Unavailable,
    /// The provider's CLI is missing or signed out, so there is no account to report on.
    NotConfigured,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaBucket {
    /// Stable identifier (e.g., "gemini-5h", "codex-primary", "claude-5h").
    pub id: String,
    /// Optional model group (e.g., "Gemini Models", "Claude and GPT models").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Human-readable label (e.g., "5h Limit", "Weekly Limit", "30d Limit").
    pub label: String,
    /// Normalized window label (e.g., "5h", "7d", "30d").
    pub window: String,
    /// Already used quota percentage in [0.0, 100.0].
    pub used_pct: f64,
    /// UTC timestamp when this bucket resets, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<DateTime<Utc>>,
    /// Whether this bucket belongs to the primary provider pool (vs 3P/secondary group).
    pub is_primary_group: bool,
    /// Optional provider-supplied explanation or status note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl QuotaBucket {
    pub fn severity(&self) -> UsageSeverity {
        UsageSeverity::from_used_pct(self.used_pct)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LocalTokenStats {
    pub window_5h_messages: u64,
    pub window_5h_tokens: u64,
    pub window_7d_messages: u64,
    pub window_7d_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_activity_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderSnapshot {
    pub provider: ProviderId,
    pub status: ProviderStatus,
    /// Where the data came from (e.g., "agy usage --json", "codex app-server", "claude oauth api").
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub buckets: Vec<QuotaBucket>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_stats: Option<LocalTokenStats>,
    /// When the underlying quota snapshot was captured (differs from `fetched_at` for cached hooks).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
    pub fetched_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ProviderSnapshot {
    pub fn error(
        provider: ProviderId,
        source: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            status: ProviderStatus::Error,
            source: source.into(),
            plan: None,
            buckets: Vec::new(),
            local_stats: None,
            observed_at: None,
            fetched_at: Utc::now(),
            note: None,
            error: Some(message.into()),
        }
    }

    pub fn unavailable(
        provider: ProviderId,
        source: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            status: ProviderStatus::Unavailable,
            source: source.into(),
            plan: None,
            buckets: Vec::new(),
            local_stats: None,
            observed_at: None,
            fetched_at: Utc::now(),
            note: Some(message.into()),
            error: None,
        }
    }

    pub fn not_configured(
        provider: ProviderId,
        source: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            status: ProviderStatus::NotConfigured,
            ..Self::unavailable(provider, source, message)
        }
    }

    /// Whether human-facing views should show this provider. Grok is optional, so it stays
    /// hidden until it is installed and signed in; `--json` still reports it.
    pub fn is_visible(&self) -> bool {
        !(self.provider == ProviderId::Grok && self.status == ProviderStatus::NotConfigured)
    }

    /// Whether the provider reports a free plan. An unreported plan is not assumed to be free.
    pub fn is_free_plan(&self) -> bool {
        self.plan.as_deref().is_some_and(|plan| {
            plan.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word.eq_ignore_ascii_case("free"))
        })
    }

    /// Highest (most constrained) used percentage among primary-group buckets (falls back to all).
    pub fn headline_used_pct(&self) -> Option<f64> {
        let primary_max = self
            .buckets
            .iter()
            .filter(|b| b.is_primary_group)
            .map(|b| b.used_pct)
            .reduce(f64::max);
        primary_max.or_else(|| self.buckets.iter().map(|b| b.used_pct).reduce(f64::max))
    }

    /// Highest used percentage among non-primary-group buckets (e.g. Antigravity 3P models).
    pub fn secondary_group_used_pct(&self) -> Option<f64> {
        self.buckets
            .iter()
            .filter(|b| !b.is_primary_group)
            .map(|b| b.used_pct)
            .reduce(f64::max)
    }

    /// Overall severity for this provider (based on primary-group headline usage).
    pub fn headline_severity(&self) -> Option<UsageSeverity> {
        self.headline_used_pct().map(UsageSeverity::from_used_pct)
    }

    /// Compact summary segment for the macOS top-right menu bar.
    pub fn menubar_segment(&self, detailed: bool) -> String {
        let code = self.provider.short_code();
        if let Some(pct) = self.headline_used_pct() {
            let rounded = pct.round() as i64;
            if detailed {
                if let Some(sec) = self.secondary_group_used_pct() {
                    let sec_r = sec.round() as i64;
                    return format!("{code} {rounded}%/{sec_r}%");
                }
            }
            return format!("{code} {rounded}%");
        }

        if let Some(stats) = &self.local_stats {
            if stats.window_5h_tokens > 0 {
                return format!("{code} ~{}", format_compact_tokens(stats.window_5h_tokens));
            }
            return format!("{code} idle");
        }

        match self.status {
            ProviderStatus::Unavailable | ProviderStatus::NotConfigured => format!("{code} n/a"),
            ProviderStatus::Error => format!("{code} err"),
            _ => format!("{code} --"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageReport {
    pub generated_at: DateTime<Utc>,
    pub providers: Vec<ProviderSnapshot>,
}

impl UsageReport {
    /// Providers to show, in display order: free plans go last, otherwise the usual order.
    pub fn visible_providers(&self) -> impl Iterator<Item = &ProviderSnapshot> {
        let (free, rest): (Vec<_>, Vec<_>) = self
            .providers
            .iter()
            .filter(|p| p.is_visible())
            .partition(|p| p.is_free_plan());
        rest.into_iter().chain(free)
    }

    /// Short hover text: one line per provider, showing its most constrained window.
    pub fn tooltip(&self, now: DateTime<Utc>) -> String {
        self.visible_providers()
            .map(|p| {
                let name = p.provider.display_name();
                let headline = p
                    .buckets
                    .iter()
                    .filter(|b| b.is_primary_group)
                    .max_by(|a, b| a.used_pct.total_cmp(&b.used_pct));
                match headline {
                    Some(b) => {
                        let reset = b
                            .resets_at
                            .map(|_| format!(", {}", format_reset_countdown(b.resets_at, now)))
                            .unwrap_or_default();
                        format!("{name}: {:.0}% of {}{reset}", b.used_pct, b.label)
                    }
                    None => p.menubar_segment(false).replacen(
                        p.provider.short_code(),
                        &format!("{name}:"),
                        1,
                    ),
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn menubar_title(&self, detailed: bool) -> String {
        let parts: Vec<String> = self
            .visible_providers()
            .map(|p| p.menubar_segment(detailed))
            .collect();
        if parts.is_empty() {
            "AI --".to_string()
        } else {
            parts.join(" · ")
        }
    }

    pub fn plain_summary(&self) -> String {
        let mut lines = Vec::new();
        let local_time = self.generated_at.with_timezone(&chrono::Local);
        lines.push(format!(
            "AI Usage Tracker ({})",
            local_time.format("%Y-%m-%d %H:%M:%S")
        ));
        for p in self.visible_providers() {
            let mut header = format!("\n[{}]", p.provider.display_name());
            if let Some(plan) = &p.plan {
                header.push_str(&format!(" ({plan})"));
            }
            header.push_str(&format!(" — {}", p.source));
            lines.push(header);

            if p.buckets.is_empty() {
                if let Some(err) = &p.error {
                    lines.push(format!("  Error: {err}"));
                } else if let Some(note) = &p.note {
                    lines.push(format!("  {note}"));
                }
            } else {
                for b in &p.buckets {
                    let group_prefix = match &b.group {
                        Some(g) => format!("{g} / "),
                        None => String::new(),
                    };
                    let reset = format_reset_countdown(b.resets_at, Utc::now());
                    lines.push(format!(
                        "  {} {}{}: {} {:>3}% used ({})",
                        b.severity().dot(),
                        group_prefix,
                        b.label,
                        render_bar(b.used_pct, 10),
                        b.used_pct.round() as i64,
                        reset
                    ));
                }
            }

            if let Some(stats) = &p.local_stats {
                let model_suffix = stats
                    .latest_model
                    .as_deref()
                    .map(|m| format!(" · {m}"))
                    .unwrap_or_default();
                lines.push(format!(
                    "  Local logs: 5h {} msgs / {} tok · 7d {} msgs / {} tok{}",
                    stats.window_5h_messages,
                    format_compact_tokens(stats.window_5h_tokens),
                    stats.window_7d_messages,
                    format_compact_tokens(stats.window_7d_tokens),
                    model_suffix
                ));
            }
        }
        lines.join("\n")
    }
}

pub fn bar_parts(used_pct: f64, width: usize) -> (String, String) {
    let clamped = used_pct.clamp(0.0, 100.0);
    let filled = ((clamped / 100.0) * width as f64).round() as usize;
    // Only an untouched quota looks empty, and only an exhausted one looks full.
    let filled = if clamped <= 0.0 {
        0
    } else if clamped >= 100.0 {
        width
    } else {
        filled.clamp(1.min(width), width.saturating_sub(1).max(1).min(width))
    };
    let empty = width - filled;
    ("█".repeat(filled), "░".repeat(empty))
}

pub fn render_bar(used_pct: f64, width: usize) -> String {
    let (filled, empty) = bar_parts(used_pct, width);
    format!("{filled}{empty}")
}

pub fn format_window_minutes(mins: i64) -> String {
    if mins <= 0 {
        return "window".to_string();
    }
    if mins % (60 * 24) == 0 {
        let days = mins / (60 * 24);
        return format!("{days}d");
    }
    if mins % 60 == 0 {
        let hours = mins / 60;
        return format!("{hours}h");
    }
    format!("{mins}m")
}

pub fn format_reset_countdown(resets_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(reset) = resets_at else {
        return "reset unknown".to_string();
    };
    let secs = (reset - now).num_seconds();
    if secs <= 0 {
        return "reset due".to_string();
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("resets {days}d {hours}h")
    } else if hours > 0 {
        format!("resets {hours}h {mins}m")
    } else {
        format!("resets {}m", mins.max(1))
    }
}

pub fn format_age(observed_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - observed_at).num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3_600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h {}m ago", secs / 3_600, (secs % 3_600) / 60)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

pub fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000_000 {
        format!("{:.1}B", tokens as f64 / 1_000_000_000.0)
    } else if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn formats_windows_bars_and_severity() {
        assert_eq!(format_window_minutes(300), "5h");
        assert_eq!(format_window_minutes(10_080), "7d");
        assert_eq!(format_window_minutes(43_200), "30d");
        assert_eq!(render_bar(0.0, 10), "░░░░░░░░░░");
        assert_eq!(render_bar(50.0, 10), "█████░░░░░");
        assert_eq!(render_bar(100.0, 10), "██████████");
        assert_eq!(render_bar(1.0, 10), "█░░░░░░░░░");
        assert_eq!(render_bar(99.0, 10), "█████████░");
        assert_eq!(UsageSeverity::from_used_pct(15.0), UsageSeverity::Low);
        assert_eq!(UsageSeverity::from_used_pct(50.0), UsageSeverity::Medium);
        assert_eq!(UsageSeverity::from_used_pct(79.9), UsageSeverity::Medium);
        assert_eq!(UsageSeverity::from_used_pct(80.0), UsageSeverity::High);
        assert_eq!(UsageSeverity::from_used_pct(100.0), UsageSeverity::High);
    }

    #[test]
    fn hides_only_signed_out_grok() {
        let report = |grok| UsageReport {
            generated_at: Utc::now(),
            providers: vec![
                ProviderSnapshot::not_configured(ProviderId::Codex, "codex", "signed out"),
                grok,
            ],
        };

        let signed_out = report(ProviderSnapshot::not_configured(
            ProviderId::Grok,
            "grok",
            "Run `grok login`",
        ));
        assert_eq!(signed_out.menubar_title(false), "CX n/a");
        assert!(!signed_out.plain_summary().contains("Grok"));
        assert_eq!(signed_out.tooltip(Utc::now()), "Codex: n/a");
        assert!(serde_json::to_string(&signed_out).unwrap().contains("\"not_configured\""));

        // A signed-in Grok that fails is a real problem and must stay visible.
        let failing = report(ProviderSnapshot::error(ProviderId::Grok, "grok", "boom"));
        assert_eq!(failing.menubar_title(false), "CX n/a · GK err");
    }

    #[test]
    fn recognizes_free_plan_names() {
        let is_free = |plan: Option<&str>| {
            ProviderSnapshot {
                plan: plan.map(Into::into),
                ..ProviderSnapshot::unavailable(ProviderId::Codex, "", "")
            }
            .is_free_plan()
        };
        for plan in ["ChatGPT Free", "Grok Free", "Free", "free_workspace"] {
            assert!(is_free(Some(plan)), "{plan}");
        }
        for plan in ["Claude Max 5x", "ChatGPT Plus", "SuperGrok", "Freedom"] {
            assert!(!is_free(Some(plan)), "{plan}");
        }
        assert!(!is_free(None));
    }

    #[test]
    fn free_plans_go_last() {
        let snap = |provider, plan: Option<&str>| ProviderSnapshot {
            plan: plan.map(Into::into),
            ..ProviderSnapshot::unavailable(provider, "", "")
        };
        let report = UsageReport {
            generated_at: Utc::now(),
            providers: vec![
                snap(ProviderId::Claude, Some("Claude Max 5x")),
                snap(ProviderId::Codex, Some("ChatGPT Free")),
                snap(ProviderId::Antigravity, None),
                snap(ProviderId::Grok, Some("Grok Free")),
            ],
        };
        assert_eq!(
            report.menubar_title(false),
            "CL n/a · AG n/a · CX n/a · GK n/a"
        );
        // `--json` serializes `providers` directly, so its order must not change.
        let stored: Vec<_> = report.providers.iter().map(|p| p.provider).collect();
        assert_eq!(
            stored,
            [
                ProviderId::Claude,
                ProviderId::Codex,
                ProviderId::Antigravity,
                ProviderId::Grok
            ]
        );
    }

    #[test]
    fn formats_countdown_and_tokens() {
        let now = Utc::now();
        assert_eq!(
            format_reset_countdown(Some(now + Duration::minutes(42)), now),
            "resets 42m"
        );
        assert_eq!(
            format_reset_countdown(Some(now + Duration::hours(3) + Duration::minutes(15)), now),
            "resets 3h 15m"
        );
        assert_eq!(
            format_reset_countdown(Some(now - Duration::minutes(5)), now),
            "reset due"
        );
        assert_eq!(format_compact_tokens(950), "950");
        assert_eq!(format_compact_tokens(12_400), "12.4k");
        assert_eq!(format_compact_tokens(2_500_000), "2.5M");
    }
}
