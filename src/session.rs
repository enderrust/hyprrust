//! Session-bus features: the notification server, MPRIS media
//! players, and the StatusNotifier tray host. Transport is in
//! `bus.rs`; BlueZ/NetworkManager live in `dbus.rs`.

use std::time::{Duration, Instant};

use crate::{
    dbus::{
        DbusMonitor, MediaPlayer, NotifEntry, SessionPending, TrayEntry, cap_device_label,
        parse_dict_message,
    },
    wire::{self, Basic, Call, Message, Reader},
};

impl DbusMonitor {
    pub(crate) fn emit_notif_closed(&mut self, id: u32, reason: u32) {
        let Some(bus) = self.session.as_mut() else {
            return;
        };
        let serial = bus.next_serial();
        let mut body = wire::body_u32(id);
        body.extend_from_slice(&wire::body_u32(reason));
        let signal = wire::encode_signal(
            serial,
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "NotificationClosed",
            "uu",
            &body,
        );
        let _ = bus.send(&signal);
    }

    pub(crate) fn handle_session_message(&mut self, message: &Message) -> bool {
        match message.kind {
            wire::METHOD_CALL => match (message.interface.as_deref(), message.member.as_deref()) {
                (Some("org.freedesktop.Notifications"), Some("Notify")) if self.notif_owned => {
                    self.handle_notify(message)
                }
                (Some("org.freedesktop.Notifications"), Some("CloseNotification"))
                    if self.notif_owned =>
                {
                    let mut reader = wire::Reader::new(&message.body, message.big_endian);
                    let Some(id) = reader.u32() else {
                        return false;
                    };
                    let reason = reader.u32().unwrap_or(3);
                    let before = self.notif_entries.len();
                    self.notif_entries.retain(|e| e.id != id);
                    if self.notif_entries.len() != before {
                        self.emit_notif_closed(id, reason);
                        true
                    } else {
                        false
                    }
                }
                (Some("org.freedesktop.Notifications"), Some("GetCapabilities")) => {
                    self.reply(
                        message,
                        "as",
                        wire::body_string_array(&[
                            "body",
                            "actions",
                            "icon-static",
                            "icon-themeable",
                        ]),
                    );
                    false
                }
                (Some("org.freedesktop.Notifications"), Some("GetServerInformation")) => {
                    self.reply(
                        message,
                        "ssssu",
                        wire::body_strings_u32(&["Hyprrust", "enderrust", "1.0", ""], 1),
                    );
                    false
                }
                _ => false,
            },
            wire::SIGNAL => match (message.interface.as_deref(), message.member.as_deref()) {
                (Some("org.freedesktop.DBus"), Some("NameOwnerChanged")) => {
                    self.handle_name_owner_changed(message)
                }
                (Some("org.freedesktop.DBus.Properties"), Some("PropertiesChanged"))
                    if message.path.as_deref() == Some("/org/mpris/MediaPlayer2") =>
                {
                    match message.sender.as_deref() {
                        Some(sender) => self.request_media_refresh(sender),
                        None => false,
                    }
                }
                (Some("org.freedesktop.DBus.Properties"), Some("PropertiesChanged"))
                    if message.path.as_deref() == Some("/org/kde/StatusNotifierItem") =>
                {
                    match message.sender.as_deref() {
                        Some(sender) => self.request_tray_refresh_for_service(sender),
                        None => false,
                    }
                }
                (Some("org.kde.StatusNotifierWatcher"), Some("StatusNotifierItemRegistered")) => {
                    let mut reader = wire::Reader::new(&message.body, message.big_endian);
                    match reader.string() {
                        Some(key) => self.register_tray_item(key),
                        None => false,
                    }
                }
                (Some("org.kde.StatusNotifierWatcher"), Some("StatusNotifierItemUnregistered")) => {
                    let mut reader = wire::Reader::new(&message.body, message.big_endian);
                    match reader.string() {
                        Some(key) => {
                            let before = self.tray_entries.len();
                            self.tray_entries.retain(|e| e.key != key);
                            self.tray_entries.len() != before
                        }
                        None => false,
                    }
                }
                _ => false,
            },
            wire::METHOD_RETURN | wire::ERROR => {
                let Some(serial) = message.reply_serial else {
                    return false;
                };
                match self.session_pending.remove(&serial) {
                    Some(SessionPending::MediaInfo(service)) => {
                        self.apply_media_reply(&service, message)
                    }
                    Some(SessionPending::TrayInfo(key)) => {
                        message.kind == wire::METHOD_RETURN && self.apply_tray_reply(&key, message)
                    }
                    None => false,
                }
            }
            _ => false,
        }
    }

