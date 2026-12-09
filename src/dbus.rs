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
    ffi::OsStr,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixStream},
        },
    },
    path::PathBuf,
    time::{Duration, Instant},
};

use crate::wire::{self, Basic, Call, Message, Reader};

/// Upper bound for the whole startup handshake of one bus.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the first BlueZ query may take; BlueZ can be started on demand.
const INITIAL_QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// Bound for writing one small request into a full socket.
const SEND_TIMEOUT: Duration = Duration::from_millis(250);
/// Reads per wakeup, so a flood on one bus cannot starve the main loop.
const MAX_READS_PER_WAKE: usize = 64;
/// Messages drained per wakeup; excess stays buffered for the next wake.
const MAX_MESSAGES_PER_WAKE: usize = 256;
/// Non-reply messages held while waiting for a reply; excess is dropped.
const MAX_QUEUED_MESSAGES: usize = 256;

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

/// One authenticated, non-blocking connection to a bus.
struct Bus {
    stream: UnixStream,
    inbuf: Vec<u8>,
    /// Start of unread bytes inside `inbuf`; consumed bytes are compacted in
    /// batches instead of drained per message.
    start: usize,
    /// Messages read while waiting for a reply, delivered by the next `receive`.
    queued: Vec<Message>,
    serial: u32,
}

