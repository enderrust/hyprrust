//! Pointer, keyboard, key-repeat, and IME text-input dispatch.

use std::time::{Duration, Instant};

use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum,
    protocol::{wl_keyboard, wl_pointer},
};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3;

use crate::{
    config,
    panel::{close_panel, open_popup},
    state::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, State},
    wayland::{brightness_device, close_delay, run_action, toggle_idle},
};

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Button {
                button,
                state: button_state,
                ..
            } => {
                if button_state != WEnum::Value(wl_pointer::ButtonState::Pressed) {
                    return;
                }
                // Clicking a toast/OSD dismisses it (panel untouched).
                if state.input.pointer_on_transient {
                    crate::panel::hide_transient(state);
                    return;
                }
                // Panel row clicks (dismiss a notification, activate a menu item).
                if state.input.pointer_on_panel && state.panel.panel_open {
                    // Wallpaper color swatches sit above the rows.
                    if button == BTN_LEFT
                        && let Some(filter) = crate::panel::wallpaper_filter_at(
                            state,
                            state.input.pointer_x,
                            state.input.pointer_y,
                        )
                    {
                        crate::panel::wallpaper_set_filter(state, filter);
                        return;
                    }
                    if button == BTN_LEFT
                        && let Some(row) = crate::panel::panel_row_at(
                            state,
                            state.input.pointer_x,
                            state.input.pointer_y,
                        )
                    {
                        if state.panel.popup_name == "__tray_menu" {
                            if let Some(monitor) = state.dbus_monitor.as_mut() {
                                monitor.tray_menu_activate(row);
                            }
                            close_panel(state);
                        } else if matches!(
                            state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                            Some(crate::config::PopupSource::Notifications)
                        ) && let Some(monitor) = state.dbus_monitor.as_mut()
                            && monitor.dismiss_notification(row)
                        {
                            state.dirty = true;
                        } else if matches!(
                            state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                            Some(crate::config::PopupSource::Launcher)
                        ) {
                            if crate::launcher::activate(state, row) {
                                close_panel(state);
                            }
                        } else if matches!(
                            state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                            Some(crate::config::PopupSource::Clipboard)
                        ) {
                            if crate::clipboard::activate(state, row) {
                                close_panel(state);
                            }
                        } else if matches!(
                            state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                            Some(crate::config::PopupSource::Network)
                        ) {
                            crate::panel::network_activate(state, row);
                        } else if matches!(
                            state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                            Some(crate::config::PopupSource::Wallpaper)
                        ) {
                            if crate::panel::wallpaper_activate(state, row) {
                                close_panel(state);
                            }
                        } else if let Some(action) = crate::panel::popup_row_action(state, row) {
                            run_action(state, &action, None, qh);
                        }
                    }
                    return;
                }
                if !state.input.pointer_on_bar {
                    return;
                }

                let index = state.pointer_module_at(state.input.pointer_x, state.input.pointer_y);

                if let Some(index) = index {
                    // Tray icons activate their item directly.
                    if button == BTN_LEFT
                        && let Some(item) = state.pointer_tray_hit(
                            index,
                            state.input.pointer_x,
                            state.input.pointer_y,
                        )
                        && let Some(monitor) = state.dbus_monitor.as_mut()
                    {
                        monitor.tray_activate(
                            item,
                            state.input.pointer_x as i32,
                            state.input.pointer_y as i32,
                        );
                        return;
                    }

                    let action =
                        state
                            .config
                            .runtime_modules
                            .get(index)
                            .and_then(|module| match button {
                                BTN_LEFT => module.on_click.as_deref(),
                                BTN_RIGHT => module.on_right_click.as_deref(),
                                BTN_MIDDLE => module.on_middle_click.as_deref(),
                                _ => None,
                            });

                    if let Some(action) = action.map(str::to_string) {
                        run_action(state, &action, Some(index), qh);
                        return;
                    }

                    // Right-click on a tray icon fetches its dbusmenu.
                    if button == BTN_RIGHT
                        && let Some(item) = state.pointer_tray_hit(
                            index,
                            state.input.pointer_x,
                            state.input.pointer_y,
                        )
                        && let Some(monitor) = state.dbus_monitor.as_mut()
                    {
                        monitor.request_tray_menu(item);
                        return;
                    }

                    // Idle module toggles inhibition on left click by default.
                    if button == BTN_LEFT
                        && state
                            .config
                            .runtime_modules
                            .get(index)
                            .is_some_and(|m| m.kind == config::ModuleKind::Idle)
                    {
                        toggle_idle(state, Some(index), qh);
                        return;
                    }

                    // A module with a popup toggles it on left click unless a
                    // configured action takes precedence.
                    if button == BTN_LEFT
                        && let Some(popup) = state
                            .config
                            .runtime_modules
                            .get(index)
                            .and_then(config::ModuleConfig::popup_name)
                            .map(str::to_string)
                    {
                        if state.panel.panel_open && state.panel.popup_name == popup {
                            state.panel.hover_suppressed = true;
                            close_panel(state);
                        } else {
                            open_popup(state, &popup, Some(index), qh);
                        }
                    }
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                // Wheel over an open panel scrolls its row window
                // (lists longer than max_rows: chooser, tray menus).
                if state.input.pointer_on_panel && state.panel.panel_open {
                    if axis == WEnum::Value(wl_pointer::Axis::VerticalScroll) {
                        let count = crate::panel::panel_row_count(state);
                        let max_rows = if matches!(
                            state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                            Some(crate::config::PopupSource::Dashboard)
                        ) {
                            count.max(1)
                        } else {
                            state
                                .config
                                .popup_panel(&state.panel.popup_name)
                                .map(|p| p.max_rows)
                                .unwrap_or(state.config.panel.max_rows)
                                .max(1)
                        };
                        let max_offset = count.saturating_sub(max_rows);
                        state.panel.scroll_accum += value;
                        let mut changed = false;
                        while state.panel.scroll_accum >= 15.0 {
                            state.panel.scroll_accum -= 15.0;
                            let next = (state.panel.scroll_offset + 1).min(max_offset);
                            changed |= next != state.panel.scroll_offset;
                            state.panel.scroll_offset = next;
                        }
                        while state.panel.scroll_accum <= -15.0 {
                            state.panel.scroll_accum += 15.0;
                            let next = state.panel.scroll_offset.saturating_sub(1);
                            changed |= next != state.panel.scroll_offset;
                            state.panel.scroll_offset = next;
                        }
                        if changed {
                            state.panel.panel_dirty = true;
                        }
                    }
                    return;
                }
                if !state.input.pointer_on_bar
                    || axis != WEnum::Value(wl_pointer::Axis::VerticalScroll)
                {
                    return;
                }

                let Some(index) =
                    state.pointer_module_at(state.input.pointer_x, state.input.pointer_y)
                else {
                    return;
                };
                // Tray scroll goes to the item under the pointer.
                if let Some(item) =
                    state.pointer_tray_hit(index, state.input.pointer_x, state.input.pointer_y)
                    && let Some(monitor) = state.dbus_monitor.as_mut()
                {
                    monitor.tray_scroll(item, if value > 0.0 { -1 } else { 1 }, "vertical");
                    return;
                }
                let scroll_step = state
                    .config
                    .runtime_modules
                    .get(index)
                    .and_then(|m| m.step)
                    .unwrap_or(5) as i32;
                if state
                    .config
                    .runtime_modules
                    .get(index)
                    .is_some_and(|m| m.kind == config::ModuleKind::Audio)
                {
                    if let Some(sender) = state.audio_sender.as_ref() {
                        let _ = sender.send(crate::audio::AudioCmd::Adjust(if value > 0.0 {
                            -scroll_step
                        } else {
                            scroll_step
                        }));
                    }
                    return;
                }
                if state
                    .config
                    .runtime_modules
                    .get(index)
                    .is_some_and(|m| m.kind == config::ModuleKind::Mic)
                {
                    if let Some(sender) = state.audio_sender.as_ref() {
                        let _ = sender.send(crate::audio::AudioCmd::AdjustSource(if value > 0.0 {
                            -scroll_step
                        } else {
                            scroll_step
                        }));
                    }
                    return;
                }
                if state
                    .config
                    .runtime_modules
                    .get(index)
                    .is_some_and(|m| m.kind == config::ModuleKind::Brightness)
                {
                    let delta = if value > 0.0 {
                        -scroll_step
                    } else {
                        scroll_step
                    };
                    if let Some(pct) = crate::metrics::adjust_brightness(
                        &mut state.metric_paths,
                        brightness_device(&state.config.runtime_modules),
                        delta,
                    ) {
                        state.metrics.brightness = Some(pct);
                        state.dirty = true;
                    }
                    return;
                }
                let action = state.config.runtime_modules.get(index).and_then(|module| {
                    if value > 0.0 {
                        module.on_scroll_down.as_deref()
                    } else {
                        module.on_scroll_up.as_deref()
                    }
                });
                if let Some(action) = action.map(str::to_string) {
                    run_action(state, &action, Some(index), qh);
                }
            }
            wl_pointer::Event::Enter { surface, .. } => {
                state.pointer_bar = state
                    .bars
                    .iter()
                    .find(|b| b.surface.as_ref() == Some(&surface))
                    .map(|b| b.id);
                state.input.pointer_on_bar = state.pointer_bar.is_some();
                state.input.pointer_on_panel = state.panel.panel_surface.as_ref() == Some(&surface);
                state.input.pointer_on_transient =
                    state.transient.surface.as_ref() == Some(&surface);
                // Entering the bar or panel cancels a pending leave-close so the
                // pointer can travel between them.
                state.panel.panel_close_deadline = None;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.input.pointer_x = surface_x;
                state.input.pointer_y = surface_y;

                let hovered = if state.input.pointer_on_bar {
                    state.pointer_module_at(surface_x, surface_y)
                } else {
                    None
                };
                let prev_hover = state
                    .pointer_bar_idx()
                    .and_then(|i| state.bars[i].hover_module);
                if hovered != prev_hover {
                    if let Some(i) = state.pointer_bar_idx() {
                        state.bars[i].hover_module = hovered;
                        state.bars[i].dirty = true;
                    }
                    if let Some(index) = hovered {
                        let action = state
                            .config
                            .runtime_modules
                            .get(index)
                            .and_then(|module| module.on_hover.as_deref())
                            .map(str::to_string);
                        if let Some(action) = action {
                            run_action(state, &action, Some(index), qh);
                        }
                    }
                }

                // Hovering a launcher row selects it (highlight follows
                // the pointer); clicks still hit-test independently.
                if state.input.pointer_on_panel
                    && state.panel.panel_open
                    && matches!(
                        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                        Some(
                            crate::config::PopupSource::Launcher
                                | crate::config::PopupSource::Clipboard
                                | crate::config::PopupSource::Network
                                | crate::config::PopupSource::Wallpaper
                        )
                    )
                    && let Some(row) = crate::panel::panel_row_at(state, surface_x, surface_y)
                    && state.panel.selected_row != row
                {
                    state.panel.selected_row = row;
                    state.panel.panel_dirty = true;
                }

                // Motion over the panel must not apply bar-local hit testing.
                if state.input.pointer_on_bar {
                    let hover_popup = hovered.and_then(|index| {
                        let module = state.config.runtime_modules.get(index)?;
                        module
                            .opens_on_hover()
                            .then(|| module.popup_name())
                            .flatten()
                            .map(|name| (index, name.to_string()))
                    });

                    let over_active_trigger = state.panel.panel_open
                        && hovered.is_some()
                        && hovered == state.panel.popup_module;

                    // A pending delayed hover is cancelled once the pointer
                    // moves to a different module.
                    if state
                        .panel
                        .hover_pending
                        .as_ref()
                        .is_some_and(|(_, idx, _)| Some(*idx) != hovered)
                    {
                        state.panel.hover_pending = None;
                    }
                    if let Some((index, name)) = hover_popup {
                        if !state.panel.hover_suppressed {
                            state.panel.panel_close_deadline = None;
                            let delay_ms = state
                                .config
                                .runtime_modules
                                .get(index)
                                .and_then(|m| m.hover_delay_ms)
                                .unwrap_or(0);
                            if delay_ms == 0 {
                                state.panel.hover_pending = None;
                                state.panel.opened_by_hover = true;
                                open_popup(state, &name, Some(index), qh);
                            } else if state
                                .panel
                                .hover_pending
                                .as_ref()
                                .is_none_or(|(_, idx, _)| *idx != index)
                            {
                                state.panel.hover_pending = Some((
                                    name,
                                    index,
                                    Instant::now() + Duration::from_millis(delay_ms),
                                ));
                            }
                        }
                    } else if over_active_trigger {
                        // A click-opened popup stays while the pointer is on
                        // its trigger, even when hover opening is disabled.
                        state.panel.panel_close_deadline = None;
                    } else {
                        state.panel.hover_suppressed = false;
                        if state.panel.panel_open
                            && !state.panel.popup_keyboard
                            && state.panel.panel_close_deadline.is_none()
                        {
                            // Let the pointer cross the gap from the bar to the panel.
                            state.panel.panel_close_deadline =
                                Some(Instant::now() + close_delay(state));
                        }
                    }
                }
            }
            wl_pointer::Event::Leave { surface, .. } => {
                if let Some(idx) = state
                    .bars
                    .iter()
                    .position(|b| b.surface.as_ref() == Some(&surface))
                {
                    state.input.pointer_on_bar = false;
                    state.pointer_bar = None;
                    state.panel.hover_suppressed = false;
                    if state.bars[idx].hover_module.take().is_some() {
                        state.bars[idx].dirty = true;
                    }
                }
                if state.panel.panel_surface.as_ref() == Some(&surface) {
                    state.input.pointer_on_panel = false;
                }
                if state.transient.surface.as_ref() == Some(&surface) {
                    state.input.pointer_on_transient = false;
                }
                if state.panel.panel_open
                    && !state.panel.popup_keyboard
                    && !state.input.pointer_on_bar
                    && !state.input.pointer_on_panel
                    && !state.input.pointer_on_transient
                {
                    // Give the pointer time to reach the other surface.
                    state.panel.panel_close_deadline = Some(Instant::now() + close_delay(state));
                }
            }
            _ => {}
        }
    }
}
/// Creates the IME text-input object once both the manager and seat
/// are known (registry order is not guaranteed).
pub(crate) fn ensure_text_input(state: &mut State, qh: &QueueHandle<State>) {
    if state.input.text_input.is_some() {
        return;
    }
    let (Some(manager), Some(seat)) = (state.text_input_manager.as_ref(), state.seat.as_ref())
    else {
        return;
    };
    state.input.text_input = Some(manager.get_text_input(seat, qh, ()));
}

