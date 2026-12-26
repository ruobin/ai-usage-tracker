# ai-usage-tracker

Single-binary Rust monitor for **Claude Code**, **Codex**, **Antigravity**, and **Grok** quota usage — available as a **native macOS top-right menu bar app**, an interactive **terminal UI (TUI)**, and a **CLI / JSON** tool.

## How Data Is Collected (Safe / No Credential Scraping)

| Provider | Source | Notes |
|---|---|---|
| **Antigravity** | `agy usage --json` | Official CLI JSON output; tracks both Gemini Models and 3P (Claude/GPT) 5h & weekly pools. |
| **Codex** | `codex -s read-only -a never app-server` | Official JSON-RPC (`account/read` + `account/rateLimits/read`); reports exact remaining % and reset times without burning tokens. |
| **Claude Code** | macOS Keychain OAuth (`/api/oauth/usage`) → `statusLine` cache → incremental JSONL index | Reads Claude Code's OAuth token strictly in-memory (never logged or written to disk) with a 3-minute cooldown & automatic 10-minute 429 backoff; falls back cleanly to `statusLine` cache and `~/.claude/projects` JSONL stats. |
| **Grok** | `grok agent --no-leader stdio` (`_x.ai/billing`) | Official Grok Build ACP JSON-RPC extension method; reports plan tier, quota usage %, reset time, and prepaid credit balance (requires active `grok login`). |

## Build & Install

```bash
cargo build --release
```

Binary output: `target/release/ai-usage` (optionally symlink or copy to `~/.local/bin/ai-usage`).

## Usage

### 1. One-shot CLI summary (or JSON)

```bash
./target/release/ai-usage
./target/release/ai-usage --json
```

### 2. macOS Top-Right Menu Bar App (No Dock Icon)

```bash
./target/release/ai-usage menubar
# Optional flags:
./target/release/ai-usage menubar --interval 120 --detailed
```

Menu bar display formats (paired with a high-contrast Retina 4-bar colored meter icon and native green/yellow/red dropdown bars: `<50%` green, `50–79%` yellow, `≥80%` red):
- **Compact** (default): `CL 19% · CX 28% · AG 26% · GK 9%`
- **Detailed** (`--detailed` or toggle from menu): `CL 19% · CX 28% · AG 26%/100% · GK 9%` (includes Antigravity 3P pool)

Click the menu bar text to view full 5h/7d/30d bars, reset countdowns, manual **Refresh Now**, refresh interval selector, clipboard copy, and Claude hook installer.

### 3. Interactive Terminal UI (`ratatui`)

```bash
./target/release/ai-usage tui
```

Keys: `r` refresh now, `d` toggle compact/detailed bar preview, `q` quit.

### 4. Enable Exact Claude Code 5h / 7d Remaining %

Claude Code does not yet ship a standalone `claude usage --json` CLI command. Register `ai-usage claude-hook` as Claude Code's `statusLine` command (automatically backs up `~/.claude/settings.json` to `~/.claude/settings.json.ai-usage-tracker.bak` and chains any existing `statusLine` command):

```bash
./target/release/ai-usage install-claude-hook
# To remove later:
./target/release/ai-usage install-claude-hook --uninstall
```

After your next Claude Code turn, exact 5h and 7d remaining percentages and reset timers will appear automatically in both the CLI and menu bar.

### 5. Auto-Start Menu Bar at Login (macOS LaunchAgent)

```bash
./target/release/ai-usage install-launchagent
# To stop and remove:
./target/release/ai-usage install-launchagent --uninstall
```

## Architecture

- `src/model.rs` — Unified `QuotaBucket`, `ProviderSnapshot`, `UsageReport`, progress bars, reset countdowns, and menu bar formatting.
- `src/providers/antigravity.rs` — Runs `agy usage --json` with a hard timeout and parses model groups.
- `src/providers/codex.rs` — Speaks JSON-RPC over stdio to `codex app-server` in read-only mode.
- `src/providers/claude.rs` — Reads the `statusLine` cache, scans recent `~/.claude/projects` JSONL logs as fallback, and implements `claude-hook`.
- `src/menubar.rs` — Native macOS `NSStatusBar` app (`tao` + `tray-icon` + `muda`) using `ActivationPolicy::Accessory` and a background polling worker.
- `src/tui.rs` & `src/cli_view.rs` — `ratatui` dashboard and ANSI terminal output.
- `src/setup.rs` — Safe `~/.claude/settings.json` hook installer and macOS LaunchAgent generator.

## Environment Overrides

- `ANTIGRAVITY_CLI_PATH` — Override path to `agy`
- `CODEX_CLI_PATH` — Override path to `codex`
- `GROK_CLI_PATH` — Override path to `grok`
- `AI_USAGE_TRACKER_CACHE_DIR` — Override cache directory (defaults to `~/Library/Caches/ai-usage-tracker` on macOS)
