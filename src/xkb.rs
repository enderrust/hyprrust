//! Minimal libxkbcommon FFI: turns the compositor-sent keymap plus
//! evdev key events into layout-correct text for launcher typing.
//! Falls back to the hardcoded US table in `launcher::key_char` when
//! no keymap is available.
//!

use std::{
    ffi::CString,
    os::{
        fd::AsRawFd,
        raw::{c_char, c_void},
    },
};

const XKB_KEYMAP_FORMAT_TEXT_V1: u32 = 1;
const XKB_KEY_UP: u32 = 0;
const XKB_KEY_DOWN: u32 = 1;

#[link(name = "xkbcommon")]
unsafe extern "C" {
    fn xkb_context_new(flags: u32) -> *mut c_void;
    fn xkb_keymap_new_from_string(
        context: *mut c_void,
        str: *const c_char,
        format: u32,
        flags: u32,
    ) -> *mut c_void;
    fn xkb_state_new(keymap: *mut c_void) -> *mut c_void;
    fn xkb_state_update_key(state: *mut c_void, keycode: u32, direction: u32) -> u32;
    fn xkb_state_update_mask(
        state: *mut c_void,
        depressed_mods: u32,
        latched_mods: u32,
        locked_mods: u32,
        depressed_group: u32,
        latched_group: u32,
        locked_group: u32,
    ) -> u32;
    fn xkb_state_key_get_utf8(
        state: *mut c_void,
        keycode: u32,
        buffer: *mut c_char,
        size: usize,
    ) -> i32;
    fn xkb_state_key_get_one_sym(state: *mut c_void, keycode: u32) -> u32;
    fn xkb_state_unref(state: *mut c_void);
    fn xkb_keymap_unref(keymap: *mut c_void);
    fn xkb_context_unref(context: *mut c_void);
}

/// Live xkb state; owns its state, keymap and context and releases
/// them on drop (single-threaded use).
pub(crate) struct Xkb {
    state: usize,
    keymap: usize,
    context: usize,
}

impl Drop for Xkb {
    fn drop(&mut self) {
        // SAFETY: the three pointers are the ones created in
        // from_keymap_text (non-null, uniquely owned by this value).
        unsafe {
            xkb_state_unref(self.state as *mut c_void);
            xkb_keymap_unref(self.keymap as *mut c_void);
            xkb_context_unref(self.context as *mut c_void);
        }
    }
}

impl Xkb {
    /// Compiles a keymap from its text form (the wl_keyboard keymap fd).
    pub(crate) fn from_keymap_text(text: &str) -> Option<Self> {
        // Compositor fds may be NUL-padded past the keymap text.
        let text = text.split('\0').next().unwrap_or(text);
        let ctext = CString::new(text).ok()?;
        // SAFETY: NULL-checked at each step; the pointers are owned by
        // the returned value (Drop unrefs all three).
        unsafe {
            let context = xkb_context_new(0);
            if context.is_null() {
                return None;
            }
            let keymap =
                xkb_keymap_new_from_string(context, ctext.as_ptr(), XKB_KEYMAP_FORMAT_TEXT_V1, 0);
            if keymap.is_null() {
                xkb_context_unref(context);
                return None;
            }
            let state = xkb_state_new(keymap);
            if state.is_null() {
                xkb_keymap_unref(keymap);
                xkb_context_unref(context);
                return None;
            }
            Some(Self {
                state: state as usize,
                keymap: keymap as usize,
                context: context as usize,
            })
        }
    }

    /// Applies a wl_keyboard modifiers event.
    pub(crate) fn update_mask(
        &mut self,
        depressed_mods: u32,
        latched_mods: u32,
        locked_mods: u32,
        depressed_group: u32,
        latched_group: u32,
        locked_group: u32,
    ) {
        unsafe {
            xkb_state_update_mask(
                self.state as *mut c_void,
                depressed_mods,
                latched_mods,
                locked_mods,
                depressed_group,
                latched_group,
                locked_group,
            );
        }
    }

    /// Feeds one evdev key event; on press returns the text it
    /// produces under the current layout/modifiers (may be empty for
    /// modifiers, dead keys, or special keys).
    pub(crate) fn key_text(&mut self, evdev: u32, pressed: bool) -> Option<String> {
        // SAFETY: state pointer from from_keymap_text, never freed.
        unsafe {
            let state = self.state as *mut c_void;
            // xkb keycodes are evdev+8 (the only place +8 applies).
            xkb_state_update_key(
                state,
                evdev + 8,
                if pressed { XKB_KEY_DOWN } else { XKB_KEY_UP },
            );
            if !pressed {
                return None;
            }
            let mut buf = [0 as c_char; 32];
            let n = xkb_state_key_get_utf8(state, evdev + 8, buf.as_mut_ptr(), buf.len());
            if n <= 0 {
                return None;
            }
            let bytes: Vec<u8> = buf[..n as usize].iter().map(|c| *c as u8).collect();
            String::from_utf8(bytes).ok()
        }
    }

