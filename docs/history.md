# Prototype history

The current bar started as a sequence of small, disposable experiments. The
prototype directories were removed from `main` once their decisions landed in
the production crate. The full sources remain in git history.

## P0: environment inventory

Read-only inventory of the development machine. It confirmed a modern Rust
toolchain, Wayland 1.26, Hyprland 0.57.2, D-Bus, fontconfig, and the native
libraries needed to evaluate Wayland and text stacks.

## P1: Wayland surface

A raw `wayland-client` prototype connected to the compositor, created an
ordinary window, attached a shared-memory buffer, handled configure and close
events, and displayed a four-quadrant test pattern. This validated the direct
protocol approach before layer-shell work began.

## P3: status bar

The bar prototype became the production crate. It uses a
`zwlr_layer_surface_v1` overlay, direct ARGB8888 shared-memory rendering,
`cosmic-text` shaping, event-driven Hyprland, BlueZ, and notification input,
and no background render loop. (The production crate later switched shaping
to `swash`; see P4.)

## P4: text stack

Compared bitmap, `fontdue`, and `cosmic-text` approaches. `cosmic-text` won
because it provides shaping, system fallback, CJK, and emoji support without a
separate shaping stack. Production later moved to `swash` shaping with
`fontdb` discovery, which fit the direct-rasterizer design better. The
bundled font was later reduced to a small Latin
subset, with system fonts loaded only on demand.

## P5: shared services

A small library proof showed how one collector can feed multiple consumers
without each widget opening its own connection. The production crate does not
use that abstraction yet; it remains a design direction for future widgets.
