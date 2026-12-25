# Audit, 2026-12-25

Audited commit: `b184372`. Line numbers refer to that commit.

**What this repo does:** a status bar for Wayland desktops. It reads text lines
on stdin and draws the latest one at the top of the screen. All code is in
`src/main.rs`.

**Assumed load:** one bar per user, left running for days. It gets a line about
once a second, and sometimes a flood from a fast script.

**How it was checked:** every source line, config file and tracked document was
read. Behaviour was tested by running the real binary against a mock compositor
(a small fake display server, `tests/compositor.rs`). "Reproduced" means a test
failed on the audited commit. "By reading" means it follows from the code or
the protocol text, but was not run.

## Must fix

1. **The bar can freeze on its first frame** (`src/main.rs:717-722, 1333-1363`)
   - **What this is:** The bar has one drawing buffer. It draws again only after the compositor (the display server) gives that buffer back.
   - **Problem:** A compositor may keep the shown buffer until a new one replaces it. The bar then waits for the buffer, and the compositor waits for a new one. Reproduced: no line after the first frame ever appears.
   - **Fix:** Keep a small pool. Allocate a second buffer only when the first is still in use. The pool also replaces `retired`, `released` and `pending_size`.
   - **If we skip it:** The bar shows old data forever on such compositors, with no error.

2. **Two parts changing together leave old pixels behind** (`src/main.rs:1262-1286`)
   - **What this is:** The bar repaints only from the first changed position to the right edge.
   - **Problem:** If center and right both change, only the center position is used. A long right part starts further left, so its old text stays on screen.
   - **Fix:** Use the smaller of the two positions.
   - **If we skip it:** Leftover pieces of old text on narrow screens or with long lines.

3. **Letters that lean outside their box leave marks** (`src/main.rs:587-595, 1262-1286`)
   - **What this is:** Some letters draw outside their own width, such as `j` to the left and `ť` to the right.
   - **Problem:** The repaint area ignores that. Reproduced: changing `jab` to `xab` and back leaves 40 wrong pixels at 64 px.
   - **Fix:** Widen the repaint area to cover the overhang, and use the same margin when deciding which runs to skip.
   - **If we skip it:** Small smudges and cut letters next to changing text.

4. **The top margin is reserved twice** (`src/main.rs:947-952, 1658-1663`)
   - **What this is:** The bar asks the compositor to keep windows away from its strip.
   - **Problem:** The code adds the margin itself, but compositors add it too. The layer-shell protocol says "The exclusive zone includes the margin", and smithay's code does the addition. Reproduced: `-g 0x32+0+10` requests 42, so windows start at 52 instead of 42.
   - **Fix:** Request the bar height only.
   - **If we skip it:** An empty gap under every bar that has a top margin.

5. **An empty line is ignored after a scale change** (`src/main.rs:1292, 1405`)
   - **What this is:** The bar skips a line equal to the last one. A scale change (moving to a HiDPI screen) clears that memory.
   - **Problem:** The cleared memory equals an empty line, so a real empty line is skipped. Reproduced: the old text stays.
   - **Fix:** Delete `last_line.clear()`. The text is already measured again there.
   - **If we skip it:** A script cannot blank the bar after such a move.

6. **Without a Wayland session the bar waits forever** (`src/main.rs:1555-1575`)
   - **What this is:** The bar retries until the compositor socket appears.
   - **Problem:** It also retries when `WAYLAND_DISPLAY` or `XDG_RUNTIME_DIR` is not set. A running process never gets those later. Reproduced.
   - **Fix:** Exit with an error when no socket path can be built. Retry only when the path is known.
   - **If we skip it:** A bar started from the wrong place hangs without a useful message.

7. **`nohup` does not work** (`src/main.rs:1200-1207`)
   - **What this is:** The bar installs its own handlers for four stop signals.
   - **Problem:** It replaces signals the parent chose to ignore. Reproduced: a bar started with `nohup` still dies on SIGHUP. A background job in a script dies on Ctrl-C the same way.
   - **Fix:** Leave a signal alone if it was already ignored.
   - **If we skip it:** Closing the terminal kills a bar the user asked to keep.

## Should fix

