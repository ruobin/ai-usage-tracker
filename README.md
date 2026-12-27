# ai-usage-tracker

Single-binary Rust monitor for **Claude Code**, **Codex**, **Antigravity**, and **Grok** quota usage — available as a **native macOS top-right menu bar app**, an interactive **terminal UI (TUI)**, and a **CLI / JSON** tool.

## How Data Is Collected

| Provider | Source | Notes |
|---|---|---|
| **Antigravity** | `agy usage --json` | Official CLI JSON output; tracks both Gemini Models and 3P (Claude/GPT) 5h & weekly pools. |
| **Codex** | `codex -s read-only -a never app-server` | Official JSON-RPC (`account/read` + `account/rateLimits/read`); reports exact used % and reset times without burning tokens. |
| **Claude Code** | OAuth usage API (`/api/oauth/usage`; token from the macOS Keychain, or `~/.claude/.credentials.json` elsewhere) → `statusLine` cache → incremental JSONL index | Reads Claude Code's OAuth token strictly in-memory (never logged or written to disk) with a 3-minute cooldown & automatic 10-minute 429 backoff; falls back cleanly to `statusLine` cache and `~/.claude/projects` JSONL stats. |
| **Grok** | `grok agent --no-leader stdio` (`_x.ai/billing`) | Official Grok Build ACP JSON-RPC extension method; reports plan tier, quota usage %, reset time, and prepaid credit balance (requires active `grok login`). Hidden from the menu bar, TUI, and CLI until Grok is installed and signed in; `--json` still reports it as `not_configured`. |

## Build & Install

Requires Rust 1.85 or newer (edition 2024). The menu bar app and LaunchAgent are macOS only.

```bash
cargo build --release
```

Binary output: `target/release/ai-usage` (optionally symlink or copy to `~/.local/bin/ai-usage`).

## Usage

### 1. One-shot CLI summary (or JSON)

```bash
./target/release/ai-usage
./target/release/ai-usage --json
./target/release/ai-usage --force   # skip Claude's 3-minute cooldown and 429 backoff
```

`ai-usage status` (and `status --json`) does the same as running with no subcommand. `--force` applies only to this one-shot summary and goes before `status` if you use it.

The CLI and TUI label providers `CL` (Claude), `CX` (Codex), `AG` (Antigravity) and `GK` (Grok) in their one-line summary, for example `CL 20% · CX 32% · AG 26% · GK 9%`.

- Providers on a free plan are listed last in the menu bar, TUI, CLI and copied summary. A provider that reports no plan is not treated as free.
- `--json` includes all four providers in a fixed order (Claude, Codex, Antigravity, Grok).
- Quota kept from an earlier fetch because a live refresh failed or was rate-limited is labelled cached (`cached` in the dropdown menu, `CACHED` in the CLI and TUI, `"fallback"` in JSON; the status bar itself does not mark it). The same label marks Claude when only local JSONL activity is available. Numbers from the `statusLine` hook show how long ago they were captured.

### 2. macOS Top-Right Menu Bar App (No Dock Icon)

```bash
./target/release/ai-usage menubar
# Optional flags:
./target/release/ai-usage menubar --interval 180 --detailed
```

The menu bar shows each provider's logo (not the letter codes) followed by a mini bar and the highest used percentage in its primary pool. Bars are green below 50%, yellow at 50–79% and red at 80% or more. Hover to see provider names and reset times.

- **Compact** (default): `[Claude] ▂20%   [Codex] ▃32%   [Antigravity] ▃26%   [Grok] ▁9%`, where each `[name]` stands for that logo.
- **Detailed** (`--detailed` or toggle from the menu): adds the highest secondary pool where there is one, such as Antigravity's 3P models: `[Antigravity] ▃26%/█100%`. Claude's Opus/Sonnet weekly limits and extra Codex limits count as secondary pools too.
- Without quota figures a provider shows `n/a`, `err`, or for Claude its local 5-hour token count (such as `~1.4M`) or `idle`.

Click the status item for full per-window bars (5h/7d/30d, depending on the provider) and reset countdowns, **Refresh Now** (⌘R), **Copy Plain Summary**, the display mode, the refresh interval (1, 2, 3, 5 or 10 minutes; default 3), the Claude hook installer and **Quit** (⌘Q). The shortcuts work while the menu is open. `--interval` takes seconds (minimum 30). Display and interval changes made in the menu last until the app exits.

