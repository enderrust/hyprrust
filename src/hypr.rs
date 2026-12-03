//! Hyprland IPC: workspace and focused-window title.

use std::{
    io::{Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::PathBuf,
    time::Duration,
};

use crate::render::clean_label;

/// Reads one JSON command from the Hyprland IPC socket.
///
/// Hyprland exposes `.socket.sock` at
/// `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/`. A fresh connection is
/// used per query because the socket has no response delimiter. This avoids
/// spawning `hyprctl` every second. Returns `None` outside Hyprland.
pub(crate) fn hypr_json(query: &str) -> Option<String> {
    let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok()?;
    let runtime = std::env::var("XDG_RUNTIME_DIR").ok()?;
    let path = PathBuf::from(runtime)
        .join("hypr")
        .join(signature)
        .join(".socket.sock");

    let mut stream = UnixStream::connect(path).ok()?;
    // Keep a stalled compositor from freezing the bar's event loop.
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .ok()?;
    stream.write_all(query.as_bytes()).ok()?;
    stream.shutdown(Shutdown::Write).ok()?;

    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    Some(response)
}

/// Extracts one string value from a Hyprland JSON response.
///
/// This is a targeted lookup, not a general JSON parser: it finds
/// `"key": "` and reads until the next unescaped quote. That is enough for
/// `name`, `title`, and `class`, and avoids a JSON dependency.
pub(crate) fn json_string<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\": \"");
    let start = json.find(&needle)? + needle.len();
    let bytes = json.as_bytes();
    let mut index = start;

    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return json.get(start..index),
            _ => index += 1,
        }
    }

    None
}

/// Builds the left-hand workspace and focused-window label.
///
/// Example: `WS 3 GEOMETRY DASH`. If no window is focused, only the workspace
/// is shown. Outside Hyprland the workspace is `?`. The text is uppercased,
/// stripped to drawable characters, and limited to 23 characters so it fits
/// the left region of the fixed-width bar.
pub(crate) fn workspace_status() -> String {
    let workspace = hypr_json("j/activeworkspace")
        .and_then(|json| json_string(&json, "name").map(str::to_string))
        .unwrap_or_else(|| "?".to_string());

    let window = hypr_json("j/activewindow").and_then(|json| {
        let title = json_string(&json, "title").unwrap_or_default();
        let class = json_string(&json, "class").unwrap_or_default();

        if !title.is_empty() {
            Some(title.to_string())
        } else if !class.is_empty() {
            Some(class.to_string())
        } else {
            None
        }
    });

    let label = match window {
        Some(title) => format!("WS {workspace} {}", clean_label(&title, 18)),
        None => format!("WS {workspace}"),
    };

    label.chars().take(23).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_string_handles_keys_and_escaped_quotes() {
        let sample = r#"{
            "name": "3",
            "title": "A \"quoted\" title",
            "class": "steam_app_322170"
        }"#;

        assert_eq!(json_string(sample, "name"), Some("3"));
        assert_eq!(json_string(sample, "title"), Some(r#"A \"quoted\" title"#));
        assert_eq!(json_string(sample, "missing"), None);
    }
}
