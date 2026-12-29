# Hyprrust Master Blueprint

> Status: Planning reference. This document consolidates the project vision, configuration architecture, runtime/resource design, UI/rendering direction, developer architecture, and implementation sequence. It is not an implementation specification with final APIs or dependency versions. Decisions are explicitly classified below.

## 1. Purpose and project scope

Hyprrust is a Rust-based, lightweight desktop shell/bar for Wayland, initially focused on Hyprland. The initial product is a useful, reliable bar - not a complete desktop environment or an all-features shell.

The project should grow from a small, testable foundation into a configurable shell with built-in features, user widgets, reusable layouts/themes, integrations, and additional surfaces as they become justified.

**Core principle: If a feature isn't being used, it shouldn't consume resources as though it were being used.**

Priorities:
1. Stability
2. Usability
3. Aesthetics
4. Speed
5. Information density
6. Keyboard workflow
7. Uniqueness

## 2. Design pillars

- Low idle CPU, RAM, wakeups, and background activity.
- Demand-driven activation of optional functionality.
- Shared collectors/services instead of per-widget duplicates.
- Explicit ownership and lifecycle for tasks, subscriptions, timers, buffers, and caches.
- Event-driven operation whenever the platform provides useful events.
- Readable, modular, validated configuration with safe reload.
- Built-ins and user widgets use the same underlying framework.
- Integration providers isolate external systems from the core.
- Small prototypes, measured results, and reversible implementation steps.
- Avoid premature plugin ecosystems, complicated abstractions, and performance theater.

## 3. Scope and growth strategy

### Initial MVP
- One Wayland bar/surface.
- Basic rendering and text.
- Components and simple layout.
- TOML config loading and validation.
- Theme tokens.
- Clock.
- Hyprland workspace integration.
- Basic pointer interactions/actions.
- Safe, change-aware config reload.
- Resource lifecycle and cleanup.
- Performance/resource measurement baseline.

### Later, staged expansion
- More built-in widgets and system status.
- Additional integrations (audio, network, battery, media, Bluetooth, etc.).
- Popups, panels, control center, launcher, OSDs and menus.
- User widgets and templates.
- Reusable widget packages, custom widget logic.
- Advanced/native extensions only after the framework is mature.

Explicitly defer in early stages: full control center, plugin marketplace, native extension ecosystem, large widget catalog, GUI config editor, complex dynamic layout system, elaborate profiles, and complex animation framework.

## 4. Architecture overview

The initial architecture should be a **modular monolith**: one application with clear subsystem boundaries. Avoid premature process splitting. Crates are introduced only when a stable boundary and practical benefit justify them; early boundaries may be ordinary modules.

Logical flow:

```
Platform / compositor / external services
                 |
          Integration providers
                 |
      Shared services and state
                 |
        Runtime / lifecycle
                 |
     Widget logic / bindings / actions
                 |
        UI / components / layout
                 |
             Renderer
```

Configuration flows through parsing, validation, resolution, desired-state comparison, preparation, and controlled application.

### Responsibilities and rules
- **Application/orchestrator:** startup, CLI, configuration coordination, subsystem wiring; not feature implementation.
- **Core:** shared types, errors, contracts, capability descriptions, event primitives.
- **Runtime:** lifecycle, resource ownership, scheduling, task cancellation, service activation, state coordination.
- **Platform/providers:** Wayland/compositor and external-system communication; normalized provider data and capabilities.
- **Services:** shared data collection and operations, authoritative service state.
- **Widget logic:** widget-specific state transitions, formatting, event handling and actions.
- **UI:** components, layout, input/hit-testing, widget composition, surfaces.
- **Renderer:** drawing, text rasterization, clipping, buffers, invalidation; no domain-specific knowledge.

Rules: widgets do not directly talk to Hyprland IPC; UI components do not collect system data; renderer does not know audio/network/workspace semantics; providers do not style UI; config parsing does not start optional services; services do not know widget appearance.

