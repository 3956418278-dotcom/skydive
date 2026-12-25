# Skydive

High-performance, cursor-isolated Linux X11 computer-use engine and MCP server written in Rust.

Skydive lets AI agents read and operate native Linux desktop applications without hijacking the user's physical mouse pointer, combining event-driven AT-SPI2 accessibility perception, a sub-millisecond local instant layer, an optional local OpenAI-compatible L2 model cascade, MIT-SHM screenshots/overlays, XInput2 MPX virtual devices, isolated Xephyr sandboxes, and context-aware safety guardrails.

## Highlights

- **Accessibility-first perception (`window_text` + `diff_from_last`)**:
  - Event-driven AT-SPI2 `TreeFreshness` cache (0 ms warm walks) with PID-direct concurrent traversal and superset region reuse.
  - Compact top-to-bottom reading-order listings mixing `# Headings`, static text, stable element IDs (`m1`, `m2`, …), switch states `(on)`/`(off)`, `find` full-word search (±2 context lines), and concurrent **closed menu bar** discovery.
  - Incremental `diff_from_last` mode (`+` / `-` lines) to cut repeated multi-turn token usage.
- **3-tier Cascade (`skydive_do`)**:
  - **L1 Fast Path (<1 ms end-to-end, zero A11y walk)**: bilingual (EN/ZH) scrolling, per-app shortcuts (`config/keymap.toml`), typing, window tiling/state, keystrokes, URL opening, and Freedesktop `.desktop` app launching/focusing.
  - **L1 UI Match**: visual pointing, state-aware switch toggling, exact control clicks, and closed menu invocation.
  - **L2 Optional Local LLM**: connects to any local OpenAI-compatible endpoint (Ollama, llama.cpp, vLLM, LM Studio, etc.) with fail-fast circuit breaker, `<think>` stripping, and strict anti-prompt-injection validation.
  - **L3 MCP Agent**: full `skydive_observe` + `skydive_act` + `skydive_guide` toolset over persistent Unix domain socket RPC.
- **Independent cursor & isolated sandbox**:
  - Ephemeral XInput2 MPX master pointer/keyboard backed by `/dev/uinput` floating slaves—zero extra cursor on screen while idle and zero hijacking of the user's cursor.
  - On-demand `Xephyr` sandbox with private D-Bus and automatic idle reaping.
- **Fast capture & gliding visual guidance**:
  - Concurrent AT-SPI2 + MIT-SHM capture, fast 128-bit frame cache (`VisionCache`), adaptive JPEG quality, and off-lock `spawn_blocking` encoding.
  - Click-through ARGB overlay with MIT-SHM dirty-rect uploads, gliding labeled agent cursor (`Tag` / `Ring` / `Glow`), highlight boxes, arrows, CJK+Latin callouts, spotlights, and step badges.
- **Defense-in-depth safety**:
  - Pre-flight policy gate over full action batches and snapshot history before step 0 runs.
  - Hard-blocks visible system auth prompts (`polkit`, `gcr-prompter`, `pinentry`, `kwalletd`), blocks reading/acting on password managers (`KeePassXC`, `1Password`, `Bitwarden`, etc.) and redacts them from screenshots.
  - Confirms destructive commands/labels, shell/interpreter launches, terminal/chat `Return` and `Send` actions, permission-grant buttons (`Allow`, `Authorize`, `Trust`), affirmative clicks in risky dialogs, and risky shortcuts (`Ctrl+q`, `Alt+F4`, `Shift+Delete`).
  - Hardware double-Space emergency stop monitored directly via physical `evdev` keyboards, plus private `0700`/`0600` `SO_PEERCRED`-verified Unix socket IPC.

## Architecture

