//! D-Bus transport: one authenticated, non-blocking connection to a bus.
//! Message encoding/decoding lives in `wire.rs`; monitor semantics in `dbus.rs`.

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

use crate::wire::{self, Call, Message};

/// Upper bound for the whole startup handshake of one bus.
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// Bound for writing one small request into a full socket.
pub(crate) const SEND_TIMEOUT: Duration = Duration::from_millis(250);
/// Reads per wakeup, so a flood on one bus cannot starve the main loop.
pub(crate) const MAX_READS_PER_WAKE: usize = 64;
/// Messages drained per wakeup; excess stays buffered for the next wake.
pub(crate) const MAX_MESSAGES_PER_WAKE: usize = 256;
/// Non-reply messages held while waiting for a reply; excess is dropped.
pub(crate) const MAX_QUEUED_MESSAGES: usize = 256;

/// One authenticated, non-blocking connection to a bus.
pub(crate) struct Bus {
    pub(crate) stream: UnixStream,
    pub(crate) inbuf: Vec<u8>,
    /// Start of unread bytes inside `inbuf`; consumed bytes are compacted in
    /// batches instead of drained per message.
    pub(crate) start: usize,
    /// Messages read while waiting for a reply, delivered by the next `receive`.
    pub(crate) queued: Vec<Message>,
    pub(crate) serial: u32,
    /// Our unique bus name (`:1.x`) from the `Hello` reply.
    pub(crate) unique_name: String,
}

impl Bus {
    /// Connects, authenticates with `EXTERNAL`, and calls `Hello`.
    pub(crate) fn open(addresses: &[Address]) -> io::Result<Self> {
        let stream = connect_any(addresses)?;
        stream.set_nonblocking(true)?;

        let mut bus = Self {
            stream,
            inbuf: Vec::new(),
            start: 0,
            queued: Vec::new(),
            serial: 0,
            unique_name: String::new(),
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

        let hello = bus.request(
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
        bus.unique_name = wire::Reader::new(&hello.body, hello.big_endian)
            .string()
            .unwrap_or_default()
            .to_owned();
        Ok(bus)
    }

    /// Sends a call and returns its serial.
    pub(crate) fn call(&mut self, call: &Call<'_>) -> io::Result<u32> {
        self.serial = self.serial.wrapping_add(1).max(1);
        let serial = self.serial;
        self.send(&wire::encode_call(serial, call))?;
        Ok(serial)
    }

    /// Sends a call and waits for its reply. An error reply becomes `Err`.
    pub(crate) fn request(&mut self, call: &Call<'_>, deadline: Instant) -> io::Result<Message> {
        let serial = self.call(call)?;
        let reply = self.wait_reply(serial, deadline)?;
        if reply.kind == wire::ERROR {
            let name = reply.error_name.as_deref().unwrap_or("unknown error");
            return Err(io::Error::other(name.to_owned()));
        }
        Ok(reply)
    }

    /// Reserves the next serial for a hand-encoded reply or signal.
    pub(crate) fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }

    pub(crate) fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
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
    pub(crate) fn receive(&mut self) -> (Vec<Message>, bool) {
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

#[derive(Debug, PartialEq)]
pub(crate) enum Address {
    Path(PathBuf),
    Abstract(Vec<u8>),
}

impl Address {
    pub(crate) fn connect(&self) -> io::Result<UnixStream> {
        match self {
            Self::Path(path) => UnixStream::connect(path),
            Self::Abstract(name) => {
                UnixStream::connect_addr(&SocketAddr::from_abstract_name(name)?)
            }
        }
    }
}

pub(crate) fn connect_any(addresses: &[Address]) -> io::Result<UnixStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no usable bus address");
    for address in addresses {
        match address.connect() {
            Ok(stream) => return Ok(stream),
            Err(error) => last = error,
        }
    }
    Err(last)
}

pub(crate) fn session_addresses() -> Vec<Address> {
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

pub(crate) fn system_addresses() -> Vec<Address> {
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
pub(crate) fn parse_addresses(list: &str) -> Vec<Address> {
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
pub(crate) fn unescape(value: &str) -> Vec<u8> {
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
pub(crate) fn wait_fd(fd: RawFd, events: i16, deadline: Instant) -> io::Result<bool> {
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
