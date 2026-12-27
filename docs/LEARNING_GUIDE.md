# Developer Study & Learning Guide

This guide walks you through `ai-usage-tracker` from zero to comfortable contributor in ~15–20 minutes. The entire codebase is **~4,900 lines of Rust** across 12 source files, with no async runtime (`tokio`) and zero hidden framework magic.

---

## 1. Big-Picture Architecture

Every mode in `ai-usage-tracker` shares one pipeline: **collect in parallel → normalize into `UsageReport` → render**.

```text
                        ┌──────────────────────┐
                        │     src/main.rs      │  (clap CLI dispatch)
                        └──────────┬───────────┘
         ┌─────────────────────────┼─────────────────────────┐
         ▼                         ▼                         ▼
   One-shot / TUI            macOS Menu Bar            Setup / Hooks
   cli_view.rs / tui.rs       menubar.rs             setup.rs / claude-hook
         │                         │
         └────────────┬────────────┘
                      ▼
        ┌───────────────────────────┐
        │   src/providers/mod.rs    │  collect_all(force_live)
        │   (4 OS threads + cache)  │
        └─┬───────┬───────┬───────┬─┘
          ▼       ▼       ▼       ▼
       claude   codex    agy    grok     (each returns ProviderSnapshot)
          └───────┴───┬───┴───────┘
                      ▼
        ┌───────────────────────────┐
        │       src/model.rs        │  UsageReport { generated_at, providers }
        │   (unified domain model)  │  + visibility, sorting, bars, formatting
        └─────────────┬─────────────┘
                      ▼
        ┌───────────────────────────┐
        │       src/cache.rs        │  atomic JSON writes in ~/Library/Caches/
        └───────────────────────────┘
```

The key design principle: **providers never know how they will be displayed, and views never know how data was fetched.** Everything meets at `UsageReport` in `src/model.rs`.

---

## 2. Recommended Reading Order (15-Minute Code Tour)

Read the files in this order so each layer builds cleanly on the last:

| Order | File | Lines | What to focus on |
|---:|---|---:|---|
| 1 | `src/model.rs` | ~575 | **Start here.** `ProviderId`, `ProviderStatus`, `QuotaBucket`, `ProviderSnapshot`, `UsageReport`. Notice `visible_providers()`, `is_free_plan()`, `headline_used_pct()`, and `UsageSeverity`. |
| 2 | `src/main.rs` | ~130 | Thin CLI router (`clap` derive macros). Maps all 6 subcommands to module entry points. |
| 3 | `src/cache.rs` | ~60 | Atomic JSON persistence (`write_json_atomic` writes to `.tmp.<pid>` then `fs::rename`). |
| 4 | `src/providers/mod.rs` | ~270 | Parallel fan-out (`collect_all`), transient-error preservation (`carry_over_previous`), `PATH` discovery for macOS LaunchAgents (`find_binary`), and timeout-safe subprocess runner (`run_command_with_timeout`). |
| 5 | `src/providers/antigravity.rs` | ~215 | **Simplest provider.** Runs `agy usage --json`, parses nested groups/buckets, converts `remaining_fraction` → `used_pct`. |
| 6 | `src/providers/codex.rs` | ~410 | **Stdio JSON-RPC.** Two-step handshake (`initialize` → wait for `id:1` → `initialized` + `account/read` + `account/rateLimits/read`), matching responses by `id` regardless of arrival order. |
| 7 | `src/providers/grok.rs` | ~525 | **ACP JSON-RPC + flexible parsing.** Queries `_x.ai/billing`, distinguishes signed-out (`ProviderStatus::NotConfigured`) from real errors, and handles multiple payload shapes. |
| 8 | `src/providers/claude.rs` | ~990 | **Layered fallback chain.** Keychain OAuth (`/api/oauth/usage`) with 55s cooldown (auto-bypassed when a reset boundary passes) & 10-min 429 backoff + live `statusLine` hook overlay whenever newer → incremental `(mtime, size)` JSONL log scanner. |
| 9 | `src/cli_view.rs` | ~105 | **Simplest renderer.** One-shot terminal table using ANSI colors (`NO_COLOR` respected). |
| 10 | `src/tui.rs` | ~345 | **Interactive terminal UI.** `ratatui` + `crossterm` event loop with non-blocking background fetch thread via `mpsc::channel`, content-sized cards, and keybindings (`r`, `d`, `q`). |
| 11 | `src/menubar.rs` | ~820 | **Native macOS menu bar.** `tao` event loop (`ActivationPolicy::Accessory`), AppKit `NSStatusBar` + `NSMenu` via `objc2-app-kit`, SVG logo tinting, and `NSAttributedString` colored bars. |
| 12 | `src/setup.rs` | ~540 | **Installers.** Atomic `~/.claude/settings.json` patching (preserving key order, symlinks, permissions, and chained commands) + macOS `LaunchAgent` plist generation. |

