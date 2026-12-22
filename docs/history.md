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

The bar prototype became the production crate on what is now the `shell`
branch: a `zwlr_layer_surface_v1` overlay with direct ARGB8888 shared-memory
rendering, event-driven Hyprland, BlueZ, and notification input, and no
background render loop. The `main` skeleton keeps only the layer surface, the
SHM renderer and the stdin protocol.

## P4: text stack

Compared bitmap, `fontdue`, and `cosmic-text` approaches for the shell; those
results belong to the `shell` branch. The `main` skeleton is different: it
uses `swash` with one bundled Google Sans Flex subset, no system font scan,
and no complex shaping.

## P5: shared services

A small library proof showed how one collector can feed multiple consumers
without each widget opening its own connection. The production crate does not
use that abstraction yet; it remains a design direction for future widgets.
