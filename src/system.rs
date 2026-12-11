//! System-bus features: BlueZ Bluetooth state and NetworkManager
//! network state, both signal-driven with coalesced refreshes like
//! the session features in `session.rs`.

use std::{io, time::Instant};

use crate::{
    bus::{Bus, HANDSHAKE_TIMEOUT, system_addresses},
    dbus::{BluetoothState, add_match, cap_device_label, parse_dict_message},
    wire::{self, Basic, Call, Message, Reader},
};

const BLUEZ_PROPERTIES_RULE: &str = "type='signal',sender='org.bluez',\
     interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',\
     path_namespace='/org/bluez'";

#[derive(Debug, PartialEq)]
pub(crate) enum SysPending {
    Bluetooth,
    PropertySet,
    NetworkDevices,
    NetworkDevice(String),
    NetworkAp(String),
    /// `GetAccessPoints` reply for one wireless device path.
    NetworkAps(String),
    /// `ActivateConnection`/`AddAndActivateConnection` reply.
    NmActivate,
}

/// One Wi-Fi access point from the NetworkManager snapshot, strongest
/// first per SSID (see `SystemBus::aps_snapshot`).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct NetworkAp {
    pub(crate) path: String,
    /// Display SSID (lossy, capped). Joining uses `ssid_bytes`.
    pub(crate) ssid: String,
    /// Raw SSID bytes as broadcast (may not be UTF-8).
    pub(crate) ssid_bytes: Vec<u8>,
    pub(crate) strength: u8,
    pub(crate) secured: bool,
    flags: u32,
    wpa_flags: u32,
    rsn_flags: u32,
}

impl NetworkAp {
    /// Recomputes `secured` from the raw capability properties:
    /// `Flags` bit 0 is privacy, any Wpa/Rsn flags mean a key is needed.
    fn refresh_secured(&mut self) {
        self.secured = self.flags & 0x1 != 0 || self.wpa_flags != 0 || self.rsn_flags != 0;
    }

    /// NetworkManager `802-11-wireless-security.key-mgmt` for this AP.
    pub(crate) fn key_mgmt(&self) -> &'static str {
        // NM80211ApSecurityFlag bits in WpaFlags/RsnFlags.
        const SAE: u32 = 0x100;
        const OWE: u32 = 0x200;
        let rsn = self.rsn_flags;
        if rsn & SAE != 0 {
            "sae"
        } else if rsn & OWE != 0 {
            "owe"
        } else {
            // WPA/RSN PSK (and the fallback for anything else).
            "wpa-psk"
        }
    }
}

#[derive(Clone)]
struct NmDevice {
    interface: String,
    dtype: u32,
    state: u32,
    access_point: Option<String>,
}

/// The system-bus half: BlueZ and NetworkManager queries driven by signals,
/// with refresh coalescing so bursts collapse into one in-flight call each.
pub(crate) struct SystemBus {
    pub(crate) bus: Bus,
    pub(crate) pending: std::collections::HashMap<u32, (SysPending, Instant)>,
    pub(crate) bt_queued: bool,
    nm_queued: bool,
    nm_devices: Vec<String>,
    device_info: std::collections::HashMap<String, NmDevice>,
    ap_info: std::collections::HashMap<String, NetworkAp>,
    /// Cached logind session object path (for SetBrightness).
    login_session: Option<String>,
    pub(crate) network: crate::metrics::NetworkInfo,
}

impl SystemBus {
    pub(crate) fn new(bus: Bus) -> Self {
        Self {
            bus,
            pending: std::collections::HashMap::new(),
            bt_queued: false,
            nm_queued: false,
            nm_devices: Vec::new(),
            device_info: std::collections::HashMap::new(),
            ap_info: std::collections::HashMap::new(),
            login_session: None,
            network: crate::metrics::NetworkInfo::default(),
        }
    }

    fn has_pending(&self, kind: &SysPending) -> bool {
        self.pending
            .values()
            .any(|(p, _)| std::mem::discriminant(p) == std::mem::discriminant(kind))
    }

