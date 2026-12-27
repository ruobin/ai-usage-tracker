# ai-usage-tracker

Single-binary Rust monitor for **Claude Code**, **Codex**, **Antigravity**, and **Grok** quota usage — available as a **native macOS top-right menu bar app**, an interactive **terminal UI (TUI)**, and a **CLI / JSON** tool.

## How Data Is Collected

| Provider | Source | Notes |
|---|---|---|
| **Claude Code** | OAuth usage API (`/api/oauth/usage`; token from macOS Keychain or `~/.claude/.credentials.json`) + `statusLine` hook → incremental JSONL index | Reads Claude Code's OAuth token strictly in-memory (never logged or written to disk) with a 55-second cooldown (bypassed when a reset boundary passes) & automatic 10-minute 429 backoff; prefers fresher `statusLine` hook snapshots whenever Claude Code ran more recently, and falls back to `~/.claude/projects` JSONL stats. |
| **Codex** | `codex -s read-only -a never app-server` | Official JSON-RPC (`account/read` + `account/rateLimits/read`); reports exact used % and reset times without burning tokens. |
| **Antigravity** | `agy usage --json` | Official CLI JSON output; tracks both Gemini Models and 3P (Claude/GPT) 5h & weekly pools. |
| **Grok** | `grok agent --no-leader stdio` (`_x.ai/billing`) | Official Grok Build ACP JSON-RPC extension method; reports plan tier, quota usage %, reset time, and prepaid credit balance (requires active `grok login`). Hidden from the menu bar, TUI, and CLI until Grok is installed and signed in; `--json` still reports it as `not_configured`. |

## Build & Install

Requires Rust 1.85 or newer (edition 2024). The menu bar app and LaunchAgent are macOS only; the CLI and TUI work on macOS and Linux.

```bash
cargo build --release
# Optional: expose `ai-usage` on your PATH
ln -sf "$PWD/target/release/ai-usage" ~/.local/bin/ai-usage
```

Or install directly with Cargo:

```bash
cargo install --path .
```

## Usage

### 1. One-shot CLI summary (or JSON)

```bash
ai-usage
ai-usage --json
ai-usage --force   # skip Claude's 55-second OAuth cooldown and 429 backoff
```

Example output:

```text
AI Usage & Quota Monitor  (2026-12-27 16:00:00)
Menu bar: CL 20% · AG 26% · CX 32%

Claude Code (Claude Max 5x)  [OK]  claude oauth api
  5h Limit       ░░░░░░░░░░░░░░░░   1% used  (resets 4h 40m)
  Weekly Limit   ███░░░░░░░░░░░░░  20% used  (resets 2d 15h)
  Local logs: 5h 910 msgs (214.7M tok) · 7d 22277 msgs (4.5B tok) · claude-opus-5-6

Antigravity  [OK]  agy usage --json
  Gemini Models
    5h Limit       █░░░░░░░░░░░░░░░   4% used  (resets 3h 40m)
    Weekly Limit   ████░░░░░░░░░░░░  26% used  (resets 1h 43m)
  Claude and GPT models
    5h Limit       ░░░░░░░░░░░░░░░░   0% used  (reset unknown)
    Weekly Limit   ████████░░░░░░░░  50% used  (resets 6d 18h)

Codex (ChatGPT Free)  [OK]  codex app-server
  30d Limit      █████░░░░░░░░░░░  32% used  (resets 11d 6h)
```

