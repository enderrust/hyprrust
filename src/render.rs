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

    let plan = frame_plan(
        state.bar_dirty,
        state.buffer.is_some() && state.surface.is_some(),
        state.buffer_released,
        state.panel_dirty,
        state.panel_buffer.is_some() && state.panel_surface.is_some(),
        state.panel_configured,
        state.panel_released,
    );

    if plan.draw_bar
        && let Some(surface) = state.surface.as_ref()
        && let Some(buffer) = state.buffer.as_mut()
    {
        let data = BarData {
            workspace: &state.workspace.name,
            window_title: &state.workspace.title,
            window_class: &state.workspace.class,
            metrics: state.metrics,
            bluetooth_on: state.bluetooth_on,
            notifications: state.notifications,
            submap: state.workspace.submap.as_deref().unwrap_or(""),
            layout: &state.workspace.layout,
            network: &state.network,
            audio: state.audio.lock().map(|g| *g).unwrap_or_default(),
            media: &state.media,
            notif_latest: &state.notif_latest,
            tray: &state.tray_icons,
            occupied: &state.workspace.occupied,
            urgent: &state.workspace.urgent,
            custom: &state.commands.outputs,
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

    // Re-check `panel_configured`: drawing the bar above can resize the panel,
    // which invalidates its configure and must defer this frame.
    if plan.draw_panel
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

/// Which surfaces may draw this pass. Pure so the busy-buffer cases can be
/// tested without a Wayland connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FramePlan {
    draw_bar: bool,
    draw_panel: bool,
}

#[allow(clippy::too_many_arguments)]
fn frame_plan(
    bar_dirty: bool,
    bar_present: bool,
    bar_released: bool,
    panel_dirty: bool,
    panel_present: bool,
    panel_configured: bool,
    panel_released: bool,
) -> FramePlan {
    FramePlan {
        draw_bar: bar_dirty && bar_present && bar_released,
        draw_panel: panel_dirty && panel_present && panel_configured && panel_released,
    }
}

#[cfg(test)]
mod tests {
    use super::frame_plan;

    #[test]
    fn busy_bar_waits_for_release_then_draws() {
        let busy = frame_plan(true, true, false, false, true, true, true);
        assert!(!busy.draw_bar);
        let released = frame_plan(true, true, true, false, true, true, true);
        assert!(released.draw_bar);
    }

    #[test]
    fn clean_or_missing_surfaces_never_draw() {
        assert!(!frame_plan(false, true, true, false, true, true, true).draw_bar);
        assert!(!frame_plan(true, false, true, false, true, true, true).draw_bar);
        assert!(!frame_plan(false, true, true, true, false, true, true).draw_panel);
        assert!(!frame_plan(false, true, true, true, true, false, true).draw_panel);
        assert!(!frame_plan(false, true, true, true, true, true, false).draw_panel);
    }

    #[test]
    fn surfaces_are_independent() {
        // A busy bar must not block a ready panel, and vice versa.
        let plan = frame_plan(true, true, false, true, true, true, true);
        assert!(!plan.draw_bar && plan.draw_panel);
        let plan = frame_plan(true, true, true, true, true, true, false);
        assert!(plan.draw_bar && !plan.draw_panel);
    }
}
