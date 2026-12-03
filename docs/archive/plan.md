# Hyprrust — Project Plan (archived, superseded by blueprint.md)

> **Status:** Planning only · No implementation started  
> **Purpose:** Track the project's vision, scope, staged development, and decisions.  
> These plans are working direction, not a claim that features or performance targets already exist.

## 1. Vision

Hyprrust is intended to become a Rust-based, resource-conscious desktop shell/bar for Wayland, initially focused on Hyprland. It should be highly configurable and extensible without becoming an always-running, resource-hungry collection of features.

The guiding principle is:

> **If a feature isn't being used, it shouldn't consume resources as though it were being used.**

Priorities:

1. Stability
2. Usability
3. Aesthetics
4. Speed
5. Information density
6. Keyboard workflow
7. Uniqueness

## 2. Product principles

- Optimize for the real idle state, not merely startup or an empty surface.
- Low idle CPU, RAM, wakeups, and background activity.
- Demand-driven features and integrations; shared resources for multiple consumers.
- Event-driven operation where available; no unexplained polling.
- Explicit ownership, cancellation, suspension, and cleanup.
- Avoid caching by default. Caches must be justified, bounded, invalidatable, and measurable.
- Configuration should be readable, modular, explicit, validated, and safe to reload.
- Built-ins and user-created widgets should use the same underlying framework.
- Prefer mature system services and libraries to reinventing infrastructure.
- Measure resource usage rather than making unverified “lightweight” claims.
- Build a small, stable foundation before adding feature breadth.

## 3. Scope and feature direction

### Shell essentials
- Bar/surface foundation
- Clock
- Hyprland workspaces
- Window information and layout indicators as future candidates

### System status and connectivity
- CPU/RAM/temperature/storage/battery
- Network and Wi-Fi
- Bluetooth, optional
- Monitoring features should activate only when configured and needed

### Media and devices
- Audio controls and device selection
- Media-player state and controls
- Shared service connections, not per-widget duplication

### Shell interfaces and utilities
- Popups, menus, panels, control center, OSDs
- Launcher, power controls, notifications, custom actions

Features will be introduced gradually. This list is a direction, not an initial release checklist.

## 4. Custom widgets

The intended widget-creation flow provides three templates:

1. **Blank** — minimum valid structure for starting from scratch.
2. **Scaffold** — example sections, placeholder state, actions, and component usage for learning.
3. **Prebuilt** — a working widget that can be customized.

Workflow:

Create → choose template → edit → validate → preview/test → enable.

Ordinary widget authoring should not require compiling Rust or rebuilding the shell. The exact widget language/runtime remains an open technical decision.

## 5. Integrations and extensions

Keep Hyprrust core independent of external technologies through integration/provider boundaries. Providers normalize external APIs, handle reconnection/failure, and expose capabilities/events to shared services.

Extension progression:

1. Built-in components and modules
2. User-created widgets
3. Custom widget logic
4. Reusable widget packages
5. Advanced/native extensions only when justified
6. Ecosystem/distribution tooling after the framework matures

Do not build a plugin manager, marketplace, or native-extension compatibility burden prematurely. Native extensions, if ever supported without real isolation, must be treated as trusted code.

## 6. Configuration direction

- TOML is the proposed primary configuration format.
- A root configuration file with optional modular files.
- Explicit imports instead of automatic directory scanning.
- Config describes desired appearance and behavior; it is not runtime state.
- Widget instances are configuration references to widget types and settings.
- Reusable layouts, bars, themes, and surfaces.
- Theme layering: system defaults → active theme → surface styles → local overrides.
- Optional services activate based on actual consumers.
- Validate and resolve configuration before applying it.
- Reload changes transactionally; invalid configuration must leave the current working runtime intact.
- Config versioning and conservative migration are planned.
- Alternative configuration roots/profiles are preferred initially over complex merge precedence.

Detailed proposal and open questions are recorded in [architecture.md](../architecture.md).

## 7. Resource lifecycle and performance

Feature/resource states:

- **Active:** in use; necessary resources and relevant updates enabled.
- **Suspended:** temporarily unused; stop timers, reduce subscriptions, release temporary resources where practical.
- **Disabled:** not configured or not wanted; optional initialization should not occur.

Resources should have explicit owners. Shared services stay alive while any consumer requires them, then release when no longer needed.