## 5. Proposed workspace organization

Logical target only - not a mandate to create every crate or directory at the start.

```
hyprrust/
├── Cargo.toml
├── Cargo.lock
├── README.md
├── docs/
│   ├── hyprrust-plan.md
│   ├── hyprrust-architecture.md
│   ├── hyprrust-developer-architecture.md
│   └── hyprrust-master-blueprint.md
├── crates/
│   ├── hyprrust-core/       # types, errors, events, capabilities
│   ├── hyprrust-runtime/    # lifecycle, scheduler, state, tasks, services
│   ├── hyprrust-ui/         # components, layout, input, widgets, surfaces
│   ├── hyprrust-render/     # drawing, text, resources, invalidation
│   └── hyprrust-platform/   # Wayland, compositor and integration providers
└── src/
    ├── main.rs
    ├── app/
    ├── cli/
    ├── startup/
    ├── config/
    └── orchestration/
```

Crate extraction is incremental. Do not create many tiny crates just to match this diagram.

## 6. Runtime, state, events, and actions

Keep these concepts distinct:

- **Events:** something happened (workspace changed, device disconnected, config reload requested).
- **State:** what is currently true (active workspace, volume, battery, widget visibility).
- **Actions:** an intended operation (switch workspace, mute, reload config).

Each subsystem owns its authoritative state. Consumers receive appropriate snapshots/subscriptions instead of duplicating the same state into multiple global stores.

Examples of ownership:
- Workspace service: workspace/monitor state and compositor event subscription.
- Audio service: device/volume state and shared audio connection.
- Config/widget manager: validated config and widget instances.
- Surface manager: surface lifecycles.
- Widget instance: widget-local state only.
- Renderer: only justified retained resources/cache.
- Runtime task owner: cancellable tasks and scheduled work.

Avoid a giant global state bag or a single unbounded event enum; keep event domains appropriately scoped.

## 7. Resource lifecycle and activation

Features/services follow resource-aware states:

- **Active:** currently used; owns necessary subscriptions/resources and may update.
- **Suspended:** temporarily unused/hidden; stop timers and expensive activity, reduce subscriptions, release temporary resources where practical.
- **Disabled:** not configured/wanted; do not initialize optional dependencies.

Resources have explicit owners and lifetimes. Tasks are owned and cancellable. Subscriptions are removed. Timers are stopped. Surfaces and buffers are released. Shutdown should be orderly and dependency-aware.

### Shared services
A shared service starts when its first consumer requires it, is reused by additional consumers, and shuts down when its final consumer releases it - unless a documented independent requirement keeps it active. A service must not be duplicated per widget.

The exact activation mechanism (leases, reference counts, dependency graph, or another design) is open for prototype.

### Scheduling
Prefer events. Necessary periodic work should be centralized and deadline-based where feasible, rather than creating independent timers for each widget. Scheduling must respect visibility, activation, cancellation, and deadlines. No polling without a documented reason.

## 8. Resource and cache policy

No cache without a reason and lifecycle. For every cache, document:
- Purpose and demonstrated benefit.
- Maximum size or bound.
- Invalidation rules.
- Lifetime/retention.
- Clear/trim behavior, including memory pressure where appropriate.
- Measurement showing it is worthwhile.

Default rules:
- Do not cache cheap-to-retrieve data.
- Do not duplicate authoritative state.
- Do not retain hidden widget render contents indefinitely.
- Do not preload optional features without need.
- Avoid unbounded history and caches.
- Share fonts/resources where appropriate; keep icon/image caches bounded and demand-loaded.
- Retain only the render buffers/layout data needed by active surfaces.
- Release temporary allocations/resources when no longer useful.

Measure actual idle state, long sessions, feature activation and deactivation; do not infer efficiency from an empty startup.

## 9. UI, components, layout, and rendering

Separate UI responsibilities from rendering:
- UI: components, widget composition, layout, interaction, hit testing, bindings, surfaces.
- Renderer: drawing primitives, rasterization, text, clipping, buffers, invalidation.

