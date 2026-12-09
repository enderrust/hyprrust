//! Frame composition and buffer commit gates.

use std::error::Error;

use crate::{
    config::PopupSource,
    draw::{BarData, draw_bar, draw_panel},
    panel::{close_panel, resize_panel, update_panel_margin},
    state::State,
};

/// Draws and commits the bar and, when configured, the Bluetooth panel overlay.
///
/// This gate prevents drawing into a buffer the compositor still displays.
/// After a commit the buffer is marked busy until `wl_buffer::Release` arrives.
pub(crate) fn maybe_render(state: &mut State) -> Result<(), Box<dyn Error>> {
    if !state.running {
        return Ok(());
    }

    // `dirty` means content changed; each surface consumes its own flag when
    // it actually draws. A busy surface keeps its flag, so the frame is drawn
    // after `wl_buffer::Release` without redrawing the other surface again.
    if state.dirty {
        state.dirty = false;
        state.bar_dirty = true;
        state.panel_dirty = true;
    }

    if !state.bar_dirty && !state.panel_dirty {
        return Ok(());
    }

    if state.bar_dirty
        && state.buffer_released
        && let Some(surface) = state.surface.as_ref()
        && let Some(buffer) = state.buffer.as_mut()
    {
        let data = BarData {
            workspace: &state.workspace_name,
            window_title: &state.window_title,
            window_class: &state.window_class,
            metrics: state.metrics,
            bluetooth_on: state.bluetooth_on,
            notifications: state.notifications,
            occupied: &state.workspace_occupied,
            urgent: &state.workspace_urgent,
            custom: &state.custom_outputs,
            histories: &state.histories,
            hovered_module: state.hover_module,
        };

        let layout = draw_bar(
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
        state.bar_dirty = false;

        let trigger = layout.module_left(state.popup_module).or_else(|| {
            (state.popup_name == "bluetooth")
                .then(|| layout.bluetooth_trigger())
                .flatten()
        });
        state.bar_layout = layout;

        // A config reload or layout change can remove the trigger module.
        if state.panel_open && trigger.is_none() {
            close_panel(state);
        }

        // The panel follows the module that opened it, not a fixed x.
        if state.panel_trigger_x != trigger {
            state.panel_trigger_x = trigger;
            update_panel_margin(state);
            if state.panel_open {
                resize_panel(state);
            }
        }
    }

    if state.panel_dirty
        && state.panel_released
        && state.panel_configured
        && let Some(surface) = state.panel_surface.as_ref()
        && let Some(buffer) = state.panel_buffer.as_mut()
    {
        // Draw at zero progress too: `draw_panel` clears the buffer first, so a
        // closed panel leaves a fully transparent frame attached. A closed
        // panel also takes no input, so it cannot swallow clicks.
        let input_region = if state.panel_progress > 0.0 {
            None
        } else {
            state.panel_input_region.as_ref()
        };
        surface.set_input_region(input_region);

        let (panel, rows): (&crate::config::PanelConfig, &[String]) =
            match state.config.popup(&state.popup_name) {
                Some((panel, PopupSource::Exec(_))) => (panel, &state.popup_lines),
                Some((panel, PopupSource::Static(lines))) => (panel, lines),
                Some((panel, PopupSource::Bluetooth)) => (panel, &state.bluetooth_devices),
                None => (&state.config.panel, [].as_slice()),
            };

        draw_panel(
            buffer.mapping.bytes_mut(),
            buffer.width,
            buffer.height,
            &mut state.text,
            state.panel_progress,
            &state.config,
            panel,
            rows,
        );

        surface.attach(Some(&buffer.proxy), 0, 0);
        surface.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
        surface.commit();
        state.panel_released = false;
        state.panel_dirty = false;
    }

    Ok(())
}
