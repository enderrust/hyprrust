//! D-Bus connections for notifications and BlueZ state.
//!
//! Two non-blocking Unix sockets, one per bus, are polled by the main loop
//! next to the Wayland and Hyprland sockets. There are no worker threads and
//! no async
//! runtime. The handshake at startup is bounded by a short timeout so a stuck
//! bus cannot hang the bar.
//!
//! - Session bus: the connection becomes a monitor that only sees
//!   `org.freedesktop.Notifications.Notify` method calls, which are counted.
//! - System bus: BlueZ `PropertiesChanged` signals for adapters and devices
//!   trigger one `GetManagedObjects` call at a time.

use std::{
    io,
    os::fd::{AsRawFd, RawFd},
    time::{Duration, Instant},
};

use crate::{
    bus::{Bus, HANDSHAKE_TIMEOUT, session_addresses, system_addresses},
    wire::{self, Basic, Call, Message, Reader},
};

/// How long the first BlueZ query may take; BlueZ can be started on demand.
const INITIAL_QUERY_TIMEOUT: Duration = Duration::from_secs(2);
const BLUEZ_PROPERTIES_RULE: &str = "type='signal',sender='org.bluez',\
     interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',\
     path_namespace='/org/bluez'";

/// Which bus-backed features the configuration actually uses. Buses and
/// match rules start only for enabled features, keeping idle cost at zero
/// for the rest.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BusNeeds {
    pub(crate) bluetooth: bool,
    pub(crate) notifications: bool,
    pub(crate) media: bool,
    pub(crate) tray: bool,
    pub(crate) network: bool,
}

impl BusNeeds {
    pub(crate) fn from_config(config: &crate::config::Config) -> Self {
        use crate::config::ModuleKind;
        let mut needs = Self::default();
        for module in &config.runtime_modules {
            match module.kind {
                ModuleKind::Bluetooth => needs.bluetooth = true,
                ModuleKind::Notifications => needs.notifications = true,
                ModuleKind::Media => needs.media = true,
                ModuleKind::Tray => needs.tray = true,
                ModuleKind::Network => needs.network = true,
                _ => {}
            }
        }
        needs
    }

    fn any(self) -> bool {
        self.bluetooth || self.notifications || self.media || self.tray || self.network
    }
}

struct NotifEntry {
    id: u32,
    app: String,
    summary: String,
    expire_at: Option<Instant>,
}

pub(crate) struct MediaPlayer {
    service: String,
    info: crate::metrics::MediaInfo,
}

struct TrayEntry {
    key: String,
    service: String,
    path: String,
    icon: Option<crate::metrics::TrayIcon>,
}

enum SessionPending {
    MediaInfo(String),
    TrayInfo(String),
}

#[derive(Debug, PartialEq)]
enum SysPending {
    Bluetooth,
    NetworkDevices,
    NetworkDevice(String),
    NetworkAp(String),
}

/// Snapshot of BlueZ adapter and connected-device state.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BluetoothState {
    pub(crate) powered: Option<bool>,
    pub(crate) devices: Vec<String>,
}

/// Live D-Bus state: Bluetooth, notifications, media players, tray items,
/// and the NetworkManager snapshot.
pub(crate) struct DbusMonitor {
    /// Normal session connection: notification server, MPRIS, tray host.
    session: Option<Bus>,
    /// Fallback notification counter (monitor mode) when the
    /// `org.freedesktop.Notifications` name is owned by another server.
    session_monitor: Option<Bus>,
    system: Option<SystemBus>,
    /// Cumulative count for monitor fallback mode.
    notifications: u32,
    bluetooth: BluetoothState,
    notif_owned: bool,
    notif_entries: Vec<NotifEntry>,
    next_notif_id: u32,
    media_players: Vec<MediaPlayer>,
    media_queued: Vec<String>,
    session_pending: std::collections::HashMap<u32, SessionPending>,
    // Tray entries keep connection details; only icon-bearing ones surface.
    tray_entries: Vec<TrayEntry>,
}