/// Which popup text field (if any) currently owns IME input.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextTarget {
    Launcher,
    Wallpaper,
    Password,
}

fn text_target(state: &State) -> Option<TextTarget> {
    if !state.panel.panel_open {
        return None;
    }
    match state.config.popup(&state.panel.popup_name).map(|(_, s)| s) {
        Some(crate::config::PopupSource::Launcher) => Some(TextTarget::Launcher),
        Some(crate::config::PopupSource::Wallpaper) => Some(TextTarget::Wallpaper),
        Some(crate::config::PopupSource::Network) if state.network_password.is_some() => {
            Some(TextTarget::Password)
        }
        _ => None,
    }
}

/// Feeds IME-committed text into the active field.
fn text_insert(state: &mut State, text: &str) {
    for c in text.chars() {
        match text_target(state) {
            Some(TextTarget::Launcher) => {
                crate::launcher::type_char(state, Some(c));
            }
            Some(TextTarget::Wallpaper) => {
                crate::panel::wallpaper_type_char(state, Some(c));
            }
            Some(TextTarget::Password) => {
                crate::panel::network_type_char(state, Some(c));
            }
            None => break,
        }
    }
}

/// Applies the IME's pending deletions to the field before the cursor.
fn text_backspace(state: &mut State, count: u32) {
    for _ in 0..count {
        match text_target(state) {
            Some(TextTarget::Launcher) => {
                crate::launcher::type_char(state, None);
            }
            Some(TextTarget::Wallpaper) => {
                crate::panel::wallpaper_type_char(state, None);
            }
            Some(TextTarget::Password) => {
                crate::panel::network_type_char(state, None);
            }
            None => break,
        }
    }
}