    fn reply(&mut self, message: &Message, signature: &str, body: Vec<u8>) {
        let Some(bus) = self.session.as_mut() else {
            return;
        };
        let serial = bus.next_serial();
        let bytes = wire::encode_method_return(
            serial,
            message.serial,
            message.sender.as_deref().unwrap_or_default(),
            signature,
            &body,
        );
        let _ = bus.send(&bytes);
    }

    fn handle_notify(&mut self, message: &Message) -> bool {
        let mut reader = wire::Reader::new(&message.body, message.big_endian);
        let Some(parsed) = parse_notify(&mut reader) else {
            // Still answer so clients do not hang waiting on a dead name.
            let id = self.next_notif_id;
            self.reply(message, "u", wire::body_u32(id));
            return false;
        };
        let (app, replaces_id, summary, expire_ms) = parsed;

        if replaces_id != 0 && self.notif_entries.iter().any(|e| e.id == replaces_id) {
            if let Some(entry) = self.notif_entries.iter_mut().find(|e| e.id == replaces_id) {
                entry.app = app;
                entry.summary = summary;
                entry.expire_at = expire_after(expire_ms);
            }
            self.reply(message, "u", wire::body_u32(replaces_id));
            return true;
        }

        let id = self.next_notif_id;
        self.next_notif_id = self.next_notif_id.wrapping_add(1).max(1);
        self.notif_entries.push(NotifEntry {
            id,
            app,
            summary,
            expire_at: expire_after(expire_ms),
        });
        const MAX_ENTRIES: usize = 64;
        if self.notif_entries.len() > MAX_ENTRIES {
            self.notif_entries.remove(0);
        }
        self.reply(message, "u", wire::body_u32(id));
        true
    }

    fn handle_name_owner_changed(&mut self, message: &Message) -> bool {
        let mut reader = wire::Reader::new(&message.body, message.big_endian);
        let (Some(name), Some(_old), Some(new_owner)) =
            (reader.string(), reader.string(), reader.string())
        else {
            return false;
        };
        let name = name.to_owned();
        let gone = new_owner.is_empty();

        if let Some(player) = name.strip_prefix("org.mpris.MediaPlayer2.") {
            let _ = player;
            if gone {
                let before = self.media_players.len();
                self.media_players.retain(|p| p.service != name);
                return self.media_players.len() != before;
            }
            return self.request_media_refresh(&name);
        }

        if gone {
            let before = self.tray_entries.len();
            self.tray_entries.retain(|e| e.service != name);
            return self.tray_entries.len() != before;
        }
        false
    }

    fn request_media_refresh(&mut self, service: &str) -> bool {
        if !self.media_players.iter().any(|p| p.service == service) {
            self.media_players.push(MediaPlayer {
                service: service.to_owned(),
                info: crate::metrics::MediaInfo {
                    player: cap_device_label(
                        service
                            .strip_prefix("org.mpris.MediaPlayer2.")
                            .unwrap_or(service),
                    ),
                    ..Default::default()
                },
            });
        }
        let in_flight = self
            .session_pending
            .values()
            .any(|p| matches!(p, SessionPending::MediaInfo(s) if s == service));
        if in_flight {
            if !self.media_queued.iter().any(|s| s == service) {
                self.media_queued.push(service.to_owned());
            }
            return false;
        }
        let Some(bus) = self.session.as_mut() else {
            return false;
        };
        match bus.call(&Call {
            destination: service,
            path: "/org/mpris/MediaPlayer2",
            interface: "org.freedesktop.DBus.Properties",
            member: "GetAll",
            signature: "s",
            body: wire::body_string("org.mpris.MediaPlayer2.Player"),
        }) {
            Ok(serial) => {
                self.session_pending
                    .insert(serial, SessionPending::MediaInfo(service.to_owned()));
                false
            }
            Err(error) => {
                eprintln!("Hyprrust: media refresh failed: {error}");
                false
            }
        }
    }

