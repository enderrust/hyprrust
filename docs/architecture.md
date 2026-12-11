# Hyprrust — Architecture Notes

> **Status (2026-12-11):** Historical design notes, written before the
> implementation. Much of it was realized differently: the crate is a
> single binary (not `hyprrust-core/-runtime/-render/-ui/-platform`),
> rendering is hand-written pixels + FreeType/HarfBuzz FFI (not
> tiny-skia candidates), and features marked MVP/deferred there —
> launcher, tray menus, control center, multi-output, vertical bars —
> have shipped. Read it as design rationale, not current fact.
> **Decision labels:** **Direction** = agreed design intent; **Proposal** = recommended but not locked; **Open** = requires later investigation or prototype.
> Architecture choices should be validated with small prototypes and real measurements before they become implementation commitments.

## Actual module map (0.4.0)

One binary crate, 27 modules in `src/main.rs`:

- Entry/loop: `main.rs` (CLI), `runtime.rs` (poll loop + tick), `state.rs` (`State` aggregate)
- Wayland: `wayland.rs` (surfaces, pointer/keyboard), `shm.rs`, `render.rs` (frame gates, hitbox normalization)
- Drawing: `draw.rs`, `layout.rs`, `paint.rs`, `text.rs` (FreeType/HarfBuzz FFI, capped caches)
- Config/content: `config/`, `widget.rs`, `content.rs`, `metrics.rs`, `hypr.rs`, `actions.rs`
- Buses: `bus.rs`, `wire.rs` (hand-rolled D-Bus), `dbus.rs` (monitor core, reconnect), `session.rs` (notifications/MPRIS/tray), `system.rs` (BlueZ/NetworkManager/logind), `audio.rs` (libpulse worker)
- Features: `panel.rs` (popups/OSD/control/calendar), `launcher.rs`, `clipboard.rs` (cliphist popup), `wallpaper.rs` (background layer), `ipc.rs` (toggle-popup socket), `xkb.rs` (libxkbcommon FFI), `png.rs` (preview/tray decode)

## 1. Architectural goals

Hyprrust should be resource-aware by design. The runtime should not start optional functionality, retain data, wake up, or render continuously without a reason.

Primary goals:
- Stability and clear ownership
- Low idle CPU/RAM and minimal unnecessary wakeups
- Demand-driven feature activation
- Shared services and authoritative state
- Event-driven operation where practical
- Small, testable subsystem boundaries
- Readable and safely reloadable configuration
- Extensible widgets without prematurely committing to a native plugin ecosystem
- Measured performance, not marketing claims

## 2. High-level conceptual layers

The proposed dependency direction is from platform capabilities toward user-facing behavior:

```text
Platform / Wayland / Compositor
            │
            ▼
Platform adapters and integration providers
            │
            ▼
Shared services and normalized capabilities
            │
            ▼
Runtime lifecycle, state, events, scheduler
            │
            ▼
Modules / widget logic / bindings / actions
            │
            ▼
UI components and layout
            │
            ▼
Renderer
```

Configuration describes desired runtime composition and is resolved before changes are applied. Diagnostics and resource inspection should be available across layers.

Avoid allowing UI/widget code to depend directly on external provider implementations. It should consume normalized state, events, capabilities, and actions.

## 3. Responsibility boundaries

### Platform
- Owns the Wayland connection and platform surface lifecycle.
- Handles platform-specific input/output and compositor interactions.
- Exposes platform capabilities through an internal boundary.
- Does not become a dumping ground for feature logic.

### Integration/provider
- Talks to an external system (e.g. Hyprland IPC, audio/network APIs).
- Normalizes provider-specific state and events.
- Handles unavailable providers, errors, reconnects, and capability reporting.
- Is isolated so alternatives can be considered without rewriting core/widget logic.

### Service
- Owns shared data collection or operations for a domain.
- Avoids duplicated connections/collectors for each widget.
- Activates only when consumers need it.
- Publishes normalized state/events and provides operations.

### Module/feature
- Coordinates feature behavior, configuration, lifecycle, dependencies, and user-facing logic.
- Requests service capabilities rather than creating duplicate collectors.
- Is not automatically a permanently running process.

