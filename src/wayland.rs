//! Wayland registry, seat, pointer, layer-surface, and buffer dispatch.

use std::{
    error::Error,
    time::{Duration, Instant},
};

use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region, wl_registry,
        wl_seat, wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3, zwp_text_input_v3,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::{
    actions::{self, Action},
    config::{self, BarAlign, BarPosition, Config, LayerSetting},
    panel::{close_panel, open_popup},
    shm::{ShmBuffer, create_shm_buffer},
    state::{
        APP_ID, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BarSurface, State, SurfaceRole, WallpaperSurface,
    },
};

/// Binds the globals Hyprrust needs as the registry advertises them.
/// Every `wl_output` gets a stable id and can later be removed again.
impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" if state.compositor.is_none() => {
                    state.compositor = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_shm" if state.shm.is_none() => {
                    state.shm = Some(registry.bind(name, 1, qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wl_output" => {
                    let id = state.next_output_id;
                    state.next_output_id += 1;
                    let obj = registry.bind(name, version.min(4), qh, id);
                    state.outputs.push(crate::state::OutputInfo {
                        id,
                        obj,
                        name: String::new(),
                        width: 0,
                        height: 0,
                        x: 0,
                        scale: 1,
                        done: false,
                    });
                    state.global_outputs.insert(name, id);
                }
                "wp_fractional_scale_manager_v1" if state.fractional_manager.is_none() => {
                    state.fractional_manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wp_viewporter" if state.viewporter.is_none() => {
                    state.viewporter = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwp_idle_inhibit_manager_v1" if state.idle_manager.is_none() => {
                    state.idle_manager = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwlr_layer_shell_v1" if state.layer_shell.is_none() => {
                    state.layer_shell = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwp_text_input_manager_v3" if state.text_input_manager.is_none() => {
                    state.text_input_manager = Some(registry.bind(name, version.min(1), qh, ()));
                    ensure_text_input(state, qh);
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(id) = state.global_outputs.remove(&name) {
                    remove_output(state, id);
                }
            }
            _ => {}
        }
    }
}

/// Records whether the compositor supports the required ARGB8888 format.
impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_shm::WlShm,
        event: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format { format } = event
            && format == WEnum::Value(wl_shm::Format::Argb8888)
        {
            state.argb8888_supported = true;
        }
    }
}

/// Records per-output geometry/scale/name and creates the bar on `Done`.
impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        id: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(out) = state.outputs.iter_mut().find(|o| o.id == *id) else {
            return;
        };
        match event {
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                if let WEnum::Value(flags) = flags
                    && flags.contains(wl_output::Mode::Current)
                {
                    out.width = width;
                    out.height = height;
                }
            }
            wl_output::Event::Scale { factor } => {
                out.scale = factor.max(1);
            }
            wl_output::Event::Name { name } => {
                out.name = name;
            }
            wl_output::Event::Geometry { x, .. } => {
                out.x = x;
            }
            wl_output::Event::Done => {
                out.done = true;
                if let Err(error) = create_bar(state, *id, qh) {
                    eprintln!("Hyprrust: bar creation failed: {error}");
                }
                if let Err(error) = create_wallpaper(state, *id, qh) {
                    eprintln!("Hyprrust: wallpaper creation failed: {error}");
                }
                crate::panel::update_panel_margin(state);
            }
            _ => {}
        }
    }
}