/// Enables text-input-v3 while a text field is active (and the panel
/// surface exists), disables it otherwise. Idempotent.
pub(crate) fn sync_text_input(state: &mut State) {
    let Some(text_input) = state.input.text_input.clone() else {
        return;
    };
    let wanted = text_target(state).is_some() && state.panel.panel_surface.is_some();
    if wanted == state.input.text_input_enabled {
        return;
    }
    if wanted {
        text_input.set_content_type(
            zwp_text_input_v3::ContentHint::None,
            zwp_text_input_v3::ContentPurpose::Normal,
        );
        text_input.enable();
    } else {
        text_input.disable();
        state.input.preedit.clear();
        if matches!(text_target(state), Some(TextTarget::Launcher)) {
            state.launcher.set_preedit("");
        }
    }
    text_input.commit();
    state.input.text_input_enabled = wanted;
}

/// IME events: preedit display, committed text, and deletions.
impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_text_input_v3::ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_text_input_v3::Event::Enter { .. } => {}
            zwp_text_input_v3::Event::Leave { .. } => {
                state.input.preedit.clear();
                if matches!(text_target(state), Some(TextTarget::Launcher)) {
                    state.launcher.set_preedit("");
                    state.panel.panel_dirty = true;
                    state.dirty = true;
                }
            }
            zwp_text_input_v3::Event::PreeditString { text, .. } => {
                state.input.preedit = text.unwrap_or_default();
                if matches!(text_target(state), Some(TextTarget::Launcher)) {
                    let preedit = state.input.preedit.clone();
                    state.launcher.set_preedit(&preedit);
                    state.panel.panel_dirty = true;
                    state.dirty = true;
                }
            }
            zwp_text_input_v3::Event::CommitString { text } => {
                state.input.preedit.clear();
                if matches!(text_target(state), Some(TextTarget::Launcher)) {
                    state.launcher.set_preedit("");
                }
                if let Some(text) = text {
                    text_insert(state, &text);
                }
            }
            zwp_text_input_v3::Event::DeleteSurroundingText { before_length, .. } => {
                text_backspace(state, before_length);
            }
            _ => {}
        }
    }
}

