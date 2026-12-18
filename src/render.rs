//! Frame composition and buffer commit gates.

use std::error::Error;

use crate::{
    config::PopupSource,
    draw::{BarData, BarLayout, draw_bar, draw_panel},
    panel::{close_panel, resize_panel, update_panel_margin},
    state::State,
};

/// Divides recorded hitboxes by the full buffer scale
/// (`bar_scale × supersample`) back to logical pixels. No-op at 1.0.
fn normalize_layout(layout: &mut BarLayout, scale: f32) {
    if (scale - 1.0).abs() <= f32::EPSILON {
        return;
    }
    let norm = |v: u32| (v as f32 / scale).round() as u32;
    for (_, l, t, r, b) in &mut layout.module_boxes {
        *l = norm(*l);
        *t = norm(*t);
        *r = norm(*r);
        *b = norm(*b);
    }
    for (_, l, r, _) in &mut layout.tray_boxes {
        *l = norm(*l);
        *r = norm(*r);
    }
    for (l, r) in &mut layout.bluetooth_boxes {
        *l = norm(*l);
        *r = norm(*r);
    }
}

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
        for bar in &mut state.bars {
            bar.dirty = true;
        }
        state.panel.panel_dirty = true;
        if state.transient.deadline.is_some() {
            state.transient.dirty = true;
        }
    }

    if !state.panel.panel_dirty
        && !state.transient.dirty
        && state.bars.iter().all(|b| !b.dirty)
        && state.wallpapers.iter().all(|w| !w.dirty)
    {
        return Ok(());
    }

    let audio_snap = state.audio.lock().map(|g| *g).unwrap_or_default();

    // Draw every ready bar. Each bar keeps its own dirty flag until its
    // buffer is released and drawn, exactly like the panel below.
    for idx in 0..state.bars.len() {
        let (bar_dirty, bar_present, bar_released, hovered, out_id) = {
            let bar = &state.bars[idx];
            (
                bar.dirty,
                bar.buffer.is_some() && bar.surface.is_some(),
                bar.released,
                bar.hover_module,
                bar.id,
            )
        };
        let plan = frame_plan(
            bar_dirty,
            bar_present,
            bar_released,
            false,
            false,
            false,
            false,
        );
        if !plan.draw_bar {
            continue;
        }
        let supersample = state.bar_supersample(out_id);
        let scale = state.bar_scale(out_id) * supersample;
        let Some(surface) = state.bars[idx].surface.clone() else {
            continue;
        };
        let out_name = state.output_name(out_id).to_owned();
        let viewport = state.bars[idx].viewport.clone();
        let cfg_rc = state.bars[idx].config_override.clone();
        let logical = (state.bars[idx].logical_w, state.bars[idx].logical_h);
        let Some(mut buffer) = state.bars[idx].buffer.take() else {
            continue;
        };
        // Fullscreen auto-hide: blank the bar and release its exclusive
        // zone while a fullscreen window owns this output.
        let eff_bar = &cfg_rc.as_deref().unwrap_or(&state.config).bar;
        let hide = eff_bar.auto_hide_fullscreen
            && state
                .workspace
                .active_by_monitor
                .get(&out_name)
                .is_some_and(|active| {
                    // True fullscreen, or a latched pseudo-fullscreen
                    // (floating window covering the output; latched
                    // until tiled again — see hypr::cover_state).
                    let ws_in = |map: &std::collections::HashMap<
                        String,
                        std::collections::HashSet<String>,
                    >| {
                        map.get(&out_name).is_some_and(|set| set.contains(active))
                    };
                    ws_in(&state.workspace.fullscreen_by_monitor)
                        || ws_in(&state.workspace.covering_by_monitor)
                });
        if hide {
            if !state.bars[idx].hidden_applied {
                state.bars[idx].hidden_applied = true;
                if let Some(layer) = &state.bars[idx].layer {
                    layer.set_exclusive_zone(0);
                }
                if let Some(region) = &state.bars[idx].empty_region {
                    surface.set_input_region(Some(region));
                }
                if state.panel.panel_output == Some(out_id) {
                    close_panel(state);
                }
            }
            buffer.mapping.bytes_mut().fill(0);
            surface.attach(Some(&buffer.proxy), 0, 0);
            surface.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
            surface.commit();
            state.bars[idx].buffer = Some(buffer);
            state.bars[idx].released = false;
            state.bars[idx].dirty = false;
            continue;
        }
        if state.bars[idx].hidden_applied {
            state.bars[idx].hidden_applied = false;
            if let Some(layer) = &state.bars[idx].layer {
                layer.set_exclusive_zone(eff_bar.exclusive_zone as i32);
            }
            surface.set_input_region(None);
        }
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
            audio: audio_snap,
            media: &state.media,
            notif_latest: &state.notif_latest,
            tray: &state.tray_icons,
            occupied: &state.workspace.occupied,
            urgent: &state.workspace.urgent,
            custom: &state.commands.outputs,
            histories: &state.histories,
            hovered_module: hovered,
            monitor: &out_name,
            active_by_monitor: &state.workspace.active_by_monitor,
            occupied_by_monitor: &state.workspace.occupied_by_monitor,
            clock_cache: &state.clock_cache,
            clock_fallback: &cfg_rc
                .as_deref()
                .unwrap_or(&state.config)
                .font
                .clock_fallback,
            idle_active: state.idle_inhibitor.is_some(),
        };
        let vertical = state.bar_vertical(out_id);
        let layout = draw_bar(
            buffer.mapping.bytes_mut(),
            buffer.width,
            buffer.height,
            &mut state.text,
            cfg_rc.as_deref().unwrap_or(&state.config),
            &data,
            state.config_error.as_deref(),
            scale,
            vertical,
        );
        // Hitboxes were recorded in buffer pixels (logical × bar_scale
        // × supersample); normalize to logical pixels so pointer
        // hit-testing and panel anchoring stay correct at any output
        // scale, fractional or integer (previously only the
        // supersample factor was divided out, breaking clicks at
        // scale > 1).
        let mut layout = layout;
        normalize_layout(&mut layout, scale);
        if let Some(vp) = viewport.as_ref() {
            vp.set_source(0.0, 0.0, buffer.width as f64, buffer.height as f64);
            vp.set_destination(logical.0 as i32, logical.1 as i32);
        } else {
            surface.set_buffer_scale(scale.round() as i32);
        }
        surface.attach(Some(&buffer.proxy), 0, 0);
        surface.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
        surface.commit();
        state.bars[idx].buffer = Some(buffer);
        state.bars[idx].released = false;
        state.bars[idx].dirty = false;
        state.bars[idx].layout = layout;
    }

    // Wallpapers draw only when created, reconfigured, or swapped —
    // never on the bar's per-tick dirty fan-out.
    for idx in 0..state.wallpapers.len() {
        let wp = &state.wallpapers[idx];
        if !wp.dirty || !wp.released || wp.buffer.is_none() || wp.surface.is_none() {
            continue;
        }
        let Some(frame) = state.wallpapers[idx].frame.take() else {
            continue;
        };
        let Some(mut buffer) = state.wallpapers[idx].buffer.take() else {
            state.wallpapers[idx].frame = Some(frame);
            continue;
        };
        let Some(surface) = state.wallpapers[idx].surface.clone() else {
            state.wallpapers[idx].buffer = Some(buffer);
            state.wallpapers[idx].frame = Some(frame);
            continue;
        };
        crate::wallpaper::draw_frame(
            &frame,
            buffer.mapping.bytes_mut(),
            buffer.width,
            buffer.height,
        );
        surface.set_buffer_scale(state.output_scale(state.wallpapers[idx].id).max(1));
        surface.attach(Some(&buffer.proxy), 0, 0);
        surface.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
        surface.commit();
        state.wallpapers[idx].frame = Some(frame);
        state.wallpapers[idx].buffer = Some(buffer);
        state.wallpapers[idx].released = false;
        state.wallpapers[idx].dirty = false;
    }

    // The panel follows its trigger module on whichever bar rendered it.
    // (The panel surface is rebound to the trigger module's output on open.)
    let trigger = trigger_x(state);
    if state.panel.panel_open && trigger.is_none() && state.panel.popup_module.is_some() {
        // Only close when no bar has the trigger anymore.
        close_panel(state);
    }
    if state.panel.panel_trigger_x != trigger {
        state.panel.panel_trigger_x = trigger;
        update_panel_margin(state);
        if state.panel.panel_open {
            resize_panel(state);
        }
    }

    let plan = frame_plan(
        false,
        true,
        true,
        state.panel.panel_dirty,
        state.panel.panel_buffer.is_some() && state.panel.panel_surface.is_some(),
        state.panel.panel_configured,
        state.panel.panel_released,
    );

    let panel_scale = state.panel_scale();

    // Control-center rows reflect live state; refresh (and resize
    // if the longest row changed) before drawing.
    if matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(crate::config::PopupSource::Control)
    ) {
        let rows = crate::panel::control_rows(state);
        if rows != state.control_rows {
            state.control_rows = rows;
            resize_panel(state);
        }
    }
    // Dashboard rows embed live sections (clock/calendar/media/system);
    // rebuild like the control center when they change.
    if matches!(
        state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
        Some(crate::config::PopupSource::Dashboard)
    ) {
        let (rows, start) = crate::panel::build_dashboard_rows(state);
        if rows != state.dashboard_rows {
            state.dashboard_rows = rows;
            state.dashboard_control_start = start;
            resize_panel(state);
        }
    }

    // Re-check `panel_configured`: drawing the bar above can resize the panel,
    // which invalidates its configure and must defer this frame.
    if plan.draw_panel
        && state.panel.panel_configured
        && let Some(surface) = state.panel.panel_surface.clone()
        && let Some(mut buffer) = state.panel.panel_buffer.take()
    {
        // Draw at zero progress too: `draw_panel` clears the buffer first, so a
        // closed panel leaves a fully transparent frame attached. A closed
        // panel also takes no input, so it cannot swallow clicks.
        let input_region = if state.panel.panel_progress > 0.0 {
            None
        } else {
            state.panel.panel_input_region.as_ref()
        };
        surface.set_input_region(input_region);

        // Launcher app-icon thumbnails are resolved before the
        // panel/rows borrows below are taken (resolution needs
        // `&mut state` for the icon cache).
        let is_launcher = matches!(
            state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
            Some(PopupSource::Launcher)
        );
        let launcher_thumbs = if is_launcher {
            let (px, tint) = {
                let p = state
                    .config
                    .popup_panel(&state.panel.popup_name)
                    .unwrap_or(&state.config.panel);
                let lh = state.config.font.style(None).line_height
                    * panel_scale
                    * p.font_factor(state.config.font.size);
                ((lh.ceil() as u32).clamp(1, 256), p.item_color)
            };
            crate::launcher::row_thumbs(state, px, tint)
        } else {
            Vec::new()
        };

        // Built-in OSD popups inherit the [panel] title ("BLUETOOTH
        // DEVICES" by default) unless the user defined their own;
        // retitle those clones for display.
        let osd_title = match state.panel.popup_name.as_str() {
            "volume" => Some(state.config.panel.volume_title.clone()),
            "brightness" => Some(state.config.panel.brightness_title.clone()),
            _ => None,
        };
        let user_defined_osd = state
            .config
            .popups
            .iter()
            .any(|p| p.name == state.panel.popup_name);
        let osd_panel = match (osd_title, user_defined_osd) {
            (Some(title), false) => {
                let mut p = state.config.panel.clone();
                p.title = title.to_string();
                Some(p)
            }
            _ => None,
        };
        // Tray menus have no meaningful legacy-panel title; hide it.
        let tray_panel = (state.panel.popup_name == "__tray_menu").then(|| {
            let mut p = state.config.panel.clone();
            p.title = String::new();
            p
        });
        let (panel, rows): (&crate::config::PanelConfig, &[String]) =
            match state.config.popup(&state.panel.popup_name) {
                Some((panel, PopupSource::Exec(_))) => (panel, &state.panel.popup_lines),
                Some((panel, PopupSource::Static(lines))) => (panel, lines),
                Some((panel, PopupSource::Bluetooth)) => (panel, &state.bluetooth_devices),
                Some((panel, PopupSource::Notifications)) => (panel, &state.notif_rows),
                Some((panel, PopupSource::Media)) => (panel, &state.media_rows),
                Some((panel, PopupSource::Volume)) => (panel, &state.volume_rows),
                Some((panel, PopupSource::Brightness)) => (panel, &state.brightness_rows),
                Some((panel, PopupSource::Calendar)) => (panel, &state.calendar_rows),
                Some((panel, PopupSource::Control)) => (panel, &state.control_rows),
                Some((panel, PopupSource::Launcher)) => (panel, &state.launcher.rows),
                Some((panel, PopupSource::Clipboard)) => (panel, &state.clipboard.rows),
                Some((panel, PopupSource::Wallpaper)) => (panel, &state.wallpaper_menu.rows),
                Some((panel, PopupSource::Network)) => (panel, &state.network_rows),
                Some((panel, PopupSource::Dashboard)) => (panel, &state.dashboard_rows),
                None if state.panel.popup_name == "__tray_menu" => {
                    (&state.config.panel, &state.tray_menu_rows)
                }
                None => (&state.config.panel, [].as_slice()),
            };
        // The wallpaper chooser shows its search query in the title.
        let wallpaper_panel = (matches!(
            state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
            Some(PopupSource::Wallpaper)
        ) && !state.wallpaper_menu.query.is_empty())
        .then(|| {
            let mut p = panel.clone();
            if p.title.is_empty() {
                p.title = state.wallpaper_menu.query.clone();
            } else {
                p.title = format!("{}: {}", p.title, state.wallpaper_menu.query);
            }
            p
        });
        // The dashboard is always fullscreen and shows every row.
        let dashboard_panel = (matches!(
            state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
            Some(PopupSource::Dashboard)
        ))
        .then(|| {
            let mut p = panel.clone();
            p.fullscreen = true;
            p.max_rows = state.dashboard_rows.len().max(1);
            if state.config.popup_spec(&state.panel.popup_name).is_none() {
                p.title = "Dashboard".to_string();
            }
            p
        });
        let panel = osd_panel
            .as_ref()
            .or(tray_panel.as_ref())
            .or(wallpaper_panel.as_ref())
            .or(dashboard_panel.as_ref())
            .unwrap_or(panel);

        let is_wallpaper = matches!(
            state.config.popup(&state.panel.popup_name).map(|(_, s)| s),
            Some(PopupSource::Wallpaper)
        );
        let view_thumbs = if is_wallpaper {
            state.wallpaper_menu.view_thumbs()
        } else if is_launcher {
            launcher_thumbs
        } else {
            Vec::new()
        };
        let thumbs = (is_wallpaper || is_launcher).then_some(view_thumbs.as_slice());
        let present_colors: Vec<&'static str> = if is_wallpaper {
            state.wallpaper_menu.present_colors()
        } else {
            Vec::new()
        };
        let swatch_colors = is_wallpaper.then_some(present_colors.as_slice());
        let color_filter = if is_wallpaper {
            state.wallpaper_menu.color_filter
        } else {
            None
        };
        let eased_progress = crate::panel::ease_progress(state.panel.panel_progress, &panel.easing);
        draw_panel(
            buffer.mapping.bytes_mut(),
            buffer.width,
            buffer.height,
            &mut state.text,
            eased_progress,
            &state.config,
            panel,
            rows,
            panel_scale,
            state.panel.selected_row,
            thumbs,
            is_wallpaper,
            state.panel.scroll_offset,
            color_filter,
            swatch_colors,
        );

        surface.set_buffer_scale(panel_scale.round() as i32);
        surface.attach(Some(&buffer.proxy), 0, 0);
        surface.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
        surface.commit();
        state.panel.panel_buffer = Some(buffer);
        state.panel.panel_released = false;
        state.panel.panel_dirty = false;
    }

    // Transient toast/OSD surface: independent of the panel above, so
    // it draws even while a popup is open (and vice versa).
    if state.transient.dirty
        && state.transient.configured
        && state.transient.released
        && state.transient.panel.is_some()
        && let Some(surface) = state.transient.surface.clone()
        && let Some(mut buffer) = state.transient.buffer.take()
    {
        let panel = state.transient.panel.clone().unwrap_or_default();
        let scale = state.transient_scale();
        draw_panel(
            buffer.mapping.bytes_mut(),
            buffer.width,
            buffer.height,
            &mut state.text,
            1.0,
            &state.config,
            &panel,
            &state.transient.rows,
            scale,
            0,
            None,
            false,
            0,
            None,
            None,
        );
        // Entrance fade: scale every premultiplied channel by the
        // eased progress (<= ~100k pixels for a few frames).
        let fade = crate::panel::transient_progress(state, std::time::Instant::now());
        if fade < 1.0 {
            for px in buffer.mapping.bytes_mut().as_chunks_mut::<4>().0 {
                for c in px.iter_mut() {
                    *c = (*c as f32 * fade).round() as u8;
                }
            }
        }
        surface.set_buffer_scale(scale.round() as i32);
        surface.attach(Some(&buffer.proxy), 0, 0);
        surface.damage_buffer(0, 0, buffer.width as i32, buffer.height as i32);
        surface.commit();
        state.transient.buffer = Some(buffer);
        state.transient.released = false;
        state.transient.dirty = false;
    }

    Ok(())
}