| Crate | Role |
|---|---|
| `skydive-core` | Pure domain models, OS-agnostic ports (`DisplayBackend`, `InputDriver`, `A11yProvider`, `OverlayRenderer`, `LocalPlannerPort`, etc.), and strict config loader |
| `skydive-kernel` | `SkydiveKernel`, `ModeRouter`, `PerceptionEngine`, `WindowText` & diff engine, `InstantLayer`, `BatchExecutor`, `GuidanceController`, `PolicyEngine`, and `AuditLogger` |
| `skydive-adapter-linux-x11` | Native X11 (`x11rb`) MIT-SHM/DAMAGE/XFixes/XInput2 MPX, `/dev/uinput`, `evdev` kill switch, `zbus` AT-SPI2 client, `.desktop` `LinuxAppIndex`, and `Xephyr` sandbox |
| `skydive-daemon` | Single-instance local RPC daemon (`daemon.sock`) + zero-dependency OpenAI-compatible L2 local planner |
| `skydive-mcp` | Stdio MCP server with persistent reconnecting Unix socket client |
| `skydive-cli` | CLI for `doctor`, `look`, `do`, `observe`, `guide-demo`, `cursor-demo`, `bench`, `bench-idle`, `audit`, and `cleanup` |

See [docs/architecture.md](docs/architecture.md) for deeper design details.

## Requirements (Linux X11)

- Rust toolchain (`cargo`, Rust 1.75+)
- Linux X11 session with MIT-SHM, DAMAGE, XInput2 >= 2.2, and XFixes extensions
- Access to `/dev/uinput` and `/dev/input/event*` (typically via `input` / `uinput` groups) for MPX virtual devices and hardware double-Space emergency stop
- AT-SPI2 session bus enabled (`org.a11y.Bus`)
- Optional: `Xephyr` for isolated sandbox mode, `tesseract` for OCR fallback

## Build & Install

```bash
cargo test --workspace
cargo build --release

mkdir -p ~/.local/bin
install -m 755 target/release/skydive-daemon ~/.local/bin/skydive-daemon
install -m 755 target/release/skydive-mcp    ~/.local/bin/skydive-mcp
install -m 755 target/release/skydive-cli    ~/.local/bin/skydive-cli
```

## Quick Start

```bash
# Start daemon (or let skydive-mcp auto-spawn it on first tool call)
skydive-daemon &

# Check host capabilities, AT-SPI2, evdev keyboards, and cursor isolation
skydive-cli doctor

# Fast text-only window reading (cached warm reads take ~1 ms)
skydive-cli look firefox
skydive-cli look firefox --diff
skydive-cli look systemsettings --find "help"

# Sub-millisecond instant commands (English & Chinese)
skydive-cli do "scroll down"
skydive-cli do "left half" --preview

# Gliding cursor demo & live latency benchmark
skydive-cli cursor-demo
skydive-cli bench
skydive-cli bench-idle 3
```

## Optional Local L2 Planner Configuration

Create `~/.config/skydive/policy.toml` (`chmod 600`) to connect any local OpenAI-compatible server (e.g., Ollama, llama.cpp, vLLM, LM Studio) as the L2 planner between L1 instant rules and L3 MCP agents:

```toml
[local_planner]
enabled = true
base_url = "http://127.0.0.1:11434/v1"
model = "auto" # auto-discovers via GET /v1/models, or pin a specific model ID
disable_thinking = true
timeout_ms = 6000
connect_timeout_ms = 150
max_tokens = 512
```

You can also override via environment variables (`SKYDIVE_LOCAL_LLM_URL`, `SKYDIVE_LOCAL_LLM_MODEL`, `SKYDIVE_LOCAL_LLM_ENABLED`). Non-loopback endpoints are refused unless `allow_remote = true`, and every action planned by the local model still passes through the full `PolicyEngine` pre-flight safety gate.

## MCP Integration

Register `skydive-mcp` in your MCP client (see [plugin/mcp_config.json](plugin/mcp_config.json)):

```json
{
  "mcpServers": {
    "skydive-computer-use": {
      "command": "skydive-mcp",
      "args": []
    }
  }
}
```

Available MCP tools: `skydive_observe`, `skydive_act`, `skydive_do`, `skydive_windows`, `skydive_guide`, `skydive_wait`, `skydive_clipboard`, `skydive_session`, and `skydive_policy`.

## License & Credits

MIT License — see [LICENSE](LICENSE) and [NOTICE](NOTICE). Inspired in part by [Skyfall](https://github.com/PycKamil/skyfall) (MIT).
