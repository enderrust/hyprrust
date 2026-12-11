//! D-Bus connections for session and system bus features.
//!
//! Non-blocking Unix sockets are polled by the main loop next to the
//! Wayland and Hyprland sockets. There are no worker threads and no async
//! runtime. The handshake at startup is bounded by a short timeout so a
//! stuck bus cannot hang the bar.
//!
//! - Session bus: notification server (when the name is ours), MPRIS
//!   players, and the StatusNotifier tray host. A separate monitor
//!   connection exists only while another daemon owns the notification
//!   name; it is drained but its traffic is not counted (see
//!   `notification_count`).
//! - System bus: BlueZ `PropertiesChanged` signals for adapters and devices
//!   trigger one `GetManagedObjects` call at a time; NetworkManager and
//!   logind live in `system.rs`.

use std::{
    io,
    os::fd::{AsRawFd, RawFd},
    time::{Duration, Instant},
};

use crate::{
    bus::{Bus, session_addresses},
    wire::{self, Basic, Call, Message},
};

/// Total budget for one (re)connect attempt across all buses, so a
/// hung endpoint cannot freeze the event loop for the sum of every
/// individual handshake deadline.
pub(crate) const RECONNECT_BUDGET: Duration = Duration::from_secs(3);
/// Unanswered calls older than this are dropped from pending maps.
pub(crate) const PENDING_TIMEOUT: Duration = Duration::from_secs(5);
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
        fn flag_source(source: &str, needs: &mut BusNeeds) {
            if source.starts_with("media.") {
                needs.media = true;
            } else if source.starts_with("notifications.") {
                needs.notifications = true;
            } else if source.starts_with("bluetooth.") {
                needs.bluetooth = true;
            } else if source.starts_with("network.") {
                needs.network = true;
            }
        }
        for module in &config.runtime_modules {
            match module.kind {
                ModuleKind::Bluetooth => needs.bluetooth = true,
                ModuleKind::Notifications => needs.notifications = true,
                ModuleKind::Media => needs.media = true,
                ModuleKind::Tray => needs.tray = true,
                ModuleKind::Network => needs.network = true,
                _ => {}
            }
            // Generic source= modules need the same workers as typed ones.
            if let Some(source) = module.source.as_deref() {
                flag_source(source, &mut needs);
            }
        }
        // The built-in network popup is keybind-reachable with no
        // module or [[popup]] reference, so the system bus must be up
        // whenever it could be opened.
        needs.network = true;
        for popup in &config.popups {
            match popup.source.trim() {
                "media" => needs.media = true,
                "notifications" => needs.notifications = true,
                "bluetooth" => needs.bluetooth = true,
                "network" => needs.network = true,
                // Control toggles drive network/bluetooth/audio state and
                // read the notifications silent flag.
                "control" => {
                    needs.network = true;
                    needs.bluetooth = true;
                    needs.notifications = true;
                }
                _ => {}
            }
        }
        needs
    }

    fn any(self) -> bool {
        self.bluetooth || self.notifications || self.media || self.tray || self.network
    }
}

pub(crate) struct NotifEntry {
    pub(crate) id: u32,
    pub(crate) app: String,
    pub(crate) summary: String,
    pub(crate) body: String,
    pub(crate) expire_at: Option<Instant>,
    pub(crate) actions: Vec<(String, String)>,
}

pub(crate) struct MediaPlayer {
    pub(crate) service: String,
    pub(crate) info: crate::metrics::MediaInfo,
}

pub(crate) struct TrayEntry {
    pub(crate) key: String,
    pub(crate) service: String,
    pub(crate) path: String,
    pub(crate) icon: Option<crate::metrics::TrayIcon>,
    pub(crate) icon_name: Option<String>,
    pub(crate) attention_icon_name: Option<String>,
    pub(crate) menu_path: Option<String>,
}

pub(crate) enum SessionPending {
    MediaInfo(String),
    TrayInfo(String),
    TrayMenu(String, i32),
    TrayList,
    /// A tray `Activate` awaiting its reply; on error we retry with
    /// `SecondaryActivate` (ayatana items like Steam lack `Activate`).
    TrayActivate(String, i32, i32),
}