### Widget
- Presents information and interaction in a composed UI.
- Consumes bindings/state/events and emits actions.
- Should not independently open a system connection or run redundant collectors.

### UI components and layout
- Provide reusable visual building blocks, composition, sizing, layout, hit testing, and interaction semantics.
- Avoid owning unrelated system service logic.

### Renderer
- Converts the resolved UI representation into pixels.
- Retains only resources justified by active surfaces and measured needs.
- Does not require continuous repainting when the scene is idle.

## 4. Runtime ownership and resource lifecycle

**Direction:** single-owner runtime orchestration with explicit resource ownership and shared services.

Every task, subscription, timer, collector, cache, connection, and temporary allocation should have a clear owner and cleanup path.

### Feature states

| State | Expected behavior |
|---|---|
| Active | In use; necessary resources and relevant updates are enabled |
| Suspended | Temporarily inactive; timers stop, subscriptions reduce, temporary resources are released where practical |
| Disabled | Not configured/wanted; optional initialization does not happen |

A shared service is not destroyed when one consumer disappears if another still needs it. Consumer/resource relationships determine activation and shutdown.

Illustrative resource graph:

```text
Runtime
├── Shared platform connection
├── Audio service
│   ├── Bar volume widget (consumer)
│   └── Audio popup (consumer while open)
├── Network service
│   └── Network widget (consumer)
└── CPU monitor
    └── CPU widget (consumer while enabled/visible)
```

The exact ownership/consumer-count mechanism is **Open** and must be designed before implementation.

## 5. Resource and cache policy

### Default rule
Do not cache data merely because caching is easy. Keep only necessary authoritative current state and avoid redundant copies.

Potentially justified shared/bounded caches:
- Font resources
- Icons
- Demand-loaded images
- Layout results
- Render buffers needed by active surfaces

Each cache must document:
- Why it exists
- Maximum size/bound
- Invalidation rules
- Lifetime/retention policy
- Clear/trim behavior
- Memory-pressure behavior, if applicable
- Evidence it improves performance

Avoid:
- Unbounded caches/history
- Hidden-widget content retained indefinitely without reason
- Duplicate state copies
- Preloading optional features without justification
- Large persistent scene graphs or old-frame retention without evidence

## 6. Scheduling, events, and tasks

**Direction:** events preferred; periodic work only when justified.

- Use provider events where available.
- Centralize necessary timer scheduling; deadline-based scheduling is a candidate.
- Avoid a timer per widget when shared scheduling is possible.
- Every asynchronous task has an owner and cancellation path.
- Suspend/stop work when its consumers are inactive.
- Stop animation scheduling when animation completes.
- Avoid polling without documented necessity and a reasoned interval.
  Sole exception: `WorkspaceMonitor::tick` polls `workspace_status()` every
  500 ms only while the Hyprland event socket (`.socket2.sock`) is missing or
  reconnecting, because no event source exists then. Polling stops as soon as
  the socket connects; each query has a 250 ms read timeout and a 64 KiB cap.
- Keep resource/wakeup behavior inspectable.

Exact scheduler model, async runtime, event bus/channel approach, and backpressure strategy are **Open**.

## 7. Rendering and UI direction

**Direction:** CPU-first rendering, with tiny-skia as a candidate.

Principles:
- Avoid needless repainting.
- Render only when state, layout, or animation requires it.
- Animations should schedule only while active.
- Retain buffers/scenes only while justified by active surfaces.
- Share font/icon resources.
- Validate rendering behavior and resource costs in prototypes.

**Open:** final renderer crate/API, Wayland buffer strategy, text shaping stack, retained vs immediate UI representation, invalidation granularity, accessibility semantics, and detailed component/layout contracts.

## 8. Integrations and service sharing

Proposed boundary:

```text
Hyprrust core
      │
Integration interface
      │
 ┌────┴─────────┬─────────────┐
 │              │             │
Hyprland      Audio         Network
provider      provider      provider
 │              │             │
IPC/API       system API    system API
```

Guidelines:
- Prefer existing system services.
- Avoid duplicate provider connections.
- Keep optional dependencies isolated.
- Do not activate integrations without consumers.
- Normalize state/events/capabilities.
- Handle errors and reconnection.
- Test providers independently.
- Keep core independent of provider-specific details.