Components should compose (e.g. audio widget = container + icon + text + slider). Components remain presentation/input elements; data collection is handled by services.

Rendering direction: **CPU-first**. tiny-skia is a candidate, not a locked dependency. Avoid a large retained scene graph or keeping previous frames without clear justification. Invalidate and repaint only when content changes or animation needs it. Partial invalidation may be useful, but must be justified by complexity and measurements.

Text shaping/rasterization, Wayland buffers, surface approach and renderer details remain prototype-dependent.

## 10. Configuration architecture

### Format and principles
TOML is the current proposal. Configuration should be readable, explicit, modular, defaults-first, validated, stable, and extensible. A simple setup should not require many files.

Proposed root: `~/.config/hyprrust/`

Possible structure:
```
config.toml
bars/
widgets/
themes/
layouts/
surfaces/
services/
scripts/
widgets-src/
```
These are optional organizational folders; avoid mandatory directory scanning or file proliferation.

### Root configuration
- Explicit config version.
- Active theme and global settings.
- Explicit imports.
- Optional surface/bar definitions.
- Predictable import resolution, relative to config root by default.
- Deterministic order, cycle detection, bounded depth, duplicate/missing diagnostics.
- Path confinement by default; no surprise execution.

### Composition
Bars/surfaces compose widgets through regions (start/center/end) or surface-specific layouts. Widget instances have IDs, type, settings, styling, bindings, actions and placement. Widget implementation stays separate from instance configuration.

Example direction:
```toml
id = "main"
monitor = "primary"
position = "top"
height = 32
theme = "default"
layout = "horizontal"

[regions]
start = ["workspaces", "launcher"]
center = ["clock"]
end = ["network", "audio", "battery"]
```

### Widget configuration example
```toml
id = "clock"
type = "builtin.clock"
format = "%H:%M"
tooltip_format = "%A, %d %B"
show_seconds = false
click_action = "open-calendar"
```

### Layouts and themes
Reusable layouts may be referenced by bars, popups and panels; shared composition should not duplicate state. Layout primitives can include containers, spacing, padding, alignment, constraints and responsive behavior as the system matures - do not overbuild the initial engine.

Theme layering proposal: system defaults -> active theme -> surface styles -> local widget overrides. Tokens may cover colors, opacity, borders, radius, spacing, typography, icons, density, shadows/blur where supported, states and animation. Keep inheritance simple (at most one parent initially).

Profiles initially mean alternative configuration roots (e.g. laptop/work/experimental), not a complex merge system.

### Services and surfaces
Service config declares options, not a permanently running service. Runtime activation is demand-driven.
Surface types may eventually include bar, popup, panel, control center, launcher, OSD, menu and custom surface. Share lifecycle/config concepts but keep surface-specific semantics.

### Validation and reload
Pipeline direction:
1. Read.
2. Parse.
3. Resolve explicit imports.
4. Validate schema and references.
5. Resolve themes, layouts, dependencies and capabilities.
6. Compare desired config to current state and create a change set.
7. Prepare changes.
8. Apply atomically/controlled.
9. Commit and release obsolete resources.

Invalid config must preserve the working runtime. Reload should update only affected widgets/styles/layouts/services; e.g. clock format changes should not restart unrelated modules. Removing a widget releases dependencies when their final consumer is gone.

Diagnostics should identify file/path, cause and suggested fix. Future CLI commands may include validate, inspect, explain, diagnostics, reload, preview and migration tools.

Version config explicitly; migrations must be conservative, preserve originals, and avoid silent data loss. A GUI editor is not required for initial development.

## 11. Integrations and provider boundaries

Core remains independent of external implementation details. Integration providers expose normalized state, capabilities, events, actions, lifecycle and clear errors/reconnection behavior.

Initial integration: Hyprland.
MVP capabilities: workspace listing/current state, workspace changes/events, switch action and only required monitor/workspace details. Avoid feature scope creep.

