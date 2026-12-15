//! D-Bus wire format, reduced to what Hyprrust needs.
//!
//! This encodes method calls, frames and decodes incoming messages, and reads
//! the few body shapes the bar cares about. Everything is bounds-checked and
//! returns `None` instead of panicking on malformed input, because the bytes
//! come from the bus.
//!
//! Alignment is relative to the start of the message for headers and to the
//! start of the body for bodies. A body always starts on an 8-byte boundary,
//! so a `Reader` over the body slice aligns correctly.

pub(crate) const METHOD_CALL: u8 = 1;
pub(crate) const METHOD_RETURN: u8 = 2;
pub(crate) const ERROR: u8 = 3;
pub(crate) const SIGNAL: u8 = 4;

/// Largest message accepted from the bus. The protocol maximum is 128 MiB;
/// nothing Hyprrust talks to comes close to this.
const MAX_MESSAGE: usize = 4 * 1024 * 1024;

/// Deepest value nesting accepted while parsing. Real messages stay in single
/// digits; the cap keeps hostile variant chains from exhausting the stack.
const MAX_NESTING: usize = 64;

/// The stream stopped being valid D-Bus framing.
#[derive(Debug)]
pub(crate) struct Malformed;

/// One received message. Header fields Hyprrust uses are decoded; the body is
/// kept as raw bytes together with its byte order.
#[derive(Debug, Default)]
pub(crate) struct Message {
    pub(crate) kind: u8,
    pub(crate) big_endian: bool,
    /// Only the tests need these two: the live test's fake BlueZ answers the
    /// caller by serial and sender.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) serial: u32,
    pub(crate) reply_serial: Option<u32>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) sender: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) interface: Option<String>,
    pub(crate) member: Option<String>,
    pub(crate) error_name: Option<String>,
    pub(crate) signature: String,
    pub(crate) body: Vec<u8>,
}

/// A method call to encode.
pub(crate) struct Call<'a> {
    pub(crate) destination: &'a str,
    pub(crate) path: &'a str,
    pub(crate) interface: &'a str,
    pub(crate) member: &'a str,
    pub(crate) signature: &'a str,
    pub(crate) body: Vec<u8>,
}

fn pad(buffer: &mut Vec<u8>, alignment: usize) {
    while !buffer.len().is_multiple_of(alignment) {
        buffer.push(0);
    }
}

fn put_u32(buffer: &mut Vec<u8>, value: u32) {
    pad(buffer, 4);
    buffer.extend_from_slice(&value.to_le_bytes());
}

fn put_string(buffer: &mut Vec<u8>, value: &str) {
    put_u32(buffer, value.len() as u32);
    buffer.extend_from_slice(value.as_bytes());
    buffer.push(0);
}

/// Header field with a string-like value (`s` or `o`).
fn put_string_field(fields: &mut Vec<u8>, code: u8, kind: u8, value: &str) {
    pad(fields, 8);
    fields.extend_from_slice(&[code, 1, kind, 0]);
    put_string(fields, value);
}

/// Header field with a signature value (`g`).
fn put_signature_field(fields: &mut Vec<u8>, code: u8, value: &str) {
    pad(fields, 8);
    fields.extend_from_slice(&[code, 1, b'g', 0]);
    fields.push(value.len() as u8);
    fields.extend_from_slice(value.as_bytes());
    fields.push(0);
}

/// Body for a call that takes one string.
pub(crate) fn body_string(value: &str) -> Vec<u8> {
    let mut body = Vec::new();
    put_string(&mut body, value);
    body
}

/// Body for two strings (`ss`), built in one buffer so the second
/// string stays 4-aligned (concatenating `body_string` results breaks
/// alignment whenever the first string's length is not a multiple
/// of 4 past its header — the broker drops such peers).
pub(crate) fn body_two_strings(first: &str, second: &str) -> Vec<u8> {
    let mut body = Vec::new();
    put_string(&mut body, first);
    put_string(&mut body, second);
    body
}

/// Body for four strings (`ssss`, e.g. GetServerInformation), built
/// in one buffer so every string stays 4-aligned. (The array helper
/// must not be used here: it writes a length prefix, and the broker
/// drops peers whose reply body does not match the signature.)
pub(crate) fn body_four_strings(values: &[&str; 4]) -> Vec<u8> {
    let mut body = Vec::new();
    for value in values {
        put_string(&mut body, value);
    }
    body
}

/// Body for `Properties.Set(interface, property, bool_value)` (`ssv`).
pub(crate) fn body_set_bool(interface: &str, property: &str, value: bool) -> Vec<u8> {
    let mut body = Vec::new();
    put_string(&mut body, interface);
    put_string(&mut body, property);
    body.extend_from_slice(&[1, b'b', 0]);
    pad(&mut body, 4);
    put_u32(&mut body, u32::from(value));
    body
}

/// Body for `(object_path, object_path, object_path)`: paths encode
/// exactly like strings.
pub(crate) fn body_three_objects(first: &str, second: &str, third: &str) -> Vec<u8> {
    let mut body = Vec::new();
    put_string(&mut body, first);
    put_string(&mut body, second);
    put_string(&mut body, third);
    body
}

/// Body for an empty `a{sv}` dictionary: length field (0, at
/// 4-alignment) plus padding to the 8-byte entry alignment — 8 zero
/// bytes total, matching libdbus/GDBus on the wire. A bare length
/// field gets the connection dropped by strict brokers.
pub(crate) fn body_empty_dict() -> Vec<u8> {
    let mut body = Vec::new();
    put_u32(&mut body, 0);
    pad(&mut body, 8);
    body
}

fn put_variant_signature(body: &mut Vec<u8>, signature: &str) {
    body.push(signature.len() as u8);
    body.extend_from_slice(signature.as_bytes());
    body.push(0);
}

