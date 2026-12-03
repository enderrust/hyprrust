# Hyprrust

A lightweight Wayland shell and bar in Rust, targeting Hyprland. If a feature is
not in use, it should not consume resources.

## Status

Early. `src/main.rs` is a working top-centered status bar (workspace, window
title, clock, CPU/RAM/temp/disk/battery, Bluetooth, notification count). The
modular runtime in the design docs is not built yet; only its lifecycle and
resource-ownership primitives exist (`src/lifecycle.rs`, `src/resources.rs`).

## Build

```sh
cargo build --release
cargo test
```

Run and service install instructions: [docs/bar.md](docs/bar.md).

## Layout

| Path | Purpose |
| --- | --- |
| `src/main.rs` | The bar: Wayland layer surface, shm rendering, metrics, D-Bus workers |
| `src/lifecycle.rs` | Active / Suspended / Disabled state machine |
| `src/resources.rs` | `ResourceScope` and `CancellationToken` |
| `prototypes/p4/` | Text stack probe; `cosmic-text` selected, not integrated |
| `packaging/hyprrust.service` | systemd user unit |
| `docs/` | Design docs; start with [docs/README.md](docs/README.md) |
