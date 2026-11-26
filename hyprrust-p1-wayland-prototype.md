# P1 Wayland Surface Prototype — Approach

> Design proposal for a disposable proof-of-concept. No production implementation and no system changes.

## Goal

Prove a minimal Rust Wayland client can connect, create an ordinary window, process configure/close events, display a static shared-memory buffer, respond to resize, and exit cleanly. This does not test bar/layer-shell semantics.

## Preferred initial stack

- `wayland-client` — direct client protocol API, connection, event queue, and Dispatch-based event handling.
- `wayland-protocols` — generated client bindings for stable XDG shell (`xdg_wm_base`, `xdg_surface`, `xdg_toplevel`).
- A small temporary-file/shared-memory helper (e.g. `tempfile`) for the disposable prototype's `wl_shm` buffer backing store. Re-evaluate if it is unnecessary or has excess dependencies.
- Rust standard library for drawing a small simple pixel pattern and writing it into the buffer.

Version research as of 2026-11-26:
- Docs.rs showed `wayland-client` 0.31.15.
- Docs.rs showed `wayland-protocols` 0.32.13.
These are prototype candidates; Cargo resolution/build must verify compatibility before treating them as selected.

## Why direct client crates for P1?

The prototype needs to answer foundational questions without adding a full UI toolkit or client toolkit abstraction. A direct protocol client gives explicit visibility into connection, globals, configure/acknowledge, buffer commit, event dispatch, and lifecycle. It is small enough to throw away or use as evidence for a higher-level abstraction later.

This is a P1-only decision, not a permanent commitment to raw protocol handling throughout Hyprrust. If the boilerplate, lifecycle complexity, input integration, or buffer management is disproportionate, compare with Smithay Client Toolkit before committing.

## Minimal window design

- Connect using the active Wayland environment.
- Discover/bind required compositor, shared-memory and XDG-shell globals.
- Create `wl_surface`, `xdg_surface`, and `xdg_toplevel`.
- Set a recognizable test-window title.
- Commit without a buffer to request initial configure.
- Handle `xdg_wm_base` ping with pong.
- On configure, acknowledge serial; create/attach a correctly sized buffer; commit.
- Draw a simple static test pattern (solid background plus a few shapes/pattern areas) in CPU memory.
- Handle toplevel close event and orderly teardown.
- Handle resize/configure with buffer size matching configured dimensions.
- Use a small fixed or compositor-configured window size; don't maximize/fullscreen.

## Safety / desktop constraints

- This uses an ordinary `xdg_toplevel`, not layer-shell.
- Do not use top-layer or equivalent placement experiments.
- Do not modify Hyprland configuration, Serpantinum, widgets, shell startup, system packages, or live desktop settings.
- Run the prototype only when needed; stop it on close.
- If it unexpectedly affects desktop behavior, close it immediately and stop.
- Avoid keyboard/input tests in P1 unless necessary; a normal window close is sufficient for the initial pass.
- Use a unique scratch directory outside the Hyprrust production source, such as `~/Projects/hyprrust-prototypes/p1-wayland-window` (adapt if that location is not present).

## Implementation scope

Include:
- Connection and global discovery.
- XDG toplevel creation.
- Ping/pong.
- Initial configure handling.
- One shared-memory buffer.
- Simple CPU pixel drawing.
- Buffer attach/commit.
- Close handling.
- Resize/configure support.
- Clean shutdown.

Exclude:
- Widgets, layout engine, config, theme system.
- Custom renderer or text.
- Layer-shell/bar positioning.
- Animations.
- Async runtime, extra threads, polling timers.
- Integration with Hyprland IPC.
- Persistent services or installation.
- Full keyboard/pointer handling.

## Success criteria

1. Cargo check/build succeeds with selected dependencies.
2. Window appears in current session and is visually recognizable.
3. Initial configure is acknowledged correctly.
4. Static contents display without an idle redraw loop.
5. Resize/configure does not cause protocol errors and buffers match dimensions.
6. Window close exits cleanly.
7. Repeated start/close cycles are reliable.
8. No desktop configuration or packages changed.
9. Dependency tree and runtime footprint are recorded.
10. A decision record says keep/revise/discard; no production code is promoted automatically.

## Measurements and observations

Record:
- Build outcome, resolved dependency versions and dependency tree.
- Startup/close behavior.
- Protocol or runtime errors.
- Idle CPU during static display (no animation).
- RSS and thread count if practical.
- Buffer allocation and release behavior.
- Resize handling.
- Any complexity that suggests SCTK or a different approach should be compared.

Do not set hard performance budgets from this one prototype. Compare and record baseline.

## Next action

Prepare the scratch prototype, build/check it, then launch the window for the user to visually verify. Keep source and artifacts isolated; do not install anything. After verification, close it and review results before P2.