Performance and memory rules:
- No recurring polling without a documented reason.
- Shared collectors/services across consumers.
- Timers centralized and scheduled by deadlines where appropriate.
- Async tasks owned and cancellable.
- No unbounded caches or histories.
- Hidden widgets should suspend unnecessary work.
- No continuous repaint without a reason.
- Animations stop scheduling when complete.
- Disabled optional features should not initialize.
- Resource use should be inspectable and measurable.

Measure actual baselines before setting hard budgets:
- Startup time
- Idle RAM and CPU
- Wakeups/activity while idle
- Resource use with feature combinations
- Repeated surface open/close
- Cleanup after removal/reload
- Active rendering and update load
- Long-session retention

## 8. Proposed development sequence

These milestones are staged, not calendar deadlines. Each should leave the project buildable and testable.

### Planning — engineering blueprint
- Consolidate vision and architectural decisions
- Mark decisions as direction, provisional, or unresolved
- Define subsystem boundaries, ownership, contracts, and event/state/action model
- Choose Rust workspace/module organization and dependencies
- Identify technical risks and prototype questions
- Finalize MVP scope

### M0 — Project foundation
- Repository/workspace skeleton
- Error and logging/diagnostics conventions
- CLI skeleton
- Build, formatting, linting, test conventions
- CI basics

### M1 — First surface
- Wayland connection and surface lifecycle
- One basic surface
- Minimal rendering path
- Static content/frame
- Shutdown and cleanup

### M2 — UI foundation
- Components and layout
- Input handling and hit testing
- Text
- Basic interaction model
- UI tests/prototypes

### M3 — Configuration and theme
- TOML load and validation
- Configuration resolution
- Theme tokens
- Configurable bar composition
- Clock widget
- Safe reload

### M4 — Hyprland integration
- Provider boundary and IPC integration
- Workspace events and state
- Workspace widget
- Click-to-switch interaction
- Error/reconnect behavior

### M5 — Resource architecture
- Lifecycle activation/suspension/disablement
- Shared services and demand activation
- Scheduling and task cancellation
- Cleanup/resource ownership
- Measurement baselines and regression checks

### M6 — Carefully expand
- Additional integrations and built-in widgets
- Audio/network/battery as appropriate
- Popups and other surfaces
- User widget authoring
- Notifications and other features based on validated needs

## 9. Initial MVP proposal

The first useful, testable vertical slice should be intentionally small:

- One Wayland bar/surface
- CPU-first rendering direction
- Basic UI components and layout
- Configuration loading and validation
- Theme tokens
- Clock widget
- Hyprland workspace integration
- Basic click interaction
- Safe configuration reload
- Lifecycle cleanup
- Resource measurement

Initially defer:
- Full control center
- Complex popup ecosystem
- Plugin manager/marketplace
- Native extensions
- Advanced animations
- Large widget library
- GUI configuration editor
- Complex dynamic layout engine
- Multiple compositor integrations
- Complex profiles and merge rules

## 10. Quality gates

Before expanding scope, check:

- Clean build and reproducible development setup
- Unit tests and integration tests for subsystem boundaries
- Valid and invalid configuration tests
- Runtime stability in a real Hyprland session
- Correct lifecycle and cleanup
- Useful, actionable diagnostics
- Resource measurements and regressions
- No accidental feature/resource activation
- Changes are small and reviewable

## 11. Working method

**Design → Prove → Measure → Expand**

For each change:
1. Establish a clear requirement and decision.
2. Make a small implementation/prototype.
3. Build and test.
4. Run it in the actual desktop session when relevant.
5. Measure or inspect behavior.
6. Review architectural impact.
7. Commit only after validation.

Do not implement the entire shell in one pass. Correct foundational problems before building on top of them.

## 12. Current status

| Area | Status |
|---|---|
| Vision and priorities | Defined |
| Resource-conscious philosophy | Defined |
| Rendering direction | CPU-first; tiny-skia is a candidate/direction, not yet validated |
| UI/component direction | Planned |
| Runtime/state direction | Planned |
| Built-in feature direction | Defined |
| User-widget templates | Direction defined |
| Integration/provider boundaries | Direction defined |
| Extension strategy | Deferred by design |
| Configuration architecture | Proposed |
| Developer/implementation blueprint | Next planning stage |
| Implementation | Not started |

## 13. Next planning step

Complete the **Developer & Implementation Architecture** blueprint: workspace/module structure, subsystem ownership, interfaces, event/state/action model, startup/shutdown lifecycle, dependency/crate choices, testing/debugging infrastructure, MVP boundaries, and prototype risks.

Only then consolidate this plan and the architecture document into an implementation-ready master blueprint.
