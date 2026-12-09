# Hyprrust — Project Goals

## The End Goal

Hyprrust is intended to become a lightweight, resource-conscious, modular desktop shell for Wayland, with a genuinely customizable widget system, useful built-in features, and room to grow without becoming resource-hungry.

The bar is the starting point for proving the foundations, not the finished project.

## 1. A Complete Desktop Shell

Hyprrust should eventually support a broad collection of shell interfaces and features, including:

- Bars and panels
- Workspace and window information
- Clock and system status
- CPU, RAM, temperature, storage and battery
- Network, Wi-Fi and Bluetooth
- Audio controls and media controls
- Popups, menus and control center
- OSDs and notifications
- Launchers and power controls
- Custom actions
- User-designed widgets

Features are optional and configurable. Users decide what is enabled and what their shell contains.

## 2. Lightweight by Design

Resource-conscious behavior is a defining characteristic of Hyprrust.

> If a feature isn't being used, it shouldn't consume resources as though it were being used.

Goals:

- Low idle RAM
- Virtually no unnecessary idle CPU activity
- No pointless polling
- No excessive background workers
- No redundant connections
- No bloated caches
- No continuously running inactive features
- Shared services instead of duplicate collectors
- Suspend hidden widgets and interfaces where practical
- Stop timers, animation loops and work when no longer needed
- Release resources when their owners no longer need them

We will measure actual resource use instead of relying on claims that the shell is lightweight.

### Measurable budgets (added 2026-12-09)

Every shell-facing path must stay inside these budgets, checked by tests or
benchmarks when a path changes:

- No config, script, or socket input may block the event loop for more than
  100 ms. External commands run on worker threads with a 5 s deadline and a
  64 KiB output cap (`actions::capture_capped`); a hung command must never
  strand its module or grow memory.
- Bounded caches everywhere: glyph/fits caches evict instead of clearing all
  entries at once, D-Bus receive queues and per-wake message counts are capped,
  socket reads are capped (64 KiB).
- Idle CPU: no polling faster than the event socket needs; any polling
  fallback must be documented in `docs/architecture.md` with its reason and
  interval, and must not block the loop.
- No feature ships without a test for its hostile-input case (truncated,
  oversized, or never-ending input), following the `wire`/`dbus` fixture style.

## 3. A Proper Widget System

Users should not be limited to widgets maintained by the project. They should be able to create, edit, validate, preview, test and enable their own widgets using Hyprrust's framework.

The three widget starting templates:

| Template | Purpose |
|---|---|
| **Blank** | Build from scratch |
| **Scaffold** | Guided starter with placeholders, examples and structure |
| **Prebuilt** | A working widget users can customize |

The widget system should eventually support layouts, styling, state, bindings, actions and logic. Ordinary widget customization should not require compiling Rust or rebuilding Hyprrust.

## 4. Built-in Features and User Widgets Share the Same Foundation

We do not want separate systems for built-in features and custom widgets. Both should use the same underlying framework and principles for lifecycle, state, resource ownership and rendering.

Core concepts:

- **Components** — reusable visual building blocks
- **Widgets** — UI, information and interaction
- **Modules** — feature logic and configuration
- **Services** — shared data sources and operations

## 5. Integrations Without Locking the Core to Everything

Hyprrust should integrate with the desktop and system through separate provider boundaries, including Hyprland, audio, network and other system services.

Integrations should be replaceable without rewriting widgets. Optional integrations remain optional, failures should be handled gracefully, and the core should not become tightly coupled to every external technology.

## 6. Customization and Configuration

Users should be able to customize their shell without modifying core source for ordinary changes.

Long-term customization goals include:

- Configurable shell surfaces
- Widget placement and instances
- Themes
- Custom layouts
- Services and integrations
- Per-widget configuration
- User widget files
- Validation and preview before applying changes

The aim is flexibility without an unmanageable configuration system.

## 7. Extensions — Eventually

We deliberately do not want to rush into a plugin system.

The intended progression:

1. Core framework and built-in components/modules
2. User-created widgets
3. Widget logic, bindings and actions
4. Reusable widget packages
5. Advanced extensions for capabilities outside the widget framework
6. A mature extension ecosystem with distribution, versioning and tooling

Native extensions, plugin APIs, compatibility systems and distribution infrastructure should come later, once the foundations have proven themselves.

## 8. Development Journey

The prototype is deliberately small. We prove the fundamentals before building the rest.

### Stage 1 — Prove the Foundation (Current Phase)

Working Wayland surface, event loop, rendering, buffer lifecycle, clock and clean resource handling.

### Stage 2 — Build the Framework

Rendering and UI foundations, components, state, runtime, lifecycle and resource ownership.

### Stage 3 — Real Shell Features

Workspace integration, system status, services, interactions, surfaces and built-in modules.

### Stage 4 — Customization

Configuration, themes, custom widget creation, editing, validation and preview.

### Stage 5 — Expansion

More shell interfaces, reusable widget packages, integrations and advanced extensions.

## What Hyprrust Should Feel Like

A user should be able to install Hyprrust, enable only the features they want, build their own widgets, customize their desktop shell, and leave it running for days without it quietly accumulating resource usage.

**Powerful when you use it, quiet when you don't, and flexible without becoming bloated.**

The current prototype is the first small piece of proving that vision is achievable.