/// Creates the pointer object when the seat advertises pointer capability.
impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            let WEnum::Value(capabilities) = capabilities else {
                return;
            };
            if capabilities.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if capabilities.contains(wl_seat::Capability::Keyboard)
                && state.input.keyboard.is_none()
            {
                state.input.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            ensure_text_input(state, qh);
        }
    }
}
/// Tracks pointer motion and button clicks for the Bluetooth panel.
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
fn ensure_text_input(state: &mut State, qh: &QueueHandle<State>) {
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

/// Tracks fractional-scale changes and reallocates the bar buffer at the
/// new preferred scale (the compositor does not always reconfigure).
impl Dispatch<wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1, SurfaceRole>
    for State
{
    fn event(
        state: &mut Self,
        _: &wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::Event,
        role: &SurfaceRole,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::Event::PreferredScale { scale } =
            event
        else {
            return;
        };
        let SurfaceRole::Bar(id) = *role else {
            return;
        };
        let Some(idx) = state.bar_index(id) else {
            return;
        };
        if state.bars[idx].frac120 == scale || scale == 0 {
            return;
        }
        state.bars[idx].frac120 = scale;
        let (lw, lh) = (state.bars[idx].logical_w, state.bars[idx].logical_h);
        if lw == 0 || lh == 0 {
            return;
        }
        let f = scale as f32 / 120.0;
        let (bw, bh) = (
            (lw as f32 * f).round().max(1.0) as u32,
            (lh as f32 * f).round().max(1.0) as u32,
        );
        if state.bars[idx]
            .buffer
            .as_ref()
            .is_some_and(|b| b.width == bw && b.height == bh)
        {
            state.bars[idx].dirty = true;
            return;
        }
        if let Some(old) = state.bars[idx].buffer.take() {
            old.proxy.destroy();
        }
        match create_buffer(state, bw, bh, qh, SurfaceRole::Bar(id)) {
            Ok(buffer) => {
                state.bars[idx].buffer = Some(buffer);
                state.bars[idx].released = true;
                state.bars[idx].dirty = true;
            }
            Err(error) => {
                eprintln!("Shared-memory buffer creation failed: {error}");
                state.running = false;
            }
        }
    }
}

/// Shared buffer (re)allocation for layer-surface configure events:
/// destroys the old buffer when the size changed, then creates a new
/// one tagged with `role`. Returns true when a buffer was replaced.
/// The caller passes its buffer slot already taken out of the owner
/// struct, keeping the `create_buffer(&state)` borrow conflict away.
fn ensure_surface_buffer(
    state: &State,
    slot: &mut Option<ShmBuffer>,
    bw: u32,
    bh: u32,
    qh: &QueueHandle<State>,
    role: SurfaceRole,
) -> Result<bool, Box<dyn Error>> {
    let needs = slot
        .as_ref()
        .is_none_or(|b| b.width != bw || b.height != bh);
    if !needs {
        return Ok(false);
    }
    if let Some(old) = slot.take() {
        old.proxy.destroy();
    }
    *slot = Some(create_buffer(state, bw, bh, qh, role)?);
    Ok(true)
}

/// Destroys a layer surface's buffer, layer, and wl_surface (in that
/// order), clearing the slots. Shared by teardown and recreation.
pub(crate) fn destroy_layer_objects(
    buffer: &mut Option<ShmBuffer>,
    layer: &mut Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    surface: &mut Option<wl_surface::WlSurface>,
) {
    if let Some(buffer) = buffer.take() {
        buffer.proxy.destroy();
    }
    if let Some(layer) = layer.take() {
        layer.destroy();
    }
    if let Some(surface) = surface.take() {
        surface.destroy();
    }
}

/// Creates one layer surface on `output_id` with the given namespace,
/// layer, anchor, keyboard mode, size, and exclusive zone, tagged
/// with `role`. Margins, input regions, and commits stay at call
/// sites (they differ per kind and timing). Returns None when the
/// output or a required global is unavailable.
#[allow(clippy::too_many_arguments)]
fn create_layer_surface(
    state: &State,
    qh: &QueueHandle<State>,
    output_id: u32,
    namespace: String,
    layer: zwlr_layer_shell_v1::Layer,
    anchor: zwlr_layer_surface_v1::Anchor,
    keyboard: zwlr_layer_surface_v1::KeyboardInteractivity,
    size: (u32, u32),
    exclusive_zone: i32,
    role: SurfaceRole,
) -> Option<(
    wl_surface::WlSurface,
    zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
)> {
    let out = state.outputs.iter().find(|o| o.id == output_id)?;
    let (compositor, layer_shell) = (state.compositor.clone()?, state.layer_shell.clone()?);
    let output_obj = out.obj.clone();
    let surface = compositor.create_surface(qh, ());
    let layer_surface =
        layer_shell.get_layer_surface(&surface, Some(&output_obj), layer, namespace, qh, role);
    layer_surface.set_size(size.0, size.1);
    layer_surface.set_anchor(anchor);
    layer_surface.set_exclusive_zone(exclusive_zone);
    layer_surface.set_keyboard_interactivity(keyboard);
    Some((surface, layer_surface))
}

/// Bar layer-surface configure: (re)allocates the bar buffer at
/// logical size x bar scale x supersample.
fn bar_layer_configure(
    state: &mut State,
    id: u32,
    width: u32,
    height: u32,
    qh: &QueueHandle<State>,
) {
    if width == 0 || height == 0 {
        eprintln!("Layer-shell configure returned an empty size.");
        state.running = false;
        return;
    }
    let scale = state.bar_scale(id) * state.bar_supersample(id);
    let (bw, bh) = (
        (width as f32 * scale).round().max(1.0) as u32,
        (height as f32 * scale).round().max(1.0) as u32,
    );
    let Some(idx) = state.bar_index(id) else {
        return;
    };
    let first = !state.bars[idx].printed;
    let mut slot = state.bars[idx].buffer.take();
    match ensure_surface_buffer(state, &mut slot, bw, bh, qh, SurfaceRole::Bar(id)) {
        Ok(replaced) => {
            state.bars[idx].buffer = slot;
            if replaced {
                state.bars[idx].logical_w = width;
                state.bars[idx].logical_h = height;
                let bar = &mut state.bars[idx];
                bar.released = true;
                bar.dirty = true;
                bar.printed = true;
                if first {
                    let name = state.output_name(id).to_owned();
                    println!("Configured {width}x{height} bar on {name} (scale {scale}).");
                }
            }
        }
        Err(error) => {
            state.bars[idx].buffer = slot;
            eprintln!("Shared-memory buffer creation failed: {error}");
            state.running = false;
        }
    }
}

/// Panel layer-surface configure. Hyprland sends an initial full-size
/// configure before the requested size, so the buffer is replaced.
fn panel_layer_configure(state: &mut State, width: u32, height: u32, qh: &QueueHandle<State>) {
    if width == 0 || height == 0 {
        return;
    }
    let scale = state.panel_scale();
    let (bw, bh) = (
        (width as f32 * scale).round().max(1.0) as u32,
        (height as f32 * scale).round().max(1.0) as u32,
    );
    let mut slot = state.panel.panel_buffer.take();
    match ensure_surface_buffer(state, &mut slot, bw, bh, qh, SurfaceRole::Panel) {
        Ok(replaced) => {
            state.panel.panel_buffer = slot;
            if replaced {
                state.panel.panel_released = true;
            }
        }
        Err(error) => {
            state.panel.panel_buffer = slot;
            eprintln!("Panel buffer creation failed: {error}");
            state.running = false;
            return;
        }
    }
    state.panel.panel_configured = true;
    state.dirty = true;
}

/// Transient (toast/OSD) layer-surface configure.
fn transient_layer_configure(state: &mut State, width: u32, height: u32, qh: &QueueHandle<State>) {
    if width == 0 || height == 0 {
        return;
    }
    let scale = state.transient_scale();
    let (bw, bh) = (
        (width as f32 * scale).round().max(1.0) as u32,
        (height as f32 * scale).round().max(1.0) as u32,
    );
    let mut slot = state.transient.buffer.take();
    match ensure_surface_buffer(state, &mut slot, bw, bh, qh, SurfaceRole::Transient) {
        Ok(replaced) => {
            state.transient.buffer = slot;
            if replaced {
                state.transient.released = true;
            }
        }
        Err(error) => {
            state.transient.buffer = slot;
            eprintln!("Transient buffer creation failed: {error}");
            crate::panel::hide_transient(state);
            return;
        }
    }
    state.transient.configured = true;
    state.transient.dirty = true;
}

/// Wallpaper layer-surface configure. A zero size or decode failure
/// here must never stop the bar.
fn wallpaper_layer_configure(
    state: &mut State,
    id: u32,
    width: u32,
    height: u32,
    qh: &QueueHandle<State>,
) {
    let Some(idx) = state.wallpapers.iter().position(|w| w.id == id) else {
        return;
    };
    let (width, height) = if width == 0 || height == 0 {
        output_logical(state, id)
    } else {
        (width, height)
    };
    if width == 0 || height == 0 {
        return;
    }
    // Frame was cropped to the mode size; recrop from the stored path
    // when the compositor reports a different logical size.
    if (
        state.wallpapers[idx].logical_w,
        state.wallpapers[idx].logical_h,
    ) != (width, height)
    {
        let path = state.wallpapers[idx].path.clone();
        // Only record the new logical size on a successful recrop:
        // otherwise the old frame would stretch to the new aspect
        // and never retry the decode.
        if let Some(frame) = crate::wallpaper::load_frame(&path, width, height) {
            state.wallpapers[idx].logical_w = width;
            state.wallpapers[idx].logical_h = height;
            state.wallpapers[idx].frame = Some(frame);
        }
    }
    let scale = state.output_scale(id).max(1) as f32;
    let (bw, bh) = (
        (width as f32 * scale).round().max(1.0) as u32,
        (height as f32 * scale).round().max(1.0) as u32,
    );
    let mut slot = state.wallpapers[idx].buffer.take();
    match ensure_surface_buffer(state, &mut slot, bw, bh, qh, SurfaceRole::Wallpaper(id)) {
        Ok(replaced) => {
            state.wallpapers[idx].buffer = slot;
            state.wallpapers[idx].dirty = true;
            if replaced {
                state.wallpapers[idx].released = true;
            }
        }
        Err(error) => {
            state.wallpapers[idx].buffer = slot;
            eprintln!("Hyprrust: wallpaper buffer failed: {error}");
        }
    }
}

/// All layer surfaces share one configure/close dispatch, routed by
/// `SurfaceRole` to the per-kind handlers above.
impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, SurfaceRole> for State {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        role: &SurfaceRole,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer_surface.ack_configure(serial);
                match *role {
                    SurfaceRole::Bar(id) => bar_layer_configure(state, id, width, height, qh),
                    SurfaceRole::Wallpaper(id) => {
                        wallpaper_layer_configure(state, id, width, height, qh)
                    }
                    SurfaceRole::Panel => panel_layer_configure(state, width, height, qh),
                    SurfaceRole::Transient => transient_layer_configure(state, width, height, qh),
                }
            }
            zwlr_layer_surface_v1::Event::Closed => match *role {
                SurfaceRole::Bar(id) => {
                    if let Some(idx) = state.bar_index(id) {
                        destroy_bar(state, idx);
                    }
                    if state.bars.is_empty() && !state.outputs.is_empty() {
                        // Last bar closed because its output went away;
                        // keep running only if outputs remain to
                        // recreate bars on.
                        if state.outputs.iter().all(|o| !o.done) {
                            state.running = false;
                        }
                    }
                }
                SurfaceRole::Wallpaper(id) => {
                    if let Some(idx) = state.wallpapers.iter().position(|w| w.id == id) {
                        destroy_wallpaper(state, idx);
                    }
                }
                SurfaceRole::Panel => {
                    state.panel.panel_configured = false;
                }
                SurfaceRole::Transient => {
                    state.transient.configured = false;
                    state.transient.deadline = None;
                }
            },
            _ => {}
        }
    }
}

