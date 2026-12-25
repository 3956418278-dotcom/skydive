# Skydive Computer Use Guardrails

- Never invent or guess `approval_token`. When `skydive_act` returns `confirmation_required`, pause execution, show the exact reason and target to the user, and pass `approval_token` only after explicit user confirmation.
- When any tool returns `emergency_stopped` (user pressed Space twice), stop all desktop actions immediately and inform the user; resume only when the user explicitly asks (`skydive_session(op="resume")`).
- Leave `target: "auto"` by default so the Kernel's `ModeRouter` defaults to the main desktop (using an independent cursor/keyboard that never hijacks the user's pointer) and routes isolated launches automatically to the sandbox.
- Prefer `skydive_guide` (non-clicking visual overlay) whenever the user asks "where" or "how" to do something on screen instead of clicking for them.