---

## 3. Deep Dive: Key Engineering Patterns & "Why It's Written This Way"

### A. Plain OS Threads Instead of `tokio`
This app does 4 short I/O tasks every 2–3 minutes. Using `std::thread::spawn` + `std::sync::mpsc` + synchronous `ureq` instead of an async runtime keeps dependencies lean, avoids `Send`/`'static` async ceremony, and plays nicely with macOS AppKit's synchronous main-thread run loop.

### B. Avoiding Subprocess Pipe Deadlocks (`src/providers/mod.rs`)
In `run_command_with_timeout`, `stdout` and `stderr` are drained on dedicated threads **while** `wait_with_timeout` polls `child.try_wait()`.
- **Why:** OS pipes have a ~64 KB buffer. If a child process (like `agy`) writes verbose startup logs to `stderr` and the parent waits for exit before reading, the child blocks forever writing to a full pipe. Draining concurrently eliminates that deadlock.

### C. Why `find_binary` Checks Hardcoded Paths (`src/providers/mod.rs`)
When macOS launches a `LaunchAgent` at login, it gives it a stripped-down `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`) that omits `~/.local/bin`, `~/.grok/bin`, and `/opt/homebrew/bin`. `find_binary` and `enriched_path_env` check env overrides, `PATH`, and those standard directories so background menu bar refreshes find `agy`, `codex`, and `grok` reliably.

### D. Transient-Error Carry-Over (`carry_over_previous` in `src/providers/mod.rs`)
If a background poll fails (e.g., laptop just woke from sleep and timed out), `carry_over_previous` inspects `last-report.json`:
- If the provider previously had quota buckets, it restores them with `ProviderStatus::Fallback` (`cached`) and attaches the error to `note` instead of wiping the menu bar to `err`.
- It preserves `plan` even without buckets so free-plan providers don't jump around in display order.
- If Grok was previously `NotConfigured` (signed out) and now times out offline, it stays `NotConfigured` (hidden) instead of suddenly surfacing as an error.

### E. Incremental JSONL Indexing (`src/providers/claude.rs`)
`~/.claude/projects/` can hold hundreds of megabytes of session logs. Re-parsing every line on every poll took ~30 seconds of CPU and starved other collectors.
- `scan_local_jsonl_stats_cached` stores a per-file index (`claude-jsonl-index.json`) keyed by `(path, mtime_secs, byte_len)`.
- Unchanged files are skipped completely; only newly modified JSONL files are streamed line-by-line (with a fast substring pre-filter before `serde_json::from_str`), dropping refresh time to milliseconds.

### F. Native macOS Menu Bar in Rust (`src/menubar.rs`)
Four subtle macOS AppKit details make the menu bar work cleanly across Light/Dark Mode and multi-monitor setups:
1. **No Dock icon:** `event_loop.set_activation_policy(ActivationPolicy::Accessory)` hides the app from the Dock and Cmd-Tab switcher.
2. **Thread safety (`MainThreadMarker`):** AppKit UI calls must run on the main thread. A background worker thread polls providers on `cmd_rx.recv_timeout(poll_every)` and pushes `UserEvent::ReportReady(report)` back to the main thread via `tao`'s `EventLoopProxy`. Changing the interval restarts the wait without forcing an unnecessary fetch.
3. **Keeping `muda::Menu` alive:** `status_item.setMenu(...)` holds a pointer to the `NSMenu` created by `muda::Menu`. Storing the current `Menu` in `active_menu: Option<Menu>` ensures Rust doesn't drop it while attached.
4. **Adaptive SVG logos inside `NSAttributedString`:** Standard `NSTextAttachment` images ignore macOS template tinting. `provider_icon` wraps each embedded SVG (`include_bytes!`) in `NSImage::imageWithSize_flipped_drawingHandler` using `NSColor::labelColor()` + `NSCompositingOperation::SourceAtop`, so AppKit re-tints the logo at draw time for light or dark menu bars. Because logos carry no text, `update_status_bar_button` also sets VoiceOver accessibility labels.