/// All buffers share one release dispatch, routed by `SurfaceRole`.
impl Dispatch<wl_buffer::WlBuffer, SurfaceRole> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        role: &SurfaceRole,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !matches!(event, wl_buffer::Event::Release) {
            return;
        }
        match *role {
            SurfaceRole::Bar(id) => {
                if let Some(idx) = state.bar_index(id) {
                    state.bars[idx].released = true;
                }
            }
            SurfaceRole::Wallpaper(id) => {
                if let Some(wp) = state.wallpapers.iter_mut().find(|w| w.id == id) {
                    wp.released = true;
                }
            }
            SurfaceRole::Panel => state.panel.panel_released = true,
            SurfaceRole::Transient => {
                state.transient.released = true;
                state.transient.dirty = true;
            }
        }
    }
}

/// Reads session-bus traffic and copies changed snapshots (notifications,
/// media, tray) into the bar state.
pub fn pump_session_bus(state: &mut State, qh: &QueueHandle<State>) {
    let snapshot = {
        let Some(monitor) = state.dbus_monitor.as_mut() else {
            return;
        };
        if !monitor.pump_session() {
            return;
        }
        (
            monitor.notification_count(),
            monitor.notif_latest(),
            monitor.media_snapshot(),
            monitor.tray_icons(),
            monitor.notif_details(),
            monitor.take_tray_menu(),
            monitor.notifications_silent(),
        )
    };
    let (count, latest, media, tray, details, menu, silent) = snapshot;
    state.notifications = count;
    state.notif_latest = latest;
    // Format rows with the notifications popup's template when defined
    // (`{app}`, `{summary}`, `{body}`, `{name}`/`{line}`, `{index}`).
    let notif_format = state
        .config
        .popups
        .iter()
        .find(|p| p.source.trim() == "notifications")
        .map(|p| p.panel.format.as_str())
        .unwrap_or("{name}");
    state.notif_rows = details
        .iter()
        .enumerate()
        .map(|(index, (app, summary, body))| {
            let legacy = if app.is_empty() {
                summary.clone()
            } else if summary.is_empty() {
                app.clone()
            } else {
                format!("{app}: {summary}")
            };
            notif_format
                .replace("{app}", app)
                .replace("{summary}", summary)
                .replace("{body}", body)
                .replace("{index}", &(index + 1).to_string())
                .replace("{name}", &legacy)
                .replace("{line}", &legacy)
        })
        .collect();
    // Toast genuinely new arrivals (count grew) unless DND is on;
    // replacements/updates (same count) never toast.
    if std::env::var_os("HYPRRUST_DEBUG_TOAST").is_some() {
        eprintln!(
            "Hyprrust: toast check silent={silent} details={} prev={}",
            details.len(),
            state.notif_details_prev.len()
        );
    }
    if !silent
        && details.len() > state.notif_details_prev.len()
        && let Some((app, summary, body)) = details.last().cloned()
    {
        crate::panel::show_notification_toast(state, &app, &summary, &body, qh);
    }
    state.notif_details_prev = details;
    state.media = media;
    let media_templates = state
        .config
        .popups
        .iter()
        .find(|p| p.source.trim() == "media")
        .and_then(|p| p.lines.as_deref());
    state.media_rows = crate::session::media_popup_rows(&state.media, media_templates);
    if tray != state.tray_icons {
        state.tray_icons = tray;
    }
    state.dirty = true;

    // Open the tray context menu popup when a dbusmenu reply arrived.
    if let Some((labels, _ids)) = menu {
        state.tray_menu_rows = labels;
        state.panel.selected_row = 0;
        state.panel.popup_name = "__tray_menu".to_string();
        state.panel.popup_module = state
            .config
            .runtime_modules
            .iter()
            .position(|m| m.kind == config::ModuleKind::Tray);
        state.panel.panel_open = true;
        state.panel.animation_deadline = Some(std::time::Instant::now());
        state.panel.panel_close_deadline = None;
        state.dirty = true;
        let trigger_bar = state
            .bars
            .iter()
            .find(|b| b.layout.module_left(state.panel.popup_module).is_some())
            .map(|b| b.id)
            .or_else(|| state.bars.first().map(|b| b.id));
        if let Some(id) = trigger_bar {
            ensure_panel_output(state, id, qh);
        }
        crate::panel::update_panel_keyboard_focus(state);
        crate::panel::resize_panel(state);
    }
}