impl DbusMonitor {
    /// Connects only the buses the enabled features need. Returns `None`
    /// when no feature uses D-Bus or every needed bus is unavailable.
    pub(crate) fn start(needs: BusNeeds) -> Option<Self> {
        if !needs.any() {
            return None;
        }

        let mut session = None;
        let mut session_monitor = None;
        let mut notif_owned = false;

        if needs.notifications || needs.media || needs.tray {
            match Bus::open(&session_addresses()) {
                Ok(mut bus) => {
                    if needs.notifications {
                        notif_owned = request_name(&mut bus, "org.freedesktop.Notifications");
                    }
                    if needs.media {
                        for rule in [
                            "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',path='/org/mpris/MediaPlayer2',arg0='org.mpris.MediaPlayer2.Player'",
                            "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0prefix='org.mpris.MediaPlayer2.'",
                        ] {
                            let _ =
                                bus.request(&add_match(rule), Instant::now() + HANDSHAKE_TIMEOUT);
                        }
                    }
                    if needs.tray {
                        for rule in [
                            "type='signal',interface='org.kde.StatusNotifierWatcher',member='StatusNotifierItemRegistered'",
                            "type='signal',interface='org.kde.StatusNotifierWatcher',member='StatusNotifierItemUnregistered'",
                            "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',path='/org/kde/StatusNotifierItem',arg0='org.kde.StatusNotifierItem'",
                        ] {
                            let _ =
                                bus.request(&add_match(rule), Instant::now() + HANDSHAKE_TIMEOUT);
                        }
                        let host = bus.unique_name.clone();
                        let _ = bus.call(&Call {
                            destination: "org.kde.StatusNotifierWatcher",
                            path: "/org/kde/StatusNotifierWatcher",
                            interface: "org.kde.StatusNotifierWatcher",
                            member: "RegisterStatusNotifierHost",
                            signature: "s",
                            body: wire::body_string(&host),
                        });
                    }
                    session = Some(bus);
                }
                Err(error) => {
                    eprintln!("Hyprrust: session bus unavailable: {error}");
                }
            }
        }

        if needs.notifications && !notif_owned {
            match open_session_monitor() {
                Ok(bus) => session_monitor = Some(bus),
                Err(error) => {
                    eprintln!("Hyprrust: notification monitor unavailable: {error}");
                }
            }
        }

        let (system, bluetooth) = if needs.bluetooth || needs.network {
            match open_system(needs) {
                Ok(pair) => (Some(pair.0), pair.1),
                Err(error) => {
                    eprintln!("Hyprrust: system bus unavailable: {error}");
                    (None, BluetoothState::default())
                }
            }
        } else {
            (None, BluetoothState::default())
        };

        if session.is_none() && session_monitor.is_none() && system.is_none() {
            return None;
        }

        let monitor = Self {
            session,
            session_monitor,
            system,
            notifications: 0,
            bluetooth,
            notif_owned,
            notif_entries: Vec::new(),
            next_notif_id: 1,
            media_players: Vec::new(),
            media_queued: Vec::new(),
            session_pending: std::collections::HashMap::new(),
            tray_entries: Vec::new(),
        };
        Some(monitor)
    }

    pub(crate) fn session_fd(&self) -> Option<RawFd> {
        self.session
            .as_ref()
            .or(self.session_monitor.as_ref())
            .map(|bus| bus.stream.as_raw_fd())
    }

    pub(crate) fn session_monitor_fd(&self) -> Option<RawFd> {
        self.session_monitor
            .as_ref()
            .map(|bus| bus.stream.as_raw_fd())
    }

    pub(crate) fn system_fd(&self) -> Option<RawFd> {
        self.system
            .as_ref()
            .map(|system| system.bus.stream.as_raw_fd())
    }

    /// Reads pending session-bus traffic. Returns true when any session
    /// snapshot (notifications, media, tray) changed.
    pub(crate) fn pump_session(&mut self) -> bool {
        let mut changed = false;

        if let Some(bus) = self.session_monitor.as_mut() {
            let (messages, dead) = bus.receive();
            let new = messages.iter().filter(|m| is_new_notification(m)).count();
            if new > 0 {
                self.notifications = self.notifications.saturating_add(new as u32);
                changed = true;
            }
            if dead {
                eprintln!("Hyprrust: session monitor closed; count stops.");
                self.session_monitor = None;
            }
        }

        // Expire notifications whose deadline passed.
        if self.notif_owned {
            let now = Instant::now();
            let mut expired = Vec::new();
            self.notif_entries.retain(|e| {
                let keep = e.expire_at.is_none_or(|at| at > now);
                if !keep {
                    expired.push(e.id);
                }
                keep
            });
            for id in expired {
                self.emit_notif_closed(id, 1);
                changed = true;
            }
        }

        let Some(bus) = self.session.as_mut() else {
            return changed;
        };
        let (messages, dead) = bus.receive();
        for message in &messages {
            changed |= self.handle_session_message(message);
        }
        if dead {
            eprintln!("Hyprrust: session bus closed.");
            self.session = None;
        }
        changed
    }