### G. Defensive Config Editing (`src/setup.rs`)
Modifying a user's `~/.claude/settings.json` is risky if done casually. `src/setup.rs` enforces five safeguards:
1. **`serde_json` `preserve_order` feature** keeps the user's JSON key ordering intact.
2. **Atomic writes** (`write_settings`) follow symlinks (for dotfile managers), preserve file permissions, write to a temp file, and atomically rename.
3. **Pre-hook backup:** `.bak` is written only when first installing the hook, never overwritten on reinstall/uninstall.
4. **Exact hook parsing (`parse_hook_command`):** Uses a proper POSIX shell word splitter (`shell_split`) rather than brittle substring checks. Chaining preserves both the previous command and options like `padding`, and uninstalling puts them back.
5. **Refuses to clobber custom hooks:** If a user manually edited their `statusLine` to wrap `claude-hook` (e.g., piping to `tee`), `runs_hook` detects it and returns an error instead of overwriting their edits.

---

## 4. Rust Concepts Used (Quick Map for Java / TypeScript / Go Devs)

If you are new to Rust, these are the exact language features you will see in this codebase:

- **Enums with data (tagged unions):** See `UserEvent`, `WorkerCmd`, and `ItemStyle` in `src/menubar.rs`. Exhaustive `match` forces you to handle every state.
- **`Option<T>` & `Result<T, E>` combinators:** Heavy use of `.and_then(...)`, `.or_else(...)`, `.map(...)`, `.is_some_and(...)`, and `?` for early error returns (`anyhow::Result` handles mixed error types cleanly).
- **Ownership across threads:** `thread::spawn(move || ...)` moves owned values (`tx`, `force_live`, piped `ChildStdout`) into worker threads; the compiler guarantees no shared mutable state bugs.
- **Conditional compilation:** `#[cfg(target_os = "macos")]` isolates AppKit/LaunchAgent code so the CLI and TUI still compile cleanly on Linux. `#[cfg(test)]` keeps unit tests right next to the parsers they verify.
- **Scoped `unsafe`:** The entire codebase is safe Rust **except** FFI calls into Objective-C AppKit in `src/menubar.rs` (extern statics like `NSFontAttributeName` and pointer bridges to `NSMenu`).

---

## 5. Testing & Local Experimentation

Run all unit tests (no network or live CLIs needed — all 27 tests run in <0.1s):

```bash
cargo test
```

Run tests for a single module while studying or editing:

```bash
cargo test model::
cargo test providers::claude::
cargo test setup::
```

Test `claude-hook` safely without touching your real cache directory:

```bash
printf '{"model":{"display_name":"Claude Opus"},"context_window":{"used_percentage":22.0},"rate_limits":{"five_hour":{"used_percentage":24.0,"resets_at":1799000000},"seven_day":{"used_percentage":40.0,"resets_at":1799500000}}}' \
  | AI_USAGE_TRACKER_CACHE_DIR=/tmp/ai-usage-dev cargo run -- claude-hook
cat /tmp/ai-usage-dev/claude-status.json
```

Inspect the normalized JSON contract directly:

```bash
cargo run -- --json
```

---

## 6. How to Add a New Provider (Checklist)

To add a 5th provider (for example, `Cursor` or `Gemini`):

1. **`src/model.rs`** — Add a variant to `ProviderId`, implement `display_name()` and `short_code()`, and decide whether it should hide when `NotConfigured` (see `ProviderSnapshot::is_visible()`).
2. **`src/providers/<name>.rs`** — Implement `pub fn collect() -> ProviderSnapshot` returning normalized `QuotaBucket`s (`used_pct` in `0.0..=100.0`, `is_primary_group`, `resets_at`), plus unit tests with sample payloads.
3. **`src/providers/mod.rs`** — Declare `pub mod <name>;` and spawn its thread inside `collect_all`.
4. **`assets/icons/<name>.svg`** — Add a monochrome SVG icon (and note its license in `assets/icons/LICENSE`).
5. **`src/menubar.rs`** — Match the new `ProviderId` in `provider_icon()` and add it to the `every_provider_icon_decodes` test.
6. **`README.md`** — Document the provider's data source, env override (if any), and caveats.

---

## 7. Starter Exercises to Build Muscle Memory

1. **Change severity thresholds:** Make yellow start at `60%` instead of `50%` in `UsageSeverity::from_used_pct` (`src/model.rs`) and update `formats_windows_bars_and_severity`.
2. **Add a `--provider <name>` filter flag:** Add an optional CLI flag in `src/main.rs` to print only one provider in `cli_view::print_report`.
3. **Add a new menu bar refresh interval:** Add an `"Every 15 minutes"` option (`900` seconds) in `src/menubar.rs` and trace how `WorkerCmd::SetInterval` updates the polling loop without triggering an extra fetch.
