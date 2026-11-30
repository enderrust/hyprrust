# HyprRust

A lightweight, native Wayland shell/bar project written in Rust, designed around one central rule:

> **If a feature isn't being used, it shouldn't consume resources as though it were being used.**

HyprRust is being developed incrementally. The architecture below records the intended direction; prototype results are kept separate from features that are not implemented yet.

## Project priorities

1. Low idle CPU: no needless polling, wakeups, background loops or repeated work.
2. Low idle RAM: avoid redundant state, unnecessary caches and inactive features held in memory.
3. Demand-driven behavior: activate functionality when it has a consumer, and suspend or release it when it does not.
4. Predictable resource use: resource ownership and costs should be understandable.
5. Stability and usability before visual polish or feature count.
6. Measure real behavior rather than describing the project as lightweight without evidence.

## Resource-conscious architecture

### Feature lifecycle

Features are intended to have three explicit resource states:

- **Active** — currently visible or otherwise needed; receives relevant events and owns the resources required to work.
- **Suspended** — temporarily unused; timers and expensive activity stop, subscriptions are reduced, and temporary allocations are released where practical.
- **Disabled** — not configured or not wanted; optional services and resources are not initialized.

Shared services must remain alive while at least one consumer needs them. A resource should have a clear owner, and multiple widgets that need the same data should share one provider rather than creating duplicate connections or collectors.

### Services, modules, widgets and components

These are separate responsibilities:

- **Service:** obtains data or performs an operation, and owns the relevant external connection or collector.
- **Module:** coordinates a feature's configuration, availability and lifecycle.
- **Widget:** presents information and exposes interaction.
- **Component:** a reusable visual building block.

Built-in features and user-created widgets should use the same underlying state, component, service and lifecycle infrastructure. The distinction should primarily be who maintains and distributes them, not separate runtime systems.

### Cache policy

Caching is not a default optimization. Every cache must have a concrete reason to exist and a defined lifecycle.

- Do not cache data that is cheap to retrieve.
- Do not duplicate authoritative service state.
- Do not retain hidden widget output indefinitely without a reason.
- Do not preload optional features unnecessarily.
- Keep caches bounded, invalidatable and measurable.
- Release temporary data when its purpose ends.

Any future cache should document its purpose, maximum size, invalidation rules, lifetime, clearing behavior and measured benefit.

### Runtime rules

- Prefer events over recurring polling.
- Share collectors and external connections between consumers.
- Keep one authoritative owner for each piece of state.
- Make asynchronous work owned, cancellable and lifecycle-aware.
- Centralize necessary timers and use deadlines where practical.
- Stop animation scheduling when animation ends.
- Avoid continuous redraws when nothing has changed.
- Avoid accumulating historical data unless a feature explicitly needs it.
- Make resource usage measurable.

## User-created widgets

The intended widget creation flow has three starting templates:

1. **Blank** — the minimum required structure; start from scratch.
2. **Scaffold** — a guided starter with example component names, placeholder state and actions, and clearly marked sections to replace.
3. **Prebuilt** — a working example with layout, state, interactions and styling that can be customized.

All three should use the same widget framework. They are different starting points, not separate widget systems.

The intended workflow is:

`Create → choose template → edit → validate → preview/test → enable`

Ordinary widget creation should not require compiling Rust or loading arbitrary native code. More advanced extension mechanisms are deferred until the core widget framework is mature and there is a demonstrated need.

## Built-in features and integrations

Built-in features are intended to be first-party modules on the same framework as user widgets. Examples of future feature areas include:

- Shell essentials: clock, workspaces, window information and layout indicators.
- System status: CPU, memory, temperature, storage and battery.
- Connectivity: network, Wi-Fi and Bluetooth.
- Media and devices: audio, media players and device controls.
- Shell interfaces: popups, menus, panels, OSDs and control surfaces.
- Utilities: launchers, power controls, custom actions and notifications.

These are architectural categories, not a claim that they are implemented.

The core should communicate through integration interfaces. Providers handle the details of Hyprland IPC, audio APIs, network services and other external systems. This keeps optional dependencies out of the core where possible, allows providers to be tested independently, and prevents widgets from creating duplicate connections.

Prefer existing system services, event-driven APIs and well-maintained dependencies. Do not add a dependency merely because it is available.