enum VariantValue<'a> {
    Text(&'a str),
    Bytes(&'a [u8]),
    Texts(&'a [&'a str]),
    Bool(bool),
    Int(i32),
}

fn put_variant_value(body: &mut Vec<u8>, value: &VariantValue<'_>) {
    match value {
        VariantValue::Text(text) => {
            put_variant_signature(body, "s");
            put_string(body, text);
        }
        VariantValue::Bytes(bytes) => {
            put_variant_signature(body, "ay");
            put_u32(body, bytes.len() as u32);
            body.extend_from_slice(bytes);
        }
        VariantValue::Texts(values) => {
            put_variant_signature(body, "as");
            let mut elements = Vec::new();
            for value in *values {
                put_string(&mut elements, value);
            }
            put_u32(body, elements.len() as u32);
            body.extend_from_slice(&elements);
        }
        VariantValue::Bool(value) => {
            put_variant_signature(body, "b");
            put_u32(body, u32::from(*value));
        }
        VariantValue::Int(value) => {
            put_variant_signature(body, "i");
            put_u32(body, *value as u32);
        }
    }
}

/// Variant-wrapped `as` body (for `Properties.Get` replies).
pub(crate) fn body_variant_string_array(values: &[&str]) -> Vec<u8> {
    let mut body = Vec::new();
    put_variant_value(&mut body, &VariantValue::Texts(values));
    body
}

/// Variant-wrapped `b` body (for `Properties.Get` replies).
pub(crate) fn body_variant_bool(value: bool) -> Vec<u8> {
    let mut body = Vec::new();
    put_variant_value(&mut body, &VariantValue::Bool(value));
    body
}

/// Variant-wrapped `i` body (for `Properties.Get` replies).
pub(crate) fn body_variant_int(value: i32) -> Vec<u8> {
    let mut body = Vec::new();
    put_variant_value(&mut body, &VariantValue::Int(value));
    body
}

/// `a{sv}` body for the StatusNotifierWatcher `GetAll` reply.
pub(crate) fn body_watcher_getall(items: &[&str], host_registered: bool) -> Vec<u8> {
    let mut body = Vec::new();
    let (len_pos, entries_start) = dict_begin(&mut body);
    for (key, value) in [
        ("RegisteredStatusNotifierItems", VariantValue::Texts(items)),
        (
            "IsStatusNotifierHostRegistered",
            VariantValue::Bool(host_registered),
        ),
        ("ProtocolVersion", VariantValue::Int(0)),
    ] {
        pad(&mut body, 8);
        put_string(&mut body, key);
        put_variant_value(&mut body, &value);
    }
    dict_end(&mut body, len_pos, entries_start);
    body
}

/// Encodes a D-Bus error reply (`s` message body).
pub(crate) fn encode_error(
    serial: u32,
    reply_serial: u32,
    destination: &str,
    error_name: &str,
    message_text: &str,
) -> Vec<u8> {
    let mut fields = Vec::new();
    pad(&mut fields, 8);
    fields.extend_from_slice(&[5, 1, b'u', 0]);
    put_u32(&mut fields, reply_serial);
    put_string_field(&mut fields, 6, b's', destination);
    put_string_field(&mut fields, 4, b's', error_name);
    put_signature_field(&mut fields, 8, "s");
    assemble(ERROR, serial, &fields, &body_string(message_text))
}

/// Opens a dict array in `body`: length field at 4-alignment, then
/// padding to the 8-byte entry alignment, matching libdbus/GDBus
/// (the length excludes that padding). Returns the length-field
/// offset and the entries start, for [`dict_end`].
fn dict_begin(body: &mut Vec<u8>) -> (usize, usize) {
    pad(body, 4);
    let len_pos = body.len();
    body.extend_from_slice(&[0; 4]);
    pad(body, 8);
    (len_pos, body.len())
}

/// Patches a dict length opened by [`dict_begin`] to the entry bytes
/// written since (excluding the post-length padding).
fn dict_end(body: &mut [u8], len_pos: usize, entries_start: usize) {
    let len = (body.len() - entries_start) as u32;
    body[len_pos..len_pos + 4].copy_from_slice(&len.to_le_bytes());
}