/// Reads system-bus traffic and applies changed BlueZ/network snapshots.
pub fn pump_system_bus(state: &mut State) {
    let (network, aps) = {
        let Some(monitor) = state.dbus_monitor.as_mut() else {
            return;
        };
        if !monitor.pump_system() {
            return;
        }
        (monitor.network_snapshot(), monitor.network_aps_snapshot())
    };
    sync_bluetooth(state);
    if network != state.network {
        state.network = network;
        state.dirty = true;
    }
    if aps != state.network_aps {
        state.network_aps = aps;
        if state.panel.panel_open
            && matches!(
                state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
                Some(crate::config::PopupSource::Network)
            )
        {
            crate::panel::sync_network_rows(state);
            state.panel.panel_dirty = true;
            crate::panel::resize_panel(state);
        }
    }
}

/// Copies the latest BlueZ snapshot into the bar state.
pub fn sync_bluetooth(state: &mut State) {
    let Some(snapshot) = state
        .dbus_monitor
        .as_ref()
        .map(crate::dbus::DbusMonitor::bluetooth_snapshot)
    else {
        return;
    };

    if snapshot.powered == state.bluetooth_on && snapshot.devices == state.bluetooth_devices {
        return;
    }

    let devices_changed = snapshot.devices != state.bluetooth_devices;
    state.bluetooth_on = snapshot.powered;
    state.bluetooth_devices = snapshot.devices;
    state.dirty = true;

    if devices_changed && state.panel.panel_open {
        crate::panel::resize_panel(state);
    }
}

/// Maps the configured layer name to the protocol enum.
pub(crate) fn layer_from_setting(setting: LayerSetting) -> zwlr_layer_shell_v1::Layer {
    match setting {
        LayerSetting::Background => zwlr_layer_shell_v1::Layer::Background,
        LayerSetting::Bottom => zwlr_layer_shell_v1::Layer::Bottom,
        LayerSetting::Top => zwlr_layer_shell_v1::Layer::Top,
        LayerSetting::Overlay => zwlr_layer_shell_v1::Layer::Overlay,
    }
}

/// Anchor bits for the configured bar edge and alignment.
pub(crate) fn bar_anchor(config: &Config) -> zwlr_layer_surface_v1::Anchor {
    use zwlr_layer_surface_v1::Anchor;
    match config.bar.position {
        BarPosition::Top | BarPosition::Bottom => {
            let vertical = match config.bar.position {
                BarPosition::Top => Anchor::Top,
                _ => Anchor::Bottom,
            };
            let horizontal = match config.bar.align {
                BarAlign::Left => Anchor::Left,
                BarAlign::Center => Anchor::empty(),
                BarAlign::Right => Anchor::Right,
            };
            vertical | horizontal
        }
        BarPosition::Left | BarPosition::Right => {
            let horizontal = match config.bar.position {
                BarPosition::Left => Anchor::Left,
                _ => Anchor::Right,
            };
            let vertical = match config.bar.align {
                BarAlign::Left => Anchor::Top,
                BarAlign::Center => Anchor::empty(),
                BarAlign::Right => Anchor::Bottom,
            };
            horizontal | vertical
        }
    }
}

