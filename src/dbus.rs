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
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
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

/// Live D-Bus state for Bluetooth and notification method calls.
pub(crate) struct DbusMonitor {
    session: Option<Bus>,
    system: Option<SystemBus>,
    /// Notifications seen and not yet taken by the caller.
    notifications: u32,
    bluetooth: BluetoothState,
}

/// Snapshot of BlueZ adapter and connected-device state.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BluetoothState {
    pub(crate) powered: Option<bool>,
    pub(crate) devices: Vec<String>,
}

impl DbusMonitor {
    /// Connects to whichever buses are available. Returns `None` when neither
    /// the session bus nor the system bus can be used.
    pub(crate) fn start() -> Option<Self> {
        let session = open_session_monitor()
            .map_err(|error| eprintln!("Hyprrust: notification monitor unavailable: {error}"))
            .ok();

        let (system, bluetooth) = match open_system() {
            Ok((system, bluetooth)) => (Some(system), bluetooth),
            Err(error) => {
                eprintln!("Hyprrust: Bluetooth unavailable: {error}");
                (None, BluetoothState::default())
            }
        };

        if session.is_none() && system.is_none() {
            return None;
        }

        let mut monitor = Self {
            session,
            system,
            notifications: 0,
            bluetooth,
        };

        // Messages that arrived together with the last handshake reply are
        // already buffered, so the socket will not report them as readable.
        monitor.absorb_session();
        monitor.pump_system();
        Some(monitor)
    }

    pub(crate) fn session_fd(&self) -> Option<RawFd> {
        self.session.as_ref().map(|bus| bus.stream.as_raw_fd())
    }

    pub(crate) fn system_fd(&self) -> Option<RawFd> {
        self.system
            .as_ref()
            .map(|system| system.bus.stream.as_raw_fd())
    }

    /// Reads pending session-bus traffic and returns newly seen notifications.
    pub(crate) fn pump_session(&mut self) -> u32 {
        self.absorb_session();
        self.take_notifications()
    }

    /// Reads pending system-bus traffic. Returns true when the Bluetooth
    /// snapshot changed.
    pub(crate) fn pump_system(&mut self) -> bool {
        let Some(system) = self.system.as_mut() else {
            return false;
        };

        let (messages, dead) = system.bus.receive();
        let mut changed = false;
        for message in &messages {
            if let Some(next) = system.handle(message)
                && next != self.bluetooth
            {
                self.bluetooth = next;
                changed = true;
            }
        }

        if dead {
            eprintln!("Hyprrust: system bus closed; Bluetooth state stays as it was.");
            self.system = None;
        }
        changed
    }

    pub(crate) fn take_notifications(&mut self) -> u32 {
        std::mem::take(&mut self.notifications)
    }

    pub(crate) fn bluetooth_snapshot(&self) -> BluetoothState {
        self.bluetooth.clone()
    }

    fn absorb_session(&mut self) {
        let Some(bus) = self.session.as_mut() else {
            return;
        };

        let (messages, dead) = bus.receive();
        let new = messages.iter().filter(|m| is_new_notification(m)).count();
        self.notifications = self.notifications.saturating_add(new as u32);

        if dead {
            eprintln!("Hyprrust: session bus closed; notification count stops.");
            self.session = None;
        }
    }
}

/// The system-bus half: BlueZ queries with at most one call in flight.
struct SystemBus {
    bus: Bus,
    pending: Option<u32>,
    refresh_queued: bool,
}

impl SystemBus {
    /// Handles one message. Returns a new snapshot when a query completed.
    fn handle(&mut self, message: &Message) -> Option<BluetoothState> {
        match message.kind {
            wire::SIGNAL if is_relevant_bluez_change(message) => {
                self.request_refresh();
                None
            }
            wire::METHOD_RETURN | wire::ERROR
                if message.reply_serial.is_some() && message.reply_serial == self.pending =>
            {
                self.pending = None;
                let next = (message.kind == wire::METHOD_RETURN)
                    .then(|| parse_managed_objects(message))
                    .flatten();

                // A change arrived while the query ran, so its answer may
                // already be stale. This coalesces bursts into one more query.
                if std::mem::take(&mut self.refresh_queued) {
                    self.request_refresh();
                }
                next
            }
            _ => None,
        }
    }

    fn request_refresh(&mut self) {
        if self.pending.is_some() {
            self.refresh_queued = true;
            return;
        }

        match self.bus.call(&get_managed_objects()) {
            Ok(serial) => self.pending = Some(serial),
            Err(error) => eprintln!("Hyprrust: Bluetooth refresh failed: {error}"),
        }
    }
}

fn get_managed_objects() -> Call<'static> {
    Call {
        destination: "org.bluez",
        path: "/",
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

/// Connects to the session bus and turns the connection into a monitor that
/// only receives `Notify` calls.
///
/// Other clients' method calls are only delivered in monitor mode; an ordinary
/// match rule would just see calls addressed to this process.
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

/// Connects to the system bus, subscribes to BlueZ changes, and reads the
/// initial state. BlueZ being absent is not an error: the state stays empty.
fn open_system() -> io::Result<(SystemBus, BluetoothState)> {
    let mut bus = Bus::open(&system_addresses())?;
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;

    // Server-side `arg0` filters keep unrelated BlueZ traffic (media players,
    // transports) from waking the bar.
    for interface in ["org.bluez.Device1", "org.bluez.Adapter1"] {
        let rule = format!("{BLUEZ_PROPERTIES_RULE},arg0='{interface}'");
        bus.request(&add_match(&rule), deadline)?;
    }

    let state = bus
        .request(
            &get_managed_objects(),
            Instant::now() + INITIAL_QUERY_TIMEOUT,
        )
        .ok()
        .and_then(|reply| parse_managed_objects(&reply))
        .unwrap_or_default();

    let system = SystemBus {
        bus,
        pending: None,
        refresh_queued: false,
    };
    Ok((system, state))
}

/// A `Notify` call with `replaces_id == 0` is a new notification. A non-zero
/// id updates an existing one, and counting it would inflate the counter on
/// every progress update.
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
    use std::{os::unix::net::UnixStream, path::PathBuf};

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
        let mut system = SystemBus {
            bus,
            pending: None,
            refresh_queued: false,
        };

        assert!(system.handle(&decode(fx::PROPS_DEVICE_CONNECTED)).is_none());
        assert_eq!(system.pending, Some(1));

        // A second change while the call is in flight is remembered, not sent.
        assert!(system.handle(&decode(fx::PROPS_ADAPTER_POWERED)).is_none());
        assert!(system.refresh_queued);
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
        assert_eq!(system.pending, Some(1));

        // The real reply yields a snapshot and sends the queued refresh.
        let state = system.handle(&reply_with_managed_objects(1)).unwrap();
        assert_eq!(state.powered, Some(true));
        assert_eq!(system.pending, Some(2));
        assert!(!system.refresh_queued);
        assert_eq!(sent_messages(&mut peer).len(), 1);

        // An error reply (BlueZ went away) clears the call without a snapshot.
        let failure = Message {
            kind: wire::ERROR,
            reply_serial: Some(2),
            ..Message::default()
        };
        assert!(system.handle(&failure).is_none());
        assert_eq!(system.pending, None);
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
            *notes += monitor.pump_session();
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

        let mut monitor = DbusMonitor::start().expect("both buses connect");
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