/// Body for NetworkManager `AddAndActivateConnection(a{sa{sv}}, o, o)`
/// creating a WPA-PSK wireless connection. Built in one buffer so
/// every dict entry lands on its body-relative 8-byte alignment.
pub(crate) fn body_add_and_activate(
    ssid_bytes: &[u8],
    ssid_id: &str,
    password: &str,
    uuid: &str,
    access_point: &str,
    device: &str,
    key_mgmt: &str,
) -> Vec<u8> {
    use VariantValue::{Bytes, Text};
    // OWE needs the security section but no PSK.
    let security: &[(&str, VariantValue<'_>)] = if key_mgmt == "owe" {
        &[("key-mgmt", Text(key_mgmt))]
    } else {
        &[("key-mgmt", Text(key_mgmt)), ("psk", Text(password))]
    };
    let sections: [(&str, &[(&str, VariantValue<'_>)]); 5] = [
        (
            "connection",
            &[
                ("type", Text("802-11-wireless")),
                ("id", Text(ssid_id)),
                ("uuid", Text(uuid)),
            ],
        ),
        (
            "802-11-wireless",
            &[
                ("ssid", Bytes(ssid_bytes)),
                ("mode", Text("infrastructure")),
            ],
        ),
        ("ipv4", &[("method", Text("auto"))]),
        ("ipv6", &[("method", Text("auto"))]),
        ("802-11-wireless-security", security),
    ];
    let mut body = Vec::new();
    let (outer_pos, outer_after) = dict_begin(&mut body);
    for (name, section_entries) in sections {
        pad(&mut body, 8);
        put_string(&mut body, name);
        put_variant_signature(&mut body, "a{sa{sv}}");
        let (inner_pos, inner_after) = dict_begin(&mut body);
        for (key, value) in section_entries {
            pad(&mut body, 8);
            put_string(&mut body, key);
            put_variant_value(&mut body, value);
        }
        dict_end(&mut body, inner_pos, inner_after);
    }
    dict_end(&mut body, outer_pos, outer_after);
    put_string(&mut body, access_point);
    put_string(&mut body, device);
    body
}

/// A random version-4 UUID from `/dev/urandom` (falling back to a
/// time/pid mix), for new NetworkManager connections.
pub(crate) fn new_uuid() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    let seeded = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if !seeded {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut x = now ^ (std::process::id() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for byte in &mut bytes {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *byte = (x >> 8) as u8;
        }
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        hex[0..4].join(""),
        hex[4..6].join(""),
        hex[6..8].join(""),
        hex[8..10].join(""),
        hex[10..16].join("")
    )
}

/// Body for a call that takes one `u32`.
pub(crate) fn body_u32(value: u32) -> Vec<u8> {
    let mut body = Vec::new();
    put_u32(&mut body, value);
    body
}

/// Body for a call that takes `(string, u32)` (`RequestName`).
pub(crate) fn body_string_u32(value: &str, number: u32) -> Vec<u8> {
    let mut body = Vec::new();
    put_string(&mut body, value);
    put_u32(&mut body, number);
    body
}

/// Body for a call that takes two `i32`s (tray `Activate`).
pub(crate) fn body_two_i32(first: i32, second: i32) -> Vec<u8> {
    let mut body = Vec::new();
    put_u32(&mut body, first as u32);
    put_u32(&mut body, second as u32);
    body
}

/// Body for a call that takes `(i32, string)` (tray `ItemScroll` is `(i32, s)`).
pub(crate) fn body_i32_string(number: i32, value: &str) -> Vec<u8> {
    let mut body = Vec::new();
    put_u32(&mut body, number as u32);
    put_string(&mut body, value);
    body
}

/// Body for an `as` string array.
pub(crate) fn body_string_array(values: &[&str]) -> Vec<u8> {
    let mut elements = Vec::new();
    for value in values {
        put_string(&mut elements, value);
    }
    let mut body = Vec::new();
    put_u32(&mut body, elements.len() as u32);
    body.extend_from_slice(&elements);
    body
}

/// Body for `ActionInvoked(u, s, v)` with an empty-string variant value.
pub(crate) fn body_action_invoked(id: u32, action: &str) -> Vec<u8> {
    let mut body = Vec::new();
    put_u32(&mut body, id);
    put_string(&mut body, action);
    // Variant: signature "s" then an empty string value.
    body.extend_from_slice(&[1, b's', 0]);
    put_string(&mut body, "");
    body
}

/// Body for dbusmenu `GetLayout(0, -1, [])`.
pub(crate) fn body_menu_getlayout(parent_id: i32) -> Vec<u8> {
    let mut body = Vec::new();
    put_u32(&mut body, parent_id as u32);
    put_u32(&mut body, u32::MAX);
    put_u32(&mut body, 0);
    body
}

/// Body for dbusmenu `Event(id, "clicked", variant(i32 0), timestamp)`.
pub(crate) fn body_menu_event(id: u32, event: &str, timestamp: u32) -> Vec<u8> {
    let mut body = Vec::new();
    put_u32(&mut body, id);
    put_string(&mut body, event);
    body.extend_from_slice(&[1, b'i', 0]);
    put_u32(&mut body, 0);
    body.extend_from_slice(&timestamp.to_le_bytes());
    body
}

/// Body for `BecomeMonitor(as, u)` with no flags.
pub(crate) fn body_monitor_rules(rules: &[&str]) -> Vec<u8> {
    let mut elements = Vec::new();
    for rule in rules {
        put_string(&mut elements, rule);
    }

    let mut body = Vec::new();
    put_u32(&mut body, elements.len() as u32);
    body.extend_from_slice(&elements);
    put_u32(&mut body, 0);
    body
}

/// Encodes a little-endian method call.
pub(crate) fn encode_call(serial: u32, call: &Call<'_>) -> Vec<u8> {
    let mut fields = Vec::new();
    put_string_field(&mut fields, 1, b'o', call.path);
    put_string_field(&mut fields, 6, b's', call.destination);
    put_string_field(&mut fields, 2, b's', call.interface);
    put_string_field(&mut fields, 3, b's', call.member);
    if !call.signature.is_empty() {
        put_signature_field(&mut fields, 8, call.signature);
    }

    let mut message = Vec::with_capacity(16 + fields.len() + 8 + call.body.len());
    message.extend_from_slice(&[b'l', METHOD_CALL, 0, 1]);
    message.extend_from_slice(&(call.body.len() as u32).to_le_bytes());
    message.extend_from_slice(&serial.to_le_bytes());
    message.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    message.extend_from_slice(&fields);
    pad(&mut message, 8);
    message.extend_from_slice(&call.body);
    message
}

fn read_u32(bytes: [u8; 4], big_endian: bool) -> u32 {
    if big_endian {
        u32::from_be_bytes(bytes)
    } else {
        u32::from_le_bytes(bytes)
    }
}

/// Returns the full length of the first message in `buffer` once the fixed
/// header is available, `None` while it is still incomplete, or an error when
/// the stream cannot be D-Bus.
pub(crate) fn message_len(buffer: &[u8]) -> Result<Option<usize>, Malformed> {
    if buffer.len() < 16 {
        return Ok(None);
    }

    let big_endian = match buffer[0] {
        b'l' => false,
        b'B' => true,
        _ => return Err(Malformed),
    };
    if buffer[3] != 1 {
        return Err(Malformed);
    }

    let word = |offset: usize| {
        let bytes = [
            buffer[offset],
            buffer[offset + 1],
            buffer[offset + 2],
            buffer[offset + 3],
        ];
        read_u32(bytes, big_endian) as usize
    };

    let body = word(4);
    let fields = word(12);
    let header = (16usize.checked_add(fields).ok_or(Malformed)? + 7) & !7;
    let total = header.checked_add(body).ok_or(Malformed)?;

    if total > MAX_MESSAGE {
        return Err(Malformed);
    }
    Ok(Some(total))
}

/// Decodes exactly one message. `data` must be the slice `message_len` framed.
/// Returns `None` when the header fields are inconsistent.
pub(crate) fn parse_message(data: &[u8]) -> Option<Message> {
    let big_endian = *data.first()? == b'B';
    let kind = *data.get(1)?;

    let mut reader = Reader::new(data, big_endian);
    reader.pos = 4;
    let body_len = reader.u32()? as usize;
    let serial = reader.u32()?;
    let fields_len = reader.u32()? as usize;
    let fields_end = reader.pos.checked_add(fields_len)?;

    let mut message = Message {
        kind,
        big_endian,
        serial,
        ..Message::default()
    };

    while reader.pos < fields_end {
        reader.align(8)?;
        if reader.pos >= fields_end {
            break;
        }

        let code = reader.u8()?;
        let signature = reader.signature()?;
        match (code, signature) {
            (1, "o") => message.path = Some(reader.string()?.to_owned()),
            (2, "s") => message.interface = Some(reader.string()?.to_owned()),
            (3, "s") => message.member = Some(reader.string()?.to_owned()),
            (4, "s") => message.error_name = Some(reader.string()?.to_owned()),
            (5, "u") => message.reply_serial = Some(reader.u32()?),
            (7, "s") => message.sender = Some(reader.string()?.to_owned()),
            (8, "g") => message.signature = reader.signature()?.to_owned(),
            _ => reader.skip(signature.as_bytes())?,
        }
    }

    let body_start = (fields_end + 7) & !7;
    message.body = data
        .get(body_start..body_start.checked_add(body_len)?)?
        .to_vec();
    Some(message)
}

/// Length in bytes of the first complete type in a signature.
fn type_len(signature: &[u8]) -> Option<usize> {
    match *signature.first()? {
        b'a' => Some(1 + type_len(&signature[1..])?),
        open @ (b'(' | b'{') => {
            let close = if open == b'(' { b')' } else { b'}' };
            let mut index = 1;
            while *signature.get(index)? != close {
                index += type_len(&signature[index..])?;
            }
            Some(index + 1)
        }
        _ => Some(1),
    }
}

fn alignment(kind: u8) -> usize {
    match kind {
        b'n' | b'q' => 2,
        b'b' | b'i' | b'u' | b'h' | b's' | b'o' | b'a' => 4,
        b'x' | b't' | b'd' | b'(' | b'{' => 8,
        _ => 1,
    }
}

/// One basic value read out of a variant.
#[derive(Debug, PartialEq)]
pub(crate) enum Basic<'a> {
    Bool(bool),
    Text(&'a str),
    UInt(u32),
    Int(i32),
    Byte(u8),
    Double(f64),
    Texts(Vec<&'a str>),
    Ints(Vec<i32>),
    Bytes(&'a [u8]),
    Long(i64),
    /// `a(iiay)` icon pixmaps: (width, height, BGRA bytes).
    Pixmap(Vec<(u32, u32, &'a [u8])>),
    Other,
}

/// Bounds-checked cursor over marshalled bytes.
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    big_endian: bool,
    /// Current nesting depth, capped so hostile variant chains cannot exhaust
    /// the stack.
    depth: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8], big_endian: bool) -> Self {
        Self {
            data,
            pos: 0,
            big_endian,
            depth: 0,
        }
    }

    pub(crate) fn pos(&self) -> usize {
        self.pos
    }

    pub(crate) fn align(&mut self, alignment: usize) -> Option<()> {
        let remainder = self.pos % alignment;
        if remainder != 0 {
            let next = self.pos + (alignment - remainder);
            if next > self.data.len() {
                return None;
            }
            self.pos = next;
        }
        Some(())
    }

    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(count)?;
        let bytes = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(bytes)
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        self.align(4)?;
        let bytes: [u8; 4] = self.take(4)?.try_into().ok()?;
        Some(read_u32(bytes, self.big_endian))
    }

    pub(crate) fn i32(&mut self) -> Option<i32> {
        Some(self.u32()? as i32)
    }

    pub(crate) fn i64(&mut self) -> Option<i64> {
        Some(self.u64()? as i64)
    }

    pub(crate) fn u64(&mut self) -> Option<u64> {
        self.align(8)?;
        let bytes: [u8; 8] = self.take(8)?.try_into().ok()?;
        Some(if self.big_endian {
            u64::from_be_bytes(bytes)
        } else {
            u64::from_le_bytes(bytes)
        })
    }

    /// Reads an `as` array of strings (bounded element count).
    pub(crate) fn array_strings(&mut self) -> Option<Vec<&'a str>> {
        let len = self.u32()? as usize;
        let end = self.pos.checked_add(len)?;
        let mut out = Vec::new();
        while self.pos < end {
            out.push(self.string()?);
            if out.len() > 1024 {
                return None;
            }
        }
        (self.pos == end).then_some(out)
    }

    /// Reads an `ai` array of i32s (bounded).
    pub(crate) fn array_ints(&mut self) -> Option<Vec<i32>> {
        let len = self.u32()? as usize;
        let end = self.pos.checked_add(len)?;
        let mut out = Vec::new();
        while self.pos < end {
            out.push(self.i32()?);
            if out.len() > 1024 {
                return None;
            }
        }
        (self.pos == end).then_some(out)
    }

    /// Reads an `ay` byte array.
    pub(crate) fn array_bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    /// Reads an `a(iiay)` pixmap array, bounding dimensions and total size.
    pub(crate) fn pixmaps(&mut self) -> Option<Vec<(u32, u32, &'a [u8])>> {
        const MAX_EDGE: u32 = 256;
        let len = self.u32()? as usize;
        self.align(8)?;
        let end = self.pos.checked_add(len)?;
        let mut out = Vec::new();
        while self.pos < end {
            self.align(8)?;
            let width = self.u32()?;
            let height = self.u32()?;
            if width > MAX_EDGE || height > MAX_EDGE {
                return None;
            }
            let data = self.array_bytes()?;
            let expect = (width as usize)
                .checked_mul(height as usize)?
                .checked_mul(4)?;
            if data.len() != expect {
                return None;
            }
            out.push((width, height, data));
            if out.len() > 16 {
                return None;
            }
        }
        (self.pos == end).then_some(out)
    }

    /// Reads one `a{sv}` dictionary at the cursor.
    pub(crate) fn dict(&mut self) -> Option<Vec<(String, Basic<'a>)>> {
        // Spec senders 8-align the array length field; godbus writes it
        // at 4-alignment with no pre-padding. Try spec first, then the
        // godbus layout, restoring the cursor between attempts.
        let save = self.pos;
        if let Some(v) = self.dict_aligned(8) {
            return Some(v);
        }
        self.pos = save;
        self.dict_aligned(4)
    }

    fn dict_aligned(&mut self, pre_align: usize) -> Option<Vec<(String, Basic<'a>)>> {
        self.align(pre_align)?;
        let len = self.u32()? as usize;
        let end = self.pos.checked_add(len)?;
        let mut out = Vec::new();
        while self.pos < end {
            self.align(8)?;
            // Spec layout counts the post-length padding in `len`, so
            // an empty dict reaches `end` right after this alignment.
            if self.pos >= end {
                break;
            }
            let key = self.string()?.to_owned();
            let value = self.variant()?;
            out.push((key, value));
            if out.len() > 512 {
                return None;
            }
        }
        // Some senders (godbus) write the array length excluding the
        // padding after the length field, so the walk can overshoot
        // the computed end by up to 7 bytes. Accept that; truncated
        // entries already failed via `?` above.
        (self.pos >= end && self.pos <= end + 7).then_some(out)
    }

    fn peek_u32(&self, at: usize) -> Option<u32> {
        let bytes: [u8; 4] = self.data.get(at..at + 4)?.try_into().ok()?;
        Some(if self.big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    /// Reads a string or object path.
    pub(crate) fn string(&mut self) -> Option<&'a str> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        if self.u8()? != 0 {
            return None;
        }
        std::str::from_utf8(bytes).ok()
    }

    /// Reads a signature (one length byte, no alignment).
    pub(crate) fn signature(&mut self) -> Option<&'a str> {
        let len = usize::from(self.u8()?);
        let bytes = self.take(len)?;
        if self.u8()? != 0 {
            return None;
        }
        std::str::from_utf8(bytes).ok()
    }

    /// Skips one value of the given complete type.
    pub(crate) fn skip(&mut self, signature: &[u8]) -> Option<()> {
        if self.depth >= MAX_NESTING {
            return None;
        }
        self.depth += 1;
        let result = self.skip_value(signature);
        self.depth -= 1;
        result
    }

    fn skip_value(&mut self, signature: &[u8]) -> Option<()> {
        match *signature.first()? {
            b'y' => {
                self.take(1)?;
            }
            b'n' | b'q' => {
                self.align(2)?;
                self.take(2)?;
            }
            b'b' | b'i' | b'u' | b'h' => {
                self.align(4)?;
                self.take(4)?;
            }
            b'x' | b't' | b'd' => {
                self.align(8)?;
                self.take(8)?;
            }
            b's' | b'o' => {
                self.string()?;
            }
            b'g' => {
                self.signature()?;
            }
            b'v' => {
                let inner = self.signature()?;
                self.skip(inner.as_bytes())?;
            }
            b'a' => {
                // Two array layouts exist in the wild: spec (padding to
                // element alignment before the length field, length
                // includes the padding after it) and godbus (length at
                // 4-alignment, length excludes padding). Spec padding
                // reads as a zero length at the 4-aligned spot.
                let elem_align = alignment(*signature.get(1)?);
                let align_up = |p: usize, a: usize| p + (a - p % a) % a;
                let len_at = align_up(self.pos, 4);
                let eight_at = align_up(self.pos, elem_align);
                let cur = self.peek_u32(len_at);
                let spec = if eight_at != len_at {
                    self.peek_u32(eight_at)
                } else {
                    None
                };
                if matches!((cur, spec), (Some(0), Some(n)) if n > 0) {
                    self.pos = eight_at;
                    let n = self.u32()? as usize;
                    let after_len = self.pos;
                    self.align(elem_align)?;
                    let pad_after = self.pos - after_len;
                    self.take(n.checked_sub(pad_after)?)?;
                } else {
                    self.pos = len_at;
                    let len = self.u32()? as usize;
                    self.align(elem_align)?;
                    self.take(len)?;
                }
            }
            b'(' | b'{' => {
                self.align(8)?;
                let total = type_len(signature)?;
                let mut index = 1;
                while index < total - 1 {
                    let len = type_len(&signature[index..])?;
                    self.skip(&signature[index..index + len])?;
                    index += len;
                }
            }
            _ => return None,
        }
        Some(())
    }

    /// Reads a variant, returning the scalar/array shapes callers inspect
    /// and skipping everything else.
    pub(crate) fn variant(&mut self) -> Option<Basic<'a>> {
        let signature = self.signature()?;
        match signature.as_bytes() {
            b"b" => Some(Basic::Bool(self.u32()? != 0)),
            b"s" | b"o" => Some(Basic::Text(self.string()?)),
            b"u" => Some(Basic::UInt(self.u32()?)),
            b"i" => Some(Basic::Int(self.i32()?)),
            b"x" => Some(Basic::Long(self.i64()?)),
            b"y" => Some(Basic::Byte(self.u8()?)),
            b"d" => Some(Basic::Double(f64::from_bits(self.u64()?))),
            b"as" => Some(Basic::Texts(self.array_strings()?)),
            b"ai" => Some(Basic::Ints(self.array_ints()?)),
            b"ay" => Some(Basic::Bytes(self.array_bytes()?)),
            b"a(iiay)" => Some(Basic::Pixmap(self.pixmaps()?)),
            other => {
                self.skip(other)?;
                Some(Basic::Other)
            }
        }
    }
}

/// Encodes a method return addressed to `destination`.
pub(crate) fn encode_method_return(
    serial: u32,
    reply_serial: u32,
    destination: &str,
    signature: &str,
    body: &[u8],
) -> Vec<u8> {
    let mut fields = Vec::new();
    pad(&mut fields, 8);
    fields.extend_from_slice(&[5, 1, b'u', 0]);
    put_u32(&mut fields, reply_serial);
    put_string_field(&mut fields, 6, b's', destination);
    if !signature.is_empty() {
        put_signature_field(&mut fields, 8, signature);
    }
    assemble(METHOD_RETURN, serial, &fields, body)
}

/// Encodes a broadcast signal.
pub(crate) fn encode_signal(
    serial: u32,
    path: &str,
    interface: &str,
    member: &str,
    signature: &str,
    body: &[u8],
) -> Vec<u8> {
    let mut fields = Vec::new();
    put_string_field(&mut fields, 1, b'o', path);
    put_string_field(&mut fields, 2, b's', interface);
    put_string_field(&mut fields, 3, b's', member);
    if !signature.is_empty() {
        put_signature_field(&mut fields, 8, signature);
    }
    assemble(SIGNAL, serial, &fields, body)
}

fn assemble(kind: u8, serial: u32, fields: &[u8], body: &[u8]) -> Vec<u8> {
    let mut message = vec![b'l', kind, 0, 1];
    message.extend_from_slice(&(body.len() as u32).to_le_bytes());
    message.extend_from_slice(&serial.to_le_bytes());
    message.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    message.extend_from_slice(fields);
    pad(&mut message, 8);
    message.extend_from_slice(body);
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_call() -> Call<'static> {
        Call {
            destination: "org.freedesktop.DBus",
            path: "/org/freedesktop/DBus",
            interface: "org.freedesktop.DBus.Monitoring",
            member: "BecomeMonitor",
            signature: "asu",
            body: body_monitor_rules(&["type='method_call',member='Notify'"]),
        }
    }

    #[test]
    fn encoded_call_is_framed_and_decodes_back() {
        let bytes = encode_call(7, &sample_call());
        assert_eq!(message_len(&bytes).unwrap(), Some(bytes.len()));

        let message = parse_message(&bytes).unwrap();
        assert_eq!(message.kind, METHOD_CALL);
        assert_eq!(message.member.as_deref(), Some("BecomeMonitor"));
        assert_eq!(
            message.interface.as_deref(),
            Some("org.freedesktop.DBus.Monitoring")
        );
        assert_eq!(message.signature, "asu");

        let mut body = Reader::new(&message.body, false);
        let array_len = body.u32().unwrap() as usize;
        let start = body.pos();
        assert_eq!(body.string(), Some("type='method_call',member='Notify'"));
        assert_eq!(body.pos() - start, array_len);
        assert_eq!(body.u32(), Some(0));
    }

    #[test]
    fn framing_waits_for_the_whole_message() {
        let bytes = encode_call(1, &sample_call());
        assert!(matches!(message_len(&bytes[..15]), Ok(None)));
        assert_eq!(message_len(&bytes[..20]).unwrap(), Some(bytes.len()));
    }

    #[test]
    fn framing_rejects_non_dbus_bytes() {
        assert!(message_len(b"OK 1234567890abcdef\r\n").is_err());

        let mut bytes = encode_call(1, &sample_call());
        bytes[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(message_len(&bytes).is_err());
    }

    #[test]
    fn truncated_or_inconsistent_messages_return_none() {
        let bytes = encode_call(1, &sample_call());
        for cut in 0..bytes.len() {
            // Must never panic; most cuts are simply rejected.
            let _ = parse_message(&bytes[..cut]);
        }
        assert!(parse_message(&bytes[..bytes.len() - 1]).is_none());
    }

    #[test]
    fn dict_parses_mpris_getall_shape() {
        fn put_sig(buf: &mut Vec<u8>, s: &str) {
            buf.push(s.len() as u8);
            buf.extend_from_slice(s.as_bytes());
            buf.push(0);
        }
        fn put_i64(buf: &mut Vec<u8>, v: i64) {
            pad(buf, 8);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        fn put_f64(buf: &mut Vec<u8>, v: f64) {
            pad(buf, 8);
            buf.extend_from_slice(&v.to_bits().to_le_bytes());
        }
        let mut buf: Vec<u8> = Vec::new();
        pad(&mut buf, 8);
        let len_at = buf.len();
        buf.extend_from_slice(&[0u8; 4]);
        pad(&mut buf, 8);
        let start = buf.len();
        let entry = |buf: &mut Vec<u8>| pad(buf, 8);
        entry(&mut buf);
        put_string(&mut buf, "MinimumRate");
        put_sig(&mut buf, "d");
        put_f64(&mut buf, 1.0);
        entry(&mut buf);
        put_string(&mut buf, "CanGoNext");
        put_sig(&mut buf, "b");
        put_u32(&mut buf, 1);
        entry(&mut buf);
        put_string(&mut buf, "Position");
        put_sig(&mut buf, "x");
        put_i64(&mut buf, 0);
        entry(&mut buf);
        put_string(&mut buf, "PlaybackStatus");
        put_sig(&mut buf, "s");
        put_string(&mut buf, "Playing");
        entry(&mut buf);
        put_string(&mut buf, "Volume");
        put_sig(&mut buf, "d");
        put_f64(&mut buf, 1.0);
        // Metadata a{sv}
        entry(&mut buf);
        put_string(&mut buf, "Metadata");
        put_sig(&mut buf, "a{sv}");
        let inner_len_at = buf.len();
        buf.extend_from_slice(&[0u8; 4]);
        pad(&mut buf, 8);
        let inner_start = buf.len();
        entry(&mut buf);
        put_string(&mut buf, "xesam:artist");
        put_sig(&mut buf, "as");
        let mut els = Vec::new();
        put_string(&mut els, "user546960697");
        put_u32(&mut buf, els.len() as u32);
        buf.extend_from_slice(&els);
        entry(&mut buf);
        put_string(&mut buf, "mpris:length");
        put_sig(&mut buf, "x");
        put_i64(&mut buf, 169_000_000);
        entry(&mut buf);
        put_string(&mut buf, "mpris:trackid");
        put_sig(&mut buf, "o");
        put_string(&mut buf, "/");
        entry(&mut buf);
        put_string(&mut buf, "xesam:title");
        put_sig(&mut buf, "s");
        put_string(&mut buf, "My Song");
        let inner_len = (buf.len() - (inner_len_at + 4)) as u32;
        buf[inner_len_at..inner_len_at + 4].copy_from_slice(&inner_len.to_le_bytes());
        let _ = inner_start;
        let total_len = (buf.len() - (len_at + 4)) as u32;
        let _ = start;
        buf[len_at..len_at + 4].copy_from_slice(&total_len.to_le_bytes());

        let mut r = Reader::new(&buf, false);
        let dict = r
            .dict()
            .expect("goosemusic-shaped GetAll dict should parse");
        let get = |key: &str| dict.iter().find(|(k, _)| k == key).map(|(_, v)| v);
        assert_eq!(get("PlaybackStatus"), Some(&Basic::Text("Playing")));
        assert!(matches!(get("Position"), Some(Basic::Long(0))));
        assert!(matches!(get("Metadata"), Some(Basic::Other)));
        assert!(matches!(get("MinimumRate"), Some(Basic::Double(v)) if *v == 1.0));
    }

    #[test]
    fn body_two_strings_roundtrips_aligned() {
        // First string sized so a naive concatenation misaligns the
        // second (29 chars -> 34 bytes, needs pad to 36).
        let body = body_two_strings(
            "org.kde.StatusNotifierWatcher",
            "RegisteredStatusNotifierItems",
        );
        let mut r = Reader::new(&body, false);
        assert_eq!(r.string(), Some("org.kde.StatusNotifierWatcher"));
        assert_eq!(r.string(), Some("RegisteredStatusNotifierItems"));
    }

    #[test]
    fn body_four_strings_roundtrips_as_ssss() {
        // GetServerInformation is `ssss`: four separate strings with
        // no array length prefix (an array-encoded body here made
        // dbus-broker drop our connection mid-Notify).
        let body = body_four_strings(&["Hyprrust", "enderrust", "1.0", "1.2"]);
        let mut r = Reader::new(&body, false);
        assert_eq!(r.string(), Some("Hyprrust"));
        assert_eq!(r.string(), Some("enderrust"));
        assert_eq!(r.string(), Some("1.0"));
        assert_eq!(r.string(), Some("1.2"));
    }

    #[test]
    fn body_set_bool_roundtrips() {
        let body = body_set_bool("org.bluez.Adapter1", "Powered", true);
        let mut r = Reader::new(&body, false);
        assert_eq!(r.string(), Some("org.bluez.Adapter1"));
        assert_eq!(r.string(), Some("Powered"));
        assert_eq!(r.variant(), Some(Basic::Bool(true)));
        let body = body_set_bool("org.freedesktop.NetworkManager", "WirelessEnabled", false);
        let mut r = Reader::new(&body, false);
        assert_eq!(r.string(), Some("org.freedesktop.NetworkManager"));
        assert_eq!(r.string(), Some("WirelessEnabled"));
        assert_eq!(r.variant(), Some(Basic::Bool(false)));
    }

    #[test]
    fn body_add_and_activate_roundtrips() {
        // `a{sa{sv}}` settings written by body_add_and_activate must walk
        // back with the spec dict layout, then the two object paths.
        let body = body_add_and_activate(
            b"Home",
            "Home",
            "secret123",
            "123e4567-e89b-42d3-a456-426614174000",
            "/org/freedesktop/NetworkManager/AccessPoint/7",
            "/org/freedesktop/NetworkManager/Devices/2",
            "sae",
        );
        let mut r = Reader::new(&body, false);
        let outer_len = r.u32().unwrap() as usize;
        r.align(8).unwrap();
        let outer_end = r.pos + outer_len;
        let mut sections: Vec<(String, Vec<(String, Basic<'_>)>)> = Vec::new();
        while r.pos < outer_end {
            r.align(8).unwrap();
            let name = r.string().unwrap().to_string();
            assert_eq!(r.signature(), Some("a{sa{sv}}"));
            let inner_len = r.u32().unwrap() as usize;
            r.align(8).unwrap();
            let inner_end = r.pos + inner_len;
            let mut entries = Vec::new();
            while r.pos < inner_end {
                r.align(8).unwrap();
                let key = r.string().unwrap().to_string();
                entries.push((key, r.variant().unwrap()));
            }
            assert_eq!(r.pos, inner_end);
            sections.push((name, entries));
        }
        assert_eq!(r.pos, outer_end);
        assert_eq!(
            r.string(),
            Some("/org/freedesktop/NetworkManager/AccessPoint/7")
        );
        assert_eq!(
            r.string(),
            Some("/org/freedesktop/NetworkManager/Devices/2")
        );
        let names: Vec<&str> = sections.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "connection",
                "802-11-wireless",
                "ipv4",
                "ipv6",
                "802-11-wireless-security"
            ]
        );
        let get = |section: &str, key: &str| {
            sections
                .iter()
                .find(|(n, _)| n == section)
                .and_then(|(_, entries)| entries.iter().find(|(k, _)| k == key))
                .map(|(_, v)| v)
        };
        assert_eq!(get("802-11-wireless", "ssid"), Some(&Basic::Bytes(b"Home")));
        assert_eq!(
            get("802-11-wireless-security", "psk"),
            Some(&Basic::Text("secret123"))
        );
        assert_eq!(
            get("802-11-wireless-security", "key-mgmt"),
            Some(&Basic::Text("sae"))
        );
        assert_eq!(
            get("connection", "type"),
            Some(&Basic::Text("802-11-wireless"))
        );
    }

    #[test]
    fn empty_dict_roundtrips() {
        let body = body_empty_dict();
        assert_eq!(body.len(), 8);
        let mut r = Reader::new(&body, false);
        assert_eq!(r.dict(), Some(Vec::new()));
    }

    #[test]
    fn watcher_getall_roundtrips() {
        let body = body_watcher_getall(&[":1.42/StatusNotifierItem"], true);
        let mut r = Reader::new(&body, false);
        let dict = r.dict().unwrap();
        assert_eq!(dict.len(), 3);
        assert_eq!(dict[0].0, "RegisteredStatusNotifierItems");
        assert_eq!(dict[0].1, Basic::Texts(vec![":1.42/StatusNotifierItem"]));
        assert_eq!(dict[1].0, "IsStatusNotifierHostRegistered");
        assert_eq!(dict[1].1, Basic::Bool(true));
        assert_eq!(dict[2].0, "ProtocolVersion");
        assert_eq!(dict[2].1, Basic::Int(0));
        let bool_body = body_variant_bool(false);
        let mut r = Reader::new(&bool_body, false);
        assert_eq!(r.variant(), Some(Basic::Bool(false)));
    }

    #[test]
    fn uuid_is_version4_shaped() {
        let uuid = new_uuid();
        assert_eq!(uuid.len(), 36);
        assert_eq!(uuid.as_bytes()[14], b'4');
        assert!(matches!(uuid.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    }

    #[test]
    fn skip_walks_nested_types() {
        // a{sv} with one entry: "k" => variant(u32 5), then a trailing u32 7.
        let mut data = Vec::new();
        let mut entries = Vec::new();
        pad(&mut entries, 8);
        put_string(&mut entries, "k");
        entries.extend_from_slice(&[1, b'u', 0]);
        put_u32(&mut entries, 5);
        put_u32(&mut data, entries.len() as u32);
        pad(&mut data, 8);
        data.extend_from_slice(&entries);
        put_u32(&mut data, 7);

        let mut reader = Reader::new(&data, false);
        reader.skip(b"a{sv}").unwrap();
        assert_eq!(reader.u32(), Some(7));
    }

    #[test]
    fn skip_walks_spec_style_array() {
        // Spec style: pad to 8 before the length field; length counts
        // the padding after the length field too.
        let mut data = Vec::new();
        put_u32(&mut data, 99); // prefix so the array starts at offset 4
        let mut entries = Vec::new();
        pad(&mut entries, 8);
        put_string(&mut entries, "k");
        entries.extend_from_slice(&[1, b'u', 0]);
        put_u32(&mut entries, 5);
        pad(&mut data, 8); // padding before the length field
        // length = pad-after-length bytes + entries
        let after_len_pad = (8 - (data.len() + 4) % 8) % 8;
        put_u32(&mut data, (after_len_pad + entries.len()) as u32);
        pad(&mut data, 8);
        data.extend_from_slice(&entries);
        put_u32(&mut data, 7);

        let mut reader = Reader::new(&data, false);
        reader.take(4).unwrap(); // skip the prefix, array starts at 4
        reader.skip(b"a{sv}").unwrap();
        assert_eq!(reader.u32(), Some(7));
    }

    #[test]
    fn skip_rejects_excessive_variant_nesting() {
        let mut data = Vec::new();
        for _ in 0..MAX_NESTING + 8 {
            data.extend_from_slice(&[1, b'v', 0]);
        }

        let mut reader = Reader::new(&data, false);
        assert!(reader.skip(b"v").is_none());
    }

    #[test]
    fn type_len_handles_containers() {
        assert_eq!(type_len(b"u"), Some(1));
        assert_eq!(type_len(b"a{sv}x"), Some(5));
        assert_eq!(type_len(b"(ii)u"), Some(4));
        assert_eq!(type_len(b"a{oa{sa{sv}}}"), Some(13));
        assert_eq!(type_len(b"a{s"), None);
    }

    #[test]
    fn big_endian_integers_are_read() {
        let data = [0, 0, 0, 5, b'h', b'i', 0];
        let mut reader = Reader::new(&data, true);
        assert_eq!(reader.u32(), Some(5));
        assert_eq!(reader.take(3), Some(&b"hi\0"[..]));
    }
}
