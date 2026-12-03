//! D-Bus workers for notification counting and BlueZ status.

use std::{
    collections::HashMap,
    io::Write,
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};

use zbus::{
    MatchRule,
    blocking::{Connection as DBusConnection, MessageIterator, Proxy as DBusProxy},
    message::{Message, Type as MessageType},
    zvariant::{OwnedObjectPath, OwnedValue, Structure},
};

use crate::resources::CancellationToken;

/// Live D-Bus state for Bluetooth and notification method calls.
///
/// Notifications arrive on the session bus. BlueZ lives on the system bus.
/// Both are collected by worker threads and exposed without subprocesses.
pub(crate) struct DbusMonitor {
    /// Notification thread writes one `N` byte per `Notify` method call.
    pub(crate) reader: UnixStream,
    pub(crate) bluetooth: Arc<Mutex<BluetoothState>>,
    pub(crate) _threads: Vec<JoinHandle<()>>,
}

/// Snapshot of BlueZ adapter and connected-device state.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct BluetoothState {
    pub(crate) powered: Option<bool>,
    pub(crate) devices: Vec<String>,
}

pub(crate) type ManagedObjects =
    HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

impl DbusMonitor {
    pub(crate) fn start(token: CancellationToken) -> Option<Self> {
        let session = DBusConnection::session().ok()?;
        let (reader, writer) = UnixStream::pair().ok()?;
        reader.set_nonblocking(true).ok()?;

        let notification_writer = writer.try_clone().ok()?;
        drop(writer);

        let mut threads = Vec::new();
        let notification_token = token.clone();
        threads.push(thread::spawn(move || {
            notification_loop(session, notification_writer, notification_token);
        }));

        let bluetooth = Arc::new(Mutex::new(BluetoothState::default()));

        if let Ok(system) = DBusConnection::system() {
            refresh_bluetooth(&system, &bluetooth);
            let shared = Arc::clone(&bluetooth);
            let bluetooth_token = token.clone();
            threads.push(thread::spawn(move || {
                bluetooth_loop(system, shared, bluetooth_token);
            }));
        }

        Some(Self {
            reader,
            bluetooth,
            _threads: threads,
        })
    }

