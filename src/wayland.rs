//! Wayland registry, seat, pointer, layer-surface, and buffer dispatch.

use std::{
    error::Error,
    time::{Duration, Instant},
};

use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    protocol::{
        wl_buffer, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::{
    actions::{self, Action},
    config::{self, BarAlign, BarPosition, Config, LayerSetting},
    panel::{close_panel, open_popup},
    shm::{ShmBuffer, create_shm_buffer},
    state::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BarRole, PanelRole, State},
};

/// Binds the globals Hyprrust needs as the registry advertises them.
impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" if state.compositor.is_none() => {
                    state.compositor = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_shm" if state.shm.is_none() => {
                    state.shm = Some(registry.bind(name, 1, qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wl_output" if state.output.is_none() => {
                    state.output = Some(registry.bind(name, version.min(3), qh, ()));
                }
                "zwlr_layer_shell_v1" if state.layer_shell.is_none() => {
                    state.layer_shell = Some(registry.bind(name, version.min(1), qh, ()));
                }
                _ => {}
            }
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

/// Records the output width used to align the panel with the bar.
impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode { flags, width, .. } = event
            && let WEnum::Value(flags) = flags
            && flags.contains(wl_output::Mode::Current)
        {
            state.output_width = width;
            crate::panel::update_panel_margin(state);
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
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Button {
                button,
                state: button_state,
                ..
            } => {
                if button_state != WEnum::Value(wl_pointer::ButtonState::Pressed)
                    || !state.pointer_on_bar
                {
                    return;
                }

                let index = state.bar_layout.module_at(state.pointer_x, state.pointer_y);

                if let Some(index) = index {
                    // Tray icons activate their item directly.
                    if button == BTN_LEFT
                        && let Some((_, _, _, item)) = state
                            .bar_layout
                            .tray_boxes
                            .iter()
                            .find(|(module, left, right, _)| {
                                *module == index
                                    && state.pointer_x >= *left as f64
                                    && state.pointer_x <= *right as f64
                            })
                            .copied()
                        && let Some(monitor) = state.dbus_monitor.as_mut()
                    {
                        monitor.tray_activate(item, state.pointer_x as i32, state.pointer_y as i32);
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
                        run_action(state, &action, Some(index));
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
                        if state.panel_open && state.popup_name == popup {
                            state.hover_suppressed = true;
                            close_panel(state);
                        } else {
                            open_popup(state, &popup, Some(index));
                        }
                    }
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                if !state.pointer_on_bar || axis != WEnum::Value(wl_pointer::Axis::VerticalScroll) {
                    return;
                }

                let Some(index) = state.bar_layout.module_at(state.pointer_x, state.pointer_y)
                else {
                    return;
                };
                // Tray scroll goes to the item under the pointer.
                if let Some((_, _, _, item)) = state
                    .bar_layout
                    .tray_boxes
                    .iter()
                    .find(|(module, left, right, _)| {
                        *module == index
                            && state.pointer_x >= *left as f64
                            && state.pointer_x <= *right as f64
                    })
                    .copied()
                    && let Some(monitor) = state.dbus_monitor.as_mut()
                {
                    monitor.tray_scroll(item, if value > 0.0 { -1 } else { 1 }, "vertical");
                    return;
                }
                if state
                    .config
                    .runtime_modules
                    .get(index)
                    .is_some_and(|m| m.kind == config::ModuleKind::Audio)
                {
                    if let Some(sender) = state.audio_sender.as_ref() {
                        let _ = sender.send(crate::audio::AudioCmd::Adjust(if value > 0.0 {
                            -5
                        } else {
                            5
                        }));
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
                    run_action(state, &action, Some(index));
                }
            }
            wl_pointer::Event::Enter { surface, .. } => {
                state.pointer_on_bar = state.surface.as_ref() == Some(&surface);
                state.pointer_on_panel = state.panel_surface.as_ref() == Some(&surface);
                // Entering the bar or panel cancels a pending leave-close so the
                // pointer can travel between them.
                state.panel_close_deadline = None;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_x = surface_x;
                state.pointer_y = surface_y;

                let hovered = if state.pointer_on_bar {
                    state.bar_layout.module_at(surface_x, surface_y)
                } else {
                    None
                };
                if hovered != state.hover_module {
                    state.hover_module = hovered;
                    state.dirty = true;
                    if let Some(index) = hovered {
                        let action = state
                            .config
                            .runtime_modules
                            .get(index)
                            .and_then(|module| module.on_hover.as_deref())
                            .map(str::to_string);
                        if let Some(action) = action {
                            run_action(state, &action, Some(index));
                        }
                    }
                }

                // Motion over the panel must not apply bar-local hit testing.
                if state.pointer_on_bar {
                    let hover_popup = hovered.and_then(|index| {
                        let module = state.config.runtime_modules.get(index)?;
                        module
                            .opens_on_hover()
                            .then(|| module.popup_name())
                            .flatten()
                            .map(|name| (index, name.to_string()))
                    });

                    let over_active_trigger =
                        state.panel_open && hovered.is_some() && hovered == state.popup_module;

                    if let Some((index, name)) = hover_popup {
                        if !state.hover_suppressed {
                            state.panel_close_deadline = None;
                            open_popup(state, &name, Some(index));
                        }
                    } else if over_active_trigger {
                        // A click-opened popup stays while the pointer is on
                        // its trigger, even when hover opening is disabled.
                        state.panel_close_deadline = None;
                    } else {
                        state.hover_suppressed = false;
                        if state.panel_open && state.panel_close_deadline.is_none() {
                            // Let the pointer cross the gap from the bar to the panel.
                            state.panel_close_deadline =
                                Some(Instant::now() + Duration::from_millis(180));
                        }
                    }
                }
            }
            wl_pointer::Event::Leave { surface, .. } => {
                if state.surface.as_ref() == Some(&surface) {
                    state.pointer_on_bar = false;
                    state.hover_suppressed = false;
                    if state.hover_module.take().is_some() {
                        state.dirty = true;
                    }
                }
                if state.panel_surface.as_ref() == Some(&surface) {
                    state.pointer_on_panel = false;
                }
                if state.panel_open && !state.pointer_on_bar && !state.pointer_on_panel {
                    // Give the pointer time to reach the other surface.
                    state.panel_close_deadline = Some(Instant::now() + Duration::from_millis(180));
                }
            }
            _ => {}
        }
    }
}
/// Handles configure and close events for the bar's layer surface.
impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, BarRole> for State {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &BarRole,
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

                if width == 0 || height == 0 {
                    eprintln!("Layer-shell configure returned an empty size.");
                    state.running = false;
                    return;
                }

                let first = state.buffer.is_none();
                let needs_buffer = state
                    .buffer
                    .as_ref()
                    .is_none_or(|buffer| buffer.width != width || buffer.height != height);

                if needs_buffer {
                    if let Some(old) = state.buffer.take() {
                        old.proxy.destroy();
                    }

                    match create_buffer(state, width, height, qh, BarRole) {
                        Ok(buffer) => {
                            state.buffer = Some(buffer);
                            state.buffer_released = true;
                            state.dirty = true;
                            if first {
                                println!("Configured {}x{} bar.", width, height);
                            }
                        }
                        Err(error) => {
                            eprintln!("Shared-memory buffer creation failed: {error}");
                            state.running = false;
                        }
                    }
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.running = false;
            }
            _ => {}
        }
    }
}