Provider contracts should support mock/test providers so widget/runtime tests can run without a real compositor. Do not generalize a universal provider trait before more than one real integration proves the abstraction.

Prefer existing system services, avoid duplicate connections, event-driven updates where available, optional dependencies isolated, and activation only when consumers need them.

## 12. Built-in features and modules

Built-ins use the same module/service/widget infrastructure as user-created widgets.

Possible later categories:
- Shell essentials: clock, workspaces, window info, layout indicators.
- System status: CPU, RAM, temperature, storage, battery.
- Connectivity: network, Wi-Fi, Bluetooth.
- Media/devices: audio, media players, device controls.
- Shell interfaces: control center, popups, menus, panels, OSDs.
- Utilities: launchers, power controls, custom actions, notifications.

No large initial feature catalog. Each built-in should be independently configurable and activate only dependencies actually needed.

## 13. User widget system and extension strategy

Widget instance is distinct from widget implementation. Logical layers:
1. Configuration: settings, appearance, bindings, actions, placement.
2. Logic: state transitions, events, formatting, actions.
3. UI: components and layout.
4. Dependencies: services, subscriptions, timers, resources.

Lifecycle direction: Created -> Validated -> Configured -> Active <-> Suspended -> Removed. Suspension behavior depends on needs; static widgets should perform no unnecessary work.

Three creation templates:
- **Blank:** minimal valid structure.
- **Scaffold:** example placeholders for state/events/actions/components and guided sections.
- **Prebuilt:** working example to customize.

Workflow: create -> edit -> validate -> preview/test -> enable. Ordinary widget authoring should not require Rust compilation.

Custom widget logic runtime/language is an open technical decision. Do not design around a speculative scripting ecosystem yet.

Extension growth:
1. Built-ins.
2. User widgets.
3. Custom widget logic.
4. Reusable packages.
5. Advanced/native extensions if justified.
6. Ecosystem/distribution after maturity.

Native extensions are trusted unless real isolation exists; do not promise sandboxing without an implemented security model.

## 14. Actions and safety model

Expose defined, typed actions and capabilities instead of allowing config loading to execute arbitrary commands. Examples: workspace switch, volume/mute, launch a configured application, reload, open a surface, or explicit script invocation.

Config parsing/validation itself must not execute scripts or commands. Explicit action/script configuration should be visible, controllable and validated. Native extensions, if introduced, require clear trust boundaries.

## 15. Dependency selection policy

Evaluate dependencies individually: problem solved, maintenance, license, maturity, runtime threads/background work, memory footprint, compile time, dependency tree, API stability and ease of replacement.

Candidate areas (not final selections):
- Wayland client/toolkit ecosystem.
- CPU rendering backend (tiny-skia candidate).
- Text shaping/rasterization.
- TOML + Serde.
- Hyprland IPC/events (library vs direct protocol).
- Async runtime/event-loop strategy.
- D-Bus/system integration.
- Structured logging.
- Config watching without needless polling.

Do not add dependencies merely because they exist. Runtime selection must account for Wayland event-loop compatibility, integrations, wakeups, threads, memory, cancellation and resource ownership. Exact library choices/versions require prototypes and research.

## 16. Testing and quality gates

Layered test approach:
- Unit: pure logic, config parsing/validation, formatting, layout calculations.
- Subsystem: services, lifecycle, scheduling, task cancellation, events, widget behavior.
- Integration: providers, config reload, surfaces, shared dependencies and failures.
- Desktop-session: real Hyprland/Wayland behavior, input, rendering, lifecycle.
- Long-session/regression: idle CPU/RAM/wakeups, growth, cleanup, repeated popup open/close, reload, widget removal, suspended collectors, duplicated service checks.

Use mock providers to simulate state changes, bursts, errors, disconnects and reconnects.

Quality gates include clean formatting, build/check/test/lint, actionable diagnostics, lifecycle cleanup and real-session verification where relevant. Establish baseline measurements before setting arbitrary budgets; then derive targets and regression thresholds.

