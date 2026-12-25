---
name: skydive-computer-use
description: Operate desktop applications, inspect UI state, render click-through visual guidance, and manage isolated sandbox sessions via the native Rust Skydive MCP tools.
---

# Skydive Computer Use Playbook

Skydive provides fast, cursor-isolated Linux X11 desktop automation and non-intrusive visual guidance without hijacking the user's mouse cursor, incorporating Skyfall's accessibility-first perception, event-driven caching, instant-layer commands, gliding cursor feedback, and context-aware safety guardrails.

## Core Principles

1. **Fast Text-First Look (`window_text` & `diff_from_last`) -> Batch Act -> Verify**:
   - Call `skydive_observe(include_screenshot=false, compact=true)` first when you only need to read a window's text and controls: it uses the event-driven AT-SPI2 `TreeFreshness` cache (~0 ms warm!) and returns a clean top-to-bottom `window_text` with stable element IDs (`m1`, `m2`, ...), switch states `(on)`/`(off)`, and dialog text.
   - On follow-up checks of the same window, pass `diff_from_last: true, compact: true` to receive only incremental `+`/`-` UI changes instead of repeating the whole page.
   - Pass `app: "chrome"` to inspect a specific running app, or `find: "export pdf"` to filter matching lines (±2 lines of context) plus matching **closed menu bar commands**.
   - Request screenshots (`include_screenshot=true`) when visual layout, icons, or non-accessible canvases matter; unchanged frames hit the fast `VisionCache` automatically and password managers are redacted.
   - Use `skydive_do` for fast single-step commands (scroll, per-app shortcuts, open app/URL, window tiling, switch toggle, exact click/closed menu, or visual pointing): fast commands skip AT-SPI2 completely (<1 ms end-to-end), falling back to UI matching and optional local L2 model planning.
2. **Compound Batches & Rich Actions (`skydive_act`)**:
   - Group related UI steps into one `skydive_act` batch: `click`, `double_click`, `triple_click`, `right_click`, `hover`, `drag`, `draw_lines` (normalized `[0..1, 0..1]` polylines clamped inside a canvas control), `scroll`, `type_text`, `key`, `focus_window`, `launch_app`, `open_url` (`http`/`https` only), `set_switch` (state-aware toggle; skips click if already set), `choose_menu` (direct AT-SPI2 closed menu invocation), `wait_settled`, `wait_for_element`, `a11y_action`.
   - `Query` targets support `near_text` to disambiguate duplicate control labels (e.g. multiple "Delete" buttons in a list).
   - Pre-action execution verifies live bounds (relocating shifted elements), in-view status, and X11 stacking-order occlusion so clicks never land on an unrelated covering window.
3. **Guidance Mode vs Action Mode (`skydive_guide`)**:
   - Use `skydive_guide` (`box`, `arrow`, `callout`, `spotlight`, `cursor`, `steps`) whenever the user asks "where" or "how" to do something instead of clicking for them.
4. **Safety Guardrails & Emergency Stop**:
   - Visible system auth prompts (`polkit`, `gcr-prompter`, `pinentry`, `kwalletd`) hard-block mutating actions; password managers (`KeePassXC`, `1Password`, `Bitwarden`) are blocked from reading too.
   - Destructive commands/labels, permission-grant buttons (`Allow`, `Authorize`, `Trust`), affirmative clicks/Return inside risky dialogs, and destructive shortcuts (`Ctrl+q`, `Alt+F4`, `Shift+Delete`) return `confirmation_required` with a single-use batch-bound `approval_token`.
   - If `emergency_stopped` is returned (user double-tapped Space), stop immediately until the user explicitly asks to resume via `skydive_session(op="resume")`.