/// Margins `(top, right, bottom, left)` for the bar.
pub(crate) fn bar_margins(config: &Config) -> (i32, i32, i32, i32) {
    let margin = config.bar.margin_x as i32;
    let vertical = config.bar.margin_y as i32;

    match config.bar.position {
        BarPosition::Top => match config.bar.align {
            BarAlign::Left | BarAlign::Center => (vertical, 0, 0, margin),
            BarAlign::Right => (vertical, margin, 0, 0),
        },
        BarPosition::Bottom => match config.bar.align {
            BarAlign::Left | BarAlign::Center => (0, 0, vertical, margin),
            BarAlign::Right => (0, margin, vertical, 0),
        },
        // Vertical bars: margin_x is the gap from the screen edge,
        // margin_y is the inset from the aligned end.
        BarPosition::Left => match config.bar.align {
            BarAlign::Left => (vertical, 0, 0, margin),
            BarAlign::Center => (0, 0, 0, margin),
            BarAlign::Right => (0, 0, vertical, margin),
        },
        BarPosition::Right => match config.bar.align {
            BarAlign::Left => (vertical, margin, 0, 0),
            BarAlign::Center => (0, margin, 0, 0),
            BarAlign::Right => (0, margin, vertical, 0),
        },
    }
}

/// Creates the bar surface for one output (once, when allowed by config).
pub(crate) fn create_bar(
    state: &mut State,
    output_id: u32,
    qh: &QueueHandle<State>,
) -> Result<(), Box<dyn Error>> {
    if state.bar_index(output_id).is_some() {
        return Ok(());
    }
    let Some(out) = state.outputs.iter().find(|o| o.id == output_id) else {
        return Ok(());
    };
    if !out.done {
        return Ok(());
    }
    if let Some(names) = &state.config.bar.outputs
        && !names.is_empty()
        && !names.iter().any(|n| n == &out.name)
    {
        return Ok(());
    }
    let config_override = state.config.for_output(&out.name);
    let Some((surface, layer)) = create_layer_surface(
        state,
        qh,
        output_id,
        APP_ID.to_string(),
        layer_from_setting(state.config.bar.layer),
        bar_anchor(&state.config),
        zwlr_layer_surface_v1::KeyboardInteractivity::None,
        (state.config.bar.width, state.config.bar.height),
        state.config.bar.exclusive_zone as i32,
        SurfaceRole::Bar(output_id),
    ) else {
        return Ok(());
    };
    let fractional = state.fractional_manager.as_ref().map(|m| {
        m.get_fractional_scale::<SurfaceRole, State>(&surface, qh, SurfaceRole::Bar(output_id))
    });
    let viewport = state
        .viewporter
        .as_ref()
        .map(|v| v.get_viewport(&surface, qh, ()));
    let (top, right, bottom, left) = bar_margins(&state.config);
    layer.set_margin(top, right, bottom, left);
    let empty_region = state
        .compositor
        .as_ref()
        .expect("create_layer_surface required the compositor")
        .create_region(qh, ());
    state.bars.push(BarSurface {
        id: output_id,
        surface: Some(surface),
        layer: Some(layer),
        buffer: None,
        released: false,
        dirty: true,
        layout: Default::default(),
        hover_module: None,
        printed: false,
        logical_w: 0,
        logical_h: 0,
        frac120: 120,
        fractional,
        viewport,
        config_override,
        hidden_applied: false,
        empty_region: Some(empty_region),
    });
    if let Some(surface) = state.bars.last().and_then(|b| b.surface.as_ref()) {
        surface.commit();
    }
    Ok(())
}

/// Destroys one bar (buffer, then layer, then surface) and removes it.
pub(crate) fn destroy_bar(state: &mut State, idx: usize) {
    let mut bar = state.bars.remove(idx);
    destroy_layer_objects(&mut bar.buffer, &mut bar.layer, &mut bar.surface);
    if state.pointer_bar == Some(bar.id) {
        state.pointer_bar = None;
        state.input.pointer_on_bar = false;
    }
}

/// Forgets a removed output and destroys its bar, if any.
pub(crate) fn remove_output(state: &mut State, id: u32) {
    state.outputs.retain(|o| o.id != id);
    if let Some(idx) = state.bar_index(id) {
        destroy_bar(state, idx);
    }
    if let Some(idx) = state.wallpapers.iter().position(|w| w.id == id) {
        destroy_wallpaper(state, idx);
    }
}

/// Logical size of an output (mode size / integer scale).
fn output_logical(state: &State, output_id: u32) -> (u32, u32) {
    let Some(out) = state.outputs.iter().find(|o| o.id == output_id) else {
        return (0, 0);
    };
    let scale = out.scale.max(1) as u32;
    (
        ((out.width.max(0) as u32) / scale).max(1),
        ((out.height.max(0) as u32) / scale).max(1),
    )
}

/// Creates the wallpaper surface for one output when its config names
/// an image. Background layer, namespace `hyprrust-wallpaper`, no
/// exclusive zone, no keyboard, no input. Decode+crop is bounded
/// one-time work on the reload/output path (like the font read).
pub(crate) fn create_wallpaper(
    state: &mut State,
    output_id: u32,
    qh: &QueueHandle<State>,
) -> Result<(), Box<dyn Error>> {
    if state.wallpapers.iter().any(|w| w.id == output_id) {
        return Ok(());
    }
    let Some(out) = state.outputs.iter().find(|o| o.id == output_id) else {
        return Ok(());
    };
    if !out.done {
        return Ok(());
    }
    let Some(path) = state.config.wallpaper_path_for(&out.name) else {
        return Ok(());
    };
    let (tw, th) = output_logical(state, output_id);
    let Some(frame) = crate::wallpaper::load_frame(&path, tw, th) else {
        eprintln!(
            "Hyprrust: wallpaper image failed to decode: {}",
            path.display()
        );
        return Ok(());
    };
    create_wallpaper_with_frame(state, output_id, &path, frame, qh)
}

