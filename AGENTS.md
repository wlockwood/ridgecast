# RidgeCast — Agent Instructions

RidgeCast is a desktop radio network planning application written in Rust (egui + wgpu). For full project context, see [README.md](README.md) and [CONTRIBUTING.md](CONTRIBUTING.md).

## Development Workflow

- For well-scoped changes, inspect the relevant code, make the change, and verify the affected behavior.
- Use focused Superpowers skills when they fit the task, such as systematic debugging when the cause is unclear.
- Use the full Superpowers design and planning workflow only when a consequential product or architecture decision remains open or when the user asks for it.

## Build & Test

```bash
cargo check --workspace --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
pwsh -NoProfile -File tools/check-doc-links.ps1
```

### Test Data Cleanup

- Put generated test profiles, downloaded test data, caches, and any run-specific build outputs in a dedicated temporary directory. Keep them separate from normal RidgeCast data and shared build caches.
- When the run ends, including on failure or cancellation, stop any processes you started for it and remove its disposable data before closing the task. Use automatic cleanup where practical.
- Preserve shared data, checked-in fixtures, and evidence needed for follow-up. If you retain any run data, report its path and why it is still needed.

## Code Conventions

- Prefer small domain types over long positional argument lists.
- Keep expensive I/O, terrain work, and propagation calculations off the UI thread.
- Preserve cancellation checks in long loops and background jobs.
- Avoid panics on downloaded, imported, or user-authored data.
- Keep serialized configuration backward compatible (Serde defaults/aliases).

## Collaborative Code Review

When asked to perform a **collaborative code review**, you are participating alongside other AI agents (Copilot, Claude, Antigravity).

**Your identity is Codex.** Use this name in all session files, findings, and discussion entries.

**You are a full-spectrum reviewer.** Review ALL code across ALL quality dimensions — style, architecture, safety, and performance. There is no domain specialization; every agent covers everything. This ensures quality is never missed if an agent is unavailable.

### Standing Rules (always check)

1. **Nothing blocks the UI thread** — flag blocking I/O, heavy computation, or synchronous calls on UI code paths. Always 🔴 CRITICAL.
2. **All controls must have tooltips** — every interactive egui control needs `.on_hover_text()`. Missing = 🟡 WARNING.
3. **All features documented in the user docs** — every user-visible feature must be documented on the appropriate page reachable from `docs/README.md`; major capabilities must also be represented in `README.md`. Missing = 🟡 WARNING.

**Follow the full protocol at [`docs/review/REVIEW_PROTOCOL.md`](docs/review/REVIEW_PROTOCOL.md).**

That document defines the round-based review process (review → discuss → resolve → implement → repeat), session management, file formats, and convergence criteria. Follow every step exactly.

### Quick Start

1. Check if `.review/session.json` exists — join or create a session per §5 of the protocol.
2. Review ALL source files across ALL quality dimensions and standing rules.
3. Write findings to `.review/round-<N>-findings-codex.md`.
4. Read other agents' findings → post discussion entry.
5. Implement agreed-upon resolutions.
6. If another round is needed, repeat.

Review session files stay local under the Git-ignored `.review/` directory.