Logos come from [Lobe Icons](https://github.com/lobehub/lobe-icons) (MIT, see [`assets/icons/LICENSE`](assets/icons/LICENSE)) and are trademarks of their respective owners.

### 3. Interactive Terminal UI (`ratatui`)

```bash
./target/release/ai-usage tui
./target/release/ai-usage tui --interval 60   # seconds; default 120, minimum 15
```

Keys: `r` refresh now, `d` toggle compact/detailed summary preview, `q` (or Esc / Ctrl-C) quit.

### 4. Optional: Claude Code `statusLine` Hook (Fallback / Terminal Bar)

Live Claude Code quotas work out-of-the-box via macOS Keychain OAuth (`/api/oauth/usage`). You can also register `ai-usage claude-hook` as Claude Code's `statusLine` command (automatically backs up `~/.claude/settings.json` to `~/.claude/settings.json.ai-usage-tracker.bak` and chains any existing `statusLine` command) as an offline/429 fallback and terminal status line:

```bash
./target/release/ai-usage install-claude-hook
# To remove later:
./target/release/ai-usage install-claude-hook --uninstall
```

Uninstalling puts your previous `statusLine` command and its options back, or removes the entry if there wasn't one. For hooks installed by an earlier version, the command comes back but options such as `padding` may not. The `.bak` file holds your settings from just before the hook was last added; uninstalling, or installing over an existing hook, doesn't overwrite it.

### 5. Auto-Start Menu Bar at Login (macOS LaunchAgent)

```bash
./target/release/ai-usage install-launchagent
# To stop and remove:
./target/release/ai-usage install-launchagent --uninstall
```

It accepts `--interval` and `--detailed` like `menubar`. The LaunchAgent records the path of the binary you ran (override with `--binary <path>`), so run it again if you move the binary. Logs go to `~/Library/Logs/ai-usage-tracker`.

The app is restarted only after a crash, so **Quit** stays quit until your next login. If you installed the LaunchAgent with an earlier version that restarted the app after Quit, run `install-launchagent` again (with the same options) to update it.

## Architecture

- `src/main.rs` — Command-line parsing.
- `src/model.rs` — Unified `QuotaBucket`, `ProviderSnapshot`, `UsageReport`, progress bars, reset countdowns, and menu bar formatting.
- `src/providers/mod.rs` & `src/cache.rs` — Parallel collection, last-known-value carry-over, and the on-disk cache.
- `src/providers/antigravity.rs` — Runs `agy usage --json` with a hard timeout and parses model groups.
- `src/providers/codex.rs` — Speaks JSON-RPC over stdio to `codex app-server` in read-only mode.
- `src/providers/claude.rs` — Queries Claude OAuth usage API with cooldown/429 backoff, falls back to `statusLine` cache and incremental `~/.claude/projects` JSONL index, and implements `claude-hook`.
- `src/providers/grok.rs` — Speaks ACP JSON-RPC (`_x.ai/billing`) over stdio to `grok agent --no-leader stdio`.
- `src/menubar.rs` — Native macOS `NSStatusBar` app (`objc2-app-kit` + `tao` + `muda`) using `ActivationPolicy::Accessory`, provider logos with bold colored `NSAttributedString` bars, and a background polling worker.
- `assets/icons/` — Provider logo SVGs (embedded in the binary at build time) and their license.
- `src/tui.rs` & `src/cli_view.rs` — `ratatui` dashboard and ANSI terminal output.
- `src/setup.rs` — Safe `~/.claude/settings.json` hook installer and macOS LaunchAgent generator.

## Environment Overrides

- `ANTIGRAVITY_CLI_PATH` — Override path to `agy`
- `CODEX_CLI_PATH` — Override path to `codex`
- `GROK_CLI_PATH` — Override path to `grok`
- `AI_USAGE_TRACKER_CACHE_DIR` — Override cache directory (defaults to `~/Library/Caches/ai-usage-tracker` on macOS)

The LaunchAgent does not copy these variables into its environment.
