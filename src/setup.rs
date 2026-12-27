use crate::providers::claude::claude_settings_path;
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const LAUNCHAGENT_LABEL: &str = "com.robert.ai-usage-tracker";

/// Install or uninstall the Claude Code `statusLine` hook in `~/.claude/settings.json`.
pub fn install_claude_hook(uninstall: bool, binary_override: Option<PathBuf>) -> Result<String> {
    let settings_path =
        claude_settings_path().ok_or_else(|| anyhow!("cannot determine ~/.claude/settings.json"))?;
    if uninstall {
        return uninstall_hook_at(&settings_path);
    }
    let bin_path = match binary_override {
        Some(p) => p,
        None => std::env::current_exe().context("cannot determine current executable path")?,
    };
    install_hook_at(&settings_path, &bin_path)
}

fn install_hook_at(settings_path: &Path, bin_path: &Path) -> Result<String> {
    let bin = bin_path.to_string_lossy();
    if !is_our_binary(&bin) {
        // Otherwise a later reinstall or uninstall couldn't tell the hook from a user command.
        return Err(anyhow!("the hook binary's name must start with `ai-usage`, got {bin}"));
    }
    if let Some(parent) = settings_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut settings = read_settings(settings_path)?;

    let existing = status_line_command(&settings).map(ToString::to_string);
    let hook = existing.as_deref().and_then(parse_hook_command);
    if hook.is_none() && existing.as_deref().is_some_and(runs_hook) {
        return Err(customized_hook_error(settings_path));
    }
    // The backup must keep the settings from before the hook, so a reinstall leaves it alone.
    if hook.is_none() && settings_path.exists() {
        let backup = settings_path.with_extension("json.ai-usage-tracker.bak");
        fs::copy(settings_path, &backup)
            .with_context(|| format!("failed to back up settings to {}", backup.display()))?;
    }

    // Chain any other statusLine command, or carry over the one already being chained.
    let chained = match hook {
        Some(hook) => hook.chained,
        None => existing.filter(|c| !c.trim().is_empty()),
    };
    let mut command = format!("{} claude-hook", shell_quote(&bin));
    if let Some(prev) = chained {
        command.push_str(&format!(" --chain {}", shell_quote(&prev)));
    }

    // Change only the command, so uninstalling can hand back options such as `padding` intact.
    match settings.get_mut("statusLine").and_then(Value::as_object_mut) {
        Some(status_line) => {
            status_line.insert("type".to_string(), json!("command"));
            status_line.insert("command".to_string(), json!(command));
        }
        None => {
            settings.insert(
                "statusLine".to_string(),
                json!({ "type": "command", "command": command, "padding": 0 }),
            );
        }
    }
    write_settings(settings_path, &settings)?;

    Ok(format!(
        "Installed Claude statusLine hook in {}\nCommand: {}\nNext Claude Code turn will populate exact 5h/7d remaining quotas.",
        settings_path.display(),
        command
    ))
}

fn uninstall_hook_at(settings_path: &Path) -> Result<String> {
    let mut settings = read_settings(settings_path)?;
    let command = status_line_command(&settings);
    let Some(hook) = command.and_then(parse_hook_command) else {
        if command.is_some_and(runs_hook) {
            return Err(customized_hook_error(settings_path));
        }
        return Ok("Claude statusLine hook is not installed; nothing changed.".to_string());
    };

    let outcome = match hook.chained {
        Some(prev) => {
            settings["statusLine"]["command"] = json!(prev);
            format!("Restored the previous statusLine command: {prev}")
        }
        None => {
            settings.shift_remove("statusLine");
            "There was no previous statusLine command to restore.".to_string()
        }
    };
    write_settings(settings_path, &settings)?;

    Ok(format!(
        "Removed ai-usage statusLine hook from {}\n{outcome}",
        settings_path.display()
    ))
}

fn read_settings(path: &Path) -> Result<Map<String, Value>> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let raw =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    match serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", path.display()))?
    {
        Value::Object(settings) => Ok(settings),
        _ => Err(anyhow!("{} root is not a JSON object", path.display())),
    }
}