## Rendering direction

The longer-term rendering direction is CPU-first, with tiny-skia identified as the current candidate. The minimal P3 proof of concept deliberately uses a smaller direct Wayland SHM drawing path and an embedded bitmap font. P3 is a validation exercise, not a final commitment to the complete renderer or UI architecture.

## Current implementation status

### P3 — Wayland bar prototype

P3 lives in `prototypes/p3/` in this repository; it is not yet integrated into the main application.

Its current scope is:

- One Rust process and one event-loop thread.
- A 1000×32 top-anchored `zwlr_layer_shell_v1` bar, plus a separate 240×76 overlay panel.
- Workspace and focused-window label from Hyprland IPC.
- Clock, CPU, RAM, temperature, storage, battery, Bluetooth status and a notification counter.
- Direct Wayland shared-memory drawing with an embedded 5×7 bitmap font.
- One deadline-based tick per second; redraw only when content changed and the compositor released the buffer.
- Pointer click toggles the Bluetooth device panel.

Known prototype shortcuts:

- Workspace/window updates use the Hyprland event socket; per-tick polling is only a fallback.
- `bluetoothctl` is spawned every 5 seconds, and `dbus-monitor` runs for notifications.
- No configuration, dynamic loading, plugin system, or shared renderer.

**Window behavior:** the bar is an edge-anchored layer surface, not an ordinary XDG window. The panel is a separate overlay surface positioned below the bar.

### Initial idle measurement

A 60-second sample was reported for an earlier, smaller P3 build:

| Measurement | Observed result |
|---|---:|
| Average CPU | 0.050% |
| Resident memory | 3,408 kB |
| Application threads | 1 |
| Voluntary context-switch delta | 160 |
| Involuntary context-switch delta | 0 |
| Sampling period | 60 seconds |

This is an encouraging initial idle baseline for the minimal prototype, not a general performance guarantee. It does not establish long-session memory behavior, feature-on costs, or prove every redraw condition.

### Shutdown validation

Graceful shutdown is verified. `SIGINT` and `SIGTERM` set a flag that interrupts the event-loop `poll`; the loop exits through the normal teardown path, destroys the buffers and layer surfaces, and logs `Hyprrust P3 exited cleanly.` A manual Ctrl+C and `kill -TERM` both produced that message with exit status 0.

### P3 acceptance checklist

- [x] Bar renders workspace/window, clock, metrics, Bluetooth and notifications.
- [x] Initial 60-second idle sample collected (predates the current feature set).
- [x] Single application thread observed in that sample.
- [ ] Confirm clock updates without busy-waiting under a focused event-loop test.
- [ ] Verify redraws happen only when content changes and the buffer is released.
- [x] Confirm graceful shutdown and resource release.
- [ ] Repeat measurements over a longer session and with the current features.

P3 should remain intentionally small until its behavior is validated. Do not add configuration, plugins or additional background workers just to make the prototype look more complete.

## Development sequence

1. Finish P3 rendering, event-loop and shutdown validation.
2. Design the configuration architecture: readable configuration for surfaces, layouts, widgets, themes and enabled services.
3. Implement the shared runtime and widget foundations.
4. Add built-in modules and integrations as demand-driven features.
5. Build the user widget authoring and validation workflow.
6. Consider reusable packages and advanced extensions only after the core is proven.

Configuration should initially favor predictable startup loading and explicit reload behavior over a permanent file-watcher or other always-running machinery. Validation should happen before applying a new configuration, with safe defaults if a configuration is invalid.

## Performance validation

Measure rather than guess. Relevant measurements include:

- Idle CPU, RSS and wakeups over meaningful periods.
- Startup time.
- Resource costs as optional features are enabled.
- Behavior when popups and widgets are repeatedly opened and closed.
- Memory retained after surfaces and widgets are destroyed.
- Long-session memory stability.

Do not set arbitrary budgets before collecting representative baselines. Once there is enough data, establish targets and regression thresholds.

## Scope discipline

HyprRust should prove its foundations before accumulating features. The early project does not need a plugin ecosystem, arbitrary native extension loading, a large persistent scene graph, configuration watchers, or a service running for every possible feature.

The intended result is not merely a bar that looks small in a screenshot. It is a shell whose idle behavior, active costs and resource lifetimes are deliberate and measurable.