    fn emit_notif_closed(&mut self, id: u32, reason: u32) {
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

    fn handle_session_message(&mut self, message: &Message) -> bool {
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

    fn preferred_player(&self) -> Option<&MediaPlayer> {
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

    /// Reads pending system-bus traffic. Returns true when the Bluetooth or
    /// network snapshot changed.
    pub(crate) fn pump_system(&mut self) -> bool {
        let Some(mut system) = self.system.take() else {
            return false;
        };
        let bt_before = self.bluetooth.clone();
        let net_before = system.network.clone();

        let (messages, dead) = system.bus.receive();
        let mut bt_next = None;
        for message in &messages {
            if let Some(next) = system.handle(message) {
                bt_next = Some(next);
            }
        }
        if let Some(next) = bt_next
            && next != self.bluetooth
        {
            self.bluetooth = next;
        }
        let changed = bt_before != self.bluetooth || net_before != system.network;
        if dead {
            eprintln!("Hyprrust: system bus closed; state stays as it was.");
        } else {
            self.system = Some(system);
        }
        changed
    }

    pub(crate) fn take_notifications(&mut self) -> u32 {
        std::mem::take(&mut self.notifications)
    }

    pub(crate) fn bluetooth_snapshot(&self) -> BluetoothState {
        self.bluetooth.clone()
    }

    pub(crate) fn notification_count(&self) -> u32 {
        if self.notif_owned {
            self.notif_entries.len() as u32
        } else {
            self.notifications
        }
    }

    pub(crate) fn notif_latest(&self) -> String {
        self.notif_entries
            .last()
            .map(|e| {
                if e.summary.is_empty() {
                    e.app.clone()
                } else {
                    e.summary.clone()
                }
            })
            .unwrap_or_default()
    }

    pub(crate) fn media_snapshot(&self) -> crate::metrics::MediaInfo {
        self.preferred_player()
            .map(|p| p.info.clone())
            .unwrap_or_default()
    }

    pub(crate) fn network_snapshot(&self) -> crate::metrics::NetworkInfo {
        self.system
            .as_ref()
            .map(|s| s.network.clone())
            .unwrap_or_default()
    }

    pub(crate) fn tray_icons(&self) -> Vec<crate::metrics::TrayIcon> {
        self.tray_entries
            .iter()
            .filter_map(|e| e.icon.clone())
            .collect()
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

/// Parses a reply whose body is one `a{sv}` dictionary.
fn parse_dict_message(message: &Message) -> Option<Vec<(String, Basic<'_>)>> {
    let mut reader = wire::Reader::new(&message.body, message.big_endian);
    reader.dict()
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
        rgba,
    })
}

fn request_name(bus: &mut Bus, name: &str) -> bool {
    let reply = bus.request(
        &Call {
            destination: "org.freedesktop.DBus",
            path: "/org/freedesktop/DBus",
            interface: "org.freedesktop.DBus",
            member: "RequestName",
            signature: "su",
            body: wire::body_string_u32(name, 0),
        },
        Instant::now() + HANDSHAKE_TIMEOUT,
    );
    match reply {
        Ok(message) => {
            let mut reader = wire::Reader::new(&message.body, message.big_endian);
            reader.u32() == Some(1)
        }
        Err(error) => {
            eprintln!("Hyprrust: could not own {name}: {error}");
            false
        }
    }
}

struct NmDevice {
    interface: String,
    dtype: u32,
    state: u32,
    access_point: Option<String>,
}

/// The system-bus half: BlueZ and NetworkManager queries driven by signals,
/// with refresh coalescing so bursts collapse into one in-flight call each.
struct SystemBus {
    bus: Bus,
    pending: std::collections::HashMap<u32, SysPending>,
    bt_queued: bool,
    nm_queued: bool,
    nm_devices: Vec<String>,
    device_info: std::collections::HashMap<String, NmDevice>,
    ap_info: std::collections::HashMap<String, (String, u8)>,
    network: crate::metrics::NetworkInfo,
}

impl SystemBus {
    fn new(bus: Bus) -> Self {
        Self {
            bus,
            pending: std::collections::HashMap::new(),
            bt_queued: false,
            nm_queued: false,
            nm_devices: Vec::new(),
            device_info: std::collections::HashMap::new(),
            ap_info: std::collections::HashMap::new(),
            network: crate::metrics::NetworkInfo::default(),
        }
    }

    fn has_pending(&self, kind: &SysPending) -> bool {
        self.pending
            .values()
            .any(|p| std::mem::discriminant(p) == std::mem::discriminant(kind))
    }

    /// Handles one message. Returns a new Bluetooth snapshot when a BlueZ
    /// query completed; network state is kept in `self.network`.
    fn handle(&mut self, message: &Message) -> Option<BluetoothState> {
        match message.kind {
            wire::SIGNAL if is_relevant_bluez_change(message) => {
                self.request_refresh();
                None
            }
            wire::SIGNAL if is_relevant_network_change(message) => {
                self.request_network_refresh();
                None
            }
            wire::METHOD_RETURN | wire::ERROR => {
                let serial = message.reply_serial?;
                match self.pending.remove(&serial)? {
                    SysPending::Bluetooth => {
                        let next = (message.kind == wire::METHOD_RETURN)
                            .then(|| parse_managed_objects(message))
                            .flatten();
                        if std::mem::take(&mut self.bt_queued) {
                            self.request_refresh();
                        }
                        next
                    }
                    SysPending::NetworkDevices => {
                        if std::mem::take(&mut self.nm_queued) {
                            self.request_network_refresh();
                            return None;
                        }
                        if message.kind == wire::METHOD_RETURN {
                            self.apply_network_devices(message);
                        }
                        None
                    }
                    SysPending::NetworkDevice(path) => {
                        if message.kind == wire::METHOD_RETURN {
                            self.apply_network_device(&path, message);
                        }
                        None
                    }
                    SysPending::NetworkAp(path) => {
                        if message.kind == wire::METHOD_RETURN {
                            self.apply_network_ap(&path, message);
                        }
                        None
                    }
                }
            }
            _ => None,
        }
    }

    fn request_refresh(&mut self) {
        if self.has_pending(&SysPending::Bluetooth) {
            self.bt_queued = true;
            return;
        }
        match self.bus.call(&get_managed_objects()) {
            Ok(serial) => {
                self.pending.insert(serial, SysPending::Bluetooth);
            }
            Err(error) => eprintln!("Hyprrust: Bluetooth refresh failed: {error}"),
        }
    }

    fn request_network_refresh(&mut self) {
        if self.has_pending(&SysPending::NetworkDevices) {
            self.nm_queued = true;
            return;
        }
        match self.bus.call(&Call {
            destination: "org.freedesktop.NetworkManager",
            path: "/org/freedesktop/NetworkManager",
            interface: "org.freedesktop.NetworkManager",
            member: "GetDevices",
            signature: "",
            body: Vec::new(),
        }) {
            Ok(serial) => {
                self.pending.insert(serial, SysPending::NetworkDevices);
            }
            Err(error) => eprintln!("Hyprrust: network refresh failed: {error}"),
        }
    }

    fn apply_network_devices(&mut self, message: &Message) {
        let mut reader = wire::Reader::new(&message.body, message.big_endian);
        let Some(devices) = reader.array_strings() else {
            return;
        };
        self.nm_devices = devices.iter().map(|d| (*d).to_owned()).collect();
        let paths = self.nm_devices.clone();
        for path in paths {
            if self
                .pending
                .values()
                .any(|p| matches!(p, SysPending::NetworkDevice(p2) if p2 == &path))
            {
                continue;
            }
            if let Ok(serial) = self.bus.call(&nm_getall(
                &path.clone(),
                "org.freedesktop.NetworkManager.Device",
            )) {
                self.pending.insert(serial, SysPending::NetworkDevice(path));
            }
        }
    }

    fn apply_network_device(&mut self, path: &str, message: &Message) {
        let Some(dict) = parse_dict_message(message) else {
            return;
        };
        let mut dev = NmDevice {
            interface: String::new(),
            dtype: 0,
            state: 0,
            access_point: None,
        };
        for (key, value) in &dict {
            match (key.as_str(), value) {
                ("Interface", Basic::Text(v)) => dev.interface = cap_device_label(v),
                ("DeviceType", Basic::UInt(v)) => dev.dtype = *v,
                ("State", Basic::UInt(v)) => dev.state = *v,
                ("ActiveAccessPoint", Basic::Text(v)) if !v.is_empty() && *v != "/" => {
                    dev.access_point = Some((*v).to_owned());
                }
                _ => {}
            }
        }
        let ap = dev.access_point.clone();
        self.device_info.insert(path.to_owned(), dev);
        self.recompute_network();
        if let Some(ap) = ap
            && !self
                .pending
                .values()
                .any(|p| matches!(p, SysPending::NetworkAp(p2) if p2 == &ap))
            && let Ok(serial) = self.bus.call(&nm_getall(
                &ap.clone(),
                "org.freedesktop.NetworkManager.AccessPoint",
            ))
        {
            self.pending.insert(serial, SysPending::NetworkAp(ap));
        }
    }

    fn apply_network_ap(&mut self, path: &str, message: &Message) {
        let Some(dict) = parse_dict_message(message) else {
            return;
        };
        let mut ssid = String::new();
        let mut strength: u8 = 0;
        for (key, value) in &dict {
            match (key.as_str(), value) {
                ("Ssid", Basic::Bytes(bytes)) => {
                    ssid = cap_device_label(&String::from_utf8_lossy(bytes));
                }
                ("Strength", Basic::Byte(v)) => strength = *v,
                ("Strength", Basic::UInt(v)) => strength = (*v).min(255) as u8,
                _ => {}
            }
        }
        self.ap_info.insert(path.to_owned(), (ssid, strength));
        self.recompute_network();
    }

    fn recompute_network(&mut self) {
        // Prefer an activated wifi device, then any activated device, then
        // the first wifi/ethernet device we know about.
        let mut best: Option<(&NmDevice, Option<&(String, u8)>)> = None;
        let mut best_score = -1i32;
        for dev in self.device_info.values() {
            if dev.dtype != 1 && dev.dtype != 2 {
                continue;
            }
            let mut score = 0;
            if dev.state == 100 {
                score += 10;
            }
            if dev.dtype == 2 {
                score += 1;
            }
            if score > best_score {
                best_score = score;
                let ap = dev.access_point.as_ref().and_then(|p| self.ap_info.get(p));
                best = Some((dev, ap));
            }
        }
        self.network = match best {
            Some((dev, ap)) => crate::metrics::NetworkInfo {
                state: nm_state_label(dev.state).to_owned(),
                interface: dev.interface.clone(),
                ssid: ap.map(|(s, _)| s.clone()).unwrap_or_default(),
                strength: ap.map(|(_, v)| *v).unwrap_or(0),
            },
            None => crate::metrics::NetworkInfo::default(),
        };
    }
}

fn nm_getall<'a>(path: &'a str, interface: &'a str) -> Call<'a> {
    Call {
        destination: "org.freedesktop.NetworkManager",
        path,
        interface: "org.freedesktop.DBus.Properties",
        member: "GetAll",
        signature: "s",
        body: wire::body_string(interface),
    }
}

fn nm_state_label(state: u32) -> &'static str {
    match state {
        100 => "connected",
        120 => "failed",
        110 => "disconnecting",
        30 => "disconnected",
        20 => "unavailable",
        40..=90 => "connecting",
        _ => "unknown",
    }
}

fn is_relevant_network_change(message: &Message) -> bool {
    message.sender.as_deref() == Some("org.freedesktop.NetworkManager")
        || message
            .path
            .as_deref()
            .is_some_and(|p| p.starts_with("/org/freedesktop/NetworkManager"))
}

fn get_managed_objects() -> Call<'static> {
    Call {
        destination: "org.bluez",
        path: "/org/bluez",
        interface: "org.freedesktop.DBus.ObjectManager",
        member: "GetManagedObjects",
        signature: "",
        body: Vec::new(),
    }
}

fn add_match(rule: &str) -> Call<'static> {
    Call {
        destination: "org.freedesktop.DBus",
        path: "/org/freedesktop/DBus",
        interface: "org.freedesktop.DBus",
        member: "AddMatch",
        signature: "s",
        body: wire::body_string(rule),
    }
}

