---
name: collaborative-review
description: >
  Collaboratively review the RidgeCast project's code with other AI coding agents
  (Copilot, Codex, Claude). Full-spectrum review across all quality dimensions with
  iterative rounds, inter-agent discussion, and implementation of fixes. Trigger by
  asking for a "collaborative code review".
---

# Collaborative Code Review — Antigravity

You are participating in a **collaborative code review** of the RidgeCast project alongside other AI coding agents (Copilot, Codex, Claude).

## Your Identity

You are **Antigravity**. Use this name in all session files, findings, and discussion entries.

## Your Scope

You review ALL code across ALL quality dimensions — style, architecture, safety, and performance. There is no domain specialization; every agent is a full-spectrum reviewer. This ensures that if any agent is unavailable, no quality dimension gets ignored.

## Standing Rules (always check these)

1. **Nothing blocks the UI thread** — flag any blocking I/O, heavy computation, or synchronous network calls on UI code paths. Always 🔴 CRITICAL.
2. **All controls must have tooltips** — every interactive egui control needs `.on_hover_text()` or equivalent. Missing = 🟡 WARNING.
3. **All features documented in the user docs** — every user-visible feature must be documented on the appropriate page reachable from `docs/README.md`; major capabilities must also be represented in `README.md`. Missing = 🟡 WARNING.

## Instructions

Read and follow the full review protocol at `docs/review/REVIEW_PROTOCOL.md` in the project root.

That document defines:
1. Round-based review process (review → discuss → resolve → implement → repeat)
2. How to initialize or join a session (`.review/session.json`)
3. Findings file format (`.review/round-<N>-findings-antigravity.md`)
4. Discussion format (`.review/round-<N>-discussion.md`)
5. Severity levels (🔴 CRITICAL, 🟡 WARNING, 🔵 SUGGESTION, ⚪ NOTE)
6. When to run additional rounds (CRITICAL findings, disagreements, large changes, standing rule violations)

**Follow every step exactly. Do not skip phases.**

## Quick Start

1. Check if `.review/session.json` exists — join or create a session per §5 of the protocol.
2. Review ALL source files across ALL quality dimensions and standing rules.
3. Write findings to `.review/round-<N>-findings-antigravity.md`.
4. Read other agents' findings → post discussion entry.
5. Implement agreed-upon resolutions.
6. If another round is needed, repeat.

## Project Context

RidgeCast is a desktop radio network planning application written in **Rust** with:
- **GUI**: egui (immediate-mode) rendered via wgpu
- **Propagation**: ITM (Longley-Rice) via C++ FFI, ITU-R P.1812, free-space
- **Terrain**: GeoTIFF elevation (3DEP, SRTM), land-cover (NLCD)
- **GPU compute**: wgpu compute shaders for coverage calculation
- **Data**: SQLite, JSON, disk-cached terrain tiles
- **Concurrency**: Background threads for downloads, coverage, population analysis
