# Hyprrust — Implementation Roadmap

> **Status:** Initial implementation planning  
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


## Progress — Lifecycle slice implementation (repository-level)

- Added `src/lifecycle.rs` with the `Active`, `Suspended`, and `Disabled` states and a transition API.
- Repeated transitions to the current state are idempotent no-ops.
- Allowed transitions: Disabled → Active; Active → Suspended or Disabled; Suspended → Active or Disabled.
- Disabled → Suspended is rejected; rejected transitions preserve the current state.
- Added seven unit tests covering allowed transitions, resume, direct disable, idempotency, invalid transition, and state preservation.
- `src/main.rs` now uses the lifecycle state for the bootstrap path.
- **Not yet build/test verified:** the available session can inspect and commit repository files but cannot execute Cargo locally. Run `cargo test` in the user's environment to confirm compile and test results.


## Progress — Resource ownership and cancellation slice (repository-level)

- Added `src/resources.rs` with a cloneable cancellation-observation token and an owner-bound `ResourceScope`.
- Scope shutdown signals cancellation before running cleanup callbacks, in reverse registration order.
- Shutdown is idempotent; dropping a scope runs cleanup.
- Registering cleanup after shutdown executes it immediately rather than retaining it.
- Cleanup panics are caught individually so remaining cleanup callbacks still run; explicit shutdown reports the panic count.
- Added six unit tests for token signaling, cleanup order, idempotency, drop cleanup, late registration, and panic containment.
- Bootstrap creates a scope, observes its token, and explicitly shuts it down.
- **Not yet build/test verified:** run `cargo test` locally. No async tasks, subscriptions, timers, or provider resources are introduced in this slice.