/// Creates one wallpaper surface around an already-decoded frame.
fn create_wallpaper_with_frame(
    state: &mut State,
    output_id: u32,
    path: &std::path::Path,
    frame: crate::wallpaper::Frame,
    qh: &QueueHandle<State>,
) -> Result<(), Box<dyn Error>> {
    // Explicit full-output size anchored top-left: anchor-all with
    // size 0 would shrink to the area outside every other surface's
    // exclusive zone (e.g. the bar's own 48px), instead of covering
    // the whole output underneath them. Exclusive zone -1
    // (DontCare): full output on every compositor (see git history
    // for why zone 0 needs compensation under Hyprland/Smithay).
    let Some((surface, layer)) = create_layer_surface(
        state,
        qh,
        output_id,
        format!("{APP_ID}-wallpaper").to_string(),
        zwlr_layer_shell_v1::Layer::Background,
        zwlr_layer_surface_v1::Anchor::Left | zwlr_layer_surface_v1::Anchor::Top,
        zwlr_layer_surface_v1::KeyboardInteractivity::None,
        (frame.width, frame.height),
        -1,
        SurfaceRole::Wallpaper(output_id),
    ) else {
        return Ok(());
    };
    layer.set_margin(0, 0, 0, 0);
    let region = state
        .compositor
        .as_ref()
        .expect("create_layer_surface required the compositor")
        .create_region(qh, ());
    surface.set_input_region(Some(&region));
    region.destroy();
    surface.commit();
    state.wallpapers.push(WallpaperSurface {
        id: output_id,
        path: path.to_path_buf(),
        surface: Some(surface),
        layer: Some(layer),
        buffer: None,
        released: false,
        dirty: true,
        logical_w: frame.width,
        logical_h: frame.height,
        frame: Some(frame),
    });
    Ok(())
}

/// Destroys one wallpaper surface (buffer, layer, surface).
pub(crate) fn destroy_wallpaper(state: &mut State, idx: usize) {
    let mut wp = state.wallpapers.remove(idx);
    destroy_layer_objects(&mut wp.buffer, &mut wp.layer, &mut wp.surface);
}

/// Swaps all wallpaper frames atomically on config change: every new
/// frame is decoded before any old surface is destroyed. If any
/// configured output fails to decode, the existing wallpapers stay.
pub(crate) fn reconcile_wallpapers(state: &mut State, qh: &QueueHandle<State>) {
    let mut frames: Vec<(u32, std::path::PathBuf, crate::wallpaper::Frame)> = Vec::new();
    let mut configured = 0usize;
    for out in state.outputs.iter().filter(|o| o.done) {
        let Some(path) = state.config.wallpaper_path_for(&out.name) else {
            continue;
        };
        configured += 1;
        let (tw, th) = output_logical(state, out.id);
        match crate::wallpaper::load_frame(&path, tw, th) {
            Some(frame) => frames.push((out.id, path, frame)),
            None => eprintln!(
                "Hyprrust: wallpaper image failed to decode: {}",
                path.display()
            ),
        }
    }
    if frames.len() != configured {
        eprintln!("Hyprrust: keeping existing wallpaper (decode failed)");
        return;
    }
    while !state.wallpapers.is_empty() {
        destroy_wallpaper(state, 0);
    }
    for (id, path, frame) in frames {
        if let Err(error) = create_wallpaper_with_frame(state, id, &path, frame, qh) {
            eprintln!("Hyprrust: wallpaper creation failed: {error}");
        }
    }
}

/// Creates bars for new outputs and drops bars the config now excludes.
pub(crate) fn reconcile_bars(state: &mut State, qh: &QueueHandle<State>) {
    let names = state.config.bar.outputs.clone();
    let mut idx = 0;
    while idx < state.bars.len() {
        let id = state.bars[idx].id;
        let excluded = names.as_ref().is_some_and(|list| {
            !list.is_empty() && !list.iter().any(|n| n == state.output_name(id))
        });
        if excluded || !state.outputs.iter().any(|o| o.id == id) {
            destroy_bar(state, idx);
        } else {
            idx += 1;
        }
    }
    let ids: Vec<u32> = state
        .outputs
        .iter()
        .filter(|o| o.done)
        .map(|o| o.id)
        .collect();
    for id in ids {
        if let Err(error) = create_bar(state, id, qh) {
            eprintln!("Hyprrust: bar creation failed: {error}");
        }
    }
}

/// Applies bar geometry changes to every bar and requests fresh configures.
pub(crate) fn apply_bar_geometry(state: &mut State) {
    let config = &state.config;
    for idx in 0..state.bars.len() {
        let scale = state.bar_scale(state.bars[idx].id);
        let bar_cfg = state.bars[idx]
            .config_override
            .as_ref()
            .map(|c| c.bar.clone())
            .unwrap_or_else(|| config.bar.clone());
        let ss = state.bar_supersample(state.bars[idx].id);
        let (want_w, want_h) = (
            (bar_cfg.width as f32 * scale * ss).round() as u32,
            (bar_cfg.height as f32 * scale * ss).round() as u32,
        );
        let (top, right, bottom, left) = bar_margins(&crate::config::Config {
            bar: bar_cfg.clone(),
            ..config.clone()
        });
        if let Some(layer) = state.bars[idx].layer.as_ref() {
            layer.set_size(bar_cfg.width, bar_cfg.height);
            layer.set_anchor(bar_anchor(&crate::config::Config {
                bar: bar_cfg.clone(),
                ..config.clone()
            }));
            layer.set_margin(top, right, bottom, left);
            // A fullscreen-hidden bar owns no reserved zone; a
            // geometry reload must not resurrect it early.
            let zone = if state.bars[idx].hidden_applied {
                0
            } else {
                bar_cfg.exclusive_zone as i32
            };
            layer.set_exclusive_zone(zone);
        }
        let resized = state.bars[idx]
            .buffer
            .as_ref()
            .is_none_or(|buffer| buffer.width != want_w || buffer.height != want_h);
        if resized {
            if let Some(old) = state.bars[idx].buffer.take() {
                old.proxy.destroy();
            }
            state.bars[idx].released = false;
        }
        if let Some(surface) = state.bars[idx].surface.as_ref() {
            surface.commit();
        }
    }
}