The initial integration target is Hyprland workspace state/actions. Additional providers should follow only after the foundation is proven.

## 9. Built-in features

Built-ins should use the same services, widget, UI, configuration, and lifecycle framework as user widgets. They should not be hardcoded special cases.

Initial feature categories (future scope):
- Shell essentials: clock, workspaces, window info, layout indicators
- System status: CPU, RAM, temperature, storage, battery
- Connectivity: network, Wi-Fi, optional Bluetooth
- Media/devices: audio, media players, device controls
- Shell interfaces: control center, popup, menus, panels, OSDs
- Utilities: launcher, power controls, notifications, custom actions

This list does not mean all features belong in the MVP.

## 10. Widget authoring and extensibility

Three creation templates are planned:

### Blank
Minimal valid widget structure.

### Scaffold
Example component usage, placeholder state, actions, and clearly marked sections to edit.

### Prebuilt
A functional example widget, designed to be customized.

Proposed workflow:

```text
Create → select template → edit → validate → preview/test → enable
```

Widget implementation should use a consistent framework. Instance configuration is separate from implementation code. Ordinary widget creation should not require Rust compilation.

Extension progression:
1. Built-ins
2. User widgets
3. Custom widget logic
4. Reusable widget packages
5. Advanced/native extensions only if justified
6. Distribution/compatibility/security ecosystem later

Do not implement a plugin manager or marketplace early. Native extensions would be trusted unless a genuine isolation/sandbox model is designed and implemented; do not claim sandboxing otherwise.

**Open:** widget logic language/runtime, API contracts, capabilities, validation/preview environment, package format, version compatibility, and security model.

### Lightweight declarative widget model

**Direction:** ordinary widgets should be described declaratively and run through one small native runtime. Optimize for maintainability and low idle resource use rather than inventing a new language or embedding a general-purpose scripting engine.

The initial model should have three distinct parts:

1. **Widget manifest** — stable identity, name, version, description, and declared compatibility.
2. **Widget definition** — a declarative component tree describing the UI and its layout.
3. **Runtime bindings and actions** — narrowly defined connections between UI properties, typed state, events, and supported operations.

The main configuration continues to decide whether a widget instance is enabled and where it is placed. A widget definition describes what that widget presents; it must not independently start services or own platform connections.

#### Composition and format

- Represent ordinary widget UI as data, not executable code.
- Use a deliberately small set of reusable components and composition primitives.
- Prefer an established, well-maintained serialization/parser library over a custom grammar or parser.
- Do not force TOML into deeply nested component trees merely because TOML is used for the main configuration. The widget-definition format should be selected by a small prototype that compares readability, parser/dependency cost, validation, and ease of editing.
- Keep the component tree independent of the eventual file syntax so the format can change without redesigning runtime ownership or widget behavior.
- Do not require Rust compilation to create, edit, validate, or use an ordinary widget.

#### Bindings, state, and actions

- Bindings expose selected, typed runtime or shared-service state to component properties.
- Shared services remain the authoritative owners of external data; widgets must not create duplicate collectors, connections, or copies of service state.
- Widget-local state is limited to presentation and interaction state that does not belong in a shared service.
- Components emit typed actions. The runtime validates and performs supported operations through declared capabilities.
- Widget definitions cannot execute arbitrary shell commands, open arbitrary system connections, create unmanaged threads, or install their own polling loops.
- Event subscriptions and scheduled updates are owned by the runtime and exist only while there is an active consumer. Periodic updates must use the shared scheduler where required.
- Static widgets should require no background work. A widget that only displays state should not receive a timer merely because it exists.

The initial binding/action vocabulary should remain small and cover real built-in and user-widget requirements. New capabilities should be added deliberately, with ownership, validation, failure behavior, and lifecycle defined before exposure.

#### Custom logic and extension boundary

The initial ordinary-widget path will not embed JavaScript, Lua, or another general-purpose scripting engine, and will not load arbitrary native code. It will also not introduce a custom widget programming language or a Rust macro that forces users to rebuild Hyprrust.

