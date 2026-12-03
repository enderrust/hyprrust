# Hyprrust — Implementation Roadmap

> **Status:** Milestone 1 in progress (slices 2 and 3 compiled and tested; see Progress)  
> Architecture remains the source of design direction. This roadmap breaks it into small, testable milestones; it does not claim implementation exists.

## Working rules

- Maintainability first, then low resource use and stability.
- Keep changes small and reversible; preserve the separate P3 validation prototype.
- Avoid new dependencies until a concrete slice requires one.
- Prefer event-driven work. No busy loops, unnecessary polling, per-widget timers, or continuously rendered idle surfaces.
- Every task, subscription, timer, connection, buffer, and cache must have an owner and cleanup path.
- Keep built-ins and user widgets on the same runtime infrastructure.
- If further recon, crate comparisons, or unfamiliar platform research is needed, delegate that investigation to OpenCode.
- Validate each slice with automated tests and real-system checks where available. Never call a feature complete merely because it compiles.

## Milestone 1 — Core foundation

### Slice 1: Project baseline and bootstrap
- Establish the Rust project layout and supported build/test commands.
- Provide a minimal application entry point with clear startup and shutdown boundaries.
- Keep initialization explicit; optional subsystems are not initialized by default.
- Add a small testable core without introducing a UI framework or large runtime prematurely.

**Acceptance:** clean build; application startup/exit path is testable; failures are reported; no background work starts without a reason.

### Slice 2: Lifecycle contract
- Define the minimal lifecycle states: Active, Suspended, Disabled.
- Define legal transitions and the responsibilities of each state.
- Keep lifecycle behavior separate from platform/provider implementation.

**Acceptance:** unit tests cover valid transitions, invalid transitions, idempotency where appropriate, and shutdown.

### Slice 3: Resource ownership and cancellation
- Define owner-bound resource/task/subscription cleanup.
- Establish cancellation and shutdown ordering.
- Avoid retaining inactive feature resources.

**Acceptance:** tests demonstrate cleanup on owner shutdown and cancellation; no leaked task/subscription in the test harness.

### Slice 4: Event foundation
- Add the simplest suitable event delivery mechanism for the first concrete use case.
- Define behavior for event ordering, closure, and boundedness/backpressure if applicable.
- Do not add a generic event bus before a concrete need.

**Acceptance:** tests demonstrate delivery and closure; no polling loop required for idle operation.

### Slice 5: First real Wayland surface
- Use a minimal surface path validated by investigation/prototype, not a prematurely selected framework.
- Surface lifecycle and rendering are separated from core state.
- Render only when content changes or an explicit scheduled update is due.

**Acceptance:** surface appears and closes cleanly on the target Hyprland environment; idle behavior is measured.

### Slice 6: First widget vertical slice
- Implement a simple clock using the shared lifecycle/event/scheduling contracts.
- Clock is a built-in using the same UI/widget infrastructure intended for user widgets.
- Use deadline scheduling; suspend updates when the surface/widget is inactive.

**Acceptance:** clock displays and updates correctly; idle CPU/wakeup behavior is measured; shutdown releases resources.

## Non-goals for this milestone

- Plugin manager, marketplace, native extension loading, arbitrary scripting.
- Full control center, popup catalog, or large built-in widget suite.
- Complex caching, retained scene graph, advanced animation, or GUI config editor.
- Multiple duplicated provider connections or per-widget polling.
- Integrating P3 as production code before its acceptance checks and design fit are reviewed.

## Verification record

For each slice, record:
- Changes and rationale
- Build and test commands/results
- Target-system checks and measured resource behavior
- Remaining failures, risks, and deferred work

Do not mark acceptance items as passed without observed evidence.


## Progress

### Slice 2: Lifecycle contract (done)
- `src/lifecycle.rs`: `Active`, `Suspended`, `Disabled` with a `transition` API. Repeating the current state is a no-op; `Disabled -> Suspended` is rejected and leaves state unchanged.
- 7 unit tests, compiled and passing.
- `main` moves `Disabled -> Active` at startup and back to `Disabled` at shutdown.

### Slice 3: Resource ownership and cancellation (done)
- `src/resources.rs`: `ResourceScope` and `CancellationToken`. Shutdown signals cancellation first, then runs cleanups in reverse order; it is idempotent, runs on drop, runs late registrations immediately, and contains cleanup panics.
- 6 unit tests, compiled and passing.
- `main` owns one scope and shuts it down on exit. The two D-Bus workers hold its token and stop at their next message.

### Known gaps
- The D-Bus workers block in a receive call, so cancellation is only observed after the next message. They are otherwise reaped at process exit. A real fix needs a wakeup path (closing the connection or a pipe in the wait).
- `ResourceScope::register_cleanup` is not used by `main` yet.
- The bar (`src/main.rs` plus the `wayland`, `state`, `render`, `shm`, `metrics`, `hypr`, `dbus` modules) is the former P3 prototype, split without behavior changes. It is not built on the slice 4+ runtime (events, scheduling, widgets).
- Next: P5 (shared service and resource lifecycle proof), then `cosmic-text` integration from P4.

Verification: `cargo test` runs 27 tests (13 foundation, 14 bar). Hyprland behavior was last checked by the author on the P3 build; this cleanup was not re-run on a live session.