- `ai-usage status` (and `status --json`) does the same as running with no subcommand. `--force` applies only to this one-shot summary and goes before `status` if you use it.
- The CLI and TUI label providers `CL` (Claude), `CX` (Codex), `AG` (Antigravity) and `GK` (Grok) in their one-line summary. Set `NO_COLOR=1` to disable ANSI colors in terminal output.
- Providers on a free plan are listed last in the menu bar, TUI, CLI, and copied summary (and keep their plan across transient refresh errors so their position doesn't jump). A provider that reports no plan is not treated as free.
- `--json` includes all four providers in a fixed order (Claude, Codex, Antigravity, Grok).
- Quota kept from an earlier fetch because a live refresh failed or was rate-limited is labelled cached (`cached` in the dropdown menu, `CACHED` in the CLI and TUI, `"fallback"` in JSON; the status bar itself does not mark it). The same label marks Claude when only local JSONL activity is available. Numbers from the `statusLine` hook show how long ago they were captured.

### 2. macOS Top-Right Menu Bar App (No Dock Icon)

```bash
ai-usage menubar
# Optional flags:
ai-usage menubar --interval 180 --detailed
```

The menu bar shows each provider's logo (tinted to the menu bar text color) followed by a vertical mini bar and the highest used percentage in its primary pool. Bars are **green** below 50%, **yellow** at 50–79%, and **red** at 80% or more. Hover to see provider names and reset times; VoiceOver announces the same provider names and reset times for the logo-based status item.

- **Compact** (default): `[Claude] ▂20%   [Antigravity] ▃26%   [Grok] ▁9%   [Codex] ▃32%`, where each `[name]` stands for that logo.
- **Detailed** (`--detailed` or toggle from the menu): adds the highest secondary pool where there is one, such as Antigravity's 3P models: `[Antigravity] ▃26%/█100%`. Claude's Opus/Sonnet weekly limits and extra Codex limits count as secondary pools too.
- Without quota figures a provider shows `n/a`, `err`, or for Claude its local 5-hour token count (such as `~1.4M`) or `idle`.

Click the status item for full per-window colored bars (5h/7d/30d, depending on the provider) and reset countdowns (clicking any quota row copies the plain summary to the clipboard), **Refresh Now** (`⌘R`), **Copy Plain Summary**, the display mode, the refresh interval (1, 2, 3, 5, or 10 minutes; default 3), the Claude hook installer, and **Quit** (`⌘Q`). Shortcuts work while the menu is open. `--interval` takes seconds (minimum 30). Display and interval changes made in the menu last until the app exits.

Logos come from [Lobe Icons](https://github.com/lobehub/lobe-icons) (MIT, see [`assets/icons/LICENSE`](assets/icons/LICENSE)) and are trademarks of their respective owners.

### 3. Interactive Terminal UI (`ratatui`)

```bash
ai-usage tui
ai-usage tui --interval 60   # seconds; default 120, minimum 15
```

Keys: `r` refresh now, `d` toggle compact/detailed summary preview, `q` (or `Esc` / `Ctrl-C`) quit.

### 4. Optional: Claude Code `statusLine` Hook (Fallback / Terminal Bar)

Live Claude Code quotas work out-of-the-box via OAuth (`/api/oauth/usage`). You can also register `ai-usage claude-hook` as Claude Code's `statusLine` command as an offline/429 fallback and terminal status line:

```bash
ai-usage install-claude-hook
# Optional: specify the binary path explicitly (filename must start with `ai-usage`)
ai-usage install-claude-hook --binary /path/to/ai-usage
# To remove later:
ai-usage install-claude-hook --uninstall
```

Safety details:
- Writes `~/.claude/settings.json` atomically while preserving key order, symlinks, and file permissions.
- Chains any existing `statusLine` command instead of replacing it, and preserves options such as `padding`.
- Saves a backup at `~/.claude/settings.json.ai-usage-tracker.bak` only when adding the hook (reinstalling or uninstalling leaves the pre-hook backup intact).
- Uninstalling restores your previous `statusLine` command and its options, or removes `statusLine` if there wasn't one. (For hooks installed by an earlier version, the command comes back but options such as `padding` may not.)
- Refuses to modify hand-customized `statusLine` commands that wrap `claude-hook`, prompting you to edit them manually instead of clobbering them.

### 5. Auto-Start Menu Bar at Login (macOS LaunchAgent)

```bash
ai-usage install-launchagent
# Optional flags:
ai-usage install-launchagent --interval 180 --detailed --binary /path/to/ai-usage
# To stop and remove:
ai-usage install-launchagent --uninstall
```

The LaunchAgent is written under `~/Library/LaunchAgents/` and records the path of the binary you ran (override with `--binary <path>`), so run it again if you move the binary. Logs go to `~/Library/Logs/ai-usage-tracker`.

The app is restarted only after a crash (`KeepAlive.SuccessfulExit = false`), so **Quit** (`⌘Q`) stays quit until your next login. If you installed the LaunchAgent with an earlier version that restarted the app after Quit, run `install-launchagent` again (with the same options) to update it.

## Cache & Privacy

On macOS, state is cached under `~/Library/Caches/ai-usage-tracker/` (or `$XDG_CACHE_HOME/ai-usage-tracker` on Linux):

- `last-report.json` — Most recent `UsageReport` (used for instant startup and carry-over on transient errors)
- `claude-oauth.json` — Cached Claude quota percentages, reset times, and 429 backoff timestamp
- `claude-status.json` — Latest snapshot captured by `claude-hook`
- `claude-jsonl-index.json` — Per-file `(mtime, size)` index of recent `~/.claude/projects` logs

No OAuth tokens, API keys, or account credentials are ever logged, printed, passed on command-line arguments, or written to cache files.

## Architecture

New to the codebase? Read the **[Developer Study & Learning Guide](docs/LEARNING_GUIDE.md)** for a 15-minute guided tour, data-flow diagram, design explanations (no-`tokio` threading, pipe deadlocks, AppKit FFI, safe config patching), Rust concept map, and a checklist for adding new providers.

- `src/main.rs` — Command-line parsing (`clap`).
- `src/model.rs` — Unified `QuotaBucket`, `ProviderSnapshot`, `UsageReport`, free-plan ordering, progress bars, reset countdowns, and menu bar formatting.
- `src/providers/mod.rs` & `src/cache.rs` — Parallel collection with timeouts, last-known-value carry-over, and atomic JSON cache.
- `src/providers/antigravity.rs` — Runs `agy usage --json` with a 35s timeout and parses model groups.
- `src/providers/codex.rs` — Speaks JSON-RPC over stdio to `codex app-server` in read-only mode.
- `src/providers/claude.rs` — Queries Claude OAuth usage API with cooldown/429 backoff, falls back to `statusLine` cache and incremental `~/.claude/projects` JSONL index, and implements `claude-hook`.
- `src/providers/grok.rs` — Speaks ACP JSON-RPC (`_x.ai/billing`) over stdio to `grok agent --no-leader stdio`.
- `src/menubar.rs` — Native macOS `NSStatusBar` app (`objc2-app-kit` + `tao` + `muda`) using `ActivationPolicy::Accessory`, provider logos with bold colored `NSAttributedString` bars, VoiceOver labels, and a background polling worker.
- `assets/icons/` — Provider logo SVGs (embedded in the binary at build time) and their MIT license.
- `src/tui.rs` & `src/cli_view.rs` — `ratatui` dashboard and ANSI terminal output.
- `src/setup.rs` — Safe `~/.claude/settings.json` hook installer/uninstaller and macOS LaunchAgent generator.

## Environment Overrides

- `ANTIGRAVITY_CLI_PATH` — Override path to `agy`
- `CODEX_CLI_PATH` — Override path to `codex`
- `GROK_CLI_PATH` — Override path to `grok`
- `AI_USAGE_TRACKER_CACHE_DIR` — Override cache directory (defaults to `~/Library/Caches/ai-usage-tracker` on macOS)
- `NO_COLOR` — Disable ANSI color output in CLI summary mode

The LaunchAgent does not copy these variables into its environment.