    /// Handles one message. Returns a new Bluetooth snapshot when a BlueZ
    /// query completed; network state is kept in `self.network`.
    pub(crate) fn handle(&mut self, message: &Message) -> Option<BluetoothState> {
        // Drop calls no service answered within the pending timeout so
        // coalescing flags cannot wedge refreshes forever.
        self.pending
            .retain(|_, (_, sent)| sent.elapsed() < crate::dbus::PENDING_TIMEOUT);
        match message.kind {
            wire::SIGNAL if is_relevant_bluez_change(message) => {
                self.request_refresh();
                None
            }
            wire::SIGNAL if is_relevant_network_change(message) => {
                // New/gone APs only arrive via these signals (the
                // initial GetAccessPoints predates the scan): refresh
                // the AP list so they enter the snapshot without a
                // popup reopen.
                if matches!(
                    message.member.as_deref(),
                    Some("AccessPointAdded" | "AccessPointRemoved")
                ) {
                    self.request_access_points();
                    return None;
                }
                // Update from the signal payload when the path is one we
                // already track; full refresh only for unknown paths.
                if !self.apply_network_changed(message) {
                    self.request_network_refresh();
                }
                None
            }
            wire::METHOD_RETURN | wire::ERROR => {
                let serial = message.reply_serial?;
                match self.pending.remove(&serial).map(|(p, _)| p)? {
                    SysPending::Bluetooth => {
                        let next = (message.kind == wire::METHOD_RETURN)
                            .then(|| parse_managed_objects(message))
                            .flatten();
                        if std::mem::take(&mut self.bt_queued) {
                            self.request_refresh();
                        }
                        next
                    }
                    SysPending::PropertySet => {
                        if message.kind == wire::ERROR {
                            eprintln!(
                                "Hyprrust: property set failed: {}",
                                message.error_name.as_deref().unwrap_or("unknown error")
                            );
                        }
                        None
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
                    SysPending::NetworkAps(device) => {
                        if message.kind == wire::METHOD_RETURN {
                            self.apply_network_aps(&device, message);
                        }
                        None
                    }
                    SysPending::NmActivate => {
                        if message.kind == wire::ERROR {
                            eprintln!(
                                "Hyprrust: network activation failed: {}",
                                message.error_name.as_deref().unwrap_or("unknown error")
                            );
                        }
                        self.request_network_refresh();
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
                self.pending
                    .insert(serial, (SysPending::Bluetooth, Instant::now()));
            }
            Err(error) => eprintln!("Hyprrust: Bluetooth refresh failed: {error}"),
        }
    }

    /// Sets a boolean property via `org.freedesktop.DBus.Properties.Set`.
    pub(crate) fn set_property_bool(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        property: &str,
        value: bool,
    ) {
        match self.bus.call(&Call {
            destination,
            path,
            interface: "org.freedesktop.DBus.Properties",
            member: "Set",
            signature: "ssv",
            body: wire::body_set_bool(interface, property, value),
        }) {
            Ok(serial) => {
                self.pending
                    .insert(serial, (SysPending::PropertySet, Instant::now()));
            }
            Err(error) => eprintln!("Hyprrust: property set send failed: {error}"),
        }
    }

    /// Sets backlight via logind (`Session.SetBrightness`), for when the
    /// sysfs file is not user-writable (the common distro default).
    pub(crate) fn set_backlight(&mut self, device: &str, raw: u32) {
        let Some(path) = self.login_session_path() else {
            return;
        };
        let mut body = wire::body_two_strings("backlight", device);
        body.extend(wire::body_u32(raw));
        let _ = self.bus.call(&Call {
            destination: "org.freedesktop.login1",
            path: &path,
            interface: "org.freedesktop.login1.Session",
            member: "SetBrightness",
            signature: "ssu",
            body,
        });
    }

    /// Logind session object path: from $XDG_SESSION_ID when present,
    /// else resolved once via `GetSessionByPID` (user services don't
    /// always inherit the session id env var).
    fn login_session_path(&mut self) -> Option<String> {
        if let Some(path) = &self.login_session {
            return Some(path.clone());
        }
        let path = match std::env::var("XDG_SESSION_ID") {
            Ok(id) if !id.is_empty() => format!("/org/freedesktop/login1/session/{id}"),
            _ => match self.bus.request(
                &Call {
                    destination: "org.freedesktop.login1",
                    path: "/org/freedesktop/login1",
                    interface: "org.freedesktop.login1.Manager",
                    member: "GetSessionByPID",
                    signature: "u",
                    body: wire::body_u32(std::process::id()),
                },
                Instant::now() + HANDSHAKE_TIMEOUT,
            ) {
                Ok(reply) => {
                    let mut reader = Reader::new(&reply.body, reply.big_endian);
                    reader.string()?.to_owned()
                }
                // User services run under user@<uid>.service, outside any
                // session scope, so GetSessionByPID misses them. Scan
                // logind's session files for our user's active session.
                Err(_) => scan_active_session()?,
            },
        };
        self.login_session = Some(path.clone());
        Some(path)
    }

    /// The wireless device path, preferring an activated one.
    fn wifi_device_path(&self) -> Option<String> {
        self.device_info
            .iter()
            .filter(|(_, d)| d.dtype == 2)
            .max_by_key(|(_, d)| (d.state == 100, d.state))
            .map(|(path, _)| path.clone())
    }

    /// Asks NetworkManager to scan, then lists cached access points.
    /// Called only while the Network popup opens — never polled. AP
    /// details stream in via `NetworkAp` GetAll replies and
    /// `PropertiesChanged` signals.
    pub(crate) fn request_access_points(&mut self) {
        let Some(device) = self.wifi_device_path() else {
            return;
        };
        if self
            .pending
            .values()
            .any(|(p, _)| matches!(p, SysPending::NetworkAps(p2) if p2 == &device))
        {
            return;
        }
        // RequestScan takes an options dict; its (empty) reply is not
        // tracked — results arrive as PropertiesChanged signals.
        let _ = self.bus.call(&Call {
            destination: "org.freedesktop.NetworkManager",
            path: &device.clone(),
            interface: "org.freedesktop.NetworkManager.Device.Wireless",
            member: "RequestScan",
            signature: "a{sv}",
            body: wire::body_empty_dict(),
        });
        match self.bus.call(&Call {
            destination: "org.freedesktop.NetworkManager",
            path: &device.clone(),
            interface: "org.freedesktop.NetworkManager.Device.Wireless",
            member: "GetAccessPoints",
            signature: "",
            body: Vec::new(),
        }) {
            Ok(serial) => {
                self.pending
                    .insert(serial, (SysPending::NetworkAps(device), Instant::now()));
            }
            Err(error) => eprintln!("Hyprrust: access point list failed: {error}"),
        }
    }

    fn apply_network_aps(&mut self, _device: &str, message: &Message) {
        let mut reader = wire::Reader::new(&message.body, message.big_endian);
        let Some(paths) = reader.array_strings() else {
            return;
        };
        // Prune departed APs: only paths NM just returned (plus any
        // device's active AP) stay joinable.
        let keep: std::collections::HashSet<&str> = paths
            .iter()
            .copied()
            .chain(
                self.device_info
                    .values()
                    .filter_map(|d| d.access_point.as_deref()),
            )
            .collect();
        self.ap_info.retain(|path, _| keep.contains(path.as_str()));
        // Bounded fan-out: strongest APs win in the snapshot cap below,
        // but GetAll storms are capped here first.
        for path in paths.iter().take(128) {
            let path = (*path).to_string();
            if self
                .pending
                .values()
                .any(|(p, _)| matches!(p, SysPending::NetworkAp(p2) if p2 == &path))
            {
                continue;
            }
            if let Ok(serial) = self.bus.call(&nm_getall(
                &path.clone(),
                "org.freedesktop.NetworkManager.AccessPoint",
            )) {
                self.pending.insert(
                    serial,
                    (SysPending::NetworkAp(path.clone()), Instant::now()),
                );
            }
            // Seed an entry so the row exists before its GetAll lands.
            self.ap_info.entry(path.clone()).or_insert(NetworkAp {
                path,
                ..Default::default()
            });
        }
    }

    /// Access points for the Network popup: non-empty SSIDs, strongest
    /// per (raw SSID, secured) — an open twin must not hide the secured
    /// AP of the same name — strength descending, capped at 32 rows.
    pub(crate) fn aps_snapshot(&self) -> Vec<NetworkAp> {
        let mut best: std::collections::HashMap<(&[u8], bool), &NetworkAp> =
            std::collections::HashMap::new();
        for ap in self.ap_info.values() {
            if ap.ssid_bytes.is_empty() {
                continue;
            }
            match best.get(&(ap.ssid_bytes.as_slice(), ap.secured)) {
                Some(existing) if existing.strength >= ap.strength => {}
                _ => {
                    best.insert((ap.ssid_bytes.as_slice(), ap.secured), ap);
                }
            }
        }
        let mut aps: Vec<NetworkAp> = best.into_values().cloned().collect();
        aps.sort_by(|a, b| b.strength.cmp(&a.strength).then(a.ssid.cmp(&b.ssid)));
        aps.truncate(32);
        aps
    }

    /// Activates an open (or saved) access point via
    /// `ActivateConnection("/", device, ap)`. Returns true when sent.
    pub(crate) fn activate_ap(&mut self, access_point: &str) -> bool {
        let Some(device) = self.wifi_device_path() else {
            return false;
        };
        match self.bus.call(&Call {
            destination: "org.freedesktop.NetworkManager",
            path: "/org/freedesktop/NetworkManager",
            interface: "org.freedesktop.NetworkManager",
            member: "ActivateConnection",
            signature: "ooo",
            body: wire::body_three_objects("/", &device.clone(), access_point),
        }) {
            Ok(serial) => {
                self.pending
                    .insert(serial, (SysPending::NmActivate, Instant::now()));
                true
            }
            Err(error) => {
                eprintln!("Hyprrust: activation failed: {error}");
                false
            }
        }
    }

    /// Creates and activates a connection for the clicked AP `path`
    /// (falling back to the strongest snapshot entry for `ssid`).
    /// Returns true when the call was dispatched.
    pub(crate) fn add_and_activate_ap(&mut self, path: &str, ssid: &str, password: &str) -> bool {
        let Some(device) = self.wifi_device_path() else {
            return false;
        };
        let Some(ap) = self
            .ap_info
            .get(path)
            .cloned()
            .or_else(|| self.aps_snapshot().into_iter().find(|ap| ap.ssid == ssid))
        else {
            return false;
        };
        match self.bus.call(&Call {
            destination: "org.freedesktop.NetworkManager",
            path: "/org/freedesktop/NetworkManager",
            interface: "org.freedesktop.NetworkManager",
            member: "AddAndActivateConnection",
            signature: "a{sa{sv}}oo",
            body: wire::body_add_and_activate(
                &ap.ssid_bytes,
                &ap.ssid,
                password,
                &wire::new_uuid(),
                &ap.path,
                &device.clone(),
                ap.key_mgmt(),
            ),
        }) {
            Ok(serial) => {
                self.pending
                    .insert(serial, (SysPending::NmActivate, Instant::now()));
                true
            }
            Err(error) => {
                eprintln!("Hyprrust: activation failed: {error}");
                false
            }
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
                self.pending
                    .insert(serial, (SysPending::NetworkDevices, Instant::now()));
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
                .any(|(p, _)| matches!(p, SysPending::NetworkDevice(p2) if p2 == &path))
            {
                continue;
            }
            if let Ok(serial) = self.bus.call(&nm_getall(
                &path.clone(),
                "org.freedesktop.NetworkManager.Device",
            )) {
                self.pending
                    .insert(serial, (SysPending::NetworkDevice(path), Instant::now()));
            }
        }
    }

    /// Applies a NetworkManager `PropertiesChanged` payload directly.
    /// Returns false when the path is unknown (caller falls back to a
    /// full device refresh).
    fn apply_network_changed(&mut self, message: &Message) -> bool {
        let Some(path) = message.path.as_deref() else {
            return false;
        };
        let is_ap = path.contains("AccessPoint");
        if !is_ap && !self.device_info.contains_key(path) {
            return false;
        }
        let mut reader = wire::Reader::new(&message.body, message.big_endian);
        let Some(_iface) = reader.string() else {
            return false;
        };
        let Some(dict) = reader.dict() else {
            return false;
        };
        if is_ap {
            self.apply_network_ap_dict(path, &dict);
            true
        } else {
            let dev = device_from_dict(path, &dict, self.device_info.get(path));
            let ap = dev.access_point.clone();
            self.device_info.insert(path.to_owned(), dev);
            self.recompute_network();
            if let Some(ap) = ap
                && !self
                    .pending
                    .values()
                    .any(|(p, _)| matches!(p, SysPending::NetworkAp(p2) if p2 == &ap))
                && let Ok(serial) = self.bus.call(&nm_getall(
                    &ap.clone(),
                    "org.freedesktop.NetworkManager.AccessPoint",
                ))
            {
                self.pending
                    .insert(serial, (SysPending::NetworkAp(ap), Instant::now()));
            }
            true
        }
    }

    fn apply_network_ap_dict(&mut self, path: &str, dict: &[(String, Basic<'_>)]) {
        let mut ap = self.ap_info.get(path).cloned().unwrap_or(NetworkAp {
            path: path.to_string(),
            ..Default::default()
        });
        for (key, value) in dict {
            match (key.as_str(), value) {
                ("Ssid", Basic::Bytes(bytes)) => {
                    ap.ssid_bytes = bytes.iter().copied().take(64).collect();
                    ap.ssid = cap_device_label(&String::from_utf8_lossy(bytes));
                }
                ("Strength", Basic::Byte(v)) => ap.strength = *v,
                ("Strength", Basic::UInt(v)) => ap.strength = (*v).min(255) as u8,
                // NM property names are `WpaFlags`/`RsnFlags`; `Flags`
                // bit 0 is privacy (WPS bits 1+ do not mean secured).
                ("Flags", Basic::UInt(v)) => {
                    ap.flags = *v;
                    ap.refresh_secured();
                }
                ("WpaFlags", Basic::UInt(v)) => {
                    ap.wpa_flags = *v;
                    ap.refresh_secured();
                }
                ("RsnFlags", Basic::UInt(v)) => {
                    ap.rsn_flags = *v;
                    ap.refresh_secured();
                }
                _ => {}
            }
        }
        self.ap_info.insert(path.to_owned(), ap);
        self.recompute_network();
    }

    fn apply_network_device(&mut self, path: &str, message: &Message) {
        let Some(dict) = parse_dict_message(message) else {
            return;
        };
        let dev = device_from_dict(path, &dict, None);
        let ap = dev.access_point.clone();
        self.device_info.insert(path.to_owned(), dev);
        self.recompute_network();
        if let Some(ap) = ap
            && !self
                .pending
                .values()
                .any(|(p, _)| matches!(p, SysPending::NetworkAp(p2) if p2 == &ap))
            && let Ok(serial) = self.bus.call(&nm_getall(
                &ap.clone(),
                "org.freedesktop.NetworkManager.AccessPoint",
            ))
        {
            self.pending
                .insert(serial, (SysPending::NetworkAp(ap), Instant::now()));
        }
    }

    fn apply_network_ap(&mut self, path: &str, message: &Message) {
        let Some(dict) = parse_dict_message(message) else {
            return;
        };
        self.apply_network_ap_dict(path, &dict);
    }

    fn recompute_network(&mut self) {
        // VPN = any activated TUN (16) / WireGuard (29) device.
        // Mullvad-style tunnels report Vpn=false in NM, so device
        // type is the reliable signal (plugin VPNs show up as TUN
        // devices too).
        let tunnel_active = self
            .device_info
            .values()
            .any(|d| (d.dtype == 16 || d.dtype == 29) && d.state == 100);
        let vpn = tunnel_active;
        // Prefer an activated wifi device, then any activated device, then
        // the first wifi/ethernet device we know about.
        let mut best: Option<(&NmDevice, Option<&NetworkAp>)> = None;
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
                ssid: ap.map(|a| a.ssid.clone()).unwrap_or_default(),
                strength: ap.map(|a| a.strength).unwrap_or(0),
                vpn,
            },
            None => crate::metrics::NetworkInfo {
                vpn,
                ..Default::default()
            },
        };
    }
}

fn device_from_dict(
    _path: &str,
    dict: &[(String, Basic<'_>)],
    existing: Option<&NmDevice>,
) -> NmDevice {
    let mut dev = existing.cloned().unwrap_or(NmDevice {
        interface: String::new(),
        dtype: 0,
        state: 0,
        access_point: None,
    });
    for (key, value) in dict {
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
    dev
}

/// Finds the user's active logind session path by scanning
/// `/run/systemd/sessions/*` (ID=/USERNAME=/STATE= files).
fn scan_active_session() -> Option<String> {
    let user = std::env::var("USER").ok()?;
    let mut fallback: Option<String> = None;
    for entry in std::fs::read_dir("/run/systemd/sessions").ok()?.flatten() {
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let field = |key: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(key))
                .map(str::trim)
        };
        if field("USER=") != Some(user.as_str()) {
            continue;
        }
        let file_name = entry.file_name();
        let Some(id) = file_name.to_str() else {
            continue;
        };
        if field("STATE=") == Some("active") {
            return Some(format!("/org/freedesktop/login1/session/{id}"));
        }
        fallback = Some(format!("/org/freedesktop/login1/session/{id}"));
    }
    fallback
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
        path: "/",
        interface: "org.freedesktop.DBus.ObjectManager",
        member: "GetManagedObjects",
        signature: "",
        body: Vec::new(),
    }
}

/// Connects to the system bus, subscribes to the enabled producers
/// (BlueZ/NetworkManager), and reads the initial Bluetooth state.
pub(crate) fn open_system(
    needs: super::dbus::BusNeeds,
    deadline: Instant,
) -> io::Result<(SystemBus, BluetoothState)> {
    let mut bus = Bus::open(&system_addresses())?;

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
        bus.request(&get_managed_objects(), deadline)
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

/// True when a BlueZ `PropertiesChanged` signal touches a property the bar
/// shows. Body: `s` interface, `a{sv}` changed, `as` invalidated.
pub(crate) fn is_relevant_bluez_change(message: &Message) -> bool {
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

/// Extracts adapter power and connected device names from a
/// `GetManagedObjects` reply (`a{oa{sa{sv}}}`).
pub(crate) fn parse_managed_objects(message: &Message) -> Option<BluetoothState> {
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

    let mut adapter_path = String::new();
    while body.pos() < objects_end {
        body.align(8)?;
        let object_path = body.string()?.to_owned();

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
                    if adapter_path.is_empty() {
                        adapter_path = object_path.clone();
                    }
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
        adapter_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::Bus;

    fn test_system() -> SystemBus {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        SystemBus::new(Bus {
            stream: a,
            inbuf: Vec::new(),
            start: 0,
            queued: Vec::new(),
            serial: 0,
            unique_name: String::new(),
        })
    }

    #[test]
    fn device_from_dict_reads_nm_fields() {
        let dict = vec![
            ("Interface".to_string(), Basic::Text("wlan0")),
            ("DeviceType".to_string(), Basic::UInt(2)),
            ("State".to_string(), Basic::UInt(100)),
            (
                "ActiveAccessPoint".to_string(),
                Basic::Text("/org/freedesktop/NetworkManager/AccessPoint/1"),
            ),
        ];
        let dev = device_from_dict("/dev/1", &dict, None);
        assert_eq!(dev.interface, "wlan0");
        assert_eq!(dev.dtype, 2);
        assert_eq!(dev.state, 100);
        assert_eq!(
            dev.access_point.as_deref(),
            Some("/org/freedesktop/NetworkManager/AccessPoint/1")
        );
    }

    #[test]
    fn recompute_prefers_connected_wifi_with_ap_info() {
        let mut system = test_system();
        system.device_info.insert(
            "/dev/wlan".to_string(),
            NmDevice {
                interface: "wlan0".to_string(),
                dtype: 2,
                state: 100,
                access_point: Some("/ap/1".to_string()),
            },
        );
        system.device_info.insert(
            "/dev/eth".to_string(),
            NmDevice {
                interface: "eth0".to_string(),
                dtype: 1,
                state: 100,
                access_point: None,
            },
        );
        system.ap_info.insert(
            "/ap/1".to_string(),
            NetworkAp {
                path: "/ap/1".to_string(),
                ssid: "HomeNet".to_string(),
                ssid_bytes: b"HomeNet".to_vec(),
                strength: 72,
                secured: true,
                ..Default::default()
            },
        );
        system.recompute_network();
        assert_eq!(system.network.interface, "wlan0");
        assert_eq!(system.network.ssid, "HomeNet");
        assert_eq!(system.network.strength, 72);
        assert_eq!(system.network.state, "connected");
    }

    #[test]
    fn aps_snapshot_dedupes_by_ssid_strongest_first() {
        let mut system = test_system();
        for (path, ssid, strength, secured) in [
            ("/ap/1", "Home", 40u8, true),
            ("/ap/2", "Home", 85u8, true),
            ("/ap/3", "Cafe", 60u8, false),
            ("/ap/4", "", 99u8, false),
        ] {
            system.ap_info.insert(
                path.to_string(),
                NetworkAp {
                    path: path.to_string(),
                    ssid: ssid.to_string(),
                    ssid_bytes: ssid.as_bytes().to_vec(),
                    strength,
                    secured,
                    ..Default::default()
                },
            );
        }
        let aps = system.aps_snapshot();
        assert_eq!(aps.len(), 2);
        assert_eq!(aps[0].ssid, "Home");
        assert_eq!(aps[0].strength, 85);
        assert!(aps[0].secured);
        assert_eq!(aps[1].ssid, "Cafe");
        assert!(!aps[1].secured);
    }

    #[test]
    fn ap_dict_reads_security_flags() {
        let mut system = test_system();
        let dict = vec![
            ("Ssid".to_string(), Basic::Bytes(b"Home")),
            ("Strength".to_string(), Basic::Byte(70)),
            ("Flags".to_string(), Basic::UInt(1)),
            ("RsnFlags".to_string(), Basic::UInt(0x48)),
        ];
        system.apply_network_ap_dict("/ap/9", &dict);
        let ap = &system.ap_info["/ap/9"];
        assert_eq!(ap.ssid, "Home");
        assert_eq!(ap.ssid_bytes, b"Home");
        assert_eq!(ap.strength, 70);
        assert!(ap.secured);
        assert_eq!(ap.key_mgmt(), "wpa-psk");
        // A later dict with Flags=0 (privacy off, WPS only) and no
        // Wpa/Rsn flags clears secured again.
        let open = vec![
            ("Flags".to_string(), Basic::UInt(6)),
            ("RsnFlags".to_string(), Basic::UInt(0)),
        ];
        system.apply_network_ap_dict("/ap/9", &open);
        assert!(!system.ap_info["/ap/9"].secured);
    }

    #[test]
    fn recompute_detects_vpn_tunnel() {
        let mut system = test_system();
        system.device_info.insert(
            "/dev/wg".to_string(),
            NmDevice {
                interface: "wg0".to_string(),
                dtype: 29,
                state: 100,
                access_point: None,
            },
        );
        system.recompute_network();
        assert!(system.network.vpn);
    }
}