8. **It draws frames nobody sees** (`src/main.rs:1333-1363`)
   - **What this is:** A frame callback is the compositor's "ready for the next picture" message.
   - **Problem:** The bar never asks for one, so it draws once per input batch. Reproduced: 20 lines gave 20 draws while the surface was not visible.
   - **Fix:** Ask for a callback on each commit and wait for it. The latest line wins.
   - **If we skip it:** A fast script burns CPU in the bar and in the compositor.

9. **No test covered drawing, buffers, scale or signals** (`src/main.rs:1822-1975`)
   - **What this is:** The 11 tests cover small helpers only.
   - **Problem:** Findings 1 to 8 all passed CI.
   - **Fix:** `tests/compositor.rs` runs the real binary against a mock compositor. It needs no live session, so CI can run it.
   - **If we skip it:** The next change to this code can break it silently.

10. **A big scale jump gives a bar that is too narrow** (`src/main.rs:621, 938-940, 1414`)
    - **What this is:** Buffer sides are capped at 8192 pixels.
    - **Problem:** The cap is applied in two places in different ways. At logical width 7680, going from scale 1 to 2 asks for 15360 and silently gets 8192. By reading.
    - **Fix:** Compute the buffer size in one function that always applies the cap.
    - **If we skip it:** A half-width bar on 8K screens until the next resize.

11. **Old compositors would drop the connection on a scale change** (`src/main.rs:805, 1354-1358, 1407`)
    - **What this is:** `set_buffer_scale` needs `wl_surface` version 3, and `damage_buffer` needs 4.
    - **Problem:** The code checks the version for one and not the other. The fallback also uses buffer units where surface units are needed. By reading.
    - **Fix:** Require version 4 at startup with a clear message, and delete the fallback.
    - **If we skip it:** Unlikely today, but the fallback path is wrong.

12. **Some invisible characters show as boxes** (`src/main.rs:252-257`)
    - **What this is:** The README says bidi and zero-width characters are removed.
    - **Problem:** U+061C, U+2060 to U+2064, U+00AD, U+180E and the variation selectors U+FE00 to U+FE0F are missed. The font has no picture for them, so they can draw an empty box. By reading.
    - **Fix:** Add them to the filter.
    - **If we skip it:** Stray boxes, for example after `❤`.

13. **Text can sit one pixel left of its background** (`src/main.rs:525, 537`)
    - **What this is:** Backgrounds round their position. Letters cut off the fraction.
    - **Problem:** At x = 10.7 the background starts at 11 and the letter at 10. By reading.
    - **Fix:** Round both.
    - **If we skip it:** Uneven letter spacing.

14. **See-through colors can be one step too bright** (`src/main.rs:469-474`)
    - **What this is:** With alpha, no color value may be larger than the alpha value.
    - **Problem:** Colors round to nearest but alpha rounds down. White at alpha 64 over white at 128 gives color 160 and alpha 159. By calculation.
    - **Fix:** Round alpha the same way.
    - **If we skip it:** Invalid pixels on see-through bars. Barely visible.

15. **Waiting for the compositor wakes up 10 times a second** (`src/main.rs:1311-1318`)
    - **What this is:** The retry wait sleeps in 100 ms slices to notice signals.
    - **Problem:** Measured: 31 sleeps in 3 seconds. The signal pipe already exists and can wake the wait.
    - **Fix:** One `poll` on the signal pipe with a 2 second limit.
    - **If we skip it:** Needless wake-ups on battery.

16. **Lines that can never be shown are still parsed** (`src/main.rs:1218-1223, 1764-1791`)
    - **What this is:** Up to 64 KiB of input is read per round, in 4 KiB pieces.
    - **Problem:** Each piece is parsed and measured, up to 16 times. Only the last line is drawn.
    - **Fix:** Read everything first, then parse once.
    - **If we skip it:** Wasted CPU with a fast script.

17. **The size setting is worse at size and at speed** (`Cargo.toml:25`)
    - **What this is:** `opt-level = "z"` asks for the smallest program.
    - **Problem:** Measured here, `"s"` is smaller (1,252,696 against 1,272,720 bytes) and draws a 1920x32 bar faster (99 against 132 µs). Level 2 takes 26 µs but adds about 118 KB.
    - **Fix:** Use `"s"`.
    - **If we skip it:** We pay speed and get a bigger file.