Simple behavior should be expressed through the declarative binding/action contract. More complex user-authored logic remains a later extension question: investigate it only when real widget use cases cannot be expressed cleanly with the initial model, and compare its maintenance, security, startup, memory, and idle costs before choosing a mechanism. Do not imply that the initial declarative model provides unrestricted custom programming.

#### Templates

Blank, Scaffold, and Prebuilt remain three starting points for the same widget format and runtime contract:

- **Blank:** minimum valid manifest and definition.
- **Scaffold:** annotated examples of components, bindings, local state, and supported actions.
- **Prebuilt:** a complete working widget assembled from the same supported primitives.

Templates must not introduce separate execution models or privileged behavior. All templates follow the same validate → preview/test → enable workflow.

**Open:** exact serialization format and file layout; initial component inventory; binding and action schema; validation diagnostics; preview implementation; and whether a later advanced-logic extension is justified.


## 11. Configuration architecture

### Configuration principles
- Declarative: describe desired appearance and behavior, not internal operations.
- Readable and modular, but splitting files remains optional.
- Explicit, deterministic imports; no directory auto-discovery.
- Validate before applying.
- Preserve the last working runtime on invalid reload.
- Reuse unaffected resources during updates.
- Version configs and migrate conservatively.
- Runtime state is not configuration.

### Proposed format and location
**Proposal:** TOML as primary format, with a root config and optional modular files under a configuration directory (e.g. `~/.config/hyprrust/`).

Possible organization:

```text
hyprrust/
├── config.toml
├── bars/
├── widgets/
├── themes/
├── layouts/
├── surfaces/
├── services/
├── scripts/
└── widgets-src/
```

This is optional modularity; a simple setup should not require a large directory tree.

### Root configuration
Proposed responsibilities:
- Config version
- Active theme
- Explicit imports
- General settings
- Main surface/bar composition

Imports:
- Explicit and deterministic
- Relative to config root by default
- No automatic directory scanning
- Cycle detection and bounded depth
- Diagnostics for duplicates and missing references
- Path confinement by default; absolute/external imports require a deliberate policy

### Bars and widget instances
Bars compose widget instances in configurable regions (start/center/end as a conventional arrangement, not a rigid UI assumption). Widget instance identity is distinct from widget type.

Illustrative TOML only:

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

Illustrative widget instance:

```toml
id = "clock"
type = "builtin.clock"
format = "%H:%M"
tooltip_format = "%A, %d %B"
show_seconds = false
click_action = "open-calendar"
```

Actual schema and syntax are **Open**.

### Reusable layouts
Layouts are first-class definitions usable by bars, popups, panels, and other surfaces. They should describe composition rather than duplicate widget/service state.

Potential primitives: nested containers, direction, spacing, padding, alignment, constraints, and eventually responsive/conditional behavior. Avoid building an elaborate dynamic layout engine before the first use cases are validated.

### Theme layering
Proposed precedence:

```text
System defaults
      ↓
Active theme
      ↓
Surface styles
      ↓
Widget/local overrides
```

Shared theme tokens may cover colors, opacity/transparency, borders, corner radii, spacing, typography, icon sizes, density, shadows/blur (when supported), component states, and animation. Theme inheritance should be shallow (at most one parent) unless real needs prove otherwise.

Theme changes should affect visuals without changing service logic or lifecycle.

### Services in config
Service configuration describes settings/availability, not a command to keep every service running. Runtime demand and dependency resolution decide when optional resources activate. Multiple consumers share one service.

### Surfaces
Bars, popups, panels, control centers, launchers, OSDs, menus, and custom surfaces share lifecycle/configuration concepts, but surface-specific semantics should remain distinct (e.g., bar monitor/anchor, popup trigger/dismissal, OSD transient lifetime).

### Profiles
Initially, profiles should be alternative configuration roots (e.g. laptop/work/experimental), not a complex multi-layer merge system.

### Validation, resolution, and reload
Proposed pipeline:

```text
Read files
  → Parse
  → Resolve imports
  → Validate schemas and references
  → Resolve themes/layouts/dependencies
  → Build desired configuration/change set
  → Prepare affected runtime changes
  → Apply atomically
  → Commit
```

If parsing, validation, or preparation fails, keep the old working runtime.

