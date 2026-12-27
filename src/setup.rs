use crate::providers::claude::claude_settings_path;
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const LAUNCHAGENT_LABEL: &str = "com.robert.ai-usage-tracker";

/// Safely install or uninstall the Claude Code `statusLine` hook in `~/.claude/settings.json`.
/// Always writes a `.bak` copy before modifying `settings.json`.
pub fn install_claude_hook(uninstall: bool, binary_override: Option<PathBuf>) -> Result<String> {
    let settings_path =
        claude_settings_path().ok_or_else(|| anyhow!("cannot determine ~/.claude/settings.json"))?;
    if let Some(parent) = settings_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut root: Value = if settings_path.exists() {
        let raw = fs::read_to_string(&settings_path)
            .with_context(|| format!("failed to read {}", settings_path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", settings_path.display()))?
    } else {
        json!({})
    };

    let obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow!("~/.claude/settings.json root is not a JSON object"))?;

    // Create a backup before editing.
    if settings_path.exists() {
        let backup = settings_path.with_extension("json.ai-usage-tracker.bak");
        fs::copy(&settings_path, &backup)
            .with_context(|| format!("failed to back up settings to {}", backup.display()))?;
    }

    if uninstall {
        let was_ours = obj
            .get("statusLine")
            .and_then(|v| v.get("command"))
            .and_then(Value::as_str)
            .is_some_and(|c| c.contains("claude-hook"));
        if !was_ours {
            return Ok("Claude statusLine hook is not installed; nothing changed.".to_string());
        }
        obj.remove("statusLine");
        let pretty = serde_json::to_string_pretty(&root)?;
        fs::write(&settings_path, format!("{pretty}\n"))?;
        return Ok(format!(
            "Removed ai-usage statusLine hook from {}",
            settings_path.display()
        ));
    }

    let bin_path = match binary_override {
        Some(p) => p,
        None => std::env::current_exe().context("cannot determine current executable path")?,
    };
    let bin_str = bin_path.to_string_lossy();

    // Preserve any existing third-party statusLine command by chaining it.
    let existing_cmd = obj
        .get("statusLine")
        .and_then(|v| v.get("command"))
        .and_then(Value::as_str)
        .filter(|c| !c.contains("claude-hook"))
        .map(ToString::to_string);

    let command = match existing_cmd {
        Some(prev) => format!(
            "{} claude-hook --chain {}",
            shell_quote(&bin_str),
            shell_quote(&prev)
        ),
        None => format!("{} claude-hook", shell_quote(&bin_str)),
    };

    obj.insert(
        "statusLine".to_string(),
        json!({
            "type": "command",
            "command": command,
            "padding": 0
        }),
    );

    let pretty = serde_json::to_string_pretty(&root)?;
    fs::write(&settings_path, format!("{pretty}\n"))?;

    Ok(format!(
        "Installed Claude statusLine hook in {}\nCommand: {}\nNext Claude Code turn will populate exact 5h/7d remaining quotas.",
        settings_path.display(),
        command
    ))
}

/// Install or remove a macOS LaunchAgent so `ai-usage menubar` starts automatically at login.
pub fn install_launchagent(
    uninstall: bool,
    interval_secs: u64,
    detailed: bool,
    binary_override: Option<PathBuf>,
) -> Result<String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (uninstall, interval_secs, detailed, binary_override);
        anyhow::bail!("LaunchAgent installation is only supported on macOS");
    }

    #[cfg(target_os = "macos")]
    {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot determine home directory"))?;
        let agents_dir = home.join("Library/LaunchAgents");
        let plist_path = agents_dir.join(format!("{LAUNCHAGENT_LABEL}.plist"));
        let log_dir = home.join("Library/Logs/ai-usage-tracker");

        if uninstall {
            let _ = Command::new("/bin/launchctl")
                .args(["unload", "-w"])
                .arg(&plist_path)
                .status();
            if plist_path.exists() {
                fs::remove_file(&plist_path)?;
                return Ok(format!("Unloaded and removed {}", plist_path.display()));
            }
            return Ok("LaunchAgent was not installed.".to_string());
        }

        fs::create_dir_all(&agents_dir)?;
        fs::create_dir_all(&log_dir)?;

        let bin_path = match binary_override {
            Some(p) => p,
            None => std::env::current_exe().context("cannot determine current executable path")?,
        };
        let mut args_xml = format!(
            "        <string>{}</string>\n        <string>menubar</string>\n        <string>--interval</string>\n        <string>{}</string>",
            xml_escape(&bin_path.to_string_lossy()),
            interval_secs.max(30)
        );
        if detailed {
            args_xml.push_str("\n        <string>--detailed</string>");
        }

        let path_env = crate::providers::enriched_path_env()
            .unwrap_or_else(|| "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin".to_string());
        let user_env = std::env::var("USER").unwrap_or_default();
        let lang_env = std::env::var("LANG").unwrap_or_else(|_| "en_US.UTF-8".to_string());
        let mut extra_env = format!(
            "        <key>HOME</key>\n        <string>{}</string>\n        <key>LANG</key>\n        <string>{}</string>",
            xml_escape(&home.to_string_lossy()),
            xml_escape(&lang_env)
        );
        if !user_env.is_empty() {
            extra_env.push_str(&format!(
                "\n        <key>USER</key>\n        <string>{}</string>",
                xml_escape(&user_env)
            ));
        }

        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCHAGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{args_xml}
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{}</string>
{extra_env}
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <!-- Restart after a crash, but let "Quit" stay quit. -->
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardOutPath</key>
    <string>{}</string>
    <key>StandardErrorPath</key>
    <string>{}</string>
</dict>
</plist>
"#,
            xml_escape(&path_env),
            xml_escape(&log_dir.join("stdout.log").to_string_lossy()),
            xml_escape(&log_dir.join("stderr.log").to_string_lossy())
        );

        let _ = Command::new("/bin/launchctl")
            .args(["unload", "-w"])
            .arg(&plist_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        fs::write(&plist_path, plist)?;
        let status = Command::new("/bin/launchctl")
            .args(["load", "-w"])
            .arg(&plist_path)
            .status()
            .context("failed to invoke launchctl load")?;

        if !status.success() {
            return Ok(format!(
                "Wrote {}, but launchctl load returned non-zero. Load manually with:\n  launchctl load -w {}",
                plist_path.display(),
                plist_path.display()
            ));
        }

        Ok(format!(
            "Installed and started LaunchAgent at {}\nLogs: {}",
            plist_path.display(),
            log_dir.display()
        ))
    }
}

fn shell_quote(s: &str) -> String {
    if !s.contains(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '$' | '`')) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
