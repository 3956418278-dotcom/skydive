# Skydive Architecture

Skydive separates pure, OS-agnostic orchestration (**Core + Kernel**) from OS-specific display, input, accessibility, overlay, app resolution, and kill-switch implementations (**Adapters**), combining Linux X11 independent-cursor isolation with Skyfall's accessibility-first perception, event-driven caching, instant-layer execution, and safety architecture.

```text
AGY Host (MCP stdio)
  └── skydive-mcp (persistent reconnecting Unix socket client)
        │  Unix Domain Socket (length-prefixed JSON)
        ▼
  skydive-daemon (entry point: config, flock, orphan reaper, idle reaper)
        ├── skydive-kernel (OS-agnostic)
        │     ├── ModeRouter         (defaults to MainDesktop; auto-routes Sandbox)
        │     ├── PerceptionEngine   (stable Element IDs, SHA-256 VisionCache, SoM badges, 3-frame ring)
        │     ├── WindowText         (top-to-bottom text + controls listing, `find` ±2 context + closed menus)
        │     ├── InstantLayer       (sub-ms EN/ZH grammar, per-app keymap, .desktop AppIndex, switch/menu match)
        │     ├── BatchExecutor      (live relocation, twin disambiguation, occlusion guard, gliding cursor, undo hints)
        │     ├── PolicyEngine       (SystemPrompts, keepsSecrets, risky dialogs, permission buttons, SHA-256 tokens)
        │     ├── GuidanceController (box, arrow, callout, spotlight, gliding AgentCursor, steps)
        │     └── AuditLogger        (rotating JSONL)
        ├── skydive-core (OS-agnostic domain types, configs & port traits)
        └── skydive-adapter-linux-x11 (Linux X11 dual-mode backend)
              ├── X11Context:  Pipelined 1-RTT list_windows, _NET_CLIENT_LIST_STACKING occlusion check, cached TS helper
              ├── AtSpiClient: PID-direct concurrent wave walk, D-Bus signal TreeFreshness cache (0ms warm), ClosedMenus, readback-verified set_text
              ├── Overlay:     32-bit ARGB XFixes click-through + MIT-SHM dirty-rect PutImage + Skyfall Tag/Ring/Glow AgentCursor
              ├── MainDesktop: Ephemeral XI2 MPX master pair + /dev/uinput + ICCCM clipboard preservation
              ├── Sandbox:     Xephyr + native Rust MiniWm + private D-Bus + XTest
              ├── AppIndex:    Freedesktop `.desktop` scanner with bilingual aliases
              └── KillSwitch:  evdev AsyncFd physical double-Space monitor (0% idle CPU)
```

## Resource & Performance Guarantees

- **Zero idle polling**: Screen capture is on-demand; `DAMAGE` settle waits use `poll()`; `evdev` uses Tokio `AsyncFd` (`epoll`); AT-SPI2 `TreeFreshness` uses D-Bus signal subscriptions; clipboard blocks on `mpsc::recv()` unless serving selection; overlay unmaps and parks on `mpsc::recv()` when empty.
- **Zero SysV SHM leaks**: Capture and overlay MIT-SHM segments are marked `IPC_RMID` immediately after X server attach so the kernel reclaims memory even on `SIGKILL`.
- **Dirty-rect MIT-SHM overlay**: Only clears, swizzles, and blits `prev_dirty ∪ curr_dirty` instead of uploading 8.3 MB/frame over X11 wire protocol.
- **Event-driven caches**: `TreeFreshness` delivers 0 ms warm a11y walks; `VisionCache` skips resize/SoM/JPEG encode on unchanged frames; `list_windows` pipelines all X11 queries in 1 RTT.
