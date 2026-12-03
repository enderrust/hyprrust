//! Layout constants for the bar and its Bluetooth panel.

/// Width of the centered bar in surface-local pixels.
///
/// Wide enough for the workspace/window label, centered clock, system metrics,
/// Bluetooth status, and notification count at the 12-pixel glyph advance.
pub(crate) const BAR_WIDTH: u32 = 1000;
/// Visible bar height, also used as the reserved top exclusive zone.
pub(crate) const BAR_HEIGHT: u32 = 32;
/// Gap between the top screen edge and the floating pill bar.
pub(crate) const BAR_MARGIN_TOP: u32 = 6;
/// Corner radius of the pill bar.
pub(crate) const BAR_RADIUS: u32 = BAR_HEIGHT / 2;
/// Panel text starts at this x offset and uses a 12-pixel glyph advance.
pub(crate) const PANEL_TEXT_X: u32 = 12;
pub(crate) const PANEL_CHAR_WIDTH: u32 = 12;
/// Panel padding: 12px left/right, 8px top/bottom.
pub(crate) const PANEL_PAD_X: u32 = 24;
pub(crate) const PANEL_PAD_Y: u32 = 8;
/// Panel rows: title at y=8, list starts at y=32, 20px per device, max 4.
pub(crate) const PANEL_TITLE_Y: u32 = 8;
pub(crate) const PANEL_LIST_Y: u32 = 32;
pub(crate) const PANEL_ROW_HEIGHT: u32 = 20;
pub(crate) const PANEL_MAX_DEVICES: usize = 4;
pub(crate) const PANEL_MAX_CHARS: usize = 28;
/// Horizontal position of `BT ON`/`BT OFF` and its click target.
pub(crate) const BT_TEXT_X: u32 = 560;
pub(crate) const BT_HIT_LEFT: u32 = 548;
pub(crate) const BT_HIT_RIGHT: u32 = 640;
/// Horizontal position of the notification counter.
pub(crate) const NOTIFICATION_TEXT_X: u32 = 640;
/// Linux input event code for the left mouse button.
pub(crate) const BTN_LEFT: u32 = 0x110;
/// Layer-shell namespace. Compositors use this to identify the surface.
pub(crate) const APP_ID: &str = "hyprrust";