/// Connects to the session bus as a monitor that only receives `Notify`
/// calls. Used as the notification fallback when another server owns the
/// well-known name.
fn open_session_monitor() -> io::Result<Bus> {
    let mut bus = Bus::open(&session_addresses())?;
    let rules = ["type='method_call',interface='org.freedesktop.Notifications',member='Notify'"];

    bus.request(
        &Call {
            destination: "org.freedesktop.DBus",
            path: "/org/freedesktop/DBus",
            interface: "org.freedesktop.DBus.Monitoring",
            member: "BecomeMonitor",
            signature: "asu",
            body: wire::body_monitor_rules(&rules),
        },
        Instant::now() + HANDSHAKE_TIMEOUT,
    )?;
    Ok(bus)
}

/// Connects to the system bus, subscribes to the enabled producers
/// (BlueZ/NetworkManager), and reads the initial Bluetooth state.
fn open_system(needs: BusNeeds) -> io::Result<(SystemBus, BluetoothState)> {
    let mut bus = Bus::open(&system_addresses())?;
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;

    if needs.bluetooth {
        // Server-side `arg0` filters keep unrelated BlueZ traffic (media
        // players, transports) from waking the bar.
        for interface in ["org.bluez.Device1", "org.bluez.Adapter1"] {
            let rule = format!("{BLUEZ_PROPERTIES_RULE},arg0='{interface}'");
            bus.request(&add_match(&rule), deadline)?;
        }
    }
    if needs.network {
        for iface in [
            "org.freedesktop.NetworkManager",
            "org.freedesktop.NetworkManager.Device",
            "org.freedesktop.NetworkManager.AccessPoint",
        ] {
            let rule = format!(
                "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='{iface}'"
            );
            let _ = bus.request(&add_match(&rule), deadline);
        }
    }

    let state = if needs.bluetooth {
        bus.request(
            &get_managed_objects(),
            Instant::now() + INITIAL_QUERY_TIMEOUT,
        )
        .ok()
        .and_then(|reply| parse_managed_objects(&reply))
        .unwrap_or_default()
    } else {
        BluetoothState::default()
    };

    let mut system = SystemBus::new(bus);
    if needs.network {
        system.request_network_refresh();
    }
    Ok((system, state))
}