    fn apply_media_reply(&mut self, service: &str, message: &Message) -> bool {
        // Re-queue a refresh requested while this call was in flight.
        if let Some(pos) = self.media_queued.iter().position(|s| s == service) {
            self.media_queued.remove(pos);
            self.request_media_refresh(service);
        }
        if message.kind != wire::METHOD_RETURN {
            return false;
        }
        let Some(dict) = parse_dict_message(message) else {
            return false;
        };
        let Some(player) = self.media_players.iter_mut().find(|p| p.service == service) else {
            return false;
        };
        let before = player.info.clone();
        for (key, value) in &dict {
            match (key.as_str(), value) {
                ("PlaybackStatus", Basic::Text(v)) => {
                    player.info.status = (*v).to_owned();
                }
                ("Metadata", _) => {
                    // Nested a{sa{sv}} arrives as Other via variant(); title is
                    // picked up by the dedicated metadata parse below if present.
                }
                _ => {}
            }
        }
        if let Some((title, artist)) = parse_metadata(&message.body, message.big_endian) {
            if !title.is_empty() {
                player.info.title = title;
            }
            if !artist.is_empty() {
                player.info.artist = artist;
            }
        }
        player.info.status = player.info.status.to_lowercase();
        player.info.title = cap_device_label(&player.info.title);
        player.info.artist = cap_device_label(&player.info.artist);
        player.info != before
    }

    fn register_tray_item(&mut self, key: &str) -> bool {
        if self.tray_entries.iter().any(|e| e.key == key) {
            return false;
        }
        let (service, path) = match key.split_once('/') {
            Some((svc, rest)) => (svc.to_owned(), format!("/{rest}")),
            None => (key.to_owned(), "/org/kde/StatusNotifierItem".to_owned()),
        };
        self.tray_entries.push(TrayEntry {
            key: key.to_owned(),
            service,
            path: String::new(),
            icon: None,
        });
        let entry = self.tray_entries.last_mut().expect("just pushed");
        entry.path = path;
        self.request_tray_refresh(key)
    }

    fn request_tray_refresh_for_service(&mut self, service: &str) -> bool {
        let key = self
            .tray_entries
            .iter()
            .find(|e| e.service == service)
            .map(|e| e.key.clone());
        match key {
            Some(key) => self.request_tray_refresh(&key),
            None => false,
        }
    }

    fn request_tray_refresh(&mut self, key: &str) -> bool {
        let Some(entry) = self.tray_entries.iter().find(|e| e.key == key) else {
            return false;
        };
        let (destination, path) = (entry.service.clone(), entry.path.clone());
        let Some(bus) = self.session.as_mut() else {
            return false;
        };
        match bus.call(&Call {
            destination: &destination,
            path: &path,
            interface: "org.freedesktop.DBus.Properties",
            member: "GetAll",
            signature: "s",
            body: wire::body_string("org.kde.StatusNotifierItem"),
        }) {
            Ok(serial) => {
                self.session_pending
                    .insert(serial, SessionPending::TrayInfo(key.to_owned()));
                false
            }
            Err(error) => {
                eprintln!("Hyprrust: tray refresh failed: {error}");
                false
            }
        }
    }

    fn apply_tray_reply(&mut self, key: &str, message: &Message) -> bool {
        let Some(dict) = parse_dict_message(message) else {
            return false;
        };
        let Some(entry) = self.tray_entries.iter_mut().find(|e| e.key == key) else {
            return false;
        };
        let before = entry.icon.clone();
        let mut title = String::new();
        for (k2, value) in &dict {
            match (k2.as_str(), value) {
                ("Title", Basic::Text(v)) => title = cap_device_label(v),
                ("Id", Basic::Text(v)) if title.is_empty() => {
                    title = cap_device_label(v);
                }
                ("IconPixmap", Basic::Pixmap(pixmaps)) => {
                    if let Some(icon) = pixmap_to_icon(&entry.service, &title, pixmaps) {
                        entry.icon = Some(icon);
                    }
                }
                _ => {}
            }
        }
        if let Some(icon) = entry.icon.as_mut() {
            icon.title.clone_from(&title);
        }
        entry.icon != before
    }

    /// Sends a player-control method to the preferred player.
    pub(crate) fn media_command(&mut self, command: &str) {
        let member = match command {
            "play" => "Play",
            "pause" => "Pause",
            "playpause" | "toggle" => "PlayPause",
            "stop" => "Stop",
            "next" => "Next",
            "previous" | "prev" => "Previous",
            _ => return,
        };
        let Some(service) = self.preferred_player().map(|p| p.service.clone()) else {
            return;
        };
        let Some(bus) = self.session.as_mut() else {
            return;
        };
        let _ = bus.call(&Call {
            destination: &service,
            path: "/org/mpris/MediaPlayer2",
            interface: "org.mpris.MediaPlayer2.Player",
            member,
            signature: "",
            body: Vec::new(),
        });
    }