/// Snapshot of BlueZ adapter and connected-device state.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BluetoothState {
    pub(crate) powered: Option<bool>,
    pub(crate) devices: Vec<String>,
    /// Object path of the first BlueZ adapter (for power toggles).
    pub(crate) adapter_path: String,
}

/// Live D-Bus state: Bluetooth, notifications, media players, tray items,
/// and the NetworkManager snapshot.
pub(crate) struct DbusMonitor {
    /// Normal session connection: notification server, MPRIS, tray host.
    pub(crate) needs: BusNeeds,
    pub(crate) session_retry: Instant,
    pub(crate) system_retry: Instant,
    pub(crate) session: Option<Bus>,
    /// Monitor-mode fallback connection, present only while another
    /// server owns `org.freedesktop.Notifications`.
    pub(crate) session_monitor: Option<Bus>,
    system: Option<crate::system::SystemBus>,
    bluetooth: BluetoothState,
    pub(crate) notif_owned: bool,
    /// True when we own `org.kde.StatusNotifierWatcher` (queued
    /// RequestName granted immediately or later via NameAcquired).
    pub(crate) watcher_owned: bool,
    /// True once a StatusNotifier host (us) registered with the watcher.
    pub(crate) tray_host_registered: bool,
    /// Notification DND flag (see `toggle_notifications_silent`).
    pub(crate) silent: bool,
    pub(crate) notif_entries: Vec<NotifEntry>,
    pub(crate) next_notif_id: u32,
    pub(crate) media_players: Vec<MediaPlayer>,
    pub(crate) media_queued: Vec<String>,
    /// In-flight session calls by serial, with send time for expiry
    /// sweeps (a service that never replies must not wedge refreshes).
    pub(crate) session_pending:
        std::collections::HashMap<u32, (SessionPending, std::time::Instant)>,
    pub(crate) tray_queued: Vec<String>,
    // Tray entries keep connection details; only icon-bearing ones surface.
    pub(crate) tray_entries: Vec<TrayEntry>,
    pub(crate) menu_return: Option<(String, Vec<String>, Vec<i32>)>,
    pub(crate) menu_return_ids: Vec<i32>,
    pub(crate) menu_target: Option<(String, String)>,
    pub(crate) menu_nodes: Vec<crate::session::MenuNode>,
    pub(crate) menu_stack: Vec<i32>,
    pub(crate) menu_parent_id: i32,
    pub(crate) menu_entry_key: Option<String>,
}

