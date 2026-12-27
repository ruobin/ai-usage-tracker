#[cfg(target_os = "macos")]
mod macos_impl {
    use crate::cache;
    use crate::model::{
        bar_parts, format_compact_tokens, format_reset_countdown, render_bar, ProviderId, ProviderStatus,
        QuotaBucket, UsageReport, UsageSeverity,
    };
    use crate::providers;
    use crate::setup;
    use anyhow::{anyhow, Result};
    use chrono::{DateTime, Local, Utc};
    use block2::RcBlock;
    use muda::accelerator::{Accelerator, Code, Modifiers};
    use muda::{CheckMenuItem, ContextMenu, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool};
    use objc2::AnyThread;
    use objc2_app_kit::{
        NSColor, NSFont, NSFontAttributeName, NSFontWeightBold, NSFontWeightRegular,
        NSFontWeightSemibold, NSForegroundColorAttributeName, NSAccessibility, NSAttributedStringAttachmentConveniences,
        NSCompositingOperation, NSImage, NSMenu, NSRectFillUsingOperation, NSStatusBar,
        NSStatusItem, NSTextAttachment, NSVariableStatusItemLength,
    };
    use objc2_foundation::{
        MainThreadMarker, NSAttributedString, NSAttributedStringKey, NSData, NSDictionary,
        NSMutableAttributedString, NSPoint, NSRect, NSSize, NSString,
    };
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    use tao::event::Event;
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};

    const ID_REFRESH: &str = "action.refresh";
    const ID_COPY: &str = "action.copy";
    const ID_INSTALL_HOOK: &str = "action.install_hook";
    const ID_BAR_COMPACT: &str = "bar.compact";
    const ID_BAR_DETAILED: &str = "bar.detailed";
    const ID_INT_60: &str = "interval.60";
    const ID_INT_120: &str = "interval.120";
    const ID_INT_180: &str = "interval.180";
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
        /// Small secondary text: timestamps, model groups, local stats, notes.
        Caption(String),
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

        let mtm = MainThreadMarker::new()
            .ok_or_else(|| anyhow!("menubar must be started on the main thread"))?;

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

        // Create native NSStatusItem directly (no overlay subview) so multi-monitor rendering
        // uses crisp vector CoreText + explicit bright NSAttributedString colors on every screen.
        let status_item: Retained<NSStatusItem> =
            NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let mut active_menu = Some(build_menu(
            current_report.as_ref(),
            interval_secs,
            detailed,
            true,
        ));
        if let Some(ref m) = active_menu {
            attach_menu(&status_item, m, mtm);
        }
        update_status_bar_button(
            &status_item,
            current_report.as_ref(),
            detailed,
            Some("AI Usage Tracker"),
            mtm,
        );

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
                loop {
                    match cmd_rx.recv_timeout(poll_every) {
                        Ok(WorkerCmd::RefreshNow) => {
                            force_live = true;
                            break;
                        }
                        // Restart the wait with the new interval; no fetch needed.
                        Ok(WorkerCmd::SetInterval(d)) => poll_every = d,
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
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
                        let tooltip = report.tooltip(Utc::now());
                        let menu = build_menu(Some(&report), interval_secs, detailed, false);
                        attach_menu(&status_item, &menu, mtm);
                        active_menu.replace(menu);
                        update_status_bar_button(
                            &status_item,
                            Some(&report),
                            detailed,
                            Some(&tooltip),
                            mtm,
                        );
                        current_report = Some(report);
                    }
                    UserEvent::MenuClicked(id) => match id.as_str() {
                        ID_REFRESH => {
                            refreshing = true;
                            let menu =
                                build_menu(current_report.as_ref(), interval_secs, detailed, true);
                            attach_menu(&status_item, &menu, mtm);
                            active_menu.replace(menu);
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
                            update_status_bar_button(
                                &status_item,
                                current_report.as_ref(),
                                detailed,
                                None,
                                mtm,
                            );
                            let menu = build_menu(
                                current_report.as_ref(),
                                interval_secs,
                                detailed,
                                refreshing,
                            );
                            attach_menu(&status_item, &menu, mtm);
                            active_menu.replace(menu);
                        }
                        ID_BAR_DETAILED => {
                            detailed = true;
                            update_status_bar_button(
                                &status_item,
                                current_report.as_ref(),
                                detailed,
                                None,
                                mtm,
                            );
                            let menu = build_menu(
                                current_report.as_ref(),
                                interval_secs,
                                detailed,
                                refreshing,
                            );
                            attach_menu(&status_item, &menu, mtm);
                            active_menu.replace(menu);
                        }
                        ID_INT_60 | ID_INT_120 | ID_INT_180 | ID_INT_300 | ID_INT_600 => {
                            interval_secs = match id.as_str() {
                                ID_INT_60 => 60,
                                ID_INT_120 => 120,
                                ID_INT_180 => 180,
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
                            attach_menu(&status_item, &menu, mtm);
                            active_menu.replace(menu);
                        }
                        ID_QUIT => {
                            NSStatusBar::systemStatusBar().removeStatusItem(&status_item);
                            let _ = active_menu.take();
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

    fn attach_menu(status_item: &NSStatusItem, menu: &Menu, _mtm: MainThreadMarker) {
        let ns_menu_ptr = menu.ns_menu() as *const NSMenu;
        if !ns_menu_ptr.is_null() {
            unsafe {
                status_item.setMenu(Some(&*ns_menu_ptr));
            }
        }
    }

    /// Render crisp bold inline colored bars + percentages directly into `NSStatusBarButton`
    /// using `NSAttributedString` so colors stay vivid and sharp on both Retina and external screens.
    fn update_status_bar_button(
        status_item: &NSStatusItem,
        report: Option<&UsageReport>,
        detailed: bool,
        tooltip: Option<&str>,
        mtm: MainThreadMarker,
    ) {
        let Some(button) = status_item.button(mtm) else {
            return;
        };
        button.setAppearsDisabled(false);

        let attr = build_status_bar_attributed_title(report, detailed);
        button.setAttributedTitle(&attr);

        // The logos carry no text, so give VoiceOver the provider names explicitly.
        let spoken = report.map_or_else(
            || "AI usage, loading".to_string(),
            |r| r.tooltip(Utc::now()).replace('\n', "; "),
        );
        let spoken = NSString::from_str(&spoken);
        button.setAccessibilityLabel(Some(&spoken));
        if let Some(cell) = button.cell() {
            cell.setAccessibilityTitle(Some(&spoken));
        }

        if let Some(tip) = tooltip {
            let ns_tip = NSString::from_str(tip);
            button.setToolTip(Some(&ns_tip));
        }
    }

    fn build_status_bar_attributed_title(
        report: Option<&UsageReport>,
        detailed: bool,
    ) -> Retained<NSMutableAttributedString> {
        let attr = NSMutableAttributedString::new();
        let (code_font, value_font) = unsafe {
            (
                NSFont::monospacedDigitSystemFontOfSize_weight(12.5, NSFontWeightSemibold),
                NSFont::monospacedDigitSystemFontOfSize_weight(12.5, NSFontWeightBold),
            )
        };
        let label_color = NSColor::labelColor();
        let muted_color = NSColor::secondaryLabelColor();
        let green = severity_ns_color(UsageSeverity::Low);
        let yellow = severity_ns_color(UsageSeverity::Medium);
        let red = severity_ns_color(UsageSeverity::High);

        let Some(report) = report else {
            unsafe {
                append_styled(&attr, "AI …", &value_font, &label_color);
            }
            return attr;
        };

        for (i, snap) in report.visible_providers().enumerate() {
            if i > 0 {
                unsafe {
                    append_styled(&attr, "   ", &code_font, &muted_color);
                }
            }
            // Fall back to the short code if the icon can't be decoded.
            let label = match provider_icon(snap.provider) {
                Some(icon) => {
                    append_icon(&attr, &icon);
                    " ".to_string()
                }
                None => format!("{} ", snap.provider.short_code()),
            };
            unsafe {
                append_styled(&attr, &label, &code_font, &label_color);
            }

            if let Some(pct) = snap.headline_used_pct() {
                let sev = UsageSeverity::from_used_pct(pct);
                let color = match sev {
                    UsageSeverity::Low => &green,
                    UsageSeverity::Medium => &yellow,
                    UsageSeverity::High => &red,
                };
                let bar = vertical_bar_glyph(pct);
                let rounded = pct.round() as i64;
                unsafe {
                    append_styled(&attr, &format!("{bar}{rounded}%"), &value_font, color);
                }

                if detailed {
                    if let Some(sec) = snap.secondary_group_used_pct() {
                        let sec_color = match UsageSeverity::from_used_pct(sec) {
                            UsageSeverity::Low => &green,
                            UsageSeverity::Medium => &yellow,
                            UsageSeverity::High => &red,
                        };
                        let sec_bar = vertical_bar_glyph(sec);
                        let sec_r = sec.round() as i64;
                        unsafe {
                            append_styled(&attr, "/", &code_font, &muted_color);
                            append_styled(
                                &attr,
                                &format!("{sec_bar}{sec_r}%"),
                                &value_font,
                                sec_color,
                            );
                        }
                    }
                }
            } else if let Some(stats) = &snap.local_stats {
                let txt = if stats.window_5h_tokens > 0 {
                    format!("~{}", format_compact_tokens(stats.window_5h_tokens))
                } else {
                    "idle".to_string()
                };
                unsafe {
                    append_styled(&attr, &txt, &code_font, &muted_color);
                }
            } else {
                match snap.status {
                    ProviderStatus::Error => unsafe {
                        append_styled(&attr, "err", &value_font, &red);
                    },
                    _ => unsafe {
                        append_styled(&attr, "n/a", &code_font, &muted_color);
                    },
                }
            }
        }

        attr
    }

    const ICON_SIZE: f64 = 13.0;
    /// Drops the icon below the baseline so it is centered on the digits.
    const ICON_BASELINE_OFFSET: f64 = -2.0;

    /// Provider logo drawn in the menu bar's text color.
    fn provider_icon(provider: ProviderId) -> Option<Retained<NSImage>> {
        let svg: &[u8] = match provider {
            ProviderId::Claude => include_bytes!("../assets/icons/claude.svg"),
            ProviderId::Codex => include_bytes!("../assets/icons/codex.svg"),
            ProviderId::Antigravity => include_bytes!("../assets/icons/antigravity.svg"),
            ProviderId::Grok => include_bytes!("../assets/icons/grok.svg"),
        };
        let logo = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(svg))?;
        // Text attachments ignore template tinting, so tint at draw time instead: labelColor
        // then resolves against whichever menu bar (light or dark) is being drawn.
        let draw = RcBlock::new(move |rect: NSRect| -> Bool {
            logo.drawInRect(rect);
            NSColor::labelColor().set();
            NSRectFillUsingOperation(rect, NSCompositingOperation::SourceAtop);
            Bool::YES
        });
        Some(NSImage::imageWithSize_flipped_drawingHandler(
            NSSize::new(ICON_SIZE, ICON_SIZE),
            false,
            &draw,
        ))
    }

    fn append_icon(target: &NSMutableAttributedString, icon: &NSImage) {
        let attachment = NSTextAttachment::new();
        attachment.setImage(Some(icon));
        attachment.setBounds(NSRect::new(
            NSPoint::new(0.0, ICON_BASELINE_OFFSET),
            NSSize::new(ICON_SIZE, ICON_SIZE),
        ));
        target.appendAttributedString(&NSAttributedString::attributedStringWithAttachment(
            &attachment,
        ));
    }

    fn vertical_bar_glyph(used_pct: f64) -> &'static str {
        let clamped = used_pct.clamp(0.0, 100.0);
        match clamped as u32 {
            0..=12 => "▁",
            13..=25 => "▂",
            26..=37 => "▃",
            38..=50 => "▄",
            51..=62 => "▅",
            63..=75 => "▆",
            76..=87 => "▇",
            _ => "█",
        }
    }

    fn severity_ns_color(sev: UsageSeverity) -> Retained<NSColor> {
        match sev {
            UsageSeverity::Low => NSColor::colorWithSRGBRed_green_blue_alpha(0.10, 0.90, 0.42, 1.0),
            UsageSeverity::Medium => {
                NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 0.80, 0.0, 1.0)
            }
            UsageSeverity::High => {
                NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 0.25, 0.22, 1.0)
            }
        }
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
            (_, true) => "Refreshing…".to_string(),
            (Some(r), false) => format!(
                "Quota used · updated {}",
                r.generated_at.with_timezone(&Local).format("%H:%M:%S")
            ),
            (None, false) => "No data yet".to_string(),
        };
        let _ = menu.append(&MenuItem::new(&header, false, None));
        styles.push((idx, ItemStyle::Caption(header)));
        idx += 1;
        let _ = menu.append(&PredefinedMenuItem::separator());
        idx += 1;

        if let Some(report) = report {
            for (p_idx, snap) in report.visible_providers().enumerate() {
                let header_title = snap.provider.display_name().to_string();
                let state = match snap.status {
                    ProviderStatus::Ok => None,
                    ProviderStatus::Fallback => Some("cached"),
                    ProviderStatus::Unavailable | ProviderStatus::NotConfigured => {
                        Some("unavailable")
                    }
                    ProviderStatus::Error => Some("error"),
                };
                let details: Vec<&str> = snap.plan.as_deref().into_iter().chain(state).collect();
                let suffix = (!details.is_empty()).then(|| format!("  {}", details.join(" · ")));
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
                    let row = format!("  Error: {err}");
                    let _ = menu.append(&MenuItem::new(&row, false, None));
                    styles.push((idx, ItemStyle::Caption(row)));
                    idx += 1;
                }

                let mut last_group: Option<&str> = None;
                for (b_idx, b) in snap.buckets.iter().enumerate() {
                    if b.group.as_deref() != last_group {
                        if let Some(g) = b.group.as_deref() {
                            let row = format!("  {g}");
                            let _ = menu.append(&MenuItem::new(&row, false, None));
                            styles.push((idx, ItemStyle::Caption(row)));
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
                        "  Local tokens: {} in 5h · {} in 7d{}",
                        format_compact_tokens(stats.window_5h_tokens),
                        format_compact_tokens(stats.window_7d_tokens),
                        model
                    );
                    let _ = menu.append(&MenuItem::new(&row, false, None));
                    styles.push((idx, ItemStyle::Caption(row)));
                    idx += 1;
                }

                if let Some(note) = &snap.note {
                    let row = format!("  {note}");
                    let _ = menu.append(&MenuItem::new(&row, false, None));
                    styles.push((idx, ItemStyle::Caption(row)));
                    idx += 1;
                }

                let _ = menu.append(&PredefinedMenuItem::separator());
                idx += 1;
            }
        }

        let _ = menu.append(&MenuItem::with_id(
            ID_REFRESH,
            "Refresh Now",
            true,
            Some(Accelerator::new(Some(Modifiers::SUPER), Code::KeyR)),
        ));
        let _ = menu.append(&MenuItem::with_id(
            ID_COPY,
            "Copy Plain Summary",
            report.is_some(),
            None,
        ));

        let bar_sub = Submenu::new("Menu Bar Display", true);
        let _ = bar_sub.append(&CheckMenuItem::with_id(
            ID_BAR_COMPACT,
            "Compact",
            true,
            !detailed,
            None,
        ));
        let _ = bar_sub.append(&CheckMenuItem::with_id(
            ID_BAR_DETAILED,
            "Detailed (with secondary pools)",
            true,
            detailed,
            None,
        ));
        let _ = menu.append(&bar_sub);

        let int_sub = Submenu::new("Refresh Interval", true);
        for (id, label, secs) in [
            (ID_INT_60, "Every 1 minute", 60),
            (ID_INT_120, "Every 2 minutes", 120),
            (ID_INT_180, "Every 3 minutes", 180),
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
        let _ = menu.append(&MenuItem::with_id(
            ID_QUIT,
            "Quit AI Usage Tracker",
            true,
            Some(Accelerator::new(Some(Modifiers::SUPER), Code::KeyQ)),
        ));

        apply_native_menu_styles(&menu, &styles);
        menu
    }

    fn format_bucket_row(b: &QuotaBucket, now: DateTime<Utc>) -> (String, ItemStyle) {
        let indent = "  ";
        // Unused windows often have no reset time; leave the column blank rather than "unknown".
        let reset_text = b
            .resets_at
            .map(|_| format_reset_countdown(b.resets_at, now))
            .unwrap_or_default();
        let bar = render_bar(b.used_pct, 12);
        let pct = b.used_pct.round() as i64;
        let plain = format!("{indent}{:<13} {bar} {:>3}%  {reset_text}", b.label, pct);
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
            let header_font = NSFont::boldSystemFontOfSize(13.0);
            let caption_font = NSFont::systemFontOfSize(11.0);

            let label_color = NSColor::labelColor();
            let secondary_color = NSColor::secondaryLabelColor();
            let track_color = NSColor::systemGrayColor();
            let green = severity_ns_color(UsageSeverity::Low);
            let yellow = severity_ns_color(UsageSeverity::Medium);
            let red = severity_ns_color(UsageSeverity::High);

            for (index, style) in styles {
                let Some(item) = ns_menu.itemAtIndex(*index) else {
                    continue;
                };
                match style {
                    ItemStyle::ProviderHeader { title, suffix } => {
                        let attr = NSMutableAttributedString::new();
                        append_styled(&attr, title, &header_font, &label_color);
                        if let Some(sfx) = suffix {
                            append_styled(&attr, sfx, &caption_font, &secondary_color);
                        }
                        item.setAttributedTitle(Some(&attr));
                    }
                    ItemStyle::Caption(text) => {
                        let attr = NSMutableAttributedString::new();
                        append_styled(&attr, text, &caption_font, &secondary_color);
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
                            &format!(" {:>3}%", pct),
                            &mono_bold,
                            &label_color,
                        );
                        append_styled(
                            &attr,
                            &format!("  {reset_text}"),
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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn every_provider_icon_decodes() {
            for provider in [
                ProviderId::Claude,
                ProviderId::Codex,
                ProviderId::Antigravity,
                ProviderId::Grok,
            ] {
                assert!(provider_icon(provider).is_some(), "{provider}");
            }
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
