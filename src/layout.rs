//! Protocol constants that are not visual configuration.

/// Linux input event codes for the three main mouse buttons.
pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;
/// Layer-shell namespace. Compositors use this to identify the surface.
pub const APP_ID: &str = "hyprrust";