/// Keyboard focus for the popup panel: arrows move the selection,
/// Enter activates it, digits 1-9 invoke notification actions, Esc closes.
impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // Keymap/modifier/enter events only feed the xkb state that
        // makes launcher typing layout-correct.
        match &event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if *format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1)
                    && let Some(text) = crate::xkb::read_keymap(fd, *size)
                {
                    match crate::xkb::Xkb::from_keymap_text(&text) {
                        Some(xkb) => state.input.xkb = Some(xkb),
                        None => {
                            eprintln!("Hyprrust: could not compile compositor keymap; US fallback")
                        }
                    }
                }
                return;
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(xkb) = state.input.xkb.as_mut() {
                    // wl_keyboard carries one group (depressed); latched/
                    // locked groups are 0 (single-layout setups unaffected).
                    xkb.update_mask(*mods_depressed, *mods_latched, *mods_locked, *group, 0, 0);
                }
                return;
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                state.input.repeat.rate = *rate;
                state.input.repeat.delay_ms = *delay;
                if *rate <= 0 {
                    state.input.repeat.key = None;
                    state.input.repeat.deadline = None;
                }
                return;
            }
            wl_keyboard::Event::Enter { keys, .. } => {
                if let Some(xkb) = state.input.xkb.as_mut() {
                    for keycode in keys {
                        xkb.key_text(u32::from(*keycode), true);
                    }
                }
                return;
            }
            _ => {}
        }
        let wl_keyboard::Event::Key {
            key,
            state: key_state,
            ..
        } = event
        else {
            return;
        };
        let pressed = key_state == WEnum::Value(wl_keyboard::KeyState::Pressed);
        // Feed xkb on press AND release so modifier/dead-key state tracks.
        // Outer None = no keymap (US fallback); inner None = key types nothing.
        // Tuple: (lowercased for matching, raw case for passwords).
        let xkb_char: crate::state::KeyChars = state.input.xkb.as_mut().map(|xkb| {
            let text = xkb.key_text(key, pressed);
            (
                text.as_deref().and_then(crate::xkb::text_char),
                text.as_deref().and_then(crate::xkb::text_char_raw),
            )
        });
        // Keysym-based identity for special keys: wtype/remapped layouts
        // do not keep evdev codes at their physical positions.
        let sym = state.input.xkb.as_ref().map(|xkb| xkb.key_sym(key));
        let canonical = canonical_key(key, sym);
        if !pressed {
            state.input.repeat.release(key);
            return;
        }
        if !state.panel.panel_open {
            return;
        }
        // An active IME composition owns the keyboard; Esc still
        // cancels it (closing the popup disables the text input).
        if !state.input.preedit.is_empty() && key != 1 {
            return;
        }
        handle_key_event(state, canonical, xkb_char, qh);
        if repeatable_key(state, canonical, xkb_char) {
            state
                .input
                .repeat
                .arm(key, canonical, xkb_char, Instant::now());
        }
    }
}