impl Bus {
    /// Connects, authenticates with `EXTERNAL`, and calls `Hello`.
    fn open(addresses: &[Address]) -> io::Result<Self> {
        let stream = connect_any(addresses)?;
        stream.set_nonblocking(true)?;

        let mut bus = Self {
            stream,
            inbuf: Vec::new(),
            start: 0,
            queued: Vec::new(),
            serial: 0,
        };
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;

        // The first byte of a connection must be NUL. EXTERNAL proves the
        // identity with the numeric uid, sent as hex-encoded ASCII.
        let uid = unsafe { libc::geteuid() }.to_string();
        let hex: String = uid.bytes().map(|byte| format!("{byte:02x}")).collect();
        bus.send(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())?;

        let line = bus.read_line(deadline)?;
        if !line.starts_with("OK") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("authentication refused: {line}"),
            ));
        }
        bus.send(b"BEGIN\r\n")?;

        bus.request(
            &Call {
                destination: "org.freedesktop.DBus",
                path: "/org/freedesktop/DBus",
                interface: "org.freedesktop.DBus",
                member: "Hello",
                signature: "",
                body: Vec::new(),
            },
            deadline,
        )?;
        Ok(bus)
    }

    /// Sends a call and returns its serial.
    fn call(&mut self, call: &Call<'_>) -> io::Result<u32> {
        self.serial = self.serial.wrapping_add(1).max(1);
        let serial = self.serial;
        self.send(&wire::encode_call(serial, call))?;
        Ok(serial)
    }

    /// Sends a call and waits for its reply. An error reply becomes `Err`.
    fn request(&mut self, call: &Call<'_>, deadline: Instant) -> io::Result<Message> {
        let serial = self.call(call)?;
        let reply = self.wait_reply(serial, deadline)?;
        if reply.kind == wire::ERROR {
            let name = reply.error_name.as_deref().unwrap_or("unknown error");
            return Err(io::Error::other(name.to_owned()));
        }
        Ok(reply)
    }

    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        let deadline = Instant::now() + SEND_TIMEOUT;
        let mut sent = 0;

        while sent < bytes.len() {
            match self.stream.write(&bytes[sent..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => sent += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if !wait_fd(self.stream.as_raw_fd(), libc::POLLOUT, deadline)? {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Reads once. `Ok(None)` means nothing is available, `Ok(Some(0))` EOF.
    fn fill_once(&mut self) -> io::Result<Option<usize>> {
        // Compact consumed bytes in batches so a burst of small messages does
        // not turn the read loop into quadratic memmoves.
        if self.start >= 64 * 1024 {
            self.inbuf.drain(..self.start);
            self.start = 0;
        }

        let mut chunk = [0u8; 8192];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(count) => {
                    self.inbuf.extend_from_slice(&chunk[..count]);
                    return Ok(Some(count));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(error) => return Err(error),
            }
        }
    }

    /// Reads one line of the text authentication phase.
    fn read_line(&mut self, deadline: Instant) -> io::Result<String> {
        loop {
            if let Some(end) = self.buffered().windows(2).position(|pair| pair == b"\r\n") {
                let line = String::from_utf8_lossy(&self.buffered()[..end]).into_owned();
                self.consume(end + 2);
                return Ok(line);
            }
            if self.buffered().len() > 4096 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.wait_and_fill(deadline)?;
        }
    }

    /// Blocks until the socket is readable or the deadline passes, then reads.
    fn wait_and_fill(&mut self, deadline: Instant) -> io::Result<()> {
        if !wait_fd(self.stream.as_raw_fd(), libc::POLLIN, deadline)? {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if self.fill_once()? == Some(0) {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }

    /// Pops one decoded message from the input buffer, if a whole one is there.
    fn pop_message(&mut self) -> io::Result<Option<Message>> {
        loop {
            let len = match wire::message_len(self.buffered()) {
                Ok(Some(len)) if len <= self.buffered().len() => len,
                Ok(_) => return Ok(None),
                Err(wire::Malformed) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "malformed D-Bus message",
                    ));
                }
            };

            let message = wire::parse_message(&self.buffered()[..len]);
            self.consume(len);
            if message.is_some() {
                return Ok(message);
            }
        }
    }

    /// Unread part of the input buffer.
    fn buffered(&self) -> &[u8] {
        &self.inbuf[self.start..]
    }

    fn consume(&mut self, count: usize) {
        debug_assert!(self.start + count <= self.inbuf.len());
        self.start += count;
    }

    /// Waits for the reply to `serial`. Other messages are kept for `receive`.
    fn wait_reply(&mut self, serial: u32, deadline: Instant) -> io::Result<Message> {
        loop {
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "reply deadline"));
            }
            while let Some(message) = self.pop_message()? {
                let is_reply = matches!(message.kind, wire::METHOD_RETURN | wire::ERROR);
                if is_reply && message.reply_serial == Some(serial) {
                    return Ok(message);
                }
                if self.queued.len() < MAX_QUEUED_MESSAGES {
                    self.queued.push(message);
                }
            }
            self.wait_and_fill(deadline)?;
        }
    }

    /// Reads everything available without blocking. The flag is true when the
    /// connection is no longer usable.
    fn receive(&mut self) -> (Vec<Message>, bool) {
        let mut messages = std::mem::take(&mut self.queued);
        let mut dead = false;

        for _ in 0..MAX_READS_PER_WAKE {
            match self.fill_once() {
                Ok(Some(0)) | Err(_) => {
                    dead = true;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
            }
        }

        while messages.len() < MAX_MESSAGES_PER_WAKE {
            match self.pop_message() {
                Ok(Some(message)) => messages.push(message),
                Ok(None) => break,
                Err(_) => {
                    dead = true;
                    break;
                }
            }
        }

        if self.start == self.inbuf.len() {
            self.inbuf.clear();
            self.start = 0;
        } else if self.start >= 64 * 1024 {
            self.inbuf.drain(..self.start);
            self.start = 0;
        }
        if self.inbuf.is_empty() && self.inbuf.capacity() > 64 * 1024 {
            self.inbuf = Vec::new();
        }
        (messages, dead)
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

/// A place a bus daemon listens.
#[derive(Debug, PartialEq)]
enum Address {
    Path(PathBuf),
    Abstract(Vec<u8>),
}

impl Address {
    fn connect(&self) -> io::Result<UnixStream> {
        match self {
            Self::Path(path) => UnixStream::connect(path),
            Self::Abstract(name) => {
                UnixStream::connect_addr(&SocketAddr::from_abstract_name(name)?)
            }
        }
    }
}

fn connect_any(addresses: &[Address]) -> io::Result<UnixStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no usable bus address");
    for address in addresses {
        match address.connect() {
            Ok(stream) => return Ok(stream),
            Err(error) => last = error,
        }
    }
    Err(last)
}

fn session_addresses() -> Vec<Address> {
    if let Ok(value) = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        && !value.is_empty()
    {
        return parse_addresses(&value);
    }

    // Same fallback as the reference implementation.
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(|dir| vec![Address::Path(PathBuf::from(dir).join("bus"))])
        .unwrap_or_default()
}

fn system_addresses() -> Vec<Address> {
    if let Ok(value) = std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
        && !value.is_empty()
    {
        return parse_addresses(&value);
    }

    vec![Address::Path(PathBuf::from(
        "/var/run/dbus/system_bus_socket",
    ))]
}

/// Parses a D-Bus address list. Only the `unix:` transport is supported.
fn parse_addresses(list: &str) -> Vec<Address> {
    list.split(';')
        .filter_map(|entry| {
            let rest = entry.strip_prefix("unix:")?;
            let mut path = None;
            let mut abstract_name = None;
            let mut runtime = false;

            for pair in rest.split(',') {
                let Some((key, value)) = pair.split_once('=') else {
                    continue;
                };
                match key {
                    "path" => path = Some(unescape(value)),
                    "abstract" => abstract_name = Some(unescape(value)),
                    "runtime" => runtime = value == "yes",
                    _ => {}
                }
            }

            if let Some(path) = path {
                Some(Address::Path(PathBuf::from(OsStr::from_bytes(&path))))
            } else if let Some(name) = abstract_name {
                Some(Address::Abstract(name))
            } else if runtime {
                let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
                Some(Address::Path(PathBuf::from(dir).join("bus")))
            } else {
                None
            }
        })
        .collect()
}

/// Decodes the `%hh` escapes allowed in address values.
fn unescape(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        let decoded = (bytes[index] == b'%' && index + 2 < bytes.len())
            .then(|| std::str::from_utf8(&bytes[index + 1..index + 3]).ok())
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());

        match decoded {
            Some(byte) => {
                out.push(byte);
                index += 3;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    out
}

/// Waits until `fd` reports `events`, returning false on timeout.
fn wait_fd(fd: RawFd, events: i16, deadline: Instant) -> io::Result<bool> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }

        // Round up so a sub-millisecond remainder does not busy-loop.
        let timeout = remaining.as_millis().min(i32::MAX as u128 - 1) as i32 + 1;
        let mut pollfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };

        let result = unsafe { libc::poll(&mut pollfd, 1, timeout) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        return Ok(result > 0);
    }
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
    use crate::dbus_fixtures as fx;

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