    /// Keysym produced by `evdev` under the current state (after
    /// `key_text` updated it), e.g. `0xff1b` for Escape or `0x6b` for
    /// `k`. Used to recognize special keys independently of the raw
    /// evdev code, which virtual keyboards and remapped layouts do
    /// not keep stable.
    pub(crate) fn key_sym(&self, evdev: u32) -> u32 {
        // SAFETY: state pointer from from_keymap_text, never freed.
        unsafe { xkb_state_key_get_one_sym(self.state as *mut c_void, evdev + 8) }
    }
}

/// Reads a keymap fd (memfd from the compositor) fully from offset 0.
pub(crate) fn read_keymap(fd: &std::os::fd::OwnedFd, size: u32) -> Option<String> {
    if size == 0 || size > 1_000_000 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let mut offset = 0usize;
    while offset < buf.len() {
        // SAFETY: fd valid for the event's lifetime; buf sized exactly.
        let n = unsafe {
            libc::pread(
                fd.as_raw_fd(),
                buf[offset..].as_mut_ptr() as *mut c_void,
                buf.len() - offset,
                offset as i64,
            )
        };
        if n <= 0 {
            return None;
        }
        offset += n as usize;
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8(buf[..end].to_vec()).ok()
}

/// One typed character from xkb text, case preserved (passwords).
/// `None` for empty, multi-char, or control output.
pub(crate) fn text_char_raw(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let c = chars.next()?;
    if chars.next().is_some() || c.is_control() {
        return None;
    }
    Some(c)
}

/// One typed character from xkb text, lowercased for matching.
/// `None` for empty, multi-char, or control output.
pub(crate) fn text_char(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let c = chars.next()?;
    if chars.next().is_some() || c.is_control() {
        return None;
    }
    Some(c.to_lowercase().next().unwrap_or(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_keymap_handles_sizes_and_truncation() {
        use std::io::Write;
        use std::os::fd::{FromRawFd, IntoRawFd};

        fn memfd_with(bytes: &[u8]) -> std::os::fd::OwnedFd {
            let fd = unsafe { libc::memfd_create(c"hyprrust-xkb-test".as_ptr(), 0) };
            assert!(fd >= 0);
            let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
            file.write_all(bytes).unwrap();
            let _ = file.into_raw_fd();
            unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }
        }

        // Exact fit and NUL padding trimmed.
        let fd = memfd_with(b"xkb_keymap {}\0\0\0");
        assert_eq!(read_keymap(&fd, 16).as_deref(), Some("xkb_keymap {}"));
        // Zero and oversized requests rejected.
        let fd = memfd_with(b"x");
        assert_eq!(read_keymap(&fd, 0), None);
        assert_eq!(read_keymap(&fd, 2_000_000), None);
        // Truncated fd (size beyond data) fails rather than fabricating.
        let fd = memfd_with(b"abc");
        assert_eq!(read_keymap(&fd, 10), None);
    }

    #[test]
    fn minimal_keymap_types_evict_char() {
        // Self-contained keymap (no includes): evdev 30 ('a' key) -> "a".
        let text = "xkb_keymap {\n\
            xkb_keycodes { minimum = 8; maximum = 255; <AC01> = 38; };\n\
            xkb_symbols { key <AC01> { [a] }; };\n\
            };\n";
        let mut xkb = Xkb::from_keymap_text(text).expect("minimal keymap compiles");
        assert_eq!(xkb.key_text(30, true).as_deref(), Some("a"));
        xkb.key_text(30, false);
        assert_eq!(xkb.key_text(31, true), None);
    }

    #[test]
    fn text_char_raw_preserves_case() {
        assert_eq!(text_char_raw("A"), Some('A'));
        assert_eq!(text_char_raw("a"), Some('a'));
        assert_eq!(text_char_raw("!"), Some('!'));
        assert_eq!(text_char_raw("ab"), None);
        assert_eq!(text_char_raw(""), None);
        assert_eq!(text_char_raw("\u{7f}"), None);
    }

    #[test]
    fn text_char_takes_single_lowercased_char() {
        assert_eq!(text_char("a"), Some('a'));
        assert_eq!(text_char("A"), Some('a'));
        assert_eq!(text_char("@"), Some('@'));
        assert_eq!(text_char("ß"), Some('ß'));
        assert_eq!(text_char(""), None);
        assert_eq!(text_char("ab"), None);
        assert_eq!(text_char("\u{7f}"), None);
    }
}