/// Allocates a buffer for either layer surface, or reports a missing `wl_shm`.
fn create_buffer<D>(
    state: &State,
    width: u32,
    height: u32,
    qh: &QueueHandle<State>,
    user_data: D,
) -> Result<ShmBuffer, Box<dyn Error>>
where
    D: Send + Sync + 'static,
    State: Dispatch<wl_buffer::WlBuffer, D>,
{
    let shm = state
        .shm
        .as_ref()
        .ok_or_else(|| std::io::Error::other("wl_shm is unavailable"))?;
    create_shm_buffer(shm, width, height, qh, user_data)
}

/// (Re)creates the transient toast/OSD surface bound to `output_id`:
/// overlay layer, top-right anchored, never takes keyboard focus, no
/// exclusive zone. Destroyed again by `panel::hide_transient`.
pub(crate) fn ensure_transient_surface(state: &mut State, output_id: u32, qh: &QueueHandle<State>) {
    if state.transient.output == Some(output_id) && state.transient.layer.is_some() {
        return;
    }
    destroy_layer_objects(
        &mut state.transient.buffer,
        &mut state.transient.layer,
        &mut state.transient.surface,
    );
    // A zero set_size is only legal with both horizontal anchors; ours
    // has Right alone, and a 0-width commit is a fatal protocol error.
    // First creation therefore starts at 1x1 uncommitted — the caller
    // (`show_transient` -> `resize_transient`) sets the real size and
    // commits immediately after.
    let (initial_w, initial_h) = (state.transient.width, state.transient.height);
    let Some((surface, layer)) = create_layer_surface(
        state,
        qh,
        output_id,
        format!("{APP_ID}-toast").to_string(),
        zwlr_layer_shell_v1::Layer::Overlay,
        zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Right,
        zwlr_layer_surface_v1::KeyboardInteractivity::None,
        (initial_w.max(1), initial_h.max(1)),
        0,
        SurfaceRole::Transient,
    ) else {
        return;
    };
    state.transient.surface = Some(surface);
    state.transient.layer = Some(layer);
    state.transient.output = Some(output_id);
    state.transient.configured = false;
    state.transient.released = false;
    if initial_w > 0
        && initial_h > 0
        && let Some(surface) = state.transient.surface.as_ref()
    {
        surface.commit();
    }
}

/// (Re)creates the popup panel surface bound to `output_id` when the
/// trigger module lives on a different output than the current panel.
pub(crate) fn ensure_panel_output(state: &mut State, output_id: u32, qh: &QueueHandle<State>) {
    if state.panel.panel_output == Some(output_id) && state.panel.panel_layer.is_some() {
        return;
    }
    destroy_layer_objects(
        &mut state.panel.panel_buffer,
        &mut state.panel.panel_layer,
        &mut state.panel.panel_surface,
    );
    let Some((surface, layer)) = create_layer_surface(
        state,
        qh,
        output_id,
        format!("{APP_ID}-panel").to_string(),
        zwlr_layer_shell_v1::Layer::Overlay,
        crate::panel::panel_anchor(&state.config.panel),
        zwlr_layer_surface_v1::KeyboardInteractivity::None,
        (state.panel.panel_width, state.panel.panel_height),
        0,
        SurfaceRole::Panel,
    ) else {
        return;
    };
    state.panel.panel_surface = Some(surface);
    state.panel.panel_layer = Some(layer);
    state.panel.panel_output = Some(output_id);
    state.panel.panel_configured = false;
    state.panel.panel_released = false;
    if let Some(surface) = state.panel.panel_surface.as_ref() {
        surface.commit();
    }
}

/// Pointer-leave grace before the open popup closes (panel config).
fn close_delay(state: &State) -> Duration {
    let ms = state
        .config
        .popup_panel(&state.panel.popup_name)
        .map(|p| p.close_delay_ms)
        .unwrap_or(180);
    Duration::from_millis(ms)
}

/// Configured backlight device (`device=` on a brightness module), if any.
/// Takes the module slice directly so callers can borrow `metric_paths`
/// mutably in the same expression (disjoint fields).
fn brightness_device(modules: &[config::ModuleConfig]) -> Option<&str> {
    crate::metrics::device_for(modules, crate::metrics::MetricKind::Brightness)
}