/// X of the popup trigger module on whichever bar rendered it.
pub(crate) fn trigger_x(state: &State) -> Option<u32> {
    state.bars.iter().find_map(|bar| {
        if state.bar_vertical(bar.id) {
            // Along-bar position is the box top on vertical bars.
            let by_module = state.panel.popup_module.and_then(|m| {
                bar.layout
                    .module_boxes
                    .iter()
                    .find(|(module, _, _, _, _)| *module == m)
                    .map(|(_, _, top, _, _)| *top)
            });
            return by_module.or_else(|| {
                (state.panel.popup_name == "bluetooth")
                    .then(|| bar.layout.bluetooth_trigger())
                    .flatten()
            });
        }
        bar.layout
            .module_left(state.panel.popup_module)
            .or_else(|| {
                (state.panel.popup_name == "bluetooth")
                    .then(|| bar.layout.bluetooth_trigger())
                    .flatten()
            })
    })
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
    use super::{frame_plan, normalize_layout};
    use crate::draw::BarLayout;

    #[test]
    fn hitboxes_normalize_by_full_scale() {
        // Logical box (10,20)-(110,220) rasterized at bar_scale 1.25 ×
        // supersample 2 = 2.5 must come back in logical pixels.
        let mut layout = BarLayout {
            module_boxes: vec![(3, 25, 50, 275, 550)],
            tray_boxes: vec![(3, 25, 275, 0)],
            bluetooth_boxes: vec![(25, 275)],
        };
        normalize_layout(&mut layout, 2.5);
        assert_eq!(layout.module_boxes, vec![(3, 10, 20, 110, 220)]);
        assert_eq!(layout.tray_boxes, vec![(3, 10, 110, 0)]);
        assert_eq!(layout.bluetooth_boxes, vec![(10, 110)]);

        // Scale 1.0 is a no-op.
        let mut layout = BarLayout {
            module_boxes: vec![(0, 1, 2, 3, 4)],
            ..Default::default()
        };
        normalize_layout(&mut layout, 1.0);
        assert_eq!(layout.module_boxes, vec![(0, 1, 2, 3, 4)]);
    }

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