Change-aware reload should touch only affected parts: e.g. clock formatting updates the clock, theme changes update affected styling, and removed widgets release dependencies when no consumer remains.

### Diagnostics and tooling
Future CLI commands may include:
- `hyprrust config validate`
- `hyprrust config inspect`
- `hyprrust config explain` (show value/source/precedence)
- `hyprrust diagnostics`
- `hyprrust reload`
- `hyprrust preview` (when preview infrastructure exists)
- `hyprrust config migrate`

Diagnostics should identify file, configuration path, cause, and helpful suggestions. Do not silently discard invalid or migrated values.

## 12. Proposed workspace organization

**Proposal, not a locked crate list:** start as a modular monolith/small purposeful workspace. Avoid both one giant unstructured crate and dozens of tiny crates.

Candidate boundaries:
- `hyprrust-core`: shared types, configuration contracts, errors, abstractions
- `hyprrust-runtime`: lifecycle, scheduler, ownership, state, activation
- `hyprrust-render`: renderer and drawing primitives
- `hyprrust-ui`: components, layout, interaction, widget composition
- `hyprrust-platform`: Wayland/compositor/platform integration boundaries
- `hyprrust`: application entry, startup/orchestration, CLI

Some boundaries may initially remain modules inside a crate. Extract crates only when boundaries and dependency needs are validated.

## 13. Startup, shutdown, and runtime flow (proposed)

Startup:
1. Parse CLI and configuration location.
2. Load and validate config.
3. Resolve dependencies, surfaces, widget composition, and required capabilities.
4. Initialize only required platform and provider resources.
5. Prepare active services and UI surfaces.
6. Start owned tasks/subscriptions.
7. Enter event-driven runtime.

Runtime:
- Receive platform/provider events, input, config changes, and scheduled deadlines.
- Update authoritative state.
- Notify affected consumers.
- Recompute/invalidate affected UI/layout only.
- Render when necessary.
- Activate/suspend shared services according to consumer demand.

Shutdown:
- Stop accepting new work.
- Cancel owned tasks and timers.
- Unsubscribe providers.
- Destroy surfaces and release temporary buffers.
- Close owned connections/resources in a predictable order.

This flow is a proposal; the event model, async runtime, scheduling design, and exact ordering need implementation planning and prototypes.

## 14. MVP and deferred scope

### MVP candidate
- One working Wayland bar/surface
- CPU-first rendering
- Basic UI components/layout
- Configuration load/validation
- Theme tokens
- Clock widget
- Hyprland workspace provider/widget
- Basic click interaction
- Safe config reload
- Lifecycle cleanup
- Resource measurements

### Defer
- Full control center
- Complex popup ecosystem
- Plugin manager/marketplace
- Native extensions
- Advanced animation system
- Large widget catalog
- GUI config editor
- Complex dynamic layouts
- Many compositor/provider integrations
- Complex profile merging

## 15. Testing and observability

Tests should cover:
- Unit tests for pure logic and configuration resolution
- Valid/invalid config and diagnostics
- Import cycle, missing reference, duplicate ID, version migration cases
- Service activation and deactivation with multiple consumers
- Task cancellation and cleanup
- Integration/provider boundaries
- Surface open/close and reload lifecycle
- Rendering/UI behavior
- Long-session and repeated lifecycle regressions

Observability should help answer:
- What is active and why?
- Which consumers require each service?
- Which tasks/timers/subscriptions are running?
- What resources are retained?
- Why did configuration reload fail or change a component?
- Where is CPU/RAM/wakeup activity coming from?

Do not add heavyweight diagnostics to the normal idle path; diagnostics should be opt-in or low-overhead.

## 16. Risks and prototype questions

Prototype/investigate before locking:
- Wayland surface/buffer architecture
- Renderer and text stack
- UI composition and layout strategy
- Event-driven runtime and scheduling
- Async runtime/dependency cost
- Hyprland IPC event integration
- Configuration reload atomicity
- Declarative widget component, binding, and action contracts
- Prototype existing widget-definition formats and measure parser/dependency/runtime costs
- Advanced custom-logic and capability boundaries (deferred; investigate only if required)
- Resource tracking without excessive overhead
- Cross-provider error/reconnect behavior

