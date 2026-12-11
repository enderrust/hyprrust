//! Session-bus features: the notification server, MPRIS media
//! players, and the StatusNotifier tray host. Transport is in
//! `bus.rs`; BlueZ/NetworkManager live in `dbus.rs`.

use std::time::{Duration, Instant};

use crate::{
    bus::HANDSHAKE_TIMEOUT,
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
                    // CloseNotification returns nothing, but the call
                    // still needs its (empty) method reply.
                    self.reply(message, "", Vec::new());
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
                (Some("org.kde.StatusNotifierWatcher"), Some("RegisterStatusNotifierItem"))
                    if self.watcher_owned =>
                {
                    self.handle_watcher_register_item(message)
                }
                (Some("org.kde.StatusNotifierWatcher"), Some("RegisterStatusNotifierHost"))
                    if self.watcher_owned =>
                {
                    self.tray_host_registered = true;
                    self.reply(message, "", Vec::new());
                    self.emit_watcher_signal("StatusNotifierHostRegistered", "", &[]);
                    false
                }
                (Some("org.freedesktop.DBus.Properties"), Some("Get")) if self.watcher_owned => {
                    self.handle_watcher_get(message)
                }
                (Some("org.freedesktop.DBus.Properties"), Some("GetAll")) if self.watcher_owned => {
                    self.handle_watcher_getall(message)
                }
                (Some("org.freedesktop.Notifications"), Some("GetServerInformation")) => {
                    // (ssss): spec_version is a STRING in the current
                    // spec; libnotify rejects a (ssssu) reply outright.
                    self.reply(
                        message,
                        "ssss",
                        wire::body_string_array(&["Hyprrust", "enderrust", "1.0", "1.2"]),
                    );
                    false
                }
                _ => false,
            },
            wire::SIGNAL => match (message.interface.as_deref(), message.member.as_deref()) {
                (Some("org.freedesktop.DBus"), Some("NameAcquired")) => {
                    // A queued RequestName was granted (previous owner
                    // exited): claim server roles we queued for.
                    let mut reader = wire::Reader::new(&message.body, message.big_endian);
                    match reader.string() {
                        Some(name) => {
                            let name = name.to_owned();
                            self.claim_name(&name)
                        }
                        None => false,
                    }
                }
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
                match self.session_pending.remove(&serial).map(|(p, _)| p) {
                    Some(SessionPending::MediaInfo(service)) => {
                        self.apply_media_reply(&service, message)
                    }
                    Some(SessionPending::TrayInfo(key)) => {
                        let applied = message.kind == wire::METHOD_RETURN
                            && self.apply_tray_reply(&key, message);
                        // Drain a coalesced re-refresh queued during flight.
                        if let Some(pos) = self.tray_queued.iter().position(|k| k == &key) {
                            self.tray_queued.remove(pos);
                            self.request_tray_refresh(&key);
                        }
                        applied
                    }
                    Some(SessionPending::TrayMenu(key, parent)) => {
                        message.kind == wire::METHOD_RETURN
                            && self.apply_tray_menu_reply(&key, parent, message)
                    }
                    Some(SessionPending::TrayActivate(key, x, y)) => {
                        // No Activate method (e.g. Steam's ayatana item):
                        // fall back to SecondaryActivate.
                        if message.kind == wire::ERROR {
                            let target = self
                                .tray_entries
                                .iter()
                                .find(|e| e.key == key)
                                .map(|e| (e.service.clone(), e.path.clone()));
                            if let Some((dest, path)) = target
                                && let Some(bus) = self.session.as_mut()
                            {
                                let _ = bus.call(&Call {
                                    destination: &dest,
                                    path: &path,
                                    interface: "org.kde.StatusNotifierItem",
                                    member: "SecondaryActivate",
                                    signature: "ii",
                                    body: wire::body_two_i32(x, y),
                                });
                            }
                        }
                        false
                    }
                    Some(SessionPending::TrayList) => {
                        if message.kind != wire::METHOD_RETURN {
                            false
                        } else {
                            let mut reader = wire::Reader::new(&message.body, message.big_endian);
                            match reader.variant() {
                                Some(wire::Basic::Texts(keys)) => {
                                    let keys: Vec<String> =
                                        keys.iter().map(|k| k.to_string()).collect();
                                    let mut changed = false;
                                    for key in &keys {
                                        changed |= self.register_tray_item(key);
                                    }
                                    changed
                                }
                                _ => false,
                            }
                        }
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
        let (app, replaces_id, summary, body, expire_ms, actions) = parsed;

        if replaces_id != 0 && self.notif_entries.iter().any(|e| e.id == replaces_id) {
            if let Some(entry) = self.notif_entries.iter_mut().find(|e| e.id == replaces_id) {
                entry.app = app;
                entry.summary = summary;
                entry.body = body;
                entry.actions = actions.clone();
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
            body,
            expire_at: expire_after(expire_ms),
            actions,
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

        // Belt and braces for the queued-name grant: if the new owner
        // is this connection, claim the role even without NameAcquired.
        let ours = self.session.as_ref().map(|bus| bus.unique_name.as_str()) == Some(new_owner);
        if ours && self.claim_name(&name) {
            return true;
        }

        if let Some(player) = name.strip_prefix("org.mpris.MediaPlayer2.") {
            let _ = player;
            if gone {
                let before = self.media_players.len();
                self.media_players.retain(|p| p.service != name);
                return self.media_players.len() != before;
            }
            return self.request_media_refresh(&name);
        }

        // Losing the watcher name invalidates every registered item:
        // tell hosts, then drop the entries and our flags.
        if gone && name == "org.kde.StatusNotifierWatcher" && self.watcher_owned {
            let removed: Vec<String> = self.tray_entries.iter().map(|e| e.key.clone()).collect();
            for key in &removed {
                self.emit_watcher_signal(
                    "StatusNotifierItemUnregistered",
                    "s",
                    &wire::body_string(key),
                );
            }
            self.tray_entries.clear();
            self.watcher_owned = false;
            self.tray_host_registered = false;
            return !removed.is_empty();
        }

        if gone {
            let removed: Vec<String> = self
                .tray_entries
                .iter()
                .filter(|e| e.service == name)
                .map(|e| e.key.clone())
                .collect();
            let before = self.tray_entries.len();
            self.tray_entries.retain(|e| e.service != name);
            let changed = self.tray_entries.len() != before;
            if self.watcher_owned {
                for key in &removed {
                    self.emit_watcher_signal(
                        "StatusNotifierItemUnregistered",
                        "s",
                        &wire::body_string(key),
                    );
                }
            }
            return changed;
        }
        false
    }

    /// Claims a queued well-known name the daemon granted to this
    /// connection (previous owner exited). Returns true on transition.
    fn claim_name(&mut self, name: &str) -> bool {
        match name {
            "org.freedesktop.Notifications" if !self.notif_owned => {
                self.notif_owned = true;
                // The monitor fallback would double-count from here on.
                self.session_monitor.take();
                eprintln!("Hyprrust: claimed org.freedesktop.Notifications");
                true
            }
            "org.kde.StatusNotifierWatcher" if !self.watcher_owned => {
                self.watcher_owned = true;
                self.tray_host_registered = true;
                eprintln!("Hyprrust: claimed org.kde.StatusNotifierWatcher");
                // Hosts waiting on this signal may register items now.
                self.emit_watcher_signal("StatusNotifierHostRegistered", "", &[]);
                // No enumerate here: items registered with the previous
                // watcher do not re-register after its death, and the
                // startup/reconnect paths enumerate when they should.
                true
            }
            _ => false,
        }
    }

    fn error_reply(&mut self, message: &Message, error_name: &str, text: &str) {
        let Some(bus) = self.session.as_mut() else {
            return;
        };
        let serial = bus.next_serial();
        let bytes = wire::encode_error(
            serial,
            message.serial,
            message.sender.as_deref().unwrap_or_default(),
            error_name,
            text,
        );
        let _ = bus.send(&bytes);
    }

    /// Broadcasts a watcher signal (we own the watcher name, so these
    /// reach every registered host, including ourselves).
    fn emit_watcher_signal(&mut self, member: &str, signature: &str, body: &[u8]) {
        let Some(bus) = self.session.as_mut() else {
            return;
        };
        let serial = bus.next_serial();
        let signal = wire::encode_signal(
            serial,
            "/org/kde/StatusNotifierWatcher",
            "org.kde.StatusNotifierWatcher",
            member,
            signature,
            body,
        );
        let _ = bus.send(&signal);
    }

    fn handle_watcher_register_item(&mut self, message: &Message) -> bool {
        let mut reader = wire::Reader::new(&message.body, message.big_endian);
        let Some(service) = reader.string() else {
            self.error_reply(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "RegisterStatusNotifierItem needs a service string",
            );
            return false;
        };
        let Some(key) = watcher_item_key(message.sender.as_deref().unwrap_or_default(), service)
        else {
            self.error_reply(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "RegisterStatusNotifierItem service does not match sender",
            );
            return false;
        };
        let changed = self.register_tray_item(&key);
        self.reply(message, "", Vec::new());
        self.emit_watcher_signal(
            "StatusNotifierItemRegistered",
            "s",
            &wire::body_string(&key),
        );
        changed
    }

    fn handle_watcher_get(&mut self, message: &Message) -> bool {
        let mut reader = wire::Reader::new(&message.body, message.big_endian);
        let (Some(iface), Some(prop)) = (reader.string(), reader.string()) else {
            self.error_reply(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "Properties.Get needs (interface, property)",
            );
            return false;
        };
        if iface != "org.kde.StatusNotifierWatcher" {
            self.error_reply(
                message,
                "org.freedesktop.DBus.Properties.UnknownInterface",
                "unknown interface",
            );
            return false;
        }
        match prop {
            "RegisteredStatusNotifierItems" => {
                let keys: Vec<&str> = self.tray_entries.iter().map(|e| e.key.as_str()).collect();
                self.reply(message, "v", wire::body_variant_string_array(&keys));
            }
            "IsStatusNotifierHostRegistered" => {
                let host = self.tray_host_registered;
                self.reply(message, "v", wire::body_variant_bool(host));
            }
            // Qt's KStatusNotifierItem probes this and only registers
            // when it reads 0.
            "ProtocolVersion" => {
                self.reply(message, "v", wire::body_variant_int(0));
            }
            _ => self.error_reply(
                message,
                "org.freedesktop.DBus.Properties.UnknownProperty",
                "unknown property",
            ),
        }
        false
    }

    fn handle_watcher_getall(&mut self, message: &Message) -> bool {
        let mut reader = wire::Reader::new(&message.body, message.big_endian);
        let Some(iface) = reader.string() else {
            self.error_reply(
                message,
                "org.freedesktop.DBus.Error.InvalidArgs",
                "Properties.GetAll needs an interface string",
            );
            return false;
        };
        // "" means all interfaces on the object: answer with ours.
        if iface == "org.kde.StatusNotifierWatcher" || iface.is_empty() {
            let keys: Vec<&str> = self.tray_entries.iter().map(|e| e.key.as_str()).collect();
            let host = self.tray_host_registered;
            self.reply(message, "a{sv}", wire::body_watcher_getall(&keys, host));
        } else {
            self.reply(message, "a{sv}", wire::body_empty_dict());
        }
        false
    }

    /// Enumerates MPRIS players already on the bus (startup/reconnect),
    /// so players that never emit a change signal still show up.
    pub(crate) fn enumerate_players(&mut self) {
        let names = {
            let Some(bus) = self.session.as_mut() else {
                return;
            };
            let reply = bus.request(
                &Call {
                    destination: "org.freedesktop.DBus",
                    path: "/org/freedesktop/DBus",
                    interface: "org.freedesktop.DBus",
                    member: "ListNames",
                    signature: "",
                    body: Vec::new(),
                },
                Instant::now() + HANDSHAKE_TIMEOUT,
            );
            let Ok(reply) = reply else {
                return;
            };
            let mut reader = Reader::new(&reply.body, reply.big_endian);
            let Some(names) = reader.array_strings() else {
                return;
            };
            names
                .into_iter()
                .filter(|name| {
                    name.starts_with("org.mpris.MediaPlayer2.")
                        && *name != "org.mpris.MediaPlayer2.playerctld"
                })
                .map(str::to_owned)
                .collect::<Vec<String>>()
        };
        for name in names {
            self.request_media_refresh(&name);
        }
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
            .any(|(p, _)| matches!(p, SessionPending::MediaInfo(s) if s == service));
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
                self.session_pending.insert(
                    serial,
                    (
                        SessionPending::MediaInfo(service.to_owned()),
                        Instant::now(),
                    ),
                );
                false
            }
            Err(error) => {
                eprintln!("Hyprrust: media refresh failed: {error}");
                false
            }
        }
    }

    /// Queues a refresh for the currently playing player, if any. Called
    /// on the metrics tick so playback position (for progress rings)
    /// advances even though players don't stream Position changes.
    pub(crate) fn poll_playing_media(&mut self) {
        if let Some(player) = self
            .media_players
            .iter()
            .find(|p| p.info.status == "playing")
            .map(|p| p.service.clone())
        {
            self.request_media_refresh(&player);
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
        let dict = parse_dict_message(message);
        let Some(player) = self.media_players.iter_mut().find(|p| p.service == service) else {
            return false;
        };
        let before = player.info.clone();
        for (key, value) in dict.as_deref().unwrap_or(&[]) {
            match (key.as_str(), value) {
                ("PlaybackStatus", Basic::Text(v)) => {
                    player.info.status = (*v).to_owned();
                }
                ("Position", Basic::Long(micros)) => {
                    player.info.position = (*micros).max(0) as f64 / 1_000_000.0;
                }
                ("Metadata", _) => {
                    // Nested a{sa{sv}} arrives as Other via variant(); title is
                    // picked up by the dedicated metadata parse below if present.
                }
                _ => {}
            }
        }
        if let Some((title, artist, length)) = parse_metadata(&message.body, message.big_endian) {
            if !title.is_empty() && title != player.info.title {
                player.info.title = cap_device_label(&title);
            }
            if !artist.is_empty() && artist != player.info.artist {
                player.info.artist = cap_device_label(&artist);
            }
            if length > 0.0 {
                player.info.length = length;
            }
        }
        if player.info.status.bytes().any(|b| b.is_ascii_uppercase()) {
            player.info.status = player.info.status.to_lowercase();
        }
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
        const MAX_TRAY_ENTRIES: usize = 64;
        if self.tray_entries.len() >= MAX_TRAY_ENTRIES {
            self.tray_entries.remove(0);
        }
        self.tray_entries.push(TrayEntry {
            key: key.to_owned(),
            service,
            path: String::new(),
            icon: None,
            icon_name: None,
            attention_icon_name: None,
            menu_path: None,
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
        // Coalesce like media refresh: one in flight per item, queue one more.
        let in_flight = self
            .session_pending
            .values()
            .any(|(p, _)| matches!(p, SessionPending::TrayInfo(k) if k == key));
        if in_flight {
            if !self.tray_queued.iter().any(|k| k == key) {
                self.tray_queued.push(key.to_owned());
            }
            return false;
        }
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
                self.session_pending.insert(
                    serial,
                    (SessionPending::TrayInfo(key.to_owned()), Instant::now()),
                );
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
        let mut pixmaps: Option<&Vec<(u32, u32, &[u8])>> = None;
        for (k2, value) in &dict {
            match (k2.as_str(), value) {
                ("Title", Basic::Text(v)) => title = cap_device_label(v),
                ("Id", Basic::Text(v)) if title.is_empty() => {
                    title = cap_device_label(v);
                }
                ("IconName", Basic::Text(v)) => {
                    entry.icon_name = Some(cap_device_label(v));
                }
                ("AttentionIconName", Basic::Text(v)) => {
                    entry.attention_icon_name = Some(cap_device_label(v));
                }
                ("Menu", Basic::Text(v)) if !v.is_empty() && *v != "/" => {
                    entry.menu_path = Some((*v).to_owned());
                }
                ("IconPixmap", Basic::Pixmap(p)) => pixmaps = Some(p),
                _ => {}
            }
        }
        if title.is_empty() {
            title = entry
                .icon_name
                .clone()
                .unwrap_or_else(|| entry.service.clone());
        }
        if let Some(pixmaps) = pixmaps
            && let Some(icon) = pixmap_to_icon(&entry.service, &title, pixmaps)
        {
            entry.icon = Some(icon);
        } else if entry.icon.is_none()
            && let Some(icon) = icon_from_name(
                entry.icon_name.as_deref(),
                entry.attention_icon_name.as_deref(),
                &entry.service,
                &title,
            )
        {
            entry.icon = Some(icon);
        }
        if let Some(icon) = entry.icon.as_mut() {
            icon.title.clone_from(&title);
        }
        entry.icon != before
    }

    /// Starts a dbusmenu fetch for the tray item at `index` (right-click).
    /// The reply is delivered via `take_tray_menu` on a later pump.
    /// Asks the watcher which items already exist (startup/reconnect):
    /// items registered before we became a host never re-signal.
    pub(crate) fn enumerate_tray(&mut self) {
        let Some(bus) = self.session.as_mut() else {
            return;
        };
        let body = wire::body_two_strings(
            "org.kde.StatusNotifierWatcher",
            "RegisteredStatusNotifierItems",
        );
        match bus.call(&Call {
            destination: "org.kde.StatusNotifierWatcher",
            path: "/StatusNotifierWatcher",
            interface: "org.freedesktop.DBus.Properties",
            member: "Get",
            signature: "ss",
            body,
        }) {
            Ok(serial) => {
                self.session_pending
                    .insert(serial, (SessionPending::TrayList, Instant::now()));
            }
            Err(error) => eprintln!("Hyprrust: tray enumeration failed: {error}"),
        }
    }

    pub(crate) fn request_tray_menu(&mut self, index: usize) {
        let Some(entry) = self
            .tray_entries
            .iter()
            .filter(|e| e.icon.is_some())
            .nth(index)
        else {
            return;
        };
        self.menu_entry_key = Some(entry.key.clone());
        self.menu_stack.clear();
        self.fetch_menu_layout(0);
    }

    fn fetch_menu_layout(&mut self, parent_id: i32) {
        let Some(key) = self.menu_entry_key.clone() else {
            return;
        };
        let Some(entry) = self.tray_entries.iter().find(|e| e.key == key) else {
            return;
        };
        let (Some(menu_path), service) = (entry.menu_path.clone(), entry.service.clone()) else {
            return;
        };
        let Some(bus) = self.session.as_mut() else {
            return;
        };
        let body = wire::body_menu_getlayout(parent_id);
        match bus.call(&Call {
            destination: &service,
            path: &menu_path,
            interface: "com.canonical.dbusmenu",
            member: "GetLayout",
            signature: "iias",
            body,
        }) {
            Ok(serial) => {
                self.session_pending.insert(
                    serial,
                    (SessionPending::TrayMenu(key, parent_id), Instant::now()),
                );
            }
            Err(error) => eprintln!("Hyprrust: tray menu fetch failed: {error}"),
        }
    }

    pub(crate) fn take_tray_menu(&mut self) -> Option<(Vec<String>, Vec<i32>)> {
        self.menu_return.take().map(|(_, labels, ids)| {
            self.menu_return_ids.clone_from(&ids);
            (labels, ids)
        })
    }

    pub(crate) fn tray_menu_activate(&mut self, row: usize) {
        let Some(id) = self.menu_return_ids.get(row).copied() else {
            return;
        };
        if id == -1 {
            let parent = self.menu_stack.pop().unwrap_or(0);
            self.fetch_menu_layout(parent);
            return;
        }
        let has_children = self
            .menu_nodes
            .iter()
            .find(|n| n.id == id)
            .is_some_and(|n| !n.children.is_empty());
        if has_children {
            self.menu_stack.push(self.menu_parent_id);
            self.fetch_menu_layout(id);
            return;
        }
        let Some((service, path)) = self.menu_target.clone() else {
            return;
        };
        let Some(bus) = self.session.as_mut() else {
            return;
        };
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u32)
            .unwrap_or(0);
        let _ = bus.call(&Call {
            destination: &service,
            path: &path,
            interface: "com.canonical.dbusmenu",
            member: "Event",
            signature: "isvu",
            body: wire::body_menu_event(id as u32, "clicked", ts),
        });
        self.menu_stack.clear();
        self.menu_return_ids.clear();
    }

    fn apply_tray_menu_reply(&mut self, key: &str, parent_id: i32, message: &Message) -> bool {
        let Some(nodes) = parse_menu_layout(&message.body, message.big_endian) else {
            eprintln!("Hyprrust: tray menu parse failed");
            return false;
        };
        let Some(entry) = self.tray_entries.iter().find(|e| e.key == key) else {
            return false;
        };
        self.menu_target = Some((
            entry.service.clone(),
            entry.menu_path.clone().unwrap_or_default(),
        ));
        self.menu_nodes = nodes;
        self.menu_parent_id = parent_id;
        let (labels, ids) = flatten_menu(&self.menu_nodes, parent_id, !self.menu_stack.is_empty());
        self.menu_return = Some((key.to_owned(), labels, ids));
        true
    }

    /// Dismisses the notification at `index`: emits `ActionInvoked` for
    /// its `default` action when present, then closes it (reason 2).
    pub(crate) fn dismiss_notification(&mut self, index: usize) -> bool {
        self.dismiss_notification_action(index, None)
    }

    /// Dismisses with a specific action key (by position in the entry's
    /// action list), or the `default` action when `action` is None.
    pub(crate) fn dismiss_notification_action(
        &mut self,
        index: usize,
        action: Option<usize>,
    ) -> bool {
        if index >= self.notif_entries.len() {
            return false;
        }
        let entry = self.notif_entries.remove(index);
        let key = match action {
            Some(i) => entry.actions.get(i).map(|(k, _)| k.clone()),
            None => entry
                .actions
                .iter()
                .find(|(k, _)| k == "default")
                .map(|(k, _)| k.clone()),
        };
        if let Some(key) = key {
            self.emit_action_invoked(entry.id, &key);
        }
        self.emit_notif_closed(entry.id, 2);
        true
    }

    fn emit_action_invoked(&mut self, id: u32, action: &str) {
        let Some(bus) = self.session.as_mut() else {
            return;
        };
        let serial = bus.next_serial();
        let signal = wire::encode_signal(
            serial,
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "ActionInvoked",
            "usv",
            &wire::body_action_invoked(id, action),
        );
        let _ = bus.send(&signal);
    }

    /// (app, summary, body) per entry, for popup row formatting.
    pub(crate) fn notif_details(&self) -> Vec<(String, String, String)> {
        self.notif_entries
            .iter()
            .map(|e| (e.app.clone(), e.summary.clone(), e.body.clone()))
            .collect()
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
        let key = entry.key.clone();
        let Some(bus) = self.session.as_mut() else {
            return;
        };
        if let Ok(serial) = bus.call(&Call {
            destination: &dest,
            path: &path,
            interface: "org.kde.StatusNotifierItem",
            member: "Activate",
            signature: "ii",
            body: wire::body_two_i32(x, y),
        }) {
            self.session_pending.insert(
                serial,
                (SessionPending::TrayActivate(key, x, y), Instant::now()),
            );
        }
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

/// Normalizes a `RegisterStatusNotifierItem` service argument into
/// the tray key format (`<bus name>/<path without leading slash>`):
/// a leading-slash path is completed with the sender's unique name,
/// a bare name gets the conventional item path appended.
fn watcher_item_key(sender: &str, service: &str) -> Option<String> {
    if service.is_empty() || sender.is_empty() {
        return None;
    }
    if let Some(rest) = service.strip_prefix('/') {
        Some(format!("{sender}/{rest}"))
    } else if let Some((name, _)) = service.split_once('/') {
        // Unique-name form must name the sender; a well-known name
        // cannot be verified cheaply and is taken at face value.
        if name.starts_with(':') && name != sender {
            return None;
        }
        Some(service.to_string())
    } else {
        Some(format!("{service}/StatusNotifierItem"))
    }
}

/// Parses a `Notify` body (`susssasa{sv}i`):
/// (app, replaces_id, summary, expire_timeout_ms, action pairs).
type NotifyParsed = (String, u32, String, String, i32, Vec<(String, String)>);

fn parse_notify(reader: &mut Reader<'_>) -> Option<NotifyParsed> {
    let app = cap_device_label(reader.string()?);
    let replaces_id = reader.u32()?;
    let _icon = reader.string()?;
    let summary = cap_device_label(reader.string()?);
    let body = cap_device_label(reader.string()?);
    let flat = reader.array_strings()?;
    let mut actions = Vec::new();
    for pair in flat.as_chunks::<2>().0 {
        if actions.len() >= 8 {
            break;
        }
        actions.push((cap_device_label(pair[0]), cap_device_label(pair[1])));
    }
    let _hints = reader.dict()?;
    let expire = reader.i32()?;
    Some((app, replaces_id, summary, body, expire, actions))
}

/// Extracts `xesam:title`/`xesam:artist` from an MPRIS GetAll reply. The
/// outer `a{sv}` reader surfaces `Metadata` as `Other` (its value is a
/// nested `a{sa{sv}}`), so walk the dictionary manually and parse that one
/// entry with a nested dictionary read.
/// Rows for the `source = "media"` hover popup (quickshell's media
/// hover card plus clickable transport controls):
/// `[title, artist, status, "", Previous, Play/Pause, Next]`.
/// Row indices 4-6 are the controls (see `panel::popup_row_action`).
/// `templates` (the popup's `lines`, first three entries) may override
/// the title/artist/status rows with `{title}`, `{artist}`, `{status}`,
/// `{player}`, `{position}` (percent) tokens.
pub(crate) fn media_popup_rows(
    media: &crate::metrics::MediaInfo,
    templates: Option<&[String]>,
) -> Vec<String> {
    if media.title.is_empty() && media.status.is_empty() {
        return vec!["No media".to_owned()];
    }
    let mut status = match media.status.as_str() {
        "playing" => "Playing".to_owned(),
        "paused" => "Paused".to_owned(),
        "stopped" => "Stopped".to_owned(),
        other => other.to_owned(),
    };
    if !media.player.is_empty() && !media.player.starts_with(':') {
        status.push_str(" · ");
        status.push_str(&media.player);
    }
    let pct = if media.length > 0.0 {
        (media.position / media.length * 100.0).round() as i64
    } else {
        0
    };
    if media.length > 0.0 {
        status.push_str(&format!(" · {pct}%"));
    }
    let fill = |template: &str, status: &str| {
        template
            .replace("{title}", &media.title)
            .replace("{artist}", &media.artist)
            .replace("{status}", status)
            .replace("{player}", &media.player)
            .replace("{position}", &pct.to_string())
            .replace("{percent}", &pct.to_string())
    };
    let row = |index: usize, fallback: String, status: &str| {
        templates
            .and_then(|t| t.get(index))
            .map(|t| fill(t, status))
            .unwrap_or(fallback)
    };
    vec![
        row(0, media.title.clone(), &status),
        row(1, media.artist.clone(), &status),
        row(2, status.clone(), &status),
        String::new(),
        "Previous".to_string(),
        if media.status == "playing" {
            "Pause".to_string()
        } else {
            "Play".to_string()
        },
        "Next".to_string(),
    ]
}

fn parse_metadata(body: &[u8], big_endian: bool) -> Option<(String, String, f64)> {
    let mut reader = wire::Reader::new(body, big_endian);
    reader.align(8)?;
    let len = reader.u32()? as usize;
    let end = reader.pos().checked_add(len)?;
    let mut title = String::new();
    let mut artist = String::new();
    let mut length = 0.0f64;
    while reader.pos() < end {
        reader.align(8)?;
        let key = reader.string()?.to_owned();
        if key == "Metadata" {
            // Consume the variant signature (`a{sa{sv}}`) before the dict.
            let _ = reader.signature()?;
            let inner = reader.dict()?;
            for (k, v) in &inner {
                match (k.as_str(), v) {
                    ("xesam:title", Basic::Texts(texts)) => {
                        title = texts.first().copied().unwrap_or_default().to_owned();
                    }
                    ("xesam:title", Basic::Text(v)) => {
                        title = (*v).to_owned();
                    }
                    ("xesam:artist", Basic::Texts(texts)) => {
                        artist = texts.first().copied().unwrap_or_default().to_owned();
                    }
                    ("xesam:artist", Basic::Text(v)) => {
                        artist = (*v).to_owned();
                    }
                    ("mpris:length", Basic::Long(micros)) => {
                        length = (*micros).max(0) as f64 / 1_000_000.0;
                    }
                    _ => {}
                }
            }
        } else {
            let _ = reader.variant()?;
        }
    }
    Some((title, artist, length))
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

/// One dbusmenu node from a `GetLayout` reply.
#[derive(Clone, Debug)]
pub(crate) struct MenuNode {
    pub(crate) id: i32,
    pub(crate) label: String,
    pub(crate) children: Vec<i32>,
    pub(crate) visible: bool,
}

/// Parses a dbusmenu `GetLayout` reply `(revision, root)` where each
/// node is `(id, properties, children)` and children are variants of
/// the same struct, recursively. Returns a flat node list.
fn parse_menu_layout(body: &[u8], big_endian: bool) -> Option<Vec<MenuNode>> {
    fn read_node(
        reader: &mut Reader<'_>,
        depth: usize,
        out: &mut Vec<MenuNode>,
        children_align: usize,
    ) -> Option<MenuNode> {
        if depth > 32 || out.len() > 256 {
            return None;
        }
        reader.align(8)?;
        let id = reader.i32()?;
        let props = reader.dict()?;
        let mut node = MenuNode {
            id,
            label: String::new(),
            children: Vec::new(),
            visible: true,
        };
        for (k, v) in &props {
            match (k.as_str(), v) {
                ("label", Basic::Text(text)) => node.label = cap_device_label(text),
                ("visible", Basic::Bool(b)) => node.visible = *b,
                _ => {}
            }
        }
        // Children: `av` of variant-wrapped `(ia{sv}av)` structs.
        // Array-length alignment is 4 in Qt-marshaled replies (the
        // variant element alignment is 1, writers pad to 4); the
        // caller retries with 8 for other writers.
        reader.align(children_align)?;
        let len = reader.u32()? as usize;
        let end = reader.pos().checked_add(len)?;
        while reader.pos() < end {
            if reader.signature() != Some("(ia{sv}av)") {
                return None;
            }
            let child = read_node(reader, depth + 1, out, children_align)?;
            node.children.push(child.id);
        }
        if reader.pos() != end {
            return None;
        }
        out.push(node.clone());
        Some(node)
    }
    for children_align in [4usize, 8] {
        let mut reader = wire::Reader::new(body, big_endian);
        reader.u32()?;
        let mut nodes = Vec::new();
        if read_node(&mut reader, 0, &mut nodes, children_align).is_some()
            && reader.pos() <= body.len()
            && !nodes.is_empty()
        {
            return Some(nodes);
        }
    }
    None
}

/// Flattens the children of `parent_id` depth-first (depth cap 3),
/// prefixing a synthetic `..` row when there is a parent to go back to.
fn flatten_menu(nodes: &[MenuNode], parent_id: i32, has_parent: bool) -> (Vec<String>, Vec<i32>) {
    let mut labels = Vec::new();
    let mut ids = Vec::new();
    if has_parent {
        labels.push("..".to_string());
        ids.push(-1);
    }
    fn walk(
        nodes: &[MenuNode],
        parent: i32,
        depth: usize,
        labels: &mut Vec<String>,
        ids: &mut Vec<i32>,
    ) {
        let Some(node) = nodes.iter().find(|n| n.id == parent) else {
            return;
        };
        for child_id in &node.children {
            if labels.len() >= 32 {
                return;
            }
            let Some(child) = nodes.iter().find(|n| n.id == *child_id) else {
                continue;
            };
            if !child.visible {
                continue;
            }
            let label = if child.label.is_empty() {
                "\u{2014}".to_string()
            } else {
                format!("{}{}", "  ".repeat(depth), child.label)
            };
            labels.push(label);
            ids.push(child.id);
            if depth < 3 && !child.children.is_empty() {
                walk(nodes, child.id, depth + 1, labels, ids);
            }
        }
    }
    walk(nodes, parent_id, 0, &mut labels, &mut ids);
    (labels, ids)
}

/// Finds a PNG icon file by themed name under the usual icon dirs.
fn find_icon_file(name: &str) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    if name.contains('/') {
        let p = PathBuf::from(name);
        if p.is_file() {
            return Some(p);
        }
    }
    let mut bases: Vec<PathBuf> = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        bases.push(PathBuf::from(&home).join(".local/share/icons/hicolor"));
        bases.push(PathBuf::from(home).join(".icons/hicolor"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    for dir in data_dirs.split(':') {
        bases.push(PathBuf::from(dir).join("icons/hicolor"));
    }
    bases.push(PathBuf::from("/usr/share/pixmaps"));
    for base in &bases {
        for size in [512, 256, 128, 96, 64, 48, 32, 24, 16] {
            let p = base
                .join(size.to_string())
                .join("apps")
                .join(format!("{name}.png"));
            if p.is_file() {
                return Some(p);
            }
        }
        let p = base.join("apps").join(format!("{name}.png"));
        if p.is_file() {
            return Some(p);
        }
        let p = base.join(format!("{name}.png"));
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn decode_png_icon(
    path: &std::path::Path,
    service: &str,
    title: &str,
) -> Option<crate::metrics::TrayIcon> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.by_ref().take(1 << 20).read_to_end(&mut bytes).ok()?;
    if bytes.len() >= (1 << 20) {
        return None;
    }
    let (width, height, rgba) = crate::png::decode_rgba(&bytes, 512)?;
    Some(crate::metrics::TrayIcon {
        service: service.to_owned(),
        title: title.to_owned(),
        width,
        height,
        rgba: std::rc::Rc::new(rgba),
    })
}

fn icon_from_name(
    name: Option<&str>,
    attention: Option<&str>,
    service: &str,
    title: &str,
) -> Option<crate::metrics::TrayIcon> {
    for candidate in [name, attention].into_iter().flatten() {
        if let Some(path) = find_icon_file(candidate)
            && let Some(icon) = decode_png_icon(&path, service, title)
        {
            return Some(icon);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_item_key_forms() {
        assert_eq!(
            watcher_item_key(":1.42", "/StatusNotifierItem").as_deref(),
            Some(":1.42/StatusNotifierItem")
        );
        assert_eq!(
            watcher_item_key(":1.42", ":1.42/StatusNotifierItem").as_deref(),
            Some(":1.42/StatusNotifierItem")
        );
        assert_eq!(
            watcher_item_key(":1.42", "org.example.Item").as_deref(),
            Some("org.example.Item/StatusNotifierItem")
        );
        assert_eq!(watcher_item_key(":1.42", ""), None);
        assert_eq!(watcher_item_key(":1.42", ":1.99/StatusNotifierItem"), None);
        assert_eq!(watcher_item_key("", "/StatusNotifierItem"), None);
    }

    fn pad(buf: &mut Vec<u8>, a: usize) {
        while !buf.len().is_multiple_of(a) {
            buf.push(0);
        }
    }
    fn put_u32(buf: &mut Vec<u8>, v: u32) {
        pad(buf, 4);
        buf.extend_from_slice(&v.to_le_bytes());
    }
    fn put_str(buf: &mut Vec<u8>, s: &str) {
        put_u32(buf, s.len() as u32);
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }
    fn put_sig(buf: &mut Vec<u8>, s: &str) {
        buf.push(s.len() as u8);
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }
    /// Writes an `a{sv}` dict at the cursor (len placeholder, pad 8, entries).

    #[test]
    fn menu_layout_parses_nested_variants() {
        // Qt-layout GetLayout reply: revision, root struct, children as
        // variants of (ia{sv}av); children array length 4-aligned.
        fn put_dict_str(buf: &mut Vec<u8>, entries: &[(&str, &str)]) {
            pad(buf, 8);
            let len_at = buf.len();
            put_u32(buf, 0);
            for (k, v) in entries {
                pad(buf, 8);
                put_str(buf, k);
                put_sig(buf, "s");
                put_str(buf, v);
            }
            let len = (buf.len() - len_at - 4) as u32;
            buf[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
        }
        fn put_node(
            buf: &mut Vec<u8>,
            id: u32,
            entries: &[(&str, &str)],
            children: &[(u32, &str)],
        ) {
            pad(buf, 8);
            put_u32(buf, id);
            put_dict_str(buf, entries);
            pad(buf, 4);
            let len_at = buf.len();
            put_u32(buf, 0);
            for (cid, label) in children {
                put_sig(buf, "(ia{sv}av)");
                put_node(buf, *cid, &[("label", label)], &[]);
            }
            let len = (buf.len() - len_at - 4) as u32;
            buf[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
        }
        let mut body: Vec<u8> = Vec::new();
        put_u32(&mut body, 7);
        put_node(
            &mut body,
            0,
            &[("children-display", "submenu")],
            &[(2, "Child"), (3, "Second")],
        );
        let nodes = parse_menu_layout(&body, false).expect("parse");
        let root = nodes.iter().find(|n| n.id == 0).unwrap();
        assert_eq!(root.children, vec![2, 3]);
        let child = nodes.iter().find(|n| n.id == 2).unwrap();
        assert_eq!(child.label, "Child");
        assert!(nodes.iter().any(|n| n.id == 3 && n.label == "Second"));
    }

    #[test]
    fn metadata_parses_title_and_artist() {
        // Build the Metadata inner dict standalone-offset-free by using the
        // same absolute buffer for the whole outer dict.
        let mut outer: Vec<u8> = Vec::new();
        // outer a{sv}: len placeholder, pad8
        pad(&mut outer, 8);
        let len_at = outer.len();
        outer.extend_from_slice(&[0u8; 4]);
        pad(&mut outer, 8);
        let entries_start = outer.len();

        // PlaybackStatus entry
        put_str(&mut outer, "PlaybackStatus");
        put_sig(&mut outer, "s");
        put_str(&mut outer, "Playing");

        // Position entry (variant "x", 8-aligned i64 microseconds).
        pad(&mut outer, 8);
        put_str(&mut outer, "Position");
        put_sig(&mut outer, "x");
        pad(&mut outer, 8);
        outer.extend_from_slice(&15_000_000i64.to_le_bytes());

        // Metadata entry
        pad(&mut outer, 8);
        put_str(&mut outer, "Metadata");
        put_sig(&mut outer, "a{sa{sv}}");
        // inner dict
        pad(&mut outer, 8);
        let inner_len_at = outer.len();
        outer.extend_from_slice(&[0u8; 4]);
        pad(&mut outer, 8);
        let inner_start = outer.len();
        // xesam:title is a plain string per spec (some players send `as`).
        pad(&mut outer, 8);
        put_str(&mut outer, "xesam:title");
        put_sig(&mut outer, "s");
        put_str(&mut outer, "My Song");
        for (k, vals) in [("xesam:artist", vec!["The Band"])] {
            pad(&mut outer, 8);
            put_str(&mut outer, k);
            put_sig(&mut outer, "as");
            let mut els = Vec::new();
            for v in &vals {
                put_str(&mut els, v);
            }
            put_u32(&mut outer, els.len() as u32);
            outer.extend_from_slice(&els);
        }
        // mpris:length entry (variant "x", microseconds).
        pad(&mut outer, 8);
        put_str(&mut outer, "mpris:length");
        put_sig(&mut outer, "x");
        pad(&mut outer, 8);
        outer.extend_from_slice(&169_000_000i64.to_le_bytes());
        let inner_len = (outer.len() - (inner_len_at + 4)) as u32;
        outer[inner_len_at..inner_len_at + 4].copy_from_slice(&inner_len.to_le_bytes());
        let _ = inner_start;

        let outer_len = (outer.len() - entries_start) as u32;
        outer[len_at..len_at + 4].copy_from_slice(&outer_len.to_le_bytes());

        let (title, artist, length) = parse_metadata(&outer, false).expect("metadata should parse");
        assert_eq!(title, "My Song");
        assert_eq!(artist, "The Band");
        assert_eq!(length, 169.0);
    }
}
