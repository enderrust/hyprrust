# Hyprrust P0 Environment Findings

> Inventory supplied by the user on 2026-11-26. Read-only assessment; no packages were installed and no system configuration was changed.

## Environment

- Rust: 1.99.0, stable
- Cargo: 1.99.0
- Session: Wayland, display `wayland-1`
- Desktop/compositor: Hyprland 0.57.2
- Wayland: 1.26.0
- Wayland protocols: 1.50
- Hyprland runtime libraries reported: Hyprgraphics 0.6.0, Hyprutils 0.14.3, Hyprcursor 0.1.14 installed, Hyprlang 0.6.8, Aquamarine 0.16.0

## Available development tooling

Present: pkg-config, CMake, Ninja (shell alias), GCC, Clang, Rust/Cargo.

## Relevant installed native packages

- cairo 1.18.6
- DBus 1.16.4 / dbus-broker
- fontconfig 2.18.3
- freetype2 2.15.0
- harfbuzz 15.1.0
- Pango 1.58.2
- pixman 0.46.4
- libinput 1.32.0
- libxkbcommon 1.13.2
- Mesa 26.2.6
- Vulkan loader and Intel Vulkan driver
- PipeWire 1.6.11
- wayland 1.26.0

## pkg-config availability

Available versions reported:
- wayland-client 1.26.0
- wayland-protocols 1.50
- xkbcommon 1.13.2
- libinput 1.32.0
- pixman-1 0.46.4
- freetype2 26.7.20 (pkg-config version string)
- harfbuzz 15.1.0
- fontconfig 2.18.3

`wayland-protocols` pkg-config entry was available, and `/usr/share/wayland-protocols` exists. `/usr/share/hyprland-protocols` was absent.

## Missing optional diagnostic utilities

- wayland-info
- weston-info
- wlr-randr

These are not blockers and do not justify installing packages at this stage. `grim` is present and can assist with visual verification.

## Assessment

The environment is ready for Rust/Wayland prototype work. We have a modern stable Rust toolchain, active Wayland/Hyprland session, protocol packages, native build tools, and a strong existing text/graphics stack.

The installed native libraries are candidates—not automatic dependencies. We must still evaluate Rust crates and architecture on their runtime overhead, API compatibility, lifecycle behavior, dependency footprint, maintenance, and actual prototype results.

## Recommended direction for P1

Begin with the smallest safe Wayland client experiment. Initially prefer a regular small test window (xdg-toplevel) so we can verify connection, event handling, drawing/buffer commit, configure/resize, and clean teardown without testing prohibited top-layer behavior or interfering with the existing shell.

The regular-window experiment does **not** prove the eventual bar/layer-shell semantics. Layer-shell/bar-specific behavior should be evaluated later only within the user's safety constraints; no top-layer experiment is permitted.

## P0 decision

**Status: complete.** No blockers were identified for beginning isolated P1. No package installation or desktop configuration changes are required for the next planning step.