## 17. Decision summary

| Topic | Current direction | Status |
|---|---|---|
| Resource philosophy | Demand-driven; idle means genuinely idle | Direction |
| Lifecycle | Active / Suspended / Disabled | Direction |
| Ownership | Explicit owners and shared resources | Direction |
| Event model | Event-driven where possible | Direction |
| Polling | Avoid unless justified | Direction |
| Caching | Bounded, justified, lifecycle-aware | Direction |
| Rendering | CPU-first; tiny-skia candidate | Proposal |
| Core/provider boundary | Integration providers normalize external APIs | Direction |
| Built-ins | Same framework as user widgets | Direction |
| Widget templates | Blank / Scaffold / Prebuilt | Direction |
| Extensions | Delay native/plugin ecosystem | Direction |
| Config format | TOML | Proposal |
| Config imports | Explicit, deterministic, bounded | Proposal |
| Config reload | Validate/prepare/apply transactionally | Proposal |
| Themes | Defaults → theme → surface → local overrides | Proposal |
| Profiles | Alternative roots initially | Proposal |
| Workspace | Modular monolith/small purposeful workspace | Proposal |
| Async/runtime/scheduler | To be selected after investigation | Open |
| Widget authoring model | Lightweight declarative composition with constrained bindings/actions | Direction |
| Ordinary widget execution | Shared native runtime; no scripting engine or Rust compilation | Direction |
| Widget definition syntax | Existing serialization format selected by prototype; no custom DSL | Open |
| Advanced custom widget logic | Deferred until demonstrated need | Open |
| Exact config schema | To be designed | Open |
| Rendering/text stack | To be prototyped/validated | Open |
| Performance budgets | Set after baseline measurements | Open |

## 18. Next architecture phase

Complete the Developer & Implementation Architecture blueprint:
- Rust workspace/module structure
- Subsystem responsibilities and ownership
- Internal interfaces and communication contracts
- Event/state/action model
- Runtime startup, reload, and shutdown lifecycle
- Crate/dependency strategy and selection
- Build, test, debug, and measurement infrastructure
- MVP scope and vertical-slice milestones
- Technical risks and prototype plan

After that, consolidate the plan and architecture notes into a single implementation-oriented master blueprint. Do not begin broad implementation until the foundation has been reviewed and tested.

## Event-loop budget exceptions (measured 2026-12-10)

The budget in `docs/goals.md` (no shell-facing path blocks the event loop
for more than 100 ms) has these known, bounded exceptions. Set
`HYPRRUST_SLOW_MS=<n>` to log any tick segment (config reload, workspace
tick, metrics sample, render, font scan) exceeding `n` ms.

- **Startup handshakes** (before the loop starts): Wayland roundtrips and
  D-Bus auth/name requests, each bounded by a 2 s timeout. A stuck bus
  delays startup, never the running loop.
- **First non-bundled glyph**: `fontdb::load_system_fonts()` scans system
  font directories once (typically tens to hundreds of ms). One-time cost
  for CJK/emoji; subsequent frames use fallback faces.
- **Font file read on reload**: `font.path` is read synchronously when the
  config changes (local file, user-controlled size).
- **Wallpaper decode on reload/output change**: the configured image is
  decoded and fill-cropped synchronously (bounded: 32 MiB file, 12 MP),
  then only the cropped frame per output is retained.
- **Hyprland resync queries**: rename/create/monitor events and socket
  reconnects trigger `workspace_status()` — up to six short IPC queries,
  each with a 250 ms read timeout. Rare (user-driven events only).
- **Fallback polling when the Hyprland event socket is unavailable**:
  `workspace_status()` retry every 500 ms (documented in `hypr.rs`); each
  query is timeout-bounded as above.
- **Audio worker poll**: the libpulse thread blocks in its mainloop with
  a 250 ms timeout so commands apply promptly; it is off-loop and exists
  only when an `audio`/`mic` module is configured.
- **Command capture workers**: `try_wait` polling every 10 ms on worker
  threads (off-loop), bounded by the 5 s capture deadline.

Everything else on the loop is event-driven or 1 s-tick work that
completes in well under 1 ms on the reference machine.
