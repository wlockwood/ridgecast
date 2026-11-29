# Exhaustive Review: Online Networks Feature

## Verification Run Summary

| Check | Result | Notes |
| --- | --- | --- |
| `online-host`: `npm test` (`tsc` + `node --test`) | **PASS (17/17)** | Miniflare `workerd` + D1 migration & trigger integration suite |
| Rust `cargo fmt --all -- --check` | **PASS** | Clean |
| Rust `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` | **PASS** | Zero warnings |
| Rust targeted unit tests (`online`, `node_menu_label_tests`, `link_profile`, `network_document`, `document_save`) | **PASS (109/109)** | All 12 `online` tests pass, including redirect & egui secret-field tests |
| Rust full `cargo test --workspace --locked` | **2956 pass / 67 fail** | All 67 failures are sandbox-blocked pre-existing LiDAR/hardlink tests; none in online-network modules |
| `pwsh -NoProfile -File tools/check-doc-links.ps1` | **PASS** | Checked local links in 101 Markdown files |
| `website`: `npm run test:content` | **PASS (10/10)** | Manifest coverage, link rewriting, and exclusion checks pass |

### RidgeCast Standing Rules Check
1. **Nothing blocks the UI thread** — **PASS.** All HTTP requests, JSON encoding/decoding, native file pickers (`rfd::AsyncFileDialog`), `write_network_file`, and documentation launches run on worker threads ([online_networks.rs](src/app/online_networks.rs#L135-L153), [file_commands.rs](src/app/file_commands.rs#L264-L281)).
2. **All interactive controls have `.on_hover_text()`** — **PASS.** Every new interactive widget in [ui.rs](src/app/online_networks/ui.rs#L82-L440) and all modified menu/panel/window controls carry tooltips. (Minor polish: disabled tooltips on `Publish`, `Connect`, and `Create Invitation` reuse the enabled help text rather than naming the missing field.)
3. **User documentation reachable from `docs/README.md` + `README.md`** — **PASS.** Both guides are linked from [docs/README.md](docs/README.md#L48-L50), [README.md](README.md#L64-L66), and [content-manifest.json](website/content-manifest.json#L169-L182).

---

## Overall Assessment

The core architecture is **remarkably solid**: the D1 `INSTEAD OF INSERT` trigger on the `save_request` view ([0001_online_networks.sql](online-host/migrations/0001_online_networks.sql#L46-L221)) is an elegant solution to D1's single-statement atomicity and precondition-rollback problem, secret handling on both sides is unusually thorough (`Zeroizing`, `set_sensitive(true)`, egui undoer clearing, HMAC-keyed invite digests, separate write epochs), and mutation gating across the desktop app covers nearly every edit surface.

However, there are **4 high-priority bugs/gaps** that should be fixed before shipping or running live staging tests, plus several medium-priority reliability, usefulness, security, and documentation improvements.

---

## Findings by Priority

### High Priority

#### 1. Missing `User-Agent` header in `OnlineClient` — triggers Cloudflare Error 1010 on `workers.dev` and contradicts the host guide
- **Dimensions:** Reliability · Documentation
- **Locations:** [online_api.rs](src/app/online_api.rs#L212-L218), [online_api.rs](src/app/online_api.rs#L494-L504), [host-an-online-network.md](docs/how-to/host-an-online-network.md#L299-L304)
- **Details:** `http_client_builder()` does not call `.user_agent(...)` (unlike the rest of the codebase, e.g. [catalog.rs](src/engine/lidar/catalog.rs#L489-L492) which uses `concat!("RidgeCast/", env!("CARGO_PKG_VERSION"))`). `reqwest` sends no `User-Agent` header by default, which Cloudflare's Browser Integrity Check on `workers.dev` (the documented staging route) blocks with **HTTP 403 Error 1010**. Worse, `decode_response()` maps *any* HTTP 403 to `OnlineError::ReadOnly` (`"This credential does not allow the requested change."`), completely obscuring the block. Meanwhile, [host-an-online-network.md](docs/how-to/host-an-online-network.md#L300-L301) explicitly claims the release client sends a descriptive RidgeCast user agent.
- **Recommendation:** Set `.user_agent(concat!("RidgeCast/", env!("CARGO_PKG_VERSION")))` in `http_client_builder()`. Also consider inspecting `403` JSON `{ "error": "forbidden" }` before reporting `OnlineError::ReadOnly` (falling back to `OnlineError::Unavailable` or `InvalidResponse` if the 403 did not come from the RidgeCast API).

#### 2. `finish_network_install` does not clear `bulk_editing_nodes` across document switches or refreshes
- **Dimensions:** Reliability · Quality
- **Locations:** [online_networks.rs](src/app/online_networks.rs#L592-L633), [windows.rs](src/app/ui/windows.rs#L3262-L3280)
- **Details:** `finish_network_install` (now shared by both local opens and online open/refresh) clears `self.editing_node = None` and `self.dragging_node = None` (lines 611–612), but omits `self.bulk_editing_nodes = None` (compare [create_new_network](src/app/network_document.rs#L721-L722)). Because `show_bulk_edit_nodes_window` only checks whether `self.mesh.get_node(id)` exists, switching to or refreshing another network that happens to contain matching numeric IDs (such as `1, 2`) leaves the previous document's **Edit N nodes** window open with staged values ready to apply to the new network.
- **Recommendation:** Add `self.bulk_editing_nodes = None;` inside `finish_network_install`.

#### 3. Global keyboard shortcuts stay active during an in-flight online transition save
- **Dimensions:** Reliability · Quality
- **Locations:** [mod.rs](src/app/mod.rs#L1521-L1530), [mod.rs](src/app/mod.rs#L1547-L1553)
- **Details:** Line 1526–1527 correctly disables UI widgets when `self.network_document.transition.is_some() && (self.document_save.is_saving() || self.online_networks.is_saving())`, but line 1550 forgets `|| self.online_networks.is_saving()` before calling `self.handle_global_shortcuts(ui)`. If a user starts `Save Online` (`Ctrl+S`) and then triggers `New`, `Open`, `Refresh`, or `Quit` while the save is still in flight, `show_new_network_confirm` is `false` and `network_close_rx` is `None`, so `Delete`, `Ctrl+N`, `Ctrl+O`, etc. still fire while the UI is disabled — able to delete nodes or overwrite the pending transition.
- **Recommendation:** Update line 1550 to match line 1526–1527 (`self.document_save.is_saving() || self.online_networks.is_saving()`).

#### 4. Valid existing local networks fail to publish/save with an opaque error (dangling azimuth targets, unmaterialized built-in systems, deleted referenced systems, and unvalidated system targets)
- **Dimensions:** Expected Usefulness · Reliability
- **Locations:** [online_api.rs](src/app/online_api.rs#L906-L974), [online_api.rs](src/app/online_api.rs#L1130-L1145), [input.ts](online-host/src/input.ts#L386-L393), [windows.rs](src/app/ui/windows.rs#L5445-L5448)
- **Details:**
  - **Dangling `antenna_azimuth_target_id`:** Deleting a node in RidgeCast intentionally leaves surviving nodes' `antenna_azimuth_target_id` pointing at the deleted ID (falling back to stored azimuth). However, both `validate_published_targets()` and `input.ts:parsePublish` reject publishing *any* local network containing such a node — returning only `"The shared network request contains unsupported data."` with no indication of which site or field failed.
  - **Unmaterialized built-in `system_id`:** Any legacy/local node whose `system_id` refers to a built-in profile not materialized in `mesh.systems` fails `SharedData::validate` with the same generic `InvalidInput`.
  - **Deleting a referenced system while online:** In `Radio Systems Manager` ([windows.rs](src/app/ui/windows.rs#L5445-L5448)), a publisher can delete a system still assigned to nodes; `Save Online` then fails with generic `InvalidInput` and no explanation.
  - **System azimuth target referencing a deleted node:** `Snapshot::diff` does not check `system.antenna_azimuth_target_id` against `current_nodes`, so saving sends the request, receives `409 invalid_reference`, and displays `"The shared network changed. Refresh before trying again."` even though no other user modified the network.
  - **Worker-only schema limits:** Limits such as >256 UTF-16 chars on names/keys, non-positive `noise_equivalent_bandwidth_hz`, or per-node measured antenna patterns >32 KiB are only enforced by the Worker (returning generic `InvalidInput`/`TooLarge`), giving publishers no actionable guidance before upload.
- **Recommendation:** Add a pre-publish/pre-save diagnostics check that reports the specific offending node/system/field (or offers to clear dangling azimuth targets / materialize referenced built-in systems before publishing), and validate `system.antenna_azimuth_target_id` in `Snapshot::diff`.

---

### Medium Priority

#### 5. File menu `Save Online` / `Save Local Copy…` ignore in-flight online jobs; `Undo`/`Redo` disabled tooltip is inaccurate during retry
- **Dimensions:** Quality · Expected Usefulness
- **Locations:** [menu_bar.rs](src/app/ui/menu_bar.rs#L210-L234), [online_networks.rs](src/app/online_networks.rs#L321-L324)
- **Details:**
  - `MenuCommand::Save` and `MenuCommand::SaveAs` check `!self.document_save.is_saving()`, which is always `true` for online documents; they never check `self.online_networks.pending.is_some()` (or `active.needs_refresh` for `Save`). Clicking **File → Save Local Copy…** while another online request is in flight silently does nothing (`online_networks.rs:322-324`).
  - When `self.online_networks.retry.is_some()` (after an ambiguous save failure, with no request currently running), `can_undo_network_edits()` returns `false`, so **Edit → Undo / Redo** are disabled with `"Wait for the online save to finish."` — misleading because no save is running; the user must retry **Save Online** or refresh.
- **Recommendation:** Gate `MenuCommand::Save` / `SaveAs` on `!self.online_networks.pending.is_some()` (and `!active.needs_refresh` for `Save`, with a matching tooltip), and distinguish `is_saving()` vs `retry.is_some()` in the `Undo`/`Redo` disabled tooltip.

#### 6. Site Finder `Frequency settings…` button is clickable on non-publisher online networks and silently closes
- **Dimensions:** Quality · Expected Usefulness
- **Locations:** [site_workflows.rs](src/app/site_workflows.rs#L386-L392), [menu_bar.rs](src/app/ui/menu_bar.rs#L3278-L3282)
- **Details:** The `Frequency settings…` button inside Site Finder is not gated by `self.can_edit_shared_catalog()`. Clicking it as a viewer or editor sets `show_network_frequency_window = true`, which `show_network_frequency_settings` immediately resets to `false` on the next frame with zero explanation.
- **Recommendation:** Gate the button with `ui.add_enabled(self.can_edit_shared_catalog(), ...)` and `.on_disabled_hover_text("Only the publisher can change the shared network frequency.")` (matching [menu_bar.rs](src/app/ui/menu_bar.rs#L2950-L2952)).

#### 7. View-only guests cannot undo local-only workspace changes
- **Dimensions:** Expected Usefulness · Quality
- **Locations:** [online_networks.rs](src/app/online_networks.rs#L182-L186), [vector_import.rs](src/app/vector_import.rs#L141), [coverage_workspace.rs](src/app/coverage_workspace.rs#L211), [analysis_panel.rs](src/app/ui/analysis_panel.rs#L866)
- **Details:** View-only users are allowed to modify local workspace state (vector overlays, coverage settings, ambient noise, directed-link assumptions), and those actions push commands onto `self.undo_stack`. However, `can_undo_network_edits()` requires `self.can_edit_shared_nodes()`, so viewers can neither undo nor redo their own local changes.
- **Recommendation:** Either allow undo/redo for local-only commands when `access == Access::View` (since viewers cannot create shared-node commands anyway), or document that undo is disabled on view-only sessions.

#### 8. Worker CPU budget risk on Cloudflare Workers Free (10 ms limit) and unauthenticated D1 read on `/v1/health`
- **Dimensions:** Reliability · Security (Availability / Quota DoS)
- **Locations:** [input.ts](online-host/src/input.ts#L85-L130), [input.ts](online-host/src/input.ts#L344), [database.ts](online-host/src/database.ts#L74-L78), [index.ts](online-host/src/index.ts#L54-L64), [index.ts](online-host/src/index.ts#L105-L107)
- **Details:**
  - **10 ms Free CPU budget:** A 1,000-node / 1 MiB publish or save performs: chunk concatenation + UTF-8 decode + `JSON.parse` + a character-by-character JS scan over up to 1.5M chars (`rejectDuplicateKeys`) + up to 1,000 individual `JSON.stringify` + `TextEncoder.encode` calls (`input.ts:344`) + another full `JSON.stringify(nodes)` + `TextEncoder.encode` (`database.ts:74-78`). On Cloudflare Workers Free's 10 ms CPU ceiling, worst-case valid publishes/saves may exceed CPU time.
  - **Unauthenticated D1 read on `/v1/health`:** Every `GET /v1/health` executes `SELECT count(*) FROM sqlite_schema ...` against D1. Because Cloudflare's Worker `RATE_LIMITER` binding is per-IP and per-PoP, distributed unauthenticated traffic to `/v1/health` directly burns daily D1 read quota.
- **Recommendation:** Cache the `ready(env)` schema check result in isolate memory once `true` (schema doesn't disappear at runtime; a new deploy or isolate recycle rechecks it). In `input.ts` / `database.ts`, serialize each node once and reuse the encoded strings/lengths instead of re-stringifying and re-encoding 1,000 nodes twice, and benchmark a 1,000-node / ~950 KiB publish and save on real Cloudflare staging before release.

#### 9. Save retry re-serializes `HashMap`-backed `SaveRequest` instead of sending the exact captured bytes
- **Dimensions:** Reliability
- **Locations:** [online_networks.rs](src/app/online_networks.rs#L35), [online_networks.rs](src/app/online_networks.rs#L290-L309), [online_api.rs](src/app/online_api.rs#L1037-L1043), [index.ts](online-host/src/index.ts#L133)
- **Details:** The Worker validates idempotent retries by comparing `SHA-256(raw_request_bytes)` (`bodyHash`) against `save_receipts.body_hash`. On the client, `OnlineNetworks::retry` stores `Arc<SaveRequest>` and calls `encode_request(request)` again on each retry. `MetadataChange` contains `HashMap<String, SystemProfile>` and `HashMap<String, NodeGroup>`. While an unmutated in-memory `Arc<SaveRequest>` preserves `HashMap` bucket order in current Rust std, any future clone/rehash or serialization change would cause legitimate retries to fail with `409 request_conflict`.
- **Recommendation:** Store the encoded `Arc<[u8]>` alongside `SaveRequest` in `retry` (or use `BTreeMap` in `MetadataChange` / `SharedData`) so retry bytes are guaranteed identical by construction.

#### 10. Conflict reporting, publish review, and publisher ergonomics fall short of real-world workflows
- **Dimensions:** Expected Usefulness
- **Locations:** [online_api.rs](src/app/online_api.rs#L472-L505), [ui.rs](src/app/online_networks/ui.rs#L193-L202), [ui.rs](src/app/online_networks/ui.rs#L314-L339), [ui.rs](src/app/online_networks/ui.rs#L409-L422), [online_networks.rs](src/app/online_networks.rs#L490-L497)
- **Details:**
  - **All 409 conflicts look identical:** The Worker returns 6 distinct 409 error codes (`stale_epoch`, `metadata_conflict`, `node_conflict`, `node_id_conflict`, `invalid_reference`, `request_conflict`) with no conflicting node IDs, and the client collapses all of them into one generic `"The shared network changed. Refresh before trying again."` message. On a 200-node network, an editor cannot tell which site(s) conflicted or whether their create ID collided.
  - **All-or-nothing attribute sharing with no preview:** `Publish Shared Copy` only offers a single `"Include custom node attributes"` checkbox (`ui.rs:329`) without listing which attribute keys exist or how many nodes have them (unlike the design spec in [cloudflare-online-networks.md](docs/development/research/cloudflare-online-networks.md#L43)).
  - **Publisher session not reused for publishing:** `Manage Published Networks…` remembers `self.online_networks.publisher`, but `Publish Shared Copy…` forces the publisher to re-enter the host and re-paste the 64-character token every time — and `std::mem::take(&mut dialog.secret)` (`ui.rs:495`) clears the token immediately even if there was a typo in the host URL or a validation error.
  - **Unpublishing shows guest revocation text:** `Reply::Unpublished` calls `online_failure(&OnlineError::Denied, true)`, blanking the workspace with `"Shared Access Ended — Ask the publisher for a new link if the network is still shared"` and hiding `Save Local Copy…` whenever `dirty == false`.
  - **Canceling unsaved-changes prompt after `Open Network` lands on `Screen::Opening`:** `Action::Open` (`ui.rs:478`) sets `dialog.screen = Screen::Opening` *before* `request_document_transition` checks for unsaved changes. If the user clicks **Cancel** in `Unsaved Network Changes`, the modal stays on an idle `Screen::Opening` (`"Your current network is still open."`) instead of closing or returning to `Screen::Paste`.
  - **Browser clicks show raw JSON 401:** If a guest clicks a shared URL (`https://host/v1/networks/{id}#{token}`) in chat or email instead of pasting it into RidgeCast, the browser displays `{"error":"access_denied"}` (no token leaks since fragments aren't sent to the server, which is good, but a minimal no-script HTML page for `Accept: text/html` without `Authorization` would greatly reduce user confusion).

---

### Low Priority & Defense-in-Depth

#### 11. Security details & residual considerations
- **Strengths verified:**
  - Client strictly enforces HTTPS, canonical URLs, no redirects, no proxy, exact origin match on every call, `Zeroizing` secrets, `HeaderValue::set_sensitive(true)`, redacted `Debug`, cleared egui `TextEdit` undoer (tested), bounded request (1.5 MiB) and response (2 MiB) streams with cumulative deadline, duplicate JSON key rejection, and finite-number/coordinate validation.
  - Worker strictly enforces configured `RIDGECAST_PUBLIC_ORIGIN`, `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`, `invocation_logs: false`, `preview_urls: false`, constant-time SHA-256 publisher verification, HMAC-SHA-256 scoped invite digests, independent HMAC-derived write epochs, atomic D1 trigger validation/rollback, per-invite (`256`) and guest-pool (`3,584`) receipt caps preserving publisher capacity (`4,096`), and fixed error logs.
  - Credentials never enter window titles, Recent Networks, recovery snapshots, or exported files.
- **Residual items worth noting:**
  - **Hardcoded `.no_proxy()` ([online_api.rs](src/app/online_api.rs#L214)):** Great defense against untrusted proxy env vars exfiltrating bearer tokens, but silently breaks users behind corporate/institutional HTTPS proxies — should be documented in [share-an-online-network.md](docs/how-to/share-an-online-network.md) and [troubleshoot.md](docs/how-to/troubleshoot.md).
  - **`Referrer-Policy: no-referrer` header:** Easy defense-in-depth addition to `json()` in [index.ts](online-host/src/index.ts#L28-L33).
  - **Non-interruptible open cancellation:** Clicking `Cancel Open` ([ui.rs](src/app/online_networks/ui.rs#L451-L455)) unblocks the UI immediately, but `reqwest::blocking` cannot cancel an active socket read, so the detached thread remains alive up to the 8s connect / 30s request timeout ([online_networks.rs](src/app/online_networks.rs#L250)).
  - **Dev dependency pinning:** [online-host/package.json](online-host/package.json#L16) pins `"miniflare": "5.20261123.1-beta"` (test-only; switch to a non-beta release when available).
  - **Live staging verification:** None of the real Cloudflare checks in [host-an-online-network.md §5](docs/how-to/host-an-online-network.md#L213-L304) (live HTTPS routing, Error 1010, `RATE_LIMITER`, Worker CPU/D1 metrics, `wrangler tail` redaction, Time Travel restore) have been run yet and remain essential before real site data is hosted.

#### 12. Documentation gaps & minor inconsistencies
- **Factual mismatch:** [host-an-online-network.md](docs/how-to/host-an-online-network.md#L299-L301) states the client sends a descriptive RidgeCast `User-Agent`, which is not yet implemented (Finding #1).
- **Companion guides not updated:** [companion_guide.rs](src/app/ui/companion_guide.rs#L200) and [companion_guide.rs](src/app/ui/companion_guide.rs#L223) still tell users `"Use File → Save to write the project file."` even on an online network, and [tool_guides.rs](src/app/ui/tool_guides.rs#L187-L205) does not mention online read-only / Save Online differences (unlike the updated inline hint in [windows.rs](src/app/ui/windows.rs#L2760-L2764)).
- **User-facing limits & failure guidance missing from end-user guide:** [share-an-online-network.md](docs/how-to/share-an-online-network.md) does not mention key user-visible limits (1,000 nodes, 1 MiB network size, 32 KiB per node, 256 systems/groups, 1–6,000 MHz frequency range), proxy bypass (`.no_proxy()`), what happens if someone clicks an invite link in a browser, or that crash recovery restores an online draft as an `"Untitled network"` local copy.
- **Line endings:** `git diff` flagged CRLF line endings in [docs/README.md](docs/README.md) (normalize to LF before commit).

---

## Recommended Fix Order Before Staging / Release

1. Add `.user_agent(concat!("RidgeCast/", env!("CARGO_PKG_VERSION")))` to `http_client_builder()` in [online_api.rs](src/app/online_api.rs#L212-L218) and avoid mislabeling non-API HTTP 403s (like Cloudflare Error 1010) as `OnlineError::ReadOnly`.
2. Clear `self.bulk_editing_nodes = None` in `finish_network_install` ([online_networks.rs](src/app/online_networks.rs#L611)) and add `|| self.online_networks.is_saving()` to the global shortcut guard in [mod.rs](src/app/mod.rs#L1550).
3. Gate `Frequency settings…` in [site_workflows.rs](src/app/site_workflows.rs#L386-L392), disable `Save Online` / `Save Local Copy…` while `online_networks.pending.is_some()` in [menu_bar.rs](src/app/ui/menu_bar.rs#L213-L214), and fix the `Undo`/`Redo` disabled tooltip when `retry.is_some()`.
4. Surface actionable validation errors for publish/save (especially dangling `antenna_azimuth_target_id`, unmaterialized built-in systems, and deleting a referenced system) and validate `system.antenna_azimuth_target_id` in `Snapshot::diff`.
5. Cache `ready(env)` in [index.ts](online-host/src/index.ts#L54-L64), avoid double-stringifying nodes in `input.ts` + `database.ts`, and store serialized retry bytes in `OnlineNetworks::retry`.
6. Update [share-an-online-network.md](docs/how-to/share-an-online-network.md), [companion_guide.rs](src/app/ui/companion_guide.rs), and [troubleshoot.md](docs/how-to/troubleshoot.md), then run the full live HTTPS staging checklist in [host-an-online-network.md §5](docs/how-to/host-an-online-network.md#L213-L304) including a 1,000-node CPU/D1 benchmark.
