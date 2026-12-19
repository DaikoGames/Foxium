# Foxium update plan

Date: 2026-12-19.

This plan is for the updates after Extension Update 5 and the sound-mute update.
It turns the open limits in `docs/EXTENSION_COEXISTENCE.md` section 7 and
`docs/extension_update_5_results.md` section 6 into small, testable updates. A
later update starts only when the earlier update meets its exit condition.

## Rules for every update

1. One root cause or one bounded compatibility area per update.
2. Keep existing behaviour and tests. Never weaken a check to pass a new one.
3. Add a permanent test and a real-browser run for every new claim.
4. Use a disposable profile for live runs. Never touch `~/.local/share/foxium`.
5. Write one results document and update the compatibility document.
6. End with the build and test sequence in `docs/FOXIUM_DEVELOPMENT_SAFETY.md`
   green, then commit locally on `main`.
7. Unsupported behaviour must return a clear error, not a fake success.

## Update sequence

| Update | Goal | Main work | Exit condition |
| --- | --- | --- | --- |
| **6** | MV3 worker runtime basics | Worker timers, `importScripts`, background asset URL grant for `runtime.getURL` | Fixture MV3 worker uses timers and classic `importScripts`; package assets load through `runtime.getURL`; idle stop still works |
| **7** | Background network access | `fetch` in extension contexts with package and host-permission rules; response limits; failure reporting | Fixture worker fetches an allowed package file and an allowed host URL, is refused for a non-allowed host, and does not hang or bypass permissions |
| **8** | Frame targeting completion | Dynamic frame discovery and cross-origin frame messaging; `tabs.sendMessage` with `frameId` | Fixture with a dynamically added same-origin frame and a cross-origin frame passes; messages reach the named frame only |
| **9** | Extension API completion, batch 1 | `storage.session`, `webNavigation` events, and `cookies` with host permissions | Page-level and live checks prove each API; permission denial is tested; unsupported APIs still fail clearly |
| **10** | Network rule parity | Safe subset of `declarativeNetRequest`: redirects, `upgradeScheme`, `modifyHeaders`, more conditions, and rule limits | A fixture proves allow, block, redirect, header change, and removal when the extension is disabled or removed |
| **11** | Extension UI and install flows | Exercise and harden popups, options pages, store install bar, extension reload/update, and visible error messages | A real package installs, updates, opens popup and options, and reports failures without a silent dead end |
| **12** | Extension isolation hardening | Reduce shared DOM prototype impact; review the bridge boundary and privileged-call checks | Security tests show a page cannot spoof an extension call or read another extension's data; remaining limits are documented |

After Update 12, compare the result with the Manifest V2 and Manifest V3 test
sets and choose the next extension update from measured failures, not from a
wish list. Engine work outside extensions stays on
`docs/G8_IMPLEMENTATION_ROADMAP.md` (for example WebGL 2 and the remaining
platform items).

## Update details

### Update 6 — MV3 worker runtime basics

**Why.** Many Manifest V3 service workers fail at startup without worker timers
and `importScripts`. Background `runtime.getURL` also needs the same
token-scoped asset access as other extension contexts.

**Scope.**

- Add `setTimeout`, `clearTimeout`, `setInterval`, and `clearInterval` to the
  service-worker global. Timers must stop with the worker and must not keep an
  idle worker alive forever.
- Add classic `importScripts(...)`: same-package paths only, path traversal
  refused, file size bounded, syntax errors reported to the extension.
- Give the background context a token-scoped asset grant for
  `runtime.getURL`; keep the grant tied to the extension id and remove it on
  disable, remove, or update.
- Keep the existing 30-second idle stop and wake-up rules.

**Not in this update.** Module service workers, `fetch`, `caches`, and
`postMessage`.

**Tests and evidence.** Unit tests for timer cleanup, script path safety, size
limits, and asset grants; MV3 fixture using a timer and `importScripts`; live
run in a disposable profile; update `EXTENSION_COEXISTENCE.md` and add
`docs/extension_update_6_results.md`.