18. **The compositor is not told the bar is solid** (`src/main.rs:857-866`)
    - **What this is:** ARGB pixels may be see-through, XRGB pixels never are.
    - **Problem:** The default bar is solid but uses ARGB, so the compositor must blend it with what is below.
    - **Fix:** Use XRGB when the background is fully opaque.
    - **If we skip it:** Extra compositor work on each repaint of that strip.

19. **Every letter searches the font table again** (`src/main.rs:380-395`)
    - **What this is:** Widths are remembered per glyph, but the letter-to-glyph lookup is not.
    - **Problem:** That lookup is most of the cost of measuring a line (about 12 µs in total).
    - **Fix:** Remember glyph and width per character, in one map instead of the current one.
    - **If we skip it:** A small cost per line.

20. **One file does every job** (`src/main.rs`, 1975 lines)
    - **What this is:** Options, line parsing, drawing, shared memory, Wayland and signals share a file.
    - **Problem:** The project rules ask for one job per file, and the file is at the size limit.
    - **Fix:** Move code as it is into `line.rs`, `render.rs`, `shm.rs` and `wayland.rs`. No behaviour change.
    - **If we skip it:** Harder reviews.

## Code to delete

21. **The final draw at exit** (`src/main.rs:1331-1332, 1365-1370, 1793, 1800, 1805`)
    - **What this is:** At end of input the bar draws the last line, then removes itself at once.
    - **Problem:** Both reach the compositor together, so nobody sees that frame.
    - **Fix:** Delete it and `flush_trailing`.
    - **If we skip it:** Code that looks important but does nothing.

22. **Handling removal of core globals** (`src/main.rs:737-739, 776-785, 794-798`)
    - **What this is:** The bar quits if the compositor withdraws `wl_compositor`, `wl_shm` or the layer shell.
    - **Problem:** The protocol says bound objects stay valid. Quitting is not needed.
    - **Fix:** Handle output removal only.
    - **If we skip it:** Three extra fields and about 20 lines.

23. **Pixel format detection** (`src/main.rs:749-753, 826-847, 857-866, 1617-1619, 1631-1633`)
    - **What this is:** The bar asks which formats exist and has a fallback. This costs a second startup round trip.
    - **Problem:** The Wayland protocol says every renderer should support both formats.
    - **Fix:** Delete it. Finding 18 picks the format.
    - **If we skip it:** Slower start and an untested path.

24. **Small leftovers** (`src/main.rs`, `.cargo/config.toml`)
    - **What this is:** Code that cannot run or repeats other code.
    - **Problem:** `SHUTDOWN` repeats `SHUTDOWN_SIGNAL`. The `-h` arm in `parse_opts` is never reached. The 4096 glyph limit cannot be hit, because the font has 497 glyphs. `Ok(0)` from `guard.read()` cannot happen with one thread. `ShmBuffer::_file` keeps a file open that is not needed. `input_region` is stored only to be destroyed. The `try_from` calls in `ShmBuffer::create` cannot fail after the clamp. `.cargo/config.toml` holds only comments.
    - **Fix:** Delete each one.
    - **If we skip it:** More to read.

## Nice to have

25. **Errors print in debug form** (`src/main.rs:1500-1512`)
    - **What this is:** Returning an error from `main` prints its internal form.
    - **Problem:** The user sees `Error: Custom { kind: Other, error: "wl_shm was not advertised" }`.
    - **Fix:** Print `hyprrust: <message>` and exit 1.
    - **If we skip it:** Ugly messages.

26. **`docs/README.md` promises too much** (`docs/README.md:4-5`)
    - **What this is:** It says the documents explain how the current code is put together.
    - **Problem:** Neither linked document does.
    - **Fix:** Correct the sentence.
    - **If we skip it:** A reader looks for something that is not there.

## Looked at and left alone

- The default layer is `overlay`, so the bar covers fullscreen windows. It is documented and `-l top` changes it.
- `echo hi | hyprrust` shows nothing, because end of input exits. It is documented.
- Text shaping, icons, clicks and several bars are documented limits.
- Switching stdin to nonblocking mode could be removed, but it protects against another reader taking the data first.

**Verdict:** the parser and bounds checks are solid. Fix the buffer handling first (1 to 3).

**Lean:** about -150 lines possible in `src/main.rs`, no dependency to remove.

**Not checked:** the `shell` branch, known vulnerabilities in dependencies
(`cargo-audit` is not installed), and real compositors.

## Fix status

Open.
