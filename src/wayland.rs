//! Wayland event handlers and frame commit.

use std::{
    error::Error,
    time::{Duration, Instant},
};

use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    protocol::{
        wl_buffer, wl_compositor, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::config::BTN_LEFT;
use crate::render::{draw_bar, draw_panel};
use crate::shm::create_shm_buffer;
use crate::state::{BarRole, PanelRole, State, over_bluetooth, set_panel_open};

/// Draws and commits the bar and, when configured, the Bluetooth panel overlay.
///
/// This gate prevents drawing into a buffer the compositor still displays.
/// After a commit the buffer is marked busy until `wl_buffer::Release` arrives.
pub(crate) fn maybe_render(state: &mut State) -> Result<(), Box<dyn Error>> {
    if !state.running || (!state.dirty && !state.input_dirty) {
        return Ok(());
    }

    let bt_label = match state.bluetooth_on {
        Some(true) => "BT ON",
        Some(false) => "BT OFF",
        None => "BT --",
    };

    if state.buffer_released
        && let Some(surface) = state.surface.as_ref()
        && let Some(buffer) = state.buffer.as_mut()
    {
        draw_bar(
            buffer.mapping.bytes_mut(),
            buffer.width,
            buffer.height,
            &state.workspace,
            &state.clock,
            &state.metrics,
            bt_label,
            state.notifications,
        );

        surface.attach(Some(&buffer.proxy), 0, 0);
        surface.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
        surface.commit();
        state.buffer_released = false;
    }

    if state.panel_released && state.panel_configured {
        if state.panel_progress <= 0.0 {
            // Fully closed: detach the buffer once so the overlay draws nothing.
            if !state.panel_detached
                && let Some(surface) = state.panel_surface.as_ref()
            {
                surface.attach(None, 0, 0);
                surface.commit();
                state.panel_detached = true;
            }
            state.panel_released = false;
        } else if let Some(surface) = state.panel_surface.as_ref()
            && let Some(buffer) = state.panel_buffer.as_mut()
        {
            draw_panel(
                buffer.mapping.bytes_mut(),
                buffer.width,
                buffer.height,
                state.panel_progress,
                &state.bluetooth_devices,
            );

            surface.attach(Some(&buffer.proxy), 0, 0);
            surface.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
            surface.commit();
            state.panel_released = false;
        }
    }

    state.dirty = false;
    state.input_dirty = false;

    Ok(())
}

/// Binds the globals P3 needs as the registry advertises them.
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
                if button == BTN_LEFT
                    && button_state == WEnum::Value(wl_pointer::ButtonState::Pressed)
                    && state.pointer_on_bar
                    && over_bluetooth(state.pointer_x, state.pointer_y)
                {
                    set_panel_open(state, !state.panel_open);
                }
            }
            wl_pointer::Event::Enter { surface, .. } => {
                state.pointer_on_bar = state.surface.as_ref() == Some(&surface);
                // Entering the bar or panel cancels a pending leave-close so the
                // pointer can travel from the bar down into the panel.
                state.panel_close_deadline = None;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_x = surface_x;
                state.pointer_y = surface_y;

                // Motion over the panel must not apply bar-local hit testing.
                if state.pointer_on_bar {
                    // Debug: hovering the Bluetooth area opens the device panel.
                    set_panel_open(state, over_bluetooth(surface_x, surface_y));
                }
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer_on_bar = false;
                if state.panel_open {
                    // Give the pointer time to reach the panel before closing.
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

                if state.buffer.is_none() {
                    let Some(shm) = state.shm.as_ref() else {
                        eprintln!("wl_shm is unavailable.");
                        state.running = false;
                        return;
                    };

                    match create_shm_buffer(shm, width, height, qh, BarRole) {
                        Ok(buffer) => {
                            state.buffer = Some(buffer);
                            state.buffer_released = true;
                            state.dirty = true;
                            println!("Configured {}x{} bar.", width, height);
                        }
                        Err(error) => {
                            eprintln!("Shared-memory buffer creation failed: {error}");
                            state.running = false;
                        }
                    }
                } else if let Some(buffer) = state.buffer.as_ref()
                    && (buffer.width != width || buffer.height != height)
                {
                    if let Some(old) = state.buffer.take() {
                        old.proxy.destroy();
                    }

                    let Some(shm) = state.shm.as_ref() else {
                        eprintln!("wl_shm is unavailable.");
                        state.running = false;
                        return;
                    };

                    match create_shm_buffer(shm, width, height, qh, BarRole) {
                        Ok(buffer) => {
                            state.buffer = Some(buffer);
                            state.buffer_released = true;
                            state.dirty = true;
                        }
                        Err(error) => {
                            eprintln!("Shared-memory buffer resize failed: {error}");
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

                if state.panel_buffer.is_none() {
                    let Some(shm) = state.shm.as_ref() else {
                        state.running = false;
                        return;
                    };

                    match create_shm_buffer(shm, width, height, qh, PanelRole) {
                        Ok(buffer) => {
                            state.panel_buffer = Some(buffer);
                            state.panel_released = true;
                            state.panel_configured = true;
                            state.dirty = true;
                        }
                        Err(error) => {
                            eprintln!("Panel buffer creation failed: {error}");
                            state.running = false;
                        }
                    }
                } else if let Some(buffer) = state.panel_buffer.as_ref()
                    && (buffer.width != width || buffer.height != height)
                {
                    // Hyprland sends a full-size configure before the requested
                    // 240x76 one, so replace the buffer instead of keeping it.
                    if let Some(old) = state.panel_buffer.take() {
                        old.proxy.destroy();
                    }

                    let Some(shm) = state.shm.as_ref() else {
                        state.running = false;
                        return;
                    };

                    match create_shm_buffer(shm, width, height, qh, PanelRole) {
                        Ok(buffer) => {
                            state.panel_buffer = Some(buffer);
                            state.panel_released = true;
                            state.panel_configured = true;
                            state.dirty = true;
                        }
                        Err(error) => {
                            eprintln!("Panel buffer resize failed: {error}");
                            state.running = false;
                        }
                    }
                }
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

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