### Update 7 — Background network access

**Why.** Extension workers commonly call `fetch` for package files and for
approved web hosts. The current worker has no `fetch`, so those extensions stop
at startup.

**Scope.**

- Provide `fetch` in the service-worker context and a clearly limited response
  shape (`ok`, `status`, `text()`, `json()`, `arrayBuffer()`).
- Allow package URLs only for the calling extension.
- Allow web URLs only when the manifest permission and host permission match.
- Enforce redirect, size, and time limits. Report network failures as rejected
  promises, never as hangs.
- Reuse the existing engine network path where possible; do not bypass browser
  permission checks.

**Tests and evidence.** Fixture worker fetches a package file, an allowed local
test host, and a refused host; tests for redirect and size limits; live run and
result document.

### Update 8 — Frame targeting completion

**Why.** Update 5 covers the top frame and same-origin child frames that exist
when scripts run. Real extensions need frames added later and frames on another
origin.

**Scope.**

- Maintain a document-scoped frame list that updates when iframes are added or
  removed.
- Send actions to a named frame across script threads, with origin checks and
  generation checks so an old frame answer cannot reach a new document.
- Add `frameId` support to `tabs.sendMessage` and keep `allFrames`/`frameIds`
  behaviour consistent.
- Bound frame count, message size, and pending answers.

**Tests and evidence.** Fixture with top page, dynamically added same-origin
frame, and cross-origin frame on a second local port; tests for stale frames and
message isolation; live run and result document.

### Update 9 — Extension API completion, batch 1

**Why.** The next common gaps after worker startup are navigation observation,
cookies, and session storage.

**Scope.**

- `storage.session` with memory-only lifetime and browser-process ownership.
- `webNavigation` events: before navigate, committed, completed, and history
  state update, with tab and frame ids.
- `cookies` read/write with host permissions, secure and HTTP-only rules, and
  clear errors on refusal.
- Keep each API behind the existing permission checks and bounded queues.

**Tests and evidence.** Fixture extension for each API; permission-denied tests;
live run with a local server; result document.

### Update 10 — Network rule parity

**Why.** Rule lists that use redirects, scheme upgrades, header changes, or
extra conditions are refused today.

**Scope.**

- Add `redirect`, `upgradeScheme`, and `modifyHeaders` actions for the supported
  request types.
- Add the common conditions: domains, excluded domains, request methods, and tab
  ids, with bounded matching cost.
- Keep rule ownership and cleanup on disable, remove, and update.
- Refuse unstable actions that the engine cannot enforce.

**Tests and evidence.** Engine and app tests for each action and condition;
fixture extension that changes a local request and proves cleanup; live run and
result document.

### Update 11 — Extension UI and install flows

**Why.** Several UI paths have unit tests but need a full live run, and error
messages must be visible to the user.

**Scope.**

- Live-check popups, options pages, action badges, and the store install bar
  with real packages.
- Exercise install, update, reload, disable, enable, and remove, including
  package errors and unsupported manifest fields.
- Show one clear status or dialog for a failed install or failed action.
- Keep the extension manager usable with a failed package present.

**Tests and evidence.** End-to-end fixture packages; live GUI evidence; docs
updates.

### Update 12 — Extension isolation hardening

**Why.** Isolated worlds separate JavaScript globals, but DOM objects and DOM
prototypes are still shared with the page.

**Scope.**

- Audit every path that crosses between page, content script, background, and
  browser process.
- Add tests that page script cannot call privileged extension operations, read
  another extension's storage, or reuse a stale capability token.
- Reduce the DOM prototype sharing where Servo allows it without breaking pages;
  document every remaining limit honestly.
- Review capability-token storage, frame checks, and message size bounds.

**Tests and evidence.** Security tests, review document, and live regression
run. This update does not claim Firefox Xray semantics unless they are actually
implemented and proved.
