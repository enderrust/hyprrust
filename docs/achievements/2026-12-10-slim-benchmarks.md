# Achievement: Slim-down + benchmarks/stress (2026-12-10)

## Dependency surgery

| Change | Effect |
|---|---|
| `png` crate → hand-rolled decoder (`src/png.rs`, `miniz_oxide` inflate with output limit) | −6 crates |
| `libpulse-binding` → hand-written libpulse FFI in `audio.rs` | −4 crates, duplicate `syn` 2 gone |
| `swash` stack (`read-fonts`, `skrifa`, `zeno`, `yazi`, `font-types`, `bytemuck`) → FreeType + HarfBuzz FFI in `text.rs` (`fontdb` kept for discovery) | −8 crates |
| Total unique crate names | 72 → 37 |
| Binary | 2.4 MB → 1.5 MB |

Runtime libs now linked directly: `libpulse.so.0`, `libfreetype.so.6`,
`libharfbuzz.so.0` (all standard on desktop systems). HarfBuzz gotcha
found by probe: use `hb_ft_font_create_referenced` — the two-arg
`hb_ft_font_create` destroy callback crashes on destroy.

## Limits tightened

- Glyph cache now byte-capped (8 MiB) as well as count-capped.
- Tray entries capped at 64; coverage cache reset at 16k entries.
- D-Bus message cap 16 MiB → 4 MiB.

## Benchmarks (this machine, release binary)

- Startup to `Configured` line: ~7 ms (3 runs).
- Idle CPU: 0 ticks user+system over a 15 s window at 100 Hz jiffies
  (<0.01%), RSS 2.7 MB with the user's normal config.
- Slow-path budget: `HYPRRUST_SLOW_MS=1` for 6 s → 0 segments > 1 ms.

## Stress tests (simulated, all PASS)

- `exec:sleep 60` + `exec:yes` modules for 12 s: bar alive throughout,
  no orphaned `sleep`/`yes` processes after the capture deadlines.
- Unicode fallback text (Latin-1 + CJK + emoji): alive, renders via
  system-font fallback.
- 256-module config: alive.
- Config churn (rewrite every 100 ms for 6 s): alive, reloads applied.
- Hostile config churn (unicode colors, broken TOML, invalid values):
  alive, no panics, last-good-bar semantics hold.
- D-Bus flood: 300 `Notify` calls against a private daemon while the
  bar owns the notification name: alive, RSS 10 MB transient (entries
  capped at 64), no panics.
- Bus kill/restart (Phase 0 test): both buses reconnect automatically.

Not covered cheaply here: second physical output, scale > 1 panels,
real tray apps/dbusmenu peers, NetworkManager hardware toggling.
See `docs/VERIFICATION.md`.
