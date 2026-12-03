//! Frame composition and buffer commit gates.

use std::error::Error;

use crate::{
    draw::{draw_bar, draw_panel},
    state::State,
};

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
            &mut state.text,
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

    if state.panel_released
        && state.panel_configured
        && let Some(surface) = state.panel_surface.as_ref()
        && let Some(buffer) = state.panel_buffer.as_mut()
    {
        // Always redraw, even at zero progress: `draw_panel` clears the buffer
        // first, so a closed panel leaves a fully transparent frame attached.
        // A closed panel also takes no input, so it cannot swallow clicks.
        let input_region = if state.panel_progress > 0.0 {
            None
        } else {
            state.panel_input_region.as_ref()
        };
        surface.set_input_region(input_region);

        draw_panel(
            buffer.mapping.bytes_mut(),
            buffer.width,
            buffer.height,
            &mut state.text,
            state.panel_progress,
            &state.bluetooth_devices,
        );

        surface.attach(Some(&buffer.proxy), 0, 0);
        surface.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
        surface.commit();
        state.panel_released = false;
    }

    state.dirty = false;
    state.input_dirty = false;

    Ok(())
}
