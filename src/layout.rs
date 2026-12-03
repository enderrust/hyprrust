//! Fixed bar and panel layout constants.

use crate::text::LINE_HEIGHT;

/// Width of the centered bar in surface-local pixels.
///
/// Wide enough for the workspace/window label, centered clock, system metrics,
/// Bluetooth status, and notification count at the 12-pixel glyph advance.
pub const BAR_WIDTH: u32 = 1000;
/// Visible bar height, also used as the reserved top exclusive zone.
pub const BAR_HEIGHT: u32 = 32;
/// Gap between the top screen edge and the floating pill bar.
pub const BAR_MARGIN_TOP: u32 = 6;
/// Corner radius of the pill bar.
pub const BAR_RADIUS: u32 = BAR_HEIGHT / 2;
/// Panel text starts at this x offset.
pub const PANEL_TEXT_X: u32 = 12;
/// Bar text left inset and the maximum measured workspace label width.
pub const BAR_TEXT_X: u32 = 12;
pub const BAR_LABEL_MAX_WIDTH: u32 = 276;
/// First separator after the workspace label.
pub const BAR_LEFT_SEPARATOR_X: u32 = 300;
/// Separator vertical inset and height inside the 32px bar.
pub const BAR_SEPARATOR_Y: u32 = 6;
pub const BAR_SEPARATOR_HEIGHT: u32 = 20;
/// Panel padding: 12px left/right, 8px top/bottom.
pub const PANEL_PAD_X: u32 = 24;
pub const PANEL_PAD_Y: u32 = 8;
/// Panel width kept at least this wide so short content does not look cramped.
pub const PANEL_MIN_WIDTH: u32 = 228;
/// Longest measure allowed for a device label before truncation.
pub const PANEL_MAX_TEXT_WIDTH: u32 = 336;
/// Panel rows: title at y=6, list starts below the title line, max 4.
pub const PANEL_TITLE_Y: u32 = 6;
pub const PANEL_LIST_Y: u32 = PANEL_TITLE_Y + LINE_HEIGHT as u32 + 4;
pub const PANEL_ROW_HEIGHT: u32 = LINE_HEIGHT as u32 + 2;
pub const PANEL_MAX_DEVICES: usize = 4;
/// Horizontal position of `BT ON`/`BT OFF` and its click target.
pub const BT_TEXT_X: u32 = 560;
pub const BT_HIT_LEFT: u32 = 548;
pub const BT_HIT_RIGHT: u32 = 640;
/// Horizontal position of the notification counter.
pub const NOTIFICATION_TEXT_X: u32 = 640;
/// Linux input event code for the left mouse button.
pub const BTN_LEFT: u32 = 0x110;
/// Layer-shell namespace. Compositors use this to identify the surface.
pub const APP_ID: &str = "hyprrust-p3-prototype";