/// Handles configure and close events for the panel's overlay layer surface.
impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, PanelRole> for State {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &PanelRole,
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

                if width == 0 || height == 0 {
                    return;
                }

                let needs_buffer = state
                    .panel_buffer
                    .as_ref()
                    .is_none_or(|buffer| buffer.width != width || buffer.height != height);

                if needs_buffer {
                    // Hyprland sends an initial full-size configure before the
                    // requested size, so replace the buffer instead of keeping it.
                    if let Some(old) = state.panel_buffer.take() {
                        old.proxy.destroy();
                    }

                    // `create_buffer` borrows `state` immutably; the take above
                    // released the mutable borrow of the buffer field.
                    match create_buffer(state, width, height, qh, PanelRole) {
                        Ok(buffer) => {
                            state.panel_buffer = Some(buffer);
                            state.panel_released = true;
                        }
                        Err(error) => {
                            eprintln!("Panel buffer creation failed: {error}");
                            state.running = false;
                            return;
                        }
                    }
                }

                state.panel_configured = true;
                state.dirty = true;
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.panel_configured = false;
            }
            _ => {}
        }
    }
}

/// Marks a released buffer reusable, for either the bar or the panel.
impl Dispatch<wl_buffer::WlBuffer, BarRole> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &BarRole,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.buffer_released = true;
        }
    }
}

