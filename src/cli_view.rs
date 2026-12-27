use crate::model::{
    bar_parts, format_compact_tokens, format_reset_countdown, ProviderStatus, UsageReport,
    UsageSeverity,
};
use chrono::{Local, Utc};
use std::io::IsTerminal;

pub fn print_report(report: &UsageReport) {
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let now = Utc::now();
    let local_ts = report.generated_at.with_timezone(&Local);

    let (bold, dim, reset, green, yellow, red, gray, cyan) = if color {
        (
            "\x1b[1m", "\x1b[2m", "\x1b[0m", "\x1b[92m", "\x1b[93m", "\x1b[91m", "\x1b[90m",
            "\x1b[96m",
        )
    } else {
        ("", "", "", "", "", "", "", "")
    };

    println!(
        "{bold}AI Usage & Quota Monitor{reset}  {dim}({}){reset}",
        local_ts.format("%Y-%m-%d %H:%M:%S")
    );
    println!(
        "{dim}Menu bar:{reset} {cyan}{}{reset}",
        report.menubar_title(false)
    );

    for snap in report.visible_providers() {
        println!();
        let plan_str = snap
            .plan
            .as_deref()
            .map(|p| format!(" {dim}({p}){reset}"))
            .unwrap_or_default();
        let status_badge = match snap.status {
            ProviderStatus::Ok => format!("{green}OK{reset}"),
            ProviderStatus::Fallback => format!("{yellow}CACHED{reset}"),
            ProviderStatus::Unavailable | ProviderStatus::NotConfigured => format!("{dim}N/A{reset}"),
            ProviderStatus::Error => format!("{red}ERR{reset}"),
        };
        println!(
            "{bold}{}{reset}{}  [{status_badge}]  {dim}{}{reset}",
            snap.provider.display_name(),
            plan_str,
            snap.source
        );

        if let Some(err) = &snap.error {
            println!("  {red}Error:{reset} {err}");
        }

        let mut last_group: Option<&str> = None;
        for b in &snap.buckets {
            if b.group.as_deref() != last_group {
                if let Some(g) = b.group.as_deref() {
                    println!("  {dim}{g}{reset}");
                }
                last_group = b.group.as_deref();
            }

            let sev = b.severity();
            let pct_color = match sev {
                UsageSeverity::Low => green,
                UsageSeverity::Medium => yellow,
                UsageSeverity::High => red,
            };
            let indent = if b.group.is_some() { "    " } else { "  " };
            let (filled, empty) = bar_parts(b.used_pct, 16);
            let reset_str = format_reset_countdown(b.resets_at, now);
            println!(
                "{indent}{:<14} {pct_color}{filled}{reset}{gray}{empty}{reset} {bold}{pct_color}{:>3}% used{reset}  {dim}({reset_str}){reset}",
                b.label,
                b.used_pct.round() as i64
            );
            if let Some(detail) = &b.detail {
                if b.used_pct >= 100.0 || detail.contains("awaiting") {
                    println!("{indent}   {dim}{detail}{reset}");
                }
            }
        }

        if let Some(stats) = &snap.local_stats {
            let model_str = stats
                .latest_model
                .as_deref()
                .map(|m| format!(" · {m}"))
                .unwrap_or_default();
            println!(
                "  {dim}Local logs: 5h {} msgs ({} tok) · 7d {} msgs ({} tok){}{reset}",
                stats.window_5h_messages,
                format_compact_tokens(stats.window_5h_tokens),
                stats.window_7d_messages,
                format_compact_tokens(stats.window_7d_tokens),
                model_str
            );
        }

        if let Some(note) = &snap.note {
            println!("  {dim}{note}{reset}");
        }
    }
    println!();
}
