# Hyprrust Prototype Plan (archived)

> Status: planning/design only. These experiments are isolated and disposable. No live desktop configuration changes, no top-layer experiments, and no production implementation are authorized by this plan.

## Purpose

Resolve the highest-risk technical unknowns before choosing dependencies or starting the shell implementation. Prototypes should be small, reversible, measurable, and easy to discard.

The guiding priorities remain stability, usability, and actual resource savings. We will not optimize by guesswork or accept unnecessary background work.

## Prototype rules

- Work in a separate scratch directory/repository branch; do not modify live Hyprland, Serpantinum, or desktop configuration.
- One prototype question at a time; one reversible experiment per step.
- Do not use top-layer or equivalent experiments. Surface tests must use a non-top layer or another isolated, safe surface arrangement.
- Do not install a replacement shell, dock, tray, or other desktop component.
- Avoid creating long-running services; experiments run on demand and are stopped/cleaned up.
- Record environment, dependencies, commands, outcome, measurements, and decision.
- Every experiment ends with keep / revise / discard and a cleanup check.
- No dependency is finalized until evidence and tradeoffs are reviewed.
- Never claim performance success without measurements.

## Ordered experiments

### P0 — Baseline environment and constraints (read-only)
**Question:** What existing environment/API constraints will prototypes need to respect?

Inventory relevant versions and available protocol/tooling without changing the system: Rust toolchain, Wayland session/protocol availability, Hyprland version, relevant development packages, current session details, and existing shell/runtime constraints.

**Methods:** Read-only diagnostics only. Do not install packages.

**Output:** Baseline note with versions, missing tooling, and constraints.

**Exit gate:** We know what is available and what would require optional installation later. No package changes.

### P1 — Wayland surface and lifecycle
**Question:** Can a small Rust program create a Wayland surface, receive events, draw/commit a buffer, resize/respond, and cleanly destroy its resources without disturbing the current desktop?

**Experiment:** Minimal isolated program. Use a safe non-top layer or otherwise non-invasive arrangement; no top-layer placement/experiments. Avoid implementing widgets or a configuration system. Test surface creation, initial configure, buffer commit, event processing, resize/configure, and exit cleanup.

**Observe:** Correct protocol behavior, stability, errors, ownership/cleanup, event-loop complexity, and dependency footprint.

**Success criteria:**
- Starts and exits repeatedly without crashing or leaving resources behind.
- Surface behavior is correct in the isolated test arrangement.
- Configure/resize events are handled without protocol errors.
- No uncontrolled polling or busy loop.
- No impact to the user's existing shell or desktop.

**Exit gate:** Keep/revise/discard surface approach documented. If the desired layer behavior cannot be safely tested under the restriction, defer that specific behavior and record it rather than using a prohibited experiment.

### P2 — Event-loop and input/event handling
**Question:** Can the selected event-loop strategy coordinate Wayland events, input, timers/deadlines, and future integration events with low idle activity?

**Experiment:** A tiny event-loop demonstration with Wayland events and a small number of explicitly scheduled deadlines. No continuous timer; include an idle period and event-triggered activity. Evaluate candidate approaches only as needed.

**Observe:** Thread count, idle CPU, wakeups if measurable, cancellation behavior, event-loop integration, complexity, and failure behavior.

**Success criteria:**
- Idle loop blocks/waits rather than spins.
- Timers occur at their requested deadlines and can be canceled.
- Event sources can coexist without polling loops.
- Cleanup and shutdown are predictable.
- Thread/runtime footprint is recorded.

**Exit gate:** Select a preferred event-loop/runtime direction, or identify the remaining blocker.

### P3 — CPU rendering and invalidation
**Question:** What renderer can meet the visual and lifecycle needs without expensive retained state or unnecessary redraws?

**Experiment:** Render a few basic primitives, rounded rectangles, clipping, simple gradients if needed, icons/bitmap assets, and text into a buffer. Compare at least one practical CPU-rendering candidate if the first candidate's tradeoffs are unclear. Include a static frame and an event-driven change.

**Observe:** Quality, CPU time per render, memory, dependencies, integration with Wayland buffers, text clarity, and invalidation complexity.

**Success criteria:**
- A static frame does not continuously redraw.
- Changes trigger rendering; no idle repaint loop.
- Basic shapes, clipping, and text are acceptable for a bar.
- Buffers/resources have clear ownership and release.
- Rendering approach is documented with tradeoffs and measurements.

**Exit gate:** Choose or shortlist renderer and invalidate/redraw strategy. No broad renderer framework yet.