    pub(crate) fn bluetooth_snapshot(&self) -> BluetoothState {
        self.bluetooth
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

/// Watches `org.freedesktop.Notifications.Notify` calls and signals the main loop.
///
/// Other clients' method calls only arrive in D-Bus monitor mode; a normal
/// match rule would just subscribe to calls addressed to this process.
pub(crate) fn notification_loop(
    connection: DBusConnection,
    mut writer: UnixStream,
    token: CancellationToken,
) {
    let Ok(proxy) = DBusProxy::new(
        &connection,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus.Monitoring",
    ) else {
        return;
    };

    let rules = ["type='method_call',interface='org.freedesktop.Notifications',member='Notify'"];
    if proxy
        .call::<_, _, ()>("BecomeMonitor", &(&rules as &[&str], 0u32))
        .is_err()
    {
        return;
    }

    let mut messages = MessageIterator::from(connection);
    while let Some(Ok(message)) = messages.next() {
        if token.is_cancelled() {
            break;
        }
        // A non-zero `replaces_id` updates an existing notification. Counting
        // it again would inflate the counter on every progress update.
        if notification_replaces_id(&message).is_some_and(|id| id == 0)
            && writer.write_all(b"N").is_err()
        {
            break;
        }
    }
}

/// Returns the `replaces_id` from a notification `Notify` call body.
///
/// The body is `susssasa{sv}i`; `replaces_id` is the second field. A parse
/// failure returns `None` and the call is not counted.
pub(crate) fn notification_replaces_id(message: &Message) -> Option<u32> {
    let body = message.body();
    let structure: Structure<'_> = body.deserialize().ok()?;
    structure.fields().get(1)?.downcast_ref::<u32>().ok()
}

/// Watches BlueZ property changes and refreshes the shared snapshot.
pub(crate) fn bluetooth_loop(
    connection: DBusConnection,
    shared: Arc<Mutex<BluetoothState>>,
    token: CancellationToken,
) {
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender("org.bluez")
        .expect("valid bus name")
        .interface("org.freedesktop.DBus.Properties")
        .expect("valid interface name")
        .member("PropertiesChanged")
        .expect("valid member name")
        .path_namespace("/org/bluez")
        .expect("valid path namespace")
        .build();

    let Ok(mut messages) = MessageIterator::for_match_rule(rule, &connection, Some(64)) else {
        return;
    };

    while let Some(Ok(_)) = messages.next() {
        if token.is_cancelled() {
            break;
        }
        refresh_bluetooth(&connection, &shared);
    }
}

/// Reads BlueZ managed objects and stores adapter power plus connected devices.
pub(crate) fn refresh_bluetooth(connection: &DBusConnection, shared: &Mutex<BluetoothState>) {
    let Ok(proxy) = DBusProxy::new(
        connection,
        "org.bluez",
        "/",
        "org.freedesktop.DBus.ObjectManager",
    ) else {
        return;
    };

    let Ok(objects) = proxy.call::<_, _, ManagedObjects>("GetManagedObjects", &()) else {
        return;
    };

    let next = bluetooth_state_from_objects(&objects);
    let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());

    if *state != next {
        *state = next;
    }
}

/// Extracts adapter power and connected device names from BlueZ objects.
pub(crate) fn bluetooth_state_from_objects(objects: &ManagedObjects) -> BluetoothState {
    let mut adapter_found = false;
    let mut powered = false;
    let mut devices = Vec::new();

    for interfaces in objects.values() {
        if let Some(adapter) = interfaces.get("org.bluez.Adapter1") {
            adapter_found = true;
            powered |= bool_property(adapter, "Powered").unwrap_or(false);
        }

        if let Some(device) = interfaces.get("org.bluez.Device1")
            && bool_property(device, "Connected").unwrap_or(false)
        {
            let name = string_property(device, "Alias")
                .or_else(|| string_property(device, "Name"))
                .unwrap_or_else(|| "UNKNOWN DEVICE".to_string());
            devices.push(name);
        }
    }

    devices.sort();
    devices.dedup();

    BluetoothState {
        powered: adapter_found.then_some(powered),
        devices,
    }
}

pub(crate) fn bool_property(properties: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    properties.get(key)?.downcast_ref::<bool>().ok()
}

pub(crate) fn string_property(
    properties: &HashMap<String, OwnedValue>,
    key: &str,
) -> Option<String> {
    properties.get(key)?.downcast_ref::<String>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_replaces_id_is_read_from_body() {
        let new = notify_message(0);
        assert_eq!(notification_replaces_id(&new), Some(0));

        let update = notify_message(42);
        assert_eq!(notification_replaces_id(&update), Some(42));
    }

    fn notify_message(replaces_id: u32) -> Message {
        let body = (
            "app".to_string(),
            replaces_id,
            String::new(),
            "summary".to_string(),
            "body".to_string(),
            Vec::<String>::new(),
            HashMap::<String, OwnedValue>::new(),
            5000i32,
        );

        Message::method_call("/org/freedesktop/Notifications", "Notify")
            .unwrap()
            .interface("org.freedesktop.Notifications")
            .unwrap()
            .destination("org.freedesktop.Notifications")
            .unwrap()
            .build(&body)
            .unwrap()
    }

    #[test]
    fn bluez_objects_yield_power_and_connected_devices() {
        let mut objects = ManagedObjects::new();

        let mut adapter = HashMap::new();
        adapter.insert("Powered".to_string(), OwnedValue::from(true));
        objects.insert(
            "/org/bluez/hci0".try_into().unwrap(),
            HashMap::from([("org.bluez.Adapter1".to_string(), adapter)]),
        );

        let mut connected = HashMap::new();
        connected.insert("Connected".to_string(), OwnedValue::from(true));
        connected.insert(
            "Alias".to_string(),
            OwnedValue::try_from(zbus::zvariant::Value::from("Headphones")).unwrap(),
        );
        objects.insert(
            "/org/bluez/hci0/dev_AA".try_into().unwrap(),
            HashMap::from([("org.bluez.Device1".to_string(), connected)]),
        );

        let mut idle = HashMap::new();
        idle.insert("Connected".to_string(), OwnedValue::from(false));
        idle.insert(
            "Alias".to_string(),
            OwnedValue::try_from(zbus::zvariant::Value::from("Idle Mouse")).unwrap(),
        );
        objects.insert(
            "/org/bluez/hci0/dev_BB".try_into().unwrap(),
            HashMap::from([("org.bluez.Device1".to_string(), idle)]),
        );

        let state = bluetooth_state_from_objects(&objects);
        assert_eq!(state.powered, Some(true));
        assert_eq!(state.devices, vec!["Headphones".to_string()]);
    }
}