/// Maps a keysym to the evdev code the key handler understands (Esc,
/// Enter, Backspace, arrows, digits); plain text keys map to 0 so they
/// only reach the typing fallback. Without a keymap the raw code is
/// already the evdev identity.
fn canonical_key(key: u32, sym: Option<u32>) -> u32 {
    let Some(sym) = sym else {
        return key;
    };
    match sym {
        0xff1b => 1,
        0xff0d | 0xff8d => 28,
        0xff08 => 14,
        0xff52 => 103,
        0xff54 => 108,
        s @ 0x31..=0x39 => (s - 0x30) + 1,
        _ => 0,
    }
}

/// Applies one key press to the open popup (also called by the repeat
/// timer with the cached text, without re-running xkb).
fn handle_key_event(
    state: &mut State,
    key: u32,
    xkb_char: crate::state::KeyChars,
    qh: &QueueHandle<State>,
) {
    let is_launcher = matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(crate::config::PopupSource::Launcher)
    );
    let is_network_pw = matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(crate::config::PopupSource::Network)
    ) && state.network_password.is_some();
    let is_wallpaper = matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(crate::config::PopupSource::Wallpaper)
    );
    // wl_keyboard delivers raw evdev keycodes.
    match key {
        1 => {
            // Esc: cancel password entry first, else close.
            if !crate::panel::network_password_cancel(state) {
                close_panel(state);
            }
        }
        108 => {
            // Down
            let max = crate::panel::panel_row_count(state);
            if max > 0 {
                state.panel.selected_row = (state.panel.selected_row + 1).min(max - 1);
                crate::panel::ensure_panel_visible(state);
                state.panel.panel_dirty = true;
            }
        }
        103 => {
            // Up
            state.panel.selected_row = state.panel.selected_row.saturating_sub(1);
            crate::panel::ensure_panel_visible(state);
            state.panel.panel_dirty = true;
        }
        28 | 96 => {
            // Enter / KP Enter
            let row = state.panel.selected_row;
            if state.panel.popup_name == "__tray_menu" {
                if let Some(monitor) = state.dbus_monitor.as_mut() {
                    monitor.tray_menu_activate(row);
                }
                close_panel(state);
            } else if matches!(
                state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                Some(crate::config::PopupSource::Notifications)
            ) && let Some(monitor) = state.dbus_monitor.as_mut()
                && monitor.dismiss_notification(row)
            {
                state.dirty = true;
            } else if matches!(
                state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                Some(crate::config::PopupSource::Launcher)
            ) {
                if crate::launcher::activate(state, row) {
                    close_panel(state);
                }
            } else if matches!(
                state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                Some(crate::config::PopupSource::Clipboard)
            ) {
                if crate::clipboard::activate(state, row) {
                    close_panel(state);
                }
            } else if matches!(
                state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                Some(crate::config::PopupSource::Network)
            ) {
                crate::panel::network_activate(state, row);
            } else if matches!(
                state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                Some(crate::config::PopupSource::Wallpaper)
            ) {
                if crate::panel::wallpaper_activate(state, row) {
                    close_panel(state);
                }
            } else if let Some(action) = crate::panel::popup_row_action(state, row) {
                run_action(state, &action, None, qh);
            }
        }
        2..=10 if !is_launcher && !is_network_pw && !is_wallpaper => {
            // Digit keys 1-9: invoke that notification action.
            // (Launcher typing falls through to the catch-all.)
            let row = state.panel.selected_row;
            let action_idx = (key - 2) as usize;
            if matches!(
                state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                Some(crate::config::PopupSource::Notifications)
            ) && let Some(monitor) = state.dbus_monitor.as_mut()
                && monitor.dismiss_notification_action(row, Some(action_idx))
            {
                state.dirty = true;
            }
        }
        _ => {
            // Launcher typing: printable keys build the query,
            // backspace (22) edits it. Lowercase only; matching is
            // case-insensitive.
            if matches!(
                state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                Some(crate::config::PopupSource::Launcher)
            ) {
                if key == 14 {
                    crate::launcher::type_char(state, None);
                } else {
                    let c = match xkb_char {
                        Some((v, _)) => v,
                        None => crate::launcher::key_char(key),
                    };
                    if let Some(c) = c {
                        crate::launcher::type_char(state, Some(c));
                    }
                }
            } else if is_wallpaper {
                // Wallpaper search typing: same key handling as
                // the launcher query.
                if key == 14 {
                    crate::panel::wallpaper_type_char(state, None);
                } else {
                    let c = match xkb_char {
                        Some((v, _)) => v,
                        None => crate::launcher::key_char(key),
                    };
                    if let Some(c) = c {
                        crate::panel::wallpaper_type_char(state, Some(c));
                    }
                }
            } else if is_network_pw {
                // Wi-Fi password typing: raw case from xkb, evdev
                // fallback (lowercase) when no keymap is live.
                if key == 14 {
                    crate::panel::network_type_char(state, None);
                } else {
                    let c = match xkb_char {
                        Some((_, raw)) => raw,
                        None => crate::launcher::key_char(key),
                    };
                    if let Some(c) = c {
                        crate::panel::network_type_char(state, Some(c));
                    }
                }
            }
        }
    }
}

/// True for keys that may auto-repeat: selection arrows anywhere, plus
/// text editing keys while a text field is active. Enter/Esc/digits
/// never repeat (they activate or dismiss).
fn repeatable_key(state: &State, key: u32, xkb_char: crate::state::KeyChars) -> bool {
    if matches!(key, 103 | 108) {
        return true;
    }
    let source = state.config.popup(&state.panel.popup_name).map(|(_, s)| s);
    let text_field = matches!(
        source,
        Some(crate::config::PopupSource::Launcher | crate::config::PopupSource::Wallpaper)
    ) || (matches!(source, Some(crate::config::PopupSource::Network))
        && state.network_password.is_some());
    text_field && (key == 14 || xkb_char.is_some_and(|(c, _)| c.is_some()))
}

/// Fires the held key's repeat when its deadline passed, then schedules
/// the next one. Called from the event loop (deadline is in its wake set).
pub(crate) fn poll_key_repeat(state: &mut State, qh: &QueueHandle<State>) {
    if !state.panel.panel_open || !state.input.preedit.is_empty() {
        state.input.repeat.clear();
        return;
    }
    if let Some((key, chars)) = state.input.repeat.due(Instant::now()) {
        handle_key_event(state, key, chars, qh);
    }
}
