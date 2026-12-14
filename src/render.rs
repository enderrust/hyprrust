//! Frame composition and buffer commit gates.

use std::error::Error;

use crate::{
    draw::{BarData, draw_bar},
    state::State,
};

/// Draws and commits the bar frame.
///
/// This gate prevents drawing into a buffer the compositor still displays.
/// After a commit the buffer is marked busy until `wl_buffer::Release` arrives.
pub(crate) fn maybe_render(state: &mut State) -> Result<(), Box<dyn Error>> {
    if !state.running || !state.dirty {
        return Ok(());
    }

    if state.buffer_released
        && let Some(surface) = state.surface.as_ref()
        && let Some(buffer) = state.buffer.as_mut()
    {
        let data = BarData {
            workspace: &state.workspace_name,
            window_title: &state.window_title,
            window_class: &state.window_class,
            metrics: state.metrics,
        };

        draw_bar(
            buffer.mapping.bytes_mut(),
            buffer.width,
            buffer.height,
            &mut state.text,
            &state.config,
            &data,
            state.config_error.as_deref(),
        );

        surface.attach(Some(&buffer.proxy), 0, 0);
        surface.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
        surface.commit();
        state.buffer_released = false;
    }

    state.dirty = false;

    Ok(())
}