fn is_new_notification(message: &Message) -> bool {
    message.kind == wire::METHOD_CALL
        && message.interface.as_deref() == Some("org.freedesktop.Notifications")
        && message.member.as_deref() == Some("Notify")
        && notification_replaces_id(message) == Some(0)
}

/// Reads `replaces_id`, the second field of the `susssasa{sv}i` body.
fn notification_replaces_id(message: &Message) -> Option<u32> {
    if !message.signature.starts_with("su") {
        return None;
    }

    let mut body = Reader::new(&message.body, message.big_endian);
    body.string()?;
    body.u32()
}

/// True when a BlueZ `PropertiesChanged` signal touches a property the bar
/// shows. Body: `s` interface, `a{sv}` changed, `as` invalidated.
fn is_relevant_bluez_change(message: &Message) -> bool {
    fn inspect(message: &Message) -> Option<bool> {
        if message.member.as_deref() != Some("PropertiesChanged")
            || !message.signature.starts_with("sa{sv}")
        {
            return Some(false);
        }

        let mut body = Reader::new(&message.body, message.big_endian);
        if !matches!(body.string()?, "org.bluez.Device1" | "org.bluez.Adapter1") {
            return Some(false);
        }

        let len = body.u32()? as usize;
        body.align(8)?;
        let end = body.pos().checked_add(len)?;

        while body.pos() < end {
            body.align(8)?;
            let key = body.string()?;
            if matches!(key, "Connected" | "Powered" | "Alias" | "Name") {
                return Some(true);
            }
            let signature = body.signature()?;
            body.skip(signature.as_bytes())?;
        }
        Some(false)
    }

    // A body that cannot be read may still hide a relevant change, so refresh.
    inspect(message).unwrap_or(true)
}

/// Device names come from remote Bluetooth peripherals, so bound their
/// length (and drop control characters) before they reach measuring,
/// fitting, and drawing code.
fn cap_device_label(value: &str) -> String {
    const MAX_CHARS: usize = 128;
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_CHARS)
        .collect()
}

/// Extracts adapter power and connected device names from a
/// `GetManagedObjects` reply (`a{oa{sa{sv}}}`).
fn parse_managed_objects(message: &Message) -> Option<BluetoothState> {
    let mut body = Reader::new(&message.body, message.big_endian);
    let objects_len = body.u32()? as usize;
    if objects_len == 0 {
        return Some(BluetoothState::default());
    }
    body.align(8)?;
    let objects_end = body.pos().checked_add(objects_len)?;

    let mut adapter_found = false;
    let mut powered = false;
    let mut devices = Vec::new();

    while body.pos() < objects_end {
        body.align(8)?;
        body.string()?;

        let interfaces_len = body.u32()? as usize;
        body.align(8)?;
        let interfaces_end = body.pos().checked_add(interfaces_len)?;

        while body.pos() < interfaces_end {
            body.align(8)?;
            let interface = body.string()?;

            let properties_len = body.u32()? as usize;
            body.align(8)?;
            let properties_end = body.pos().checked_add(properties_len)?;

            let mut is_powered = false;
            let mut is_connected = false;
            let mut alias = None;
            let mut name = None;

            while body.pos() < properties_end {
                body.align(8)?;
                let key = body.string()?;
                match (key, body.variant()?) {
                    ("Powered", Basic::Bool(value)) => is_powered = value,
                    ("Connected", Basic::Bool(value)) => is_connected = value,
                    ("Alias", Basic::Text(value)) => alias = Some(cap_device_label(value)),
                    ("Name", Basic::Text(value)) => name = Some(cap_device_label(value)),
                    _ => {}
                }
            }

            match interface {
                "org.bluez.Adapter1" => {
                    adapter_found = true;
                    powered |= is_powered;
                }
                "org.bluez.Device1" if is_connected => {
                    devices.push(
                        alias
                            .or(name)
                            .unwrap_or_else(|| "UNKNOWN DEVICE".to_string()),
                    );
                }
                _ => {}
            }
        }
    }

    devices.sort();
    devices.dedup();

    Some(BluetoothState {
        powered: adapter_found.then_some(powered),
        devices,
    })
}