    pub(crate) fn preferred_player(&self) -> Option<&MediaPlayer> {
        self.media_players
            .iter()
            .find(|p| p.info.status == "playing")
            .or_else(|| self.media_players.first())
    }

    pub(crate) fn tray_activate(&mut self, index: usize, x: i32, y: i32) {
        let Some(entry) = self
            .tray_entries
            .iter()
            .filter(|e| e.icon.is_some())
            .nth(index)
        else {
            return;
        };
        let (dest, path) = (entry.service.clone(), entry.path.clone());
        let Some(bus) = self.session.as_mut() else {
            return;
        };
        let _ = bus.call(&Call {
            destination: &dest,
            path: &path,
            interface: "org.kde.StatusNotifierItem",
            member: "Activate",
            signature: "ii",
            body: wire::body_two_i32(x, y),
        });
    }

    pub(crate) fn tray_scroll(&mut self, index: usize, delta: i32, orientation: &str) {
        let Some(entry) = self
            .tray_entries
            .iter()
            .filter(|e| e.icon.is_some())
            .nth(index)
        else {
            return;
        };
        let (dest, path) = (entry.service.clone(), entry.path.clone());
        let Some(bus) = self.session.as_mut() else {
            return;
        };
        let _ = bus.call(&Call {
            destination: &dest,
            path: &path,
            interface: "org.kde.StatusNotifierItem",
            member: "Scroll",
            signature: "is",
            body: wire::body_i32_string(delta, orientation),
        });
    }
}

fn expire_after(expire_ms: i32) -> Option<Instant> {
    if expire_ms > 0 {
        Some(Instant::now() + Duration::from_millis(expire_ms as u64))
    } else {
        None
    }
}

/// Parses a `Notify` body (`susssasa{sv}i`):
/// (app, replaces_id, summary, expire_timeout_ms).
fn parse_notify(reader: &mut Reader<'_>) -> Option<(String, u32, String, i32)> {
    let app = cap_device_label(reader.string()?);
    let replaces_id = reader.u32()?;
    let _icon = reader.string()?;
    let summary = cap_device_label(reader.string()?);
    let _body = reader.string()?;
    let _actions = reader.array_strings()?;
    let _hints = reader.dict()?;
    let expire = reader.i32()?;
    Some((app, replaces_id, summary, expire))
}

/// Extracts `xesam:title`/`xesam:artist` from an MPRIS GetAll reply. The
/// outer `a{sv}` reader surfaces `Metadata` as `Other` (its value is a
/// nested `a{sa{sv}}`), so walk the dictionary manually and parse that one
/// entry with a nested dictionary read.
fn parse_metadata(body: &[u8], big_endian: bool) -> Option<(String, String)> {
    let mut reader = wire::Reader::new(body, big_endian);
    reader.align(8)?;
    let len = reader.u32()? as usize;
    let end = reader.pos().checked_add(len)?;
    let mut title = String::new();
    let mut artist = String::new();
    while reader.pos() < end {
        reader.align(8)?;
        let key = reader.string()?.to_owned();
        if key == "Metadata" {
            let inner = reader.dict()?;
            for (k, v) in &inner {
                match (k.as_str(), v) {
                    ("xesam:title", Basic::Texts(texts)) => {
                        title = texts.first().copied().unwrap_or_default().to_owned();
                    }
                    ("xesam:artist", Basic::Texts(texts)) => {
                        artist = texts.first().copied().unwrap_or_default().to_owned();
                    }
                    _ => {}
                }
            }
        } else {
            let _ = reader.variant()?;
        }
    }
    Some((title, artist))
}

fn pixmap_to_icon(
    service: &str,
    title: &str,
    pixmaps: &[(u32, u32, &[u8])],
) -> Option<crate::metrics::TrayIcon> {
    let (width, height, data) = pixmaps
        .iter()
        .max_by_key(|(w, h, _)| (*w as u64) * (*h as u64))?;
    let mut rgba = Vec::with_capacity(data.len());
    for px in data.as_chunks::<4>().0 {
        rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
    }
    Some(crate::metrics::TrayIcon {
        service: service.to_owned(),
        title: title.to_owned(),
        width: *width,
        height: *height,
        rgba: std::rc::Rc::new(rgba),
    })
}
