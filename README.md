# ai-usage-tracker

Single-binary Rust monitor for **Claude Code**, **Codex**, **Antigravity**, and **Grok** quota usage — available as a **native macOS top-right menu bar app**, an interactive **terminal UI (TUI)**, and a **CLI / JSON** tool.

## How Data Is Collected

| Provider | Source | Notes |
|---|---|---|
| **Antigravity** | `agy usage --json` | Official CLI JSON output; tracks both Gemini Models and 3P (Claude/GPT) 5h & weekly pools. |
| **Codex** | `codex -s read-only -a never app-server` | Official JSON-RPC (`account/read` + `account/rateLimits/read`); reports exact used % and reset times without burning tokens. |
| **Claude Code** | macOS Keychain OAuth (`/api/oauth/usage`) → `statusLine` cache → incremental JSONL index | Reads Claude Code's OAuth token strictly in-memory (never logged or written to disk) with a 3-minute cooldown & automatic 10-minute 429 backoff; falls back cleanly to `statusLine` cache and `~/.claude/projects` JSONL stats. |
| **Grok** | `grok agent --no-leader stdio` (`_x.ai/billing`) | Official Grok Build ACP JSON-RPC extension method; reports plan tier, quota usage %, reset time, and prepaid credit balance (requires active `grok login`). Hidden from the menu bar, TUI, and CLI until Grok is installed and signed in; `--json` still reports it as `not_configured`. |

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
./target/release/ai-usage menubar --interval 180 --detailed
```

Menu bar display formats (rendered directly on `NSStatusBarButton` via bold `NSAttributedString` inline bars + native green/yellow/red dropdown bars: `<50%` green, `50–79%` yellow, `≥80%` red):
- **Compact** (default): `CL ▂20%  CX ▃32%  AG ▃26%  GK ▁9%`
- **Detailed** (`--detailed` or toggle from menu): `CL ▂20%  CX ▃32%  AG ▃26%/█100%  GK ▁9%` (includes Antigravity 3P pool)

Click the menu bar text to view full 5h/7d/30d bars, reset countdowns, manual **Refresh Now** (⌘R), refresh interval selector, clipboard copy, and Claude hook installer.

### 3. Interactive Terminal UI (`ratatui`)

```bash
./target/release/ai-usage tui
```

Keys: `r` refresh now, `d` toggle compact/detailed bar preview, `q` quit.

### 4. Optional: Claude Code `statusLine` Hook (Fallback / Terminal Bar)

Live Claude Code quotas work out-of-the-box via macOS Keychain OAuth (`/api/oauth/usage`). You can also register `ai-usage claude-hook` as Claude Code's `statusLine` command (automatically backs up `~/.claude/settings.json` to `~/.claude/settings.json.ai-usage-tracker.bak` and chains any existing `statusLine` command) as an offline/429 fallback and terminal status line:

```bash
./target/release/ai-usage install-claude-hook
# To remove later:
./target/release/ai-usage install-claude-hook --uninstall
```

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
- `src/providers/claude.rs` — Queries Claude OAuth usage API with cooldown/429 backoff, falls back to `statusLine` cache and incremental `~/.claude/projects` JSONL index, and implements `claude-hook`.
- `src/providers/grok.rs` — Speaks ACP JSON-RPC (`_x.ai/billing`) over stdio to `grok agent --no-leader stdio`.
- `src/menubar.rs` — Native macOS `NSStatusBar` app (`objc2-app-kit` + `tao` + `muda`) using `ActivationPolicy::Accessory`, bold colored `NSAttributedString` bars, and a background polling worker.
- `src/tui.rs` & `src/cli_view.rs` — `ratatui` dashboard and ANSI terminal output.
- `src/setup.rs` — Safe `~/.claude/settings.json` hook installer and macOS LaunchAgent generator.

## Environment Overrides

- `ANTIGRAVITY_CLI_PATH` — Override path to `agy`
- `CODEX_CLI_PATH` — Override path to `codex`
- `GROK_CLI_PATH` — Override path to `grok`
- `AI_USAGE_TRACKER_CACHE_DIR` — Override cache directory (defaults to `~/Library/Caches/ai-usage-tracker` on macOS)