#[cfg(test)]
mod tests {
    use std::{
        process::Command,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
    };

    use super::*;
    use crate::{
        bus::{Address, parse_addresses, unescape, wait_fd},
        dbus_fixtures as fx,
    };
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        path::PathBuf,
    };

    fn unhex(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
            .collect()
    }

    fn decode(hex: &str) -> Message {
        let bytes = unhex(hex);
        assert_eq!(wire::message_len(&bytes).unwrap(), Some(bytes.len()));
        wire::parse_message(&bytes).expect("reference message decodes")
    }

    /// A `Bus` over one end of a socket pair, plus the other end.
    fn bus_pair() -> (Bus, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let bus = Bus {
            stream: ours,
            inbuf: Vec::new(),
            start: 0,
            queued: Vec::new(),
            serial: 0,
            unique_name: String::new(),
        };
        (bus, theirs)
    }

    /// Everything the bar wrote to the peer, decoded.
    fn sent_messages(peer: &mut UnixStream) -> Vec<Message> {
        peer.set_nonblocking(true).unwrap();
        let mut bytes = Vec::new();
        let _ = peer.read_to_end(&mut bytes);

        let mut messages = Vec::new();
        while let Ok(Some(len)) = wire::message_len(&bytes) {
            messages.push(wire::parse_message(&bytes[..len]).unwrap());
            bytes.drain(..len);
        }
        messages
    }

    fn reply_with_managed_objects(reply_serial: u32) -> Message {
        let managed = decode(fx::MANAGED_OBJECTS);
        Message {
            kind: wire::METHOD_RETURN,
            reply_serial: Some(reply_serial),
            signature: managed.signature,
            body: managed.body,
            ..Message::default()
        }
    }

    #[test]
    fn reference_messages_decode() {
        let hello = decode(fx::HELLO_CALL);
        assert_eq!(hello.kind, wire::METHOD_CALL);
        assert_eq!(hello.member.as_deref(), Some("Hello"));
        assert_eq!(hello.sender.as_deref(), Some(":1.1"));
        assert_eq!(hello.serial, 1);

        let reply = decode(fx::HELLO_REPLY);
        assert_eq!(reply.kind, wire::METHOD_RETURN);
        assert_eq!(reply.reply_serial, Some(1));
        assert_eq!(reply.signature, "s");

        let acquired = decode(fx::NAME_ACQUIRED);
        assert_eq!(acquired.kind, wire::SIGNAL);
        assert_eq!(acquired.member.as_deref(), Some("NameAcquired"));

        let error = decode(fx::ERROR_REPLY);
        assert_eq!(error.kind, wire::ERROR);
        assert!(
            error
                .error_name
                .as_deref()
                .is_some_and(|name| name.starts_with("org.freedesktop.DBus.Error."))
        );
    }

    #[test]
    fn notify_counts_only_new_notifications() {
        let new = decode(fx::NOTIFY_NEW);
        let update = decode(fx::NOTIFY_UPDATE);

        // dbus-send cannot build `a{sv}` hints, so the tail differs from a real
        // client. Only the leading `su` matters: nothing past it is read.
        assert!(new.signature.starts_with("susss"));
        assert_eq!(notification_replaces_id(&new), Some(0));
        assert_eq!(notification_replaces_id(&update), Some(42));

        assert!(is_new_notification(&new));
        assert!(!is_new_notification(&update));
        assert!(!is_new_notification(&decode(fx::HELLO_CALL)));
    }

    #[test]
    fn only_displayed_bluez_properties_trigger_a_refresh() {
        assert!(is_relevant_bluez_change(&decode(
            fx::PROPS_DEVICE_CONNECTED
        )));
        assert!(is_relevant_bluez_change(&decode(fx::PROPS_ADAPTER_POWERED)));
        // RSSI alone changes constantly during discovery and is never shown.
        assert!(!is_relevant_bluez_change(&decode(fx::PROPS_DEVICE_RSSI)));
    }

    #[test]
    fn managed_objects_reference_payload() {
        let state = parse_managed_objects(&decode(fx::MANAGED_OBJECTS)).unwrap();

        assert_eq!(state.powered, Some(true));
        // The alias wins over the name, the unnamed device gets a placeholder,
        // and the disconnected mouse is left out.
        assert_eq!(state.devices, ["Headset", "Keyboard", "UNKNOWN DEVICE"]);
    }

    #[test]
    fn empty_managed_objects_is_an_empty_state() {
        let message = Message {
            kind: wire::METHOD_RETURN,
            body: vec![0; 4],
            ..Message::default()
        };
        assert_eq!(
            parse_managed_objects(&message),
            Some(BluetoothState::default())
        );
    }

    /// Corrupts and truncates every reference message. Nothing may panic.
    #[test]
    fn hostile_bytes_never_panic() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let originals = [
            fx::HELLO_CALL,
            fx::ERROR_REPLY,
            fx::NOTIFY_NEW,
            fx::PROPS_DEVICE_CONNECTED,
            fx::PROPS_DEVICE_RSSI,
            fx::MANAGED_OBJECTS,
        ];

        for hex in originals {
            let original = unhex(hex);
            for round in 0..1500 {
                let mut bytes = original.clone();
                for _ in 0..=(round % 4) {
                    let index = next() as usize % bytes.len();
                    bytes[index] = next() as u8;
                }
                if round % 5 == 0 {
                    bytes.truncate(next() as usize % bytes.len());
                }

                if let Ok(Some(len)) = wire::message_len(&bytes)
                    && len <= bytes.len()
                    && let Some(message) = wire::parse_message(&bytes[..len])
                {
                    let _ = is_new_notification(&message);
                    let _ = is_relevant_bluez_change(&message);
                    let _ = parse_managed_objects(&message);
                }
            }
        }
    }

    #[test]
    fn receive_reassembles_split_messages_and_reports_eof() {
        let (mut bus, mut peer) = bus_pair();
        let first = unhex(fx::NOTIFY_NEW);

        peer.write_all(&first[..10]).unwrap();
        let (messages, dead) = bus.receive();
        assert!(messages.is_empty() && !dead);

        peer.write_all(&first[10..]).unwrap();
        peer.write_all(&unhex(fx::NOTIFY_UPDATE)).unwrap();
        let (messages, dead) = bus.receive();
        assert_eq!(messages.len(), 2);
        assert!(!dead);
        assert!(is_new_notification(&messages[0]));
        assert!(!is_new_notification(&messages[1]));

        drop(peer);
        let (messages, dead) = bus.receive();
        assert!(messages.is_empty() && dead);
    }

    #[test]
    fn a_peer_that_is_not_dbus_is_dropped() {
        let (mut bus, mut peer) = bus_pair();
        peer.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();

        let (messages, dead) = bus.receive();
        assert!(messages.is_empty());
        assert!(dead);
    }

    #[test]
    fn bluez_refreshes_run_one_at_a_time() {
        let (bus, mut peer) = bus_pair();
        let mut system = SystemBus::new(bus);

        assert!(system.handle(&decode(fx::PROPS_DEVICE_CONNECTED)).is_none());
        assert!(matches!(
            system.pending.get(&1),
            Some(SysPending::Bluetooth)
        ));

        // A second change while the call is in flight is remembered, not sent.
        assert!(system.handle(&decode(fx::PROPS_ADAPTER_POWERED)).is_none());
        assert!(system.bt_queued);
        // An irrelevant one is ignored outright.
        assert!(system.handle(&decode(fx::PROPS_DEVICE_RSSI)).is_none());

        let calls = sent_messages(&mut peer);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].member.as_deref(), Some("GetManagedObjects"));
        assert_eq!(calls[0].serial, 1);

        // A reply for some other call changes nothing.
        let stray = Message {
            kind: wire::METHOD_RETURN,
            reply_serial: Some(99),
            ..Message::default()
        };
        assert!(system.handle(&stray).is_none());
        assert!(matches!(
            system.pending.get(&1),
            Some(SysPending::Bluetooth)
        ));

        // The real reply yields a snapshot and sends the queued refresh.
        let state = system.handle(&reply_with_managed_objects(1)).unwrap();
        assert_eq!(state.powered, Some(true));
        assert!(matches!(
            system.pending.get(&2),
            Some(SysPending::Bluetooth)
        ));
        assert!(!system.bt_queued);
        assert_eq!(sent_messages(&mut peer).len(), 1);

        // An error reply (BlueZ went away) clears the call without a snapshot.
        let failure = Message {
            kind: wire::ERROR,
            reply_serial: Some(2),
            ..Message::default()
        };
        assert!(system.handle(&failure).is_none());
        assert!(system.pending.is_empty());
    }

    #[test]
    fn address_lists_are_parsed() {
        assert_eq!(
            parse_addresses("unix:path=/run/user/1000/bus"),
            [Address::Path(PathBuf::from("/run/user/1000/bus"))]
        );
        assert_eq!(
            parse_addresses("unix:path=/tmp/a%20b,guid=0123"),
            [Address::Path(PathBuf::from("/tmp/a b"))]
        );
        assert_eq!(
            parse_addresses("unix:abstract=/tmp/dbus-XYZ,guid=1"),
            [Address::Abstract(b"/tmp/dbus-XYZ".to_vec())]
        );
        // Unsupported transports are skipped; the next entry is still used.
        assert_eq!(
            parse_addresses("tcp:host=example,port=1;unix:path=/x"),
            [Address::Path(PathBuf::from("/x"))]
        );
        assert!(parse_addresses("tcp:host=example").is_empty());
        assert!(parse_addresses("unix:guid=only").is_empty());
    }

    #[test]
    fn bad_escapes_are_kept_literally() {
        assert_eq!(unescape("a%zzb"), b"a%zzb");
        assert_eq!(unescape("100%"), b"100%");
        assert_eq!(unescape("%41%2f"), b"A/");
    }

    fn settle(monitor: &mut DbusMonitor, how_long: Duration, notes: &mut u32, changed: &mut bool) {
        let end = Instant::now() + how_long;
        while Instant::now() < end {
            if monitor.pump_session() {
                *notes = monitor.notification_count();
            }
            *changed |= monitor.pump_system();
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Runs the real client against a real `dbus-daemon`, with a fake BlueZ
    /// and `dbus-send` producing the traffic. Run by hand:
    ///
    /// ```text
    /// dbus-run-session -- sh -c 'DBUS_SYSTEM_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS \
    ///     cargo test live_private_bus -- --ignored --nocapture'
    /// ```
    #[test]
    #[ignore = "needs a private dbus-daemon, see the doc comment"]
    fn live_private_bus_end_to_end() {
        assert!(
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
                && std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS").is_some(),
            "set both bus addresses to the private bus"
        );

        // Fake BlueZ: owns org.bluez and answers GetManagedObjects.
        let mut fake = Bus::open(&system_addresses()).unwrap();
        let mut flags = wire::body_string("org.bluez");
        flags.resize(16, 0);
        flags.extend_from_slice(&0u32.to_le_bytes());
        fake.request(
            &Call {
                destination: "org.freedesktop.DBus",
                path: "/org/freedesktop/DBus",
                interface: "org.freedesktop.DBus",
                member: "RequestName",
                signature: "su",
                body: flags,
            },
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap();

        let served = Arc::new(Mutex::new(decode(fx::MANAGED_OBJECTS).body));
        let queries = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (emit, outbox) = mpsc::channel::<Vec<u8>>();

        let service = {
            let (served, queries, stop) = (served.clone(), queries.clone(), stop.clone());
            thread::spawn(move || {
                let mut serial = 100;
                while !stop.load(Ordering::Relaxed) {
                    let _ = wait_fd(
                        fake.stream.as_raw_fd(),
                        libc::POLLIN,
                        Instant::now() + Duration::from_millis(20),
                    );
                    let (messages, dead) = fake.receive();

                    for message in messages {
                        if message.kind == wire::METHOD_CALL
                            && message.member.as_deref() == Some("GetManagedObjects")
                        {
                            queries.fetch_add(1, Ordering::SeqCst);
                            serial += 1;
                            let body = served.lock().unwrap().clone();
                            let reply = wire::encode_method_return(
                                serial,
                                message.serial,
                                message.sender.as_deref().unwrap(),
                                "a{oa{sa{sv}}}",
                                &body,
                            );
                            fake.send(&reply).unwrap();
                        }
                    }
                    while let Ok(raw) = outbox.try_recv() {
                        fake.send(&raw).unwrap();
                    }
                    if dead {
                        break;
                    }
                }
            })
        };

        let signal = |fixture: &str, path: &str| {
            wire::encode_signal(
                7,
                path,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                "sa{sv}as",
                &decode(fixture).body,
            )
        };

        let mut monitor = DbusMonitor::start(BusNeeds {
            bluetooth: true,
            notifications: true,
            ..Default::default()
        })
        .expect("both buses connect");
        let (mut notes, mut changed) = (0, false);

        // Initial BlueZ state came from the fake service.
        let initial = monitor.bluetooth_snapshot();
        assert_eq!(initial.powered, Some(true));
        assert_eq!(initial.devices, ["Headset", "Keyboard", "UNKNOWN DEVICE"]);
        assert_eq!(queries.load(Ordering::SeqCst), 1);

        // libdbus sends two new notifications and one update of an old one.
        for id in ["0", "42", "0"] {
            Command::new("dbus-send")
                .args([
                    "--session",
                    "--type=method_call",
                    "--dest=org.freedesktop.Notifications",
                    "/org/freedesktop/Notifications",
                    "org.freedesktop.Notifications.Notify",
                    "string:live-test",
                    &format!("uint32:{id}"),
                    "string:icon",
                    "string:Summary",
                    "string:Body",
                    "array:string:",
                    "dict:string:string:",
                    "int32:-1",
                ])
                .output()
                .expect("dbus-send runs");
        }
        settle(
            &mut monitor,
            Duration::from_millis(500),
            &mut notes,
            &mut changed,
        );
        assert_eq!(notes, 2, "two new notifications, one update ignored");

        // A change nobody displays must not cost a BlueZ query.
        emit.send(signal(fx::PROPS_DEVICE_RSSI, "/org/bluez/hci0/dev_AA"))
            .unwrap();
        settle(
            &mut monitor,
            Duration::from_millis(400),
            &mut notes,
            &mut changed,
        );
        assert_eq!(queries.load(Ordering::SeqCst), 1);
        assert!(!changed);

        // A connection change does: the adapter is now gone from BlueZ.
        *served.lock().unwrap() = vec![0; 8];
        emit.send(signal(fx::PROPS_DEVICE_CONNECTED, "/org/bluez/hci0/dev_AA"))
            .unwrap();
        settle(
            &mut monitor,
            Duration::from_millis(500),
            &mut notes,
            &mut changed,
        );
        assert_eq!(queries.load(Ordering::SeqCst), 2);
        assert!(changed);
        assert_eq!(monitor.bluetooth_snapshot(), BluetoothState::default());

        stop.store(true, Ordering::Relaxed);
        service.join().unwrap();
    }
}