fn write_settings(path: &Path, settings: &Map<String, Value>) -> Result<()> {
    let pretty = serde_json::to_string_pretty(settings)?;
    // Replace the file in one step so a crash can't truncate it. Follow symlinks (dotfile
    // setups) and keep the file's permissions.
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let tmp = target.with_extension(format!("json.tmp.{}", std::process::id()));
    let result = fs::write(&tmp, format!("{pretty}\n"))
        .and_then(|()| match fs::metadata(&target) {
            Ok(meta) => fs::set_permissions(&tmp, meta.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| fs::rename(&tmp, &target));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("failed to write {}", path.display()))
}

fn customized_hook_error(path: &Path) -> anyhow::Error {
    anyhow!(
        "the statusLine command in {} runs the ai-usage hook but was customized; edit it by hand",
        path.display()
    )
}

fn status_line_command(settings: &Map<String, Value>) -> Option<&str> {
    settings.get("statusLine")?.get("command")?.as_str()
}

/// A `statusLine` command written by `install_hook_at`.
#[derive(Debug, PartialEq)]
pub struct HookCommand {
    /// The user's own statusLine command, which the hook runs and prints.
    pub chained: Option<String>,
}

/// Recognize exactly `<ai-usage> claude-hook [--chain <command>]`, as written by any release.
pub fn parse_hook_command(command: &str) -> Option<HookCommand> {
    let words = shell_split(command)?;
    let (binary, args) = words.split_first()?;
    if !is_our_binary(binary) {
        return None;
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let chained = match args.as_slice() {
        // Older releases wrote a bare `--chain` when the previous command was empty.
        ["claude-hook"] | ["claude-hook", "--chain"] => None,
        ["claude-hook", "--chain", prev] => Some(prev.to_string()),
        ["claude-hook", arg] => Some(arg.strip_prefix("--chain=")?.to_string()),
        _ => return None,
    };
    Some(HookCommand { chained })
}

/// Whether a command runs our hook at all, including hand-edited forms such as `... | tee log`.
pub fn runs_hook(command: &str) -> bool {
    shell_split(command).is_some_and(|words| {
        words
            .windows(2)
            .any(|pair| is_our_binary(&pair[0]) && pair[1] == "claude-hook")
    })
}

/// Matches `ai-usage*`, or this executable's own name in case it was renamed.
fn is_our_binary(word: &str) -> bool {
    let Some(name) = Path::new(word).file_name() else {
        return false;
    };
    name.to_string_lossy().starts_with("ai-usage")
        || std::env::current_exe().is_ok_and(|exe| exe.file_name() == Some(name))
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
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c);
    if !s.is_empty() && s.chars().all(is_plain) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Split a command into words using POSIX quoting rules (no expansion). `None` if unterminated.
fn shell_split(s: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => words.extend(word.take()),
            '\'' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => word.push(c),
                    }
                }
            }
            '"' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            c @ ('"' | '\\' | '$' | '`') => word.push(c),
                            c => word.extend(['\\', c]),
                        },
                        c => word.push(c),
                    }
                }
            }
            '\\' => word.get_or_insert_default().push(chars.next()?),
            c => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    Some(words)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    const BIN: &str = "/opt/my tools/ai-usage";

    /// A settings file in its own temp directory, removed on drop.
    struct TempSettings(PathBuf);

    impl TempSettings {
        fn new(name: &str, content: &Value) -> Self {
            let dir = std::env::temp_dir().join(format!("ai-usage-{}-{name}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("settings.json"), content.to_string()).unwrap();
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("settings.json")
        }

        fn read(&self, file: &str) -> Value {
            serde_json::from_str(&fs::read_to_string(self.0.join(file)).unwrap()).unwrap()
        }

        fn install(&self) {
            install_hook_at(&self.path(), Path::new(BIN)).unwrap();
        }
    }

    impl Drop for TempSettings {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn uninstall_restores_original_settings_even_after_reinstall() {
        for (i, command) in [
            "~/.claude/statusline.sh",
            "jq -r '.model.display_name' | tr a-z A-Z",
            r#"printf "%s\n" "it's $HOME" \\ done"#,
            "a;b",
            "my-claude-hook.sh",
            "echo 用量\necho two",
        ]
        .into_iter()
        .enumerate()
        {
            let original = json!({
                "model": "opus",
                "statusLine": { "type": "command", "command": command, "padding": 2 }
            });
            let settings = TempSettings::new(&format!("restore-{i}"), &original);
            settings.install();
            settings.install();
            let installed = settings.read("settings.json");
            let hook = installed["statusLine"]["command"].as_str().unwrap();
            assert_eq!(
                parse_hook_command(hook).unwrap().chained.as_deref(),
                Some(command)
            );

            uninstall_hook_at(&settings.path()).unwrap();
            assert_eq!(settings.read("settings.json"), original);
            assert_eq!(settings.read("settings.json.ai-usage-tracker.bak"), original);
        }
    }

    #[test]
    fn uninstall_removes_status_line_when_there_was_none() {
        let original = json!({ "model": "opus" });
        let settings = TempSettings::new("none", &original);
        settings.install();
        assert!(settings.read("settings.json")["statusLine"].is_object());
        uninstall_hook_at(&settings.path()).unwrap();
        assert_eq!(settings.read("settings.json"), original);
    }

    #[test]
    fn uninstall_leaves_other_commands_alone() {
        for (i, command) in ["claude-hook.sh", "bash claude-hook", "npx claude-hook --chain z"]
            .into_iter()
            .enumerate()
        {
            let original = json!({ "statusLine": { "type": "command", "command": command } });
            let settings = TempSettings::new(&format!("foreign-{i}"), &original);
            uninstall_hook_at(&settings.path()).unwrap();
            assert_eq!(settings.read("settings.json"), original);
            settings.install();
            uninstall_hook_at(&settings.path()).unwrap();
            assert_eq!(settings.read("settings.json"), original);
        }
    }

    #[test]
    fn refuses_a_binary_it_could_not_recognize_later() {
        let original = json!({ "statusLine": { "type": "command", "command": "s.sh" } });
        let settings = TempSettings::new("renamed", &original);
        assert!(install_hook_at(&settings.path(), Path::new("/x/other")).is_err());
        assert_eq!(settings.read("settings.json"), original);
    }

    #[test]
    fn customized_hook_is_refused_not_wrapped() {
        for (i, command) in ["ai-usage claude-hook | tee log", "X=1 /b/ai-usage claude-hook"]
            .into_iter()
            .enumerate()
        {
            assert!(runs_hook(command));
            let original = json!({ "statusLine": { "type": "command", "command": command } });
            let settings = TempSettings::new(&format!("custom-{i}"), &original);
            assert!(install_hook_at(&settings.path(), Path::new(BIN)).is_err());
            assert!(uninstall_hook_at(&settings.path()).is_err());
            assert_eq!(settings.read("settings.json"), original);
        }
    }

    #[test]
    fn reads_hooks_written_by_older_releases() {
        for (command, chained) in [
            ("/x/ai-usage claude-hook", None),
            ("/x/ai-usage claude-hook --chain ", None),
            ("/x/ai-usage claude-hook --chain a;b", Some("a;b")),
            ("'/my x/ai-usage' claude-hook --chain 'sh s.sh'", Some("sh s.sh")),
            ("/x/ai-usage claude-hook --chain=s.sh", Some("s.sh")),
        ] {
            let hook = parse_hook_command(command).expect(command);
            assert_eq!(hook.chained.as_deref(), chained, "{command}");
        }
    }

    #[test]
    fn writes_keep_key_order_symlinks_and_permissions() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let settings = TempSettings::new("write", &json!({}));
        let raw = "{\n  \"z\": 1,\n  \"statusLine\": {\n    \"type\": \"command\",\n    \"command\": \"s.sh\"\n  },\n  \"b\": 2,\n  \"a\": 3\n}\n";
        let real = settings.0.join("dotfile.json");
        fs::write(&real, raw).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(settings.path()).unwrap();
        symlink(&real, settings.path()).unwrap();

        settings.install();
        uninstall_hook_at(&settings.path()).unwrap();
        assert!(fs::symlink_metadata(settings.path()).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), raw);
        let mode = fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn quoted_commands_survive_a_real_shell() {
        for command in ["a;b", "x && y", "~/s.sh", "it's \"$HOME\" `id` \\", "*", "#c", ""] {
            let quoted = shell_quote(command);
            let out = Command::new("/bin/sh")
                .args(["-c", &format!("printf %s {quoted}")])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), command);
            assert_eq!(shell_split(&quoted).unwrap(), [command]);
        }
    }
}