Measure: startup, idle RAM, idle CPU, wakeups, optional-feature resource cost, active CPU, popup lifecycle, long-session retention, cleanup after removal.

## 17. Implementation workflow

**Design -> Prototype -> Prove -> Measure -> Expand**

For each step:
- Make one small change.
- Keep it reversible.
- Build and test.
- Test in a real desktop session when appropriate.
- Measure behavior/resource impact.
- Review architecture and failure modes.
- Commit a coherent verified change.

Diagnostics/inspection should explain active features, services, resource ownership and failures without becoming a continuously expensive monitoring feature.

## 18. Milestones

| Milestone | Focus | Exit gate |
|---|---|---|
| M0 | Engineering foundation: repo structure, logging, errors, CLI, tests, CI | Clean, reproducible project foundation |
| M1 | Wayland surface, buffers, render path, lifecycle | Stable minimal surface in real session |
| M2 | UI foundation: components, layout, input, text, hit testing | Small composed UI works predictably |
| M3 | TOML config, validation, theme, bar, clock, safe reload | Config-driven bar; invalid reload does not break running state |
| M4 | Hyprland provider/workspaces/actions | Event-driven workspace widget and action |
| M5 | Shared services, activation/suspension, scheduler, cancellation, resource baselines | Verified cleanup and measurable resource behavior |
| M6 | Incremental feature expansion | New features reuse proven foundations |

Milestones are gates, not calendar deadlines.

## 19. Prototype risks and open decisions

Prototype before committing to:
- Wayland surface/buffer architecture and toolkit strategy.
- Event loop and async integration strategy.
- Rendering and text stack.
- Invalidation strategy.
- Service activation/lease model.
- Central scheduler design.
- Widget logic runtime.
- Config watching and reload implementation.
- Dependency selection/version strategy.
- Actual performance baseline and targets.

High-risk areas: Wayland surface/buffer behavior, rendering/text, runtime/event-loop, resource lifecycle. Config reload and widget logic model are medium-risk.

Prototypes should be isolated, small, reversible, measurable, and discardable if they fail to prove the approach.

## 20. Decision register

### Firm project requirements
- Resource-conscious idle behavior is foundational.
- Optional features must not initialize unnecessarily.
- Shared collectors/services; no per-widget duplicate collectors.
- Explicit ownership and lifecycle.
- Active/Suspended/Disabled semantics.
- Event-driven preferred; polling must be justified.
- Cache must be bounded, justified and lifecycle-managed.
- Built-ins and user widgets share the framework.
- Widgets consume services, not direct platform IPC.
- Config validates before application.
- Invalid reload preserves working runtime.
- Start with a minimal bar; expand incrementally.
- Measure performance; no premature claims.
- Avoid premature plugin ecosystem/native extension work.

### Design directions/proposals
- Modular monolith initially.
- Logical crate boundaries described above, extracted incrementally.
- TOML config.
- CPU-first rendering; tiny-skia candidate.
- Central deadline-based scheduler.
- Integration/provider boundary, Hyprland first.
- Change-aware transactional reload.
- Three widget templates.
- Simple theme layering and optional modular config.

### Open/prototype-dependent
- Final crate split.
- Wayland/toolkit stack and surface approach.
- Renderer and text dependencies.
- Async/event-loop strategy.
- Service activation implementation.
- Scheduler mechanics.
- Widget logic language/runtime.
- Extension isolation/security approach.
- Cache and invalidation specifics.
- Performance budgets and benchmarks.

## 21. Recommended next phase

The planning architecture is consolidated. Next, move into **technical prototypes and dependency evaluation**, not full implementation yet. Prioritize the highest-risk foundations - Wayland surface/event loop, rendering/text, and resource/lifecycle behavior - with tiny throwaway experiments and measurements. Select dependencies only after the prototypes answer the key questions. Then begin M0/M1 with a validated foundation.
