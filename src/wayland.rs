//! Wayland registry, layer-surface, and buffer dispatch.

use std::error::Error;

use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    protocol::{wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::{
    config::{BarAlign, BarPosition, Config, LayerSetting},
    shm::{ShmBuffer, create_shm_buffer},
    state::{BarRole, State},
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

/// Marks a released buffer reusable.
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

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