/// Marks the panel buffer reusable when the compositor releases it.
impl Dispatch<wl_buffer::WlBuffer, PanelRole> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &PanelRole,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.panel_released = true;
        }
    }
}

/// Reads session-bus traffic and copies changed snapshots (notifications,
/// media, tray) into the bar state.
pub fn pump_session_bus(state: &mut State) {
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
        )
    };
    let (count, latest, media, tray) = snapshot;
    state.notifications = count;
    state.notif_latest = latest;
    state.media = media;
    if tray != state.tray_icons {
        state.tray_icons = tray;
    }
    state.dirty = true;
}

/// Reads system-bus traffic and applies changed BlueZ/network snapshots.
pub fn pump_system_bus(state: &mut State) {
    let network = {
        let Some(monitor) = state.dbus_monitor.as_mut() else {
            return;
        };
        if !monitor.pump_system() {
            return;
        }
        monitor.network_snapshot()
    };
    sync_bluetooth(state);
    if network != state.network {
        state.network = network;
        state.dirty = true;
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

    if devices_changed && state.panel_open {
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
    let vertical = match config.bar.position {
        BarPosition::Top => zwlr_layer_surface_v1::Anchor::Top,
        BarPosition::Bottom => zwlr_layer_surface_v1::Anchor::Bottom,
    };
    let horizontal = match config.bar.align {
        BarAlign::Left => zwlr_layer_surface_v1::Anchor::Left,
        BarAlign::Center => zwlr_layer_surface_v1::Anchor::empty(),
        BarAlign::Right => zwlr_layer_surface_v1::Anchor::Right,
    };
    vertical | horizontal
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
    }
}

/// Applies bar geometry changes and requests a fresh configure when resized.
pub(crate) fn apply_bar_geometry(state: &mut State) {
    let config = &state.config;
    let (top, right, bottom, left) = bar_margins(config);

    if let Some(layer_surface) = state.layer_surface.as_ref() {
        layer_surface.set_size(config.bar.width, config.bar.height);
        layer_surface.set_anchor(bar_anchor(config));
        layer_surface.set_margin(top, right, bottom, left);
        layer_surface.set_exclusive_zone(config.bar.exclusive_zone as i32);
    }

    let resized = state.buffer.as_ref().is_none_or(|buffer| {
        buffer.width != config.bar.width || buffer.height != config.bar.height
    });

    if resized {
        if let Some(old) = state.buffer.take() {
            old.proxy.destroy();
        }
        state.buffer_released = false;
    }

    if let Some(surface) = state.surface.as_ref() {
        surface.commit();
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

/// Runs one parsed pointer action. `source` is the module that triggered it.
fn run_action(state: &mut State, action: &str, source: Option<usize>) {
    match actions::parse(action) {
        Some(Action::Shell(command)) => actions::spawn_shell(&command),
        Some(Action::Reload) => {
            // Clearing the mtime makes the next tick reload the file.
            state.config_mtime = None;
        }
        Some(Action::TogglePopup(name)) => {
            if state.panel_open && state.popup_name == name {
                state.hover_suppressed = true;
                close_panel(state);
            } else {
                open_popup(state, &name, source);
            }
        }
        Some(Action::WorkspaceNext) => actions::dispatch_workspace(true),
        Some(Action::WorkspacePrevious) => actions::dispatch_workspace(false),
        Some(Action::Media(command)) => {
            if let Some(monitor) = state.dbus_monitor.as_mut() {
                monitor.media_command(&command);
            }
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