impl DbusMonitor {
    /// Connects only the buses the enabled features need. Returns `None`
    /// when no feature uses D-Bus or every needed bus is unavailable.
    pub(crate) fn start(needs: BusNeeds) -> Option<Self> {
        if !needs.any() {
            return None;
        }

        let deadline = Instant::now() + RECONNECT_BUDGET;
        let (session, session_monitor, notif_owned, watcher_owned) =
            open_session_buses(needs, deadline);

        let (system, bluetooth) = if needs.bluetooth || needs.network {
            match crate::system::open_system(needs, deadline) {
                Ok(pair) => (Some(pair.0), pair.1),
                Err(error) => {
                    eprintln!("Hyprrust: system bus unavailable: {error}");
                    (None, BluetoothState::default())
                }
            }
        } else {
            (None, BluetoothState::default())
        };

        let mut monitor = Self {
            session,
            session_monitor,
            system,
            needs,
            session_retry: Instant::now() + Duration::from_secs(5),
            system_retry: Instant::now() + Duration::from_secs(5),
            bluetooth,
            notif_owned,
            watcher_owned,
            tray_host_registered: false,
            silent: false,
            notif_entries: Vec::new(),
            next_notif_id: 1,
            media_players: Vec::new(),
            media_queued: Vec::new(),
            session_pending: std::collections::HashMap::new(),
            tray_queued: Vec::new(),
            tray_entries: Vec::new(),
            menu_return: None,
            menu_return_ids: Vec::new(),
            menu_nodes: Vec::new(),
            menu_stack: Vec::new(),
            menu_parent_id: 0,
            menu_entry_key: None,
            menu_target: None,
        };
        if needs.media {
            monitor.enumerate_players();
        }
        if needs.tray {
            monitor.enumerate_tray();
        }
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

    /// Reconnects buses that died (or were unavailable at startup),
    /// throttled to one attempt per 5 s per bus. Returns true when the
    /// Bluetooth snapshot changed as a side effect.
    pub(crate) fn tick_reconnect(&mut self, now: Instant) -> bool {
        let mut bt_changed = false;
        // One shared budget for every bus this tick tries to reopen.
        let deadline = now + RECONNECT_BUDGET;
        let wants_session = self.needs.notifications || self.needs.media || self.needs.tray;
        if wants_session && self.session.is_none() && now >= self.session_retry {
            let (session, monitor_bus, owned, watcher_owned) =
                open_session_buses(self.needs, deadline);
            if session.is_some() || monitor_bus.is_some() {
                eprintln!("Hyprrust: session bus reconnected.");
                self.session = session;
                self.session_monitor = monitor_bus;
                self.notif_owned = owned;
                self.watcher_owned = watcher_owned;
                if self.needs.media {
                    self.enumerate_players();
                }
                if self.needs.tray {
                    self.enumerate_tray();
                }
            } else {
                self.session_retry = now + Duration::from_secs(5);
            }
        } else if self.needs.notifications
            && !self.notif_owned
            && self.session_monitor.is_none()
            && self.session.is_some()
            && now >= self.session_retry
        {
            match open_session_monitor(deadline) {
                Ok(bus) => {
                    eprintln!("Hyprrust: session monitor reconnected.");
                    self.session_monitor = Some(bus);
                }
                Err(_) => {
                    self.session_retry = now + Duration::from_secs(5);
                }
            }
        }
        if (self.needs.bluetooth || self.needs.network)
            && self.system.is_none()
            && now >= self.system_retry
        {
            match crate::system::open_system(self.needs, deadline) {
                Ok((system, bluetooth)) => {
                    eprintln!("Hyprrust: system bus reconnected.");
                    self.system = Some(system);
                    if bluetooth != self.bluetooth {
                        self.bluetooth = bluetooth;
                        bt_changed = true;
                    }
                }
                Err(_) => {
                    self.system_retry = now + Duration::from_secs(5);
                }
            }
        }
        bt_changed
    }

    /// Reads pending session-bus traffic. Returns true when any session
    /// snapshot (notifications, media, tray) changed.
    pub(crate) fn pump_session(&mut self) -> bool {
        // Expire unanswered calls so a hung service cannot wedge
        // refreshes (or leak pending entries) forever.
        let before = self.session_pending.len();
        self.session_pending
            .retain(|_, (_, sent)| sent.elapsed() < PENDING_TIMEOUT);
        let mut changed = before != self.session_pending.len();

        if let Some(bus) = self.session_monitor.as_mut() {
            let (_messages, dead) = bus.receive();
            // Monitored Notify calls (owned by another daemon) are not
            // counted: without owning the name we cannot list them.
            if dead {
                eprintln!("Hyprrust: session monitor closed; will reconnect.");
                self.session_monitor = None;
                self.session_retry = Instant::now() + Duration::from_secs(5);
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
            eprintln!("Hyprrust: session bus closed; will reconnect.");
            self.session = None;
            self.notif_owned = false;
            self.watcher_owned = false;
            self.tray_host_registered = false;
            self.session_retry = Instant::now() + Duration::from_secs(5);
            self.notif_entries.clear();
            self.media_players.clear();
            self.tray_entries.clear();
            self.session_pending.clear();
        }
        changed
    }

    /// Reads pending system-bus traffic. Returns true when the Bluetooth or
    /// network snapshot changed.
    /// Enables/disables NetworkManager wireless (control-center toggle).
    pub(crate) fn set_wireless(&mut self, on: bool) {
        if let Some(system) = self.system.as_mut() {
            system.set_property_bool(
                "org.freedesktop.NetworkManager",
                "/org/freedesktop/NetworkManager",
                "org.freedesktop.NetworkManager",
                "WirelessEnabled",
                on,
            );
        }
    }

    /// Powers the first BlueZ adapter on/off (control-center toggle).
    pub(crate) fn set_bluetooth_powered(&mut self, on: bool) {
        let path = self.bluetooth.adapter_path.clone();
        if path.is_empty() {
            eprintln!("Hyprrust: Bluetooth toggle ignored: no adapter path known");
            return;
        }
        if let Some(system) = self.system.as_mut() {
            system.set_property_bool("org.bluez", &path, "org.bluez.Adapter1", "Powered", on);
        }
    }

    /// Sets backlight brightness via logind (fallback when sysfs is not
    /// user-writable).
    pub(crate) fn set_backlight(&mut self, device: &str, raw: u32) {
        if let Some(system) = self.system.as_mut() {
            system.set_backlight(device, raw);
        }
    }

    pub(crate) fn pump_system(&mut self) -> bool {
        let Some(mut system) = self.system.take() else {
            return false;
        };
        let bt_before = self.bluetooth.clone();
        let net_before = system.network.clone();
        let aps_before = system.aps_snapshot();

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
        let changed = bt_before != self.bluetooth
            || net_before != system.network
            || aps_before != system.aps_snapshot();
        if dead {
            eprintln!("Hyprrust: system bus closed; will reconnect.");
            self.system_retry = Instant::now() + Duration::from_secs(5);
        } else {
            self.system = Some(system);
        }
        changed
    }

    pub(crate) fn bluetooth_snapshot(&self) -> BluetoothState {
        self.bluetooth.clone()
    }

    pub(crate) fn notification_count(&self) -> u32 {
        if self.silent {
            0
        } else if self.notif_owned {
            self.notif_entries.len() as u32
        } else {
            // Another daemon owns org.freedesktop.Notifications: we
            // cannot list or dismiss its notifications, so a passive
            // count would be a badge the panel cannot back up.
            0
        }
    }

    /// Notification DND: while silent, entries are kept but the count
    /// (and thus the bell) reads zero until unsilenced.
    pub(crate) fn notifications_silent(&self) -> bool {
        self.silent
    }

    pub(crate) fn toggle_notifications_silent(&mut self) {
        self.silent = !self.silent;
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

    /// Starts a Wi-Fi access-point listing for the Network popup
    /// (scan + cached APs; results arrive via the system-bus pump).
    pub(crate) fn request_ap_scan(&mut self) {
        if let Some(system) = self.system.as_mut() {
            system.request_access_points();
        }
    }

    /// Access-point snapshot for the Network popup rows.
    pub(crate) fn network_aps_snapshot(&self) -> Vec<crate::system::NetworkAp> {
        self.system
            .as_ref()
            .map(|s| s.aps_snapshot())
            .unwrap_or_default()
    }

    /// Activates an open/saved access point by object path.
    pub(crate) fn activate_network_ap(&mut self, access_point: &str) -> bool {
        self.system
            .as_mut()
            .is_some_and(|system| system.activate_ap(access_point))
    }

    /// Creates and activates a connection for the clicked AP.
    /// Returns true when the call was dispatched.
    pub(crate) fn add_and_activate_network_ap(
        &mut self,
        path: &str,
        ssid: &str,
        password: &str,
    ) -> bool {
        self.system
            .as_mut()
            .is_some_and(|system| system.add_and_activate_ap(path, ssid, password))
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

/// Parses a reply whose body is one `a{sv}` dictionary.
pub(crate) fn parse_dict_message(message: &Message) -> Option<Vec<(String, Basic<'_>)>> {
    let mut reader = wire::Reader::new(&message.body, message.big_endian);
    reader.dict()
}

fn request_name(bus: &mut Bus, name: &str, deadline: Instant) -> bool {
    let reply = bus.request(
        &Call {
            destination: "org.freedesktop.DBus",
            path: "/org/freedesktop/DBus",
            interface: "org.freedesktop.DBus",
            member: "RequestName",
            signature: "su",
            body: wire::body_string_u32(name, 0),
        },
        deadline,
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

pub(crate) fn add_match(rule: &str) -> Call<'static> {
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
/// Opens the normal session bus (notification server name, MPRIS/tray
/// matches) plus the monitor-mode fallback when the name is taken.
fn open_session_buses(
    needs: BusNeeds,
    deadline: Instant,
) -> (Option<Bus>, Option<Bus>, bool, bool) {
    let mut session = None;
    let mut session_monitor = None;
    let mut notif_owned = false;
    let mut watcher_owned = false;

    if needs.notifications || needs.media || needs.tray {
        match Bus::open(&session_addresses()) {
            Ok(mut bus) => {
                if needs.notifications {
                    notif_owned = request_name(&mut bus, "org.freedesktop.Notifications", deadline);
                }
                if needs.media {
                    for rule in [
                        "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',path='/org/mpris/MediaPlayer2',arg0='org.mpris.MediaPlayer2.Player'",
                        "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0prefix='org.mpris.MediaPlayer2.'",
                    ] {
                        let _ = bus.request(&add_match(rule), deadline);
                    }
                }
                if needs.tray {
                    // Queue for the watcher name: granted immediately on a
                    // fresh session, or later via NameAcquired when the
                    // previous watcher exits (handled in session.rs).
                    watcher_owned =
                        request_name(&mut bus, "org.kde.StatusNotifierWatcher", deadline);
                    for rule in [
                        "type='signal',interface='org.kde.StatusNotifierWatcher',member='StatusNotifierItemRegistered'",
                        "type='signal',interface='org.kde.StatusNotifierWatcher',member='StatusNotifierItemUnregistered'",
                        "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',path='/org/kde/StatusNotifierItem',arg0='org.kde.StatusNotifierItem'",
                        // Generic NameOwnerChanged: tray item/host
                        // unique names are unknowable in advance, and
                        // dead-name cleanup (ours or a served watcher's
                        // Unregistered broadcasts) depends on it.
                        "type='signal',interface='org.freedesktop.DBus',member='NameOwnerChanged'",
                    ] {
                        let _ = bus.request(&add_match(rule), deadline);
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
        match open_session_monitor(deadline) {
            Ok(bus) => session_monitor = Some(bus),
            Err(error) => {
                eprintln!("Hyprrust: notification monitor unavailable: {error}");
            }
        }
    }

    (session, session_monitor, notif_owned, watcher_owned)
}

fn open_session_monitor(deadline: Instant) -> io::Result<Bus> {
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
        deadline,
    )?;
    Ok(bus)
}

#[cfg(test)]
fn is_new_notification(message: &Message) -> bool {
    message.kind == wire::METHOD_CALL
        && message.interface.as_deref() == Some("org.freedesktop.Notifications")
        && message.member.as_deref() == Some("Notify")
        && notification_replaces_id(message) == Some(0)
}

/// Reads `replaces_id`, the second field of the `susssasa{sv}i` body.
#[cfg(test)]
fn notification_replaces_id(message: &Message) -> Option<u32> {
    if !message.signature.starts_with("su") {
        return None;
    }

    let mut body = wire::Reader::new(&message.body, message.big_endian);
    body.string()?;
    body.u32()
}

/// Device names come from remote Bluetooth peripherals, so bound their
/// length (and drop control characters) before they reach measuring,
/// fitting, and drawing code.
pub(crate) fn cap_device_label(value: &str) -> String {
    const MAX_CHARS: usize = 128;
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_CHARS)
        .collect()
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
    use crate::bus::system_addresses;
    use crate::system::{SysPending, SystemBus, is_relevant_bluez_change, parse_managed_objects};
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
            Some((SysPending::Bluetooth, _))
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
            Some((SysPending::Bluetooth, _))
        ));

        // The real reply yields a snapshot and sends the queued refresh.
        let state = system.handle(&reply_with_managed_objects(1)).unwrap();
        assert_eq!(state.powered, Some(true));
        assert!(matches!(
            system.pending.get(&2),
            Some((SysPending::Bluetooth, _))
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
