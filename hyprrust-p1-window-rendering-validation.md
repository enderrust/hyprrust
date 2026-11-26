# P1 Window Rendering — First Visual Validation

**Date:** 2026-11-26  
**Prototype:** Disposable P1 Wayland window prototype  
**Status:** First visible output confirmed

## Result

The prototype window appeared successfully in the current Hyprland session. Its contents were visibly divided into four quadrants:

- **Upper-left:** White
- **Upper-right:** Gray
- **Lower-left:** Black
- **Lower-right:** Dotted pattern

This confirms that the prototype progressed beyond connection and window creation to displaying the test buffer on screen.

## What this validates

- The prototype successfully launched and produced a visible ordinary Wayland window.
- The compositor accepted the client’s window/surface path far enough to display content.
- The shared-memory test buffer and its simple pixel pattern were visibly presented.
- The four-part test pattern provides a basic visual check of distinct pixel values and a patterned area.

This is an initial proof of visible output—not evidence that the renderer, buffer lifecycle, or surface handling is production-ready.

## Still unverified

The following P1 checks remain to be performed or recorded:

- Resize/configure behavior and matching buffer dimensions.
- Window close and clean shutdown behavior.
- Reliability across repeated launch/close cycles.
- Idle CPU, RSS, thread count, and runtime footprint measurements.
- Buffer release/cleanup behavior.
- Whether any protocol/runtime warnings or errors occur during the above checks.

## Scope and constraints

This remains a disposable proof-of-concept using an ordinary XDG toplevel window. It does not validate layer-shell, bar positioning, widgets, the production renderer, configuration, theming, or integrations.

No Hyprland configuration, shell configuration, Serpantinum, widgets, system packages, or desktop settings were changed as part of this visual confirmation.

## Next step

Continue P1 validation with resize/configure and clean close/reopen checks. Record the results before making a keep/revise/discard decision or advancing to P2.
