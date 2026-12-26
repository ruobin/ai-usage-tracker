#[cfg(target_os = "macos")]
mod macos_impl {
    use crate::cache;
    use crate::model::{
        bar_parts, format_compact_tokens, format_reset_countdown, render_bar, ProviderStatus,
        QuotaBucket, UsageReport, UsageSeverity,
    };
    use crate::providers;
    use crate::setup;
    use anyhow::{Context, Result};
    use chrono::{DateTime, Local, Utc};
    use muda::{CheckMenuItem, ContextMenu, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::AnyThread;
    use objc2_app_kit::{
        NSColor, NSFont, NSFontWeightRegular, NSFontWeightSemibold, NSForegroundColorAttributeName,
        NSFontAttributeName, NSMenu,
    };
    use objc2_foundation::{
        NSAttributedString, NSAttributedStringKey, NSDictionary, NSMutableAttributedString,
        NSString,
    };
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    use tao::event::Event;
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
    use tray_icon::{Icon, TrayIconBuilder};

    const ID_REFRESH: &str = "action.refresh";
    const ID_COPY: &str = "action.copy";
    const ID_INSTALL_HOOK: &str = "action.install_hook";
    const ID_BAR_COMPACT: &str = "bar.compact";
    const ID_BAR_DETAILED: &str = "bar.detailed";
    const ID_INT_60: &str = "interval.60";
    const ID_INT_120: &str = "interval.120";
    const ID_INT_300: &str = "interval.300";
    const ID_INT_600: &str = "interval.600";
    const ID_QUIT: &str = "action.quit";

    enum UserEvent {
        ReportReady(UsageReport),
        MenuClicked(String),
    }

    enum WorkerCmd {
        RefreshNow,
        SetInterval(Duration),
    }

    /// Pending rich-text styling applied to specific NSMenuItem indices after building a `muda::Menu`.
    enum ItemStyle {
        ProviderHeader {
            title: String,
            suffix: Option<String>,
        },
        BucketRow {
            indent: &'static str,
            label: String,
            used_pct: f64,
            severity: UsageSeverity,
            reset_text: String,
        },
    }

    pub fn run(interval_secs: u64, detailed_bar: bool) -> Result<()> {
        let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
        // Accessory policy keeps the app in the top-right menu bar with no Dock icon.
        event_loop.set_activation_policy(ActivationPolicy::Accessory);

        let proxy = event_loop.create_proxy();
        let menu_proxy = event_loop.create_proxy();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let _ = menu_proxy.send_event(UserEvent::MenuClicked(event.id.0));
        }));

        let mut interval_secs = interval_secs.max(30);
        let mut detailed = detailed_bar;
        let mut current_report: Option<UsageReport> =
            cache::read_json(&cache::last_report_cache_path())
                .ok()
                .flatten();

        let initial_title = current_report
            .as_ref()
            .map(|r| r.menubar_title(detailed))
            .unwrap_or_else(|| "AI …".to_string());
        let initial_icon = build_bars_icon(current_report.as_ref());
        let initial_menu = build_menu(current_report.as_ref(), interval_secs, detailed, true);

        let mut builder = TrayIconBuilder::new()
            .with_title(&initial_title)
            .with_tooltip("AI Usage Tracker — Claude · Codex · Antigravity · Grok")
            .with_menu(Box::new(initial_menu));
        if let Some(icon) = initial_icon {
            builder = builder.with_icon(icon).with_icon_as_template(false);
        }
        let tray = builder
            .build()
            .context("failed to create macOS status bar item")?;

        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
        thread::spawn(move || {
            let mut poll_every = Duration::from_secs(interval_secs);
            let mut force_live = false;
            loop {
                let report = providers::collect_all(force_live);
                force_live = false;
                if proxy.send_event(UserEvent::ReportReady(report)).is_err() {
                    break;
                }
                match cmd_rx.recv_timeout(poll_every) {
                    Ok(WorkerCmd::RefreshNow) => {
                        force_live = true;
                        continue;
                    }
                    Ok(WorkerCmd::SetInterval(d)) => {
                        poll_every = d;
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        let mut refreshing = true;

        event_loop.run(move |event, _, control_flow| {
            *control_flow = ControlFlow::Wait;

            if let Event::UserEvent(user_event) = event {
                match user_event {
                    UserEvent::ReportReady(report) => {
                        refreshing = false;
                        let title = report.menubar_title(detailed);
                        let tooltip = report.plain_summary();
                        let menu = build_menu(Some(&report), interval_secs, detailed, false);
                        if let Some(icon) = build_bars_icon(Some(&report)) {
                            let _ = tray.set_icon(Some(icon));
                        }
                        tray.set_title(Some(&title));
                        let _ = tray.set_tooltip(Some(&tooltip));
                        tray.set_menu(Some(Box::new(menu)));
                        current_report = Some(report);
                    }
                    UserEvent::MenuClicked(id) => match id.as_str() {
                        ID_REFRESH => {
                            refreshing = true;
                            let menu =
                                build_menu(current_report.as_ref(), interval_secs, detailed, true);
                            tray.set_menu(Some(Box::new(menu)));
                            let _ = cmd_tx.send(WorkerCmd::RefreshNow);
                        }
                        ID_COPY => {
                            if let Some(ref r) = current_report {
                                copy_to_clipboard(&r.plain_summary());
                            }
                        }
                        ID_INSTALL_HOOK => {
                            let _ = setup::install_claude_hook(false, None);
                            let _ = cmd_tx.send(WorkerCmd::RefreshNow);
                        }
                        ID_BAR_COMPACT => {
                            detailed = false;
                            if let Some(ref r) = current_report {
                                tray.set_title(Some(&r.menubar_title(detailed)));
                            }
                            let menu = build_menu(
                                current_report.as_ref(),
                                interval_secs,
                                detailed,
                                refreshing,
                            );
                            tray.set_menu(Some(Box::new(menu)));
                        }
                        ID_BAR_DETAILED => {
                            detailed = true;
                            if let Some(ref r) = current_report {
                                tray.set_title(Some(&r.menubar_title(detailed)));
                            }
                            let menu = build_menu(
                                current_report.as_ref(),
                                interval_secs,
                                detailed,
                                refreshing,
                            );
                            tray.set_menu(Some(Box::new(menu)));
                        }
                        ID_INT_60 | ID_INT_120 | ID_INT_300 | ID_INT_600 => {
                            interval_secs = match id.as_str() {
                                ID_INT_60 => 60,
                                ID_INT_120 => 120,
                                ID_INT_300 => 300,
                                _ => 600,
                            };
                            let _ = cmd_tx
                                .send(WorkerCmd::SetInterval(Duration::from_secs(interval_secs)));
                            let menu = build_menu(
                                current_report.as_ref(),
                                interval_secs,
                                detailed,
                                refreshing,
                            );
                            tray.set_menu(Some(Box::new(menu)));
                        }
                        ID_QUIT => {
                            *control_flow = ControlFlow::Exit;
                        }
                        _ => {
                            if id.starts_with("row.") {
                                if let Some(ref r) = current_report {
                                    copy_to_clipboard(&r.plain_summary());
                                }
                            }
                        }
                    },
                }
            }
        });
    }

    fn build_menu(
        report: Option<&UsageReport>,
        interval_secs: u64,
        detailed: bool,
        refreshing: bool,
    ) -> Menu {
        let menu = Menu::new();
        let now = Utc::now();
        let mut idx: isize = 0;
        let mut styles: Vec<(isize, ItemStyle)> = Vec::new();

        let header = match (report, refreshing) {
            (_, true) => "AI Usage Tracker  (refreshing…)".to_string(),
            (Some(r), false) => format!(
                "AI Usage Tracker  (updated {})",
                r.generated_at.with_timezone(&Local).format("%H:%M:%S")
            ),
            (None, false) => "AI Usage Tracker  (no data yet)".to_string(),
        };
        let _ = menu.append(&MenuItem::new(header, false, None));
        idx += 1;
        let _ = menu.append(&PredefinedMenuItem::separator());
        idx += 1;

        if let Some(report) = report {
            for (p_idx, snap) in report.providers.iter().enumerate() {
                let mut header_title = snap.provider.display_name().to_string();
                if let Some(plan) = &snap.plan {
                    header_title.push_str(&format!(" ({plan})"));
                }
                let suffix = match snap.status {
                    ProviderStatus::Ok => None,
                    ProviderStatus::Fallback => Some("  [cached]".to_string()),
                    ProviderStatus::Unavailable => Some("  [unavailable]".to_string()),
                    ProviderStatus::Error => Some("  [error]".to_string()),
                };
                let plain_header = format!(
                    "{}{}",
                    header_title,
                    suffix.as_deref().unwrap_or_default()
                );
                let _ = menu.append(&MenuItem::new(plain_header, false, None));
                styles.push((
                    idx,
                    ItemStyle::ProviderHeader {
                        title: header_title,
                        suffix,
                    },
                ));
                idx += 1;

                if let Some(err) = &snap.error {
                    let _ = menu.append(&MenuItem::new(format!("  Error: {err}"), false, None));
                    idx += 1;
                }

                let mut last_group: Option<&str> = None;
                for (b_idx, b) in snap.buckets.iter().enumerate() {
                    if b.group.as_deref() != last_group {
                        if let Some(g) = b.group.as_deref() {
                            let _ = menu.append(&MenuItem::new(format!("  {g}"), false, None));
                            idx += 1;
                        }
                        last_group = b.group.as_deref();
                    }

                    let (plain_row, style) = format_bucket_row(b, now);
                    // Enabled=true ensures full vibrancy for our colored NSAttributedString bars.
                    let _ = menu.append(&MenuItem::with_id(
                        format!("row.{p_idx}.{b_idx}"),
                        plain_row,
                        true,
                        None,
                    ));
                    styles.push((idx, style));
                    idx += 1;
                }

                if let Some(stats) = &snap.local_stats {
                    let model = stats
                        .latest_model
                        .as_deref()
                        .map(|m| format!(" · {m}"))
                        .unwrap_or_default();
                    let row = format!(
                        "  Logs: 5h {} ({}) · 7d {} ({}){}",
                        stats.window_5h_messages,
                        format_compact_tokens(stats.window_5h_tokens),
                        stats.window_7d_messages,
                        format_compact_tokens(stats.window_7d_tokens),
                        model
                    );
                    let _ = menu.append(&MenuItem::new(row, false, None));
                    idx += 1;
                }

                if let Some(note) = &snap.note {
                    let _ = menu.append(&MenuItem::new(format!("  {note}"), false, None));
                    idx += 1;
                }

                let _ = menu.append(&PredefinedMenuItem::separator());
                idx += 1;
            }
        }

        let _ = menu.append(&MenuItem::with_id(ID_REFRESH, "Refresh Now", true, None));
        let _ = menu.append(&MenuItem::with_id(
            ID_COPY,
            "Copy Plain Summary",
            report.is_some(),
            None,
        ));

        let bar_sub = Submenu::new("Menu Bar Display", true);
        let _ = bar_sub.append(&CheckMenuItem::with_id(
            ID_BAR_COMPACT,
            "Compact (CL · CX · AG · GK)",
            true,
            !detailed,
            None,
        ));
        let _ = bar_sub.append(&CheckMenuItem::with_id(
            ID_BAR_DETAILED,
            "Detailed (incl. AG 3P pool)",
            true,
            detailed,
            None,
        ));
        let _ = menu.append(&bar_sub);

        let int_sub = Submenu::new("Refresh Interval", true);
        for (id, label, secs) in [
            (ID_INT_60, "Every 1 minute", 60),
            (ID_INT_120, "Every 2 minutes", 120),
            (ID_INT_300, "Every 5 minutes", 300),
            (ID_INT_600, "Every 10 minutes", 600),
        ] {
            let _ = int_sub.append(&CheckMenuItem::with_id(
                id,
                label,
                true,
                interval_secs == secs,
                None,
            ));
        }
        let _ = menu.append(&int_sub);

        let hook_installed = providers::claude::is_claude_hook_installed();
        if hook_installed {
            let _ = menu.append(&MenuItem::new("Claude Hook: Installed", false, None));
        } else {
            let _ = menu.append(&MenuItem::with_id(
                ID_INSTALL_HOOK,
                "Install Claude statusLine Hook",
                true,
                None,
            ));
        }

        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&MenuItem::with_id(ID_QUIT, "Quit AI Usage Tracker", true, None));

        apply_native_menu_styles(&menu, &styles);
        menu
    }

    fn format_bucket_row(b: &QuotaBucket, now: DateTime<Utc>) -> (String, ItemStyle) {
        let indent = if b.group.is_some() { "    " } else { "  " };
        let reset_text = format_reset_countdown(b.resets_at, now);
        let bar = render_bar(b.used_pct, 12);
        let pct = b.used_pct.round() as i64;
        let plain = format!("{indent}{:<13} {bar} {:>3}% used  ({reset_text})", b.label, pct);
        let style = ItemStyle::BucketRow {
            indent,
            label: b.label.clone(),
            used_pct: b.used_pct,
            severity: b.severity(),
            reset_text,
        };
        (plain, style)
    }

    /// Apply native macOS `NSAttributedString` styling so progress bars and percentages
    /// render in crisp green / yellow / red with monospaced alignment.
    fn apply_native_menu_styles(menu: &Menu, styles: &[(isize, ItemStyle)]) {
        let ns_menu_ptr = menu.ns_menu() as *const NSMenu;
        if ns_menu_ptr.is_null() {
            return;
        }
        unsafe {
            let ns_menu = &*ns_menu_ptr;
            let mono_regular = NSFont::monospacedSystemFontOfSize_weight(12.5, NSFontWeightRegular);
            let mono_bold = NSFont::monospacedSystemFontOfSize_weight(12.5, NSFontWeightSemibold);
            let header_font = NSFont::boldSystemFontOfSize(12.5);

            let label_color = NSColor::labelColor();
            let secondary_color = NSColor::secondaryLabelColor();
            let track_color = NSColor::systemGrayColor();
            let green = NSColor::colorWithSRGBRed_green_blue_alpha(0.12, 0.82, 0.38, 1.0);
            let yellow = NSColor::colorWithSRGBRed_green_blue_alpha(0.95, 0.72, 0.0, 1.0);
            let red = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 0.27, 0.23, 1.0);

            for (index, style) in styles {
                let Some(item) = ns_menu.itemAtIndex(*index) else {
                    continue;
                };
                match style {
                    ItemStyle::ProviderHeader { title, suffix } => {
                        let attr = NSMutableAttributedString::new();
                        append_styled(&attr, title, &header_font, &label_color);
                        if let Some(sfx) = suffix {
                            append_styled(&attr, sfx, &mono_regular, &secondary_color);
                        }
                        item.setAttributedTitle(Some(&attr));
                    }
                    ItemStyle::BucketRow {
                        indent,
                        label,
                        used_pct,
                        severity,
                        reset_text,
                    } => {
                        let bar_color = match severity {
                            UsageSeverity::Low => &green,
                            UsageSeverity::Medium => &yellow,
                            UsageSeverity::High => &red,
                        };
                        let (filled, empty) = bar_parts(*used_pct, 12);
                        let pct = used_pct.round() as i64;

                        let attr = NSMutableAttributedString::new();
                        append_styled(
                            &attr,
                            &format!("{indent}{label:<13} "),
                            &mono_regular,
                            &label_color,
                        );
                        if !filled.is_empty() {
                            append_styled(&attr, &filled, &mono_regular, bar_color);
                        }
                        if !empty.is_empty() {
                            append_styled(&attr, &empty, &mono_regular, &track_color);
                        }
                        append_styled(
                            &attr,
                            &format!(" {:>3}% used", pct),
                            &mono_bold,
                            bar_color,
                        );
                        append_styled(
                            &attr,
                            &format!("  ({reset_text})"),
                            &mono_regular,
                            &secondary_color,
                        );
                        item.setAttributedTitle(Some(&attr));
                    }
                }
            }
        }
    }

    unsafe fn append_styled(
        target: &NSMutableAttributedString,
        text: &str,
        font: &NSFont,
        color: &NSColor,
    ) {
        let ns_str = NSString::from_str(text);
        let keys: [&NSAttributedStringKey; 2] =
            unsafe { [NSFontAttributeName, NSForegroundColorAttributeName] };
        let font_obj: &AnyObject = font;
        let color_obj: &AnyObject = color;
        let vals: [&AnyObject; 2] = [font_obj, color_obj];
        let attrs = NSDictionary::from_slices(&keys, &vals);
        let segment: Retained<NSAttributedString> = unsafe {
            NSAttributedString::initWithString_attributes(
                NSAttributedString::alloc(),
                &ns_str,
                Some(&attrs),
            )
        };
        target.appendAttributedString(&segment);
    }

    /// Render a high-contrast 48x36 (@2x Retina = 24x18 pt) 4-bar colored meter icon for the
    /// macOS top-right status bar: Claude, Codex, Antigravity, Grok (top to bottom).
    /// Uses an opaque dark capsule + 100%-opaque vivid bars so colors remain clearly legible
    /// even when macOS dims inactive external displays or scales to 1x monitors.
    fn build_bars_icon(report: Option<&UsageReport>) -> Option<Icon> {
        const W: u32 = 48;
        const H: u32 = 36;
        let mut rgba = vec![0u8; (W * H * 4) as usize];

        let values: [Option<f64>; 4] = match report {
            Some(r) => [
                r.providers.first().and_then(|p| p.headline_used_pct()),
                r.providers.get(1).and_then(|p| p.headline_used_pct()),
                r.providers.get(2).and_then(|p| p.headline_used_pct()),
                r.providers.get(3).and_then(|p| p.headline_used_pct()),
            ],
            None => [None, None, None, None],
        };

        // Opaque dark rounded capsule + crisp light rim so bars pop on any wallpaper or dimmed screen.
        draw_rounded_rect(&mut rgba, W, 0, 0, W, H, 5, [190, 190, 200, 190]);
        draw_rounded_rect(&mut rgba, W, 2, 2, W - 4, H - 4, 4, [24, 24, 28, 250]);

        let bar_x0: u32 = 5;
        let bar_w: u32 = 38;
        let bar_h: u32 = 6;
        let y_positions: [u32; 4] = [3, 11, 19, 27];
        let track_rgba: [u8; 4] = [74, 74, 82, 255];

        for (slot, &y0) in y_positions.iter().enumerate() {
            draw_rounded_rect(&mut rgba, W, bar_x0, y0, bar_w, bar_h, 2, track_rgba);

            if let Some(used_pct) = values[slot] {
                let clamped = used_pct.clamp(0.0, 100.0);
                let fill_color: [u8; 4] = match UsageSeverity::from_used_pct(clamped) {
                    UsageSeverity::Low => [0, 235, 115, 255],     // high-contrast vivid green
                    UsageSeverity::Medium => [255, 214, 0, 255],  // high-contrast vivid yellow
                    UsageSeverity::High => [255, 59, 48, 255],    // high-contrast vivid red
                };
                // Minimum 8px (4pt) pill ensures the color is unmistakable even at low usage %.
                let fill_w = ((clamped / 100.0) * bar_w as f64).round() as u32;
                let fill_w = fill_w.clamp(8, bar_w);
                draw_rounded_rect(&mut rgba, W, bar_x0, y0, fill_w, bar_h, 2, fill_color);
            }
        }

        Icon::from_rgba(rgba, W, H).ok()
    }

    fn draw_rounded_rect(
        buf: &mut [u8],
        stride_w: u32,
        x0: u32,
        y0: u32,
        w: u32,
        h: u32,
        radius: u32,
        color: [u8; 4],
    ) {
        if w == 0 || h == 0 {
            return;
        }
        let r = radius.min(w / 2).min(h / 2) as i32;
        for dy in 0..h {
            for dx in 0..w {
                if r > 0 {
                    let cx = if (dx as i32) < r {
                        r - dx as i32 - 1
                    } else if (dx as i32) >= w as i32 - r {
                        dx as i32 - (w as i32 - r)
                    } else {
                        0
                    };
                    let cy = if (dy as i32) < r {
                        r - dy as i32 - 1
                    } else if (dy as i32) >= h as i32 - r {
                        dy as i32 - (h as i32 - r)
                    } else {
                        0
                    };
                    if cx > 0 && cy > 0 && (cx * cx + cy * cy) > (r * r) {
                        continue;
                    }
                }
                let px = x0 + dx;
                let py = y0 + dy;
                let offset = ((py * stride_w + px) * 4) as usize;
                if offset + 3 < buf.len() {
                    buf[offset..offset + 4].copy_from_slice(&color);
                }
            }
        }
    }

    fn copy_to_clipboard(text: &str) {
        if let Ok(mut child) = Command::new("/usr/bin/pbcopy")
            .stdin(Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
    }
}

pub fn run(interval_secs: u64, detailed_bar: bool) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos_impl::run(interval_secs, detailed_bar)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (interval_secs, detailed_bar);
        anyhow::bail!("menubar mode is only supported on macOS; use `ai-usage tui` instead")
    }
}