/// Runs one parsed pointer action. `source` is the module that triggered it.
pub(crate) fn run_action(
    state: &mut State,
    action: &str,
    source: Option<usize>,
    qh: &QueueHandle<State>,
) {
    match actions::parse(action) {
        Some(Action::Shell(command)) => actions::spawn_shell(&command),
        Some(Action::Reload) => {
            // Clearing the mtime makes the next tick reload the file.
            state.config_mtime = None;
        }
        Some(Action::TogglePopup(name)) => {
            if state.panel.panel_open && state.panel.popup_name == name {
                state.panel.hover_suppressed = true;
                close_panel(state);
            } else {
                open_popup(state, &name, source, qh);
            }
        }
        Some(Action::WorkspaceNext) => actions::dispatch_workspace(true),
        Some(Action::WorkspacePrevious) => actions::dispatch_workspace(false),
        Some(Action::Media(command)) => {
            if let Some(monitor) = state.dbus_monitor.as_mut() {
                monitor.media_command(&command);
            }
        }
        Some(Action::Brightness(delta)) => {
            if let Some(pct) = crate::metrics::adjust_brightness(
                &mut state.metric_paths,
                brightness_device(&state.config.runtime_modules),
                delta,
            ) {
                state.metrics.brightness = Some(pct);
                state.dirty = true;
            } else if let Some((name, current, max)) = crate::metrics::backlight_state(
                &mut state.metric_paths,
                brightness_device(&state.config.runtime_modules),
            ) && max > 0
            {
                // Sysfs not user-writable: go through logind.
                let pct = ((current as u64 * 100 + max as u64 / 2) / max as u64) as i32;
                let new_pct = (pct + delta).clamp(0, 100) as u32;
                let raw = (u64::from(new_pct) * u64::from(max) / 100) as u32;
                if let Some(monitor) = state.dbus_monitor.as_mut() {
                    monitor.set_backlight(&name, raw);
                }
            }
        }
        Some(Action::IdleToggle) => toggle_idle(state, source, qh),
        Some(Action::WifiToggle) => {
            let wifi_on =
                state.network.state == "connected" && state.network.interface.starts_with("wl");
            if let Some(monitor) = state.dbus_monitor.as_mut() {
                monitor.set_wireless(!wifi_on);
            }
        }
        Some(Action::BluetoothToggle) => {
            let on = state.bluetooth_on != Some(true);
            if let Some(monitor) = state.dbus_monitor.as_mut() {
                monitor.set_bluetooth_powered(on);
            }
        }
        Some(Action::NotificationsDnd) => {
            if let Some(monitor) = state.dbus_monitor.as_mut() {
                monitor.toggle_notifications_silent();
                state.notifications = monitor.notification_count();
                state.dirty = true;
            }
        }
        Some(Action::Screenshot { edit, full }) => {
            actions::spawn_shell(&actions::screenshot_command(edit, full));
        }
        Some(Action::Audio(command)) => {
            if let Some(sender) = state.audio_sender.as_ref() {
                let _ = sender.send(command);
            }
        }
        None => {}
    }
}

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_region::WlRegion);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(State: ignore zwp_text_input_manager_v3::ZwpTextInputManagerV3);

delegate_noop!(State: ignore wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(State: ignore wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter);
delegate_noop!(State: ignore wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport);

delegate_noop!(State: ignore wayland_protocols::wp::idle_inhibit::zv1::client::zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1);
delegate_noop!(State: ignore wayland_protocols::wp::idle_inhibit::zv1::client::zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1);

/// Toggles the Wayland idle inhibitor on the source module's bar (or the
/// first bar).
fn toggle_idle(state: &mut State, source: Option<usize>, qh: &QueueHandle<State>) {
    if let Some(inhibitor) = state.idle_inhibitor.take() {
        inhibitor.destroy();
        state.dirty = true;
        return;
    }
    let Some(manager) = state.idle_manager.clone() else {
        return;
    };
    let surface = state
        .bars
        .iter()
        .find(|b| source.is_some_and(|i| b.layout.module_left(Some(i)).is_some()))
        .or_else(|| state.bars.first())
        .and_then(|b| b.surface.clone());
    if let Some(surface) = surface {
        state.idle_inhibitor = Some(manager.create_inhibitor(&surface, qh, ()));
        state.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zwlr_layer_surface_v1::Anchor;

    fn config(position: BarPosition, align: BarAlign) -> Config {
        let mut config = Config::default();
        config.bar.position = position;
        config.bar.align = align;
        config.bar.margin_x = 3;
        config.bar.margin_y = 7;
        config
    }

    #[test]
    fn layer_setting_maps_to_protocol_enum() {
        use zwlr_layer_shell_v1::Layer;
        assert_eq!(
            layer_from_setting(LayerSetting::Background),
            Layer::Background
        );
        assert_eq!(layer_from_setting(LayerSetting::Bottom), Layer::Bottom);
        assert_eq!(layer_from_setting(LayerSetting::Top), Layer::Top);
        assert_eq!(layer_from_setting(LayerSetting::Overlay), Layer::Overlay);
    }

    #[test]
    fn bar_anchor_combines_edge_and_alignment() {
        assert_eq!(
            bar_anchor(&config(BarPosition::Top, BarAlign::Left)),
            Anchor::Top | Anchor::Left
        );
        assert_eq!(
            bar_anchor(&config(BarPosition::Top, BarAlign::Center)),
            Anchor::Top
        );
        assert_eq!(
            bar_anchor(&config(BarPosition::Bottom, BarAlign::Right)),
            Anchor::Bottom | Anchor::Right
        );
        // Vertical bars: align maps to top/empty/bottom.
        assert_eq!(
            bar_anchor(&config(BarPosition::Left, BarAlign::Center)),
            Anchor::Left
        );
        assert_eq!(
            bar_anchor(&config(BarPosition::Right, BarAlign::Right)),
            Anchor::Right | Anchor::Bottom
        );
    }

    #[test]
    fn bar_margins_follow_position_and_align() {
        // margin_x=3 (along-edge inset), margin_y=7 (edge gap).
        assert_eq!(
            bar_margins(&config(BarPosition::Top, BarAlign::Left)),
            (7, 0, 0, 3)
        );
        assert_eq!(
            bar_margins(&config(BarPosition::Top, BarAlign::Right)),
            (7, 3, 0, 0)
        );
        assert_eq!(
            bar_margins(&config(BarPosition::Bottom, BarAlign::Center)),
            (0, 0, 7, 3)
        );
        assert_eq!(
            bar_margins(&config(BarPosition::Left, BarAlign::Center)),
            (0, 0, 0, 3)
        );
        assert_eq!(
            bar_margins(&config(BarPosition::Left, BarAlign::Right)),
            (0, 0, 7, 3)
        );
        assert_eq!(
            bar_margins(&config(BarPosition::Right, BarAlign::Left)),
            (7, 3, 0, 0)
        );
    }
}