### P4 — Text shaping and font handling
**Question:** What text stack is practical for readable UI, correct shaping, reasonable memory use, and low complexity?

**Experiment:** Render clock text, Latin strings, mixed-width text, symbols, and a small set of representative glyphs using candidate text stacks. Check shaping, font fallback, rasterization, cache behavior, and resize/layout integration.

**Observe:** Quality, correctness, dependency complexity, memory retention, CPU cost, font discovery/fallback, and cache policy.

**Success criteria:**
- Text is legible at intended bar sizes.
- Common strings and symbols behave acceptably.
- Fallback behavior is understood.
- Cache is bounded or justified; static text avoids needless rerasterization.
- Integration with the chosen renderer is viable.

**Exit gate:** Select text stack or shortlist and record limitations.

### P5 — Resource lifecycle and shared service proof
**Question:** Can consumers share one service, and can service work stop when its last consumer suspends/removes?

**Experiment:** A synthetic provider/service with two consumers. Activate first consumer, add second, remove one, suspend both, re-activate, then remove. Use instrumentation for consumer count, service starts/stops, subscriptions, tasks, timers, and memory.

**Success criteria:**
- Exactly one shared service instance for concurrent consumers.
- Service activation occurs on first consumer (or documented dependency).
- Removing one consumer does not disrupt another.
- Service shuts down when no active consumer remains.
- Suspended consumers stop their unneeded work.
- Repeated lifecycle cycles do not accumulate tasks/subscriptions/resources.

**Exit gate:** Proven lifecycle mechanism or revise the ownership/lease model.

### P6 — Configuration parsing and safe reload proof (small)
**Question:** Can configuration be validated and changes applied without destroying the running working state when input is invalid?

**Experiment:** Minimal TOML config with a surface, a clock widget, and theme token. Parse and validate, compare old/new desired state, prepare a small change, apply, and simulate invalid config. Avoid building the complete configuration system.

**Success criteria:**
- Clear validation errors include actionable context.
- Invalid configuration does not replace the valid running state.
- A small targeted change only touches its affected element.
- Failed preparation can be rolled back/abandoned.
- No config parsing executes commands/scripts.

**Exit gate:** Reload design supported by a small proof; full config implementation deferred.

### P7 — Hyprland provider and mock parity
**Question:** Can Hyprland state/events/actions be exposed through a small provider boundary without widget code depending on IPC details?

**Experiment:** Read workspace snapshot, listen for relevant events, expose a switch-workspace action. Add a mock provider with deterministic test events, failures and reconnect scenarios. Keep the initial surface/workspace widget scope only.

**Success criteria:**
- Provider data is normalized and typed.
- Event updates avoid needless polling.
- IPC failure/reconnection behavior is defined.
- Widget/service can be tested with mock provider.
- Provider owns and cleans up its connections.

**Exit gate:** Provider contract and initial integration approach documented.

## Resource measurements

Collect what is practical for each prototype, without inventing arbitrary budgets yet:

- Idle CPU usage and whether it remains near baseline.
- Resident memory and growth over repeated lifecycle cycles.
- Thread count.
- Wakeups / event-loop activity when measurable.
- Startup and shutdown time.
- Render CPU/time and redraw frequency.
- Task, timer, subscription, connection and buffer counts.
- Resource behavior with active, suspended, and removed consumers.

First record a baseline, then compare candidate approaches under the same conditions. Performance targets will be established from evidence and practical needs.

## Decision record format

For every prototype, keep a short record:

- **Question**
- **Environment**
- **Candidate(s)**
- **Method**
- **Result / measurements**
- **Problems and limitations**
- **Decision:** keep / revise / discard / defer
- **Why**
- **Cleanup verified**
- **Next experiment**

## Proposed sequence and gates

1. P0 read-only environment inventory.
2. P1 Wayland surface/lifecycle.
3. P2 event loop.
4. P3 renderer/invalidation.
5. P4 text.
6. P5 shared service/resource lifecycle.
7. P6 safe config reload proof.
8. P7 Hyprland provider/mock parity.
9. Review findings together, select dependencies and finalize M0/M1 technical decisions.
10. Begin implementation only after those decisions are sufficiently grounded.

Some experiments may be combined when they share a minimal harness, but each question and exit gate remains distinct. We should not expand a prototype into production code by accident.

## Immediate next step

Start with P0: read-only inventory. Inspect the relevant Rust/Wayland/Hyprland environment, report what is already present, and identify any missing tools. No package installation or system changes.
