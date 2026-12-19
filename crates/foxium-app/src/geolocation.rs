//! G8.5: the system location provider.
//!
//! Foxium asks GeoClue 2, the Linux location service, over the system bus. The
//! conversation runs on its own thread: a D-Bus round trip or a slow provider
//! must never stop the GTK loop, and a page must never wait on the main thread.
//! The thread reports positions and failures back to the loop through a
//! channel, and the loop answers the engine.
//!
//! Privacy rules this module keeps:
//!
//! - It only runs while a document the user allowed waits for a position. When
//!   the last request or watch ends, the GeoClue client is stopped, so the
//!   device is not polled for nothing.
//! - Nothing is written to disk and nothing is logged but the fact that a
//!   position arrived. The numbers stay in memory.
//! - A provider that cannot answer reports a failure. No position is invented
//!   and no address lookup is used as a substitute.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;

use foxium_engine::GeoPosition;

/// The D-Bus name of the location service.
const SERVICE: &str = "org.freedesktop.GeoClue2";
/// The manager object, which hands out clients.
const MANAGER_PATH: &str = "/org/freedesktop/GeoClue2/Manager";
/// The manager interface.
const MANAGER: &str = "org.freedesktop.GeoClue2.Manager";
/// The client interface.
const CLIENT: &str = "org.freedesktop.GeoClue2.Client";
/// The location interface.
const LOCATION: &str = "org.freedesktop.GeoClue2.Location";
/// The desktop id GeoClue records for the request.
const DESKTOP_ID: &str = "org.foxium.Foxium";
/// How long one D-Bus call may take before it counts as a failure.
const CALL_TIMEOUT_MS: i32 = 8000;
/// How long the provider waits before it tries again after a failure.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// What the provider thread tells the browser.
#[derive(Debug, Clone)]
pub enum GeoEvent {
    /// A position the provider reported.
    Position(GeoPosition),
    /// The provider cannot give a position. The text says why.
    Unavailable(String),
}

/// What the browser tells the provider thread.
#[derive(Debug, Clone, Copy)]
enum Command {
    /// A document needs positions now.
    Needed,
    /// No document needs positions any more.
    Idle,
}

/// The handle the window keeps. Dropping it stops the thread.
pub struct GeoClue {
    commands: Sender<Command>,
}

impl GeoClue {
    /// Starts the provider thread. It connects to GeoClue only when a document
    /// first needs a position.
    pub fn start(events: async_channel::Sender<GeoEvent>) -> Self {
        let (commands, inbox) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("foxium-geoclue".into())
            .spawn(move || run(events, inbox));
        if let Err(error) = spawned {
            tracing::warn!(%error, "cannot start the location thread");
        }
        Self { commands }
    }

    /// A document needs positions now.
    pub fn needed(&self) {
        let _ = self.commands.send(Command::Needed);
    }

    /// No document needs positions any more.
    pub fn idle(&self) {
        let _ = self.commands.send(Command::Idle);
    }
}

/// The provider thread: one GeoClue client, polled only while it is needed.
fn run(events: async_channel::Sender<GeoEvent>, inbox: Receiver<Command>) {
    let mut needed = false;
    let mut client: Option<Client> = None;
    let mut last: Option<GeoPosition> = None;
    let mut failed = false;
    let mut retry_at: Option<Instant> = None;

    loop {
        let wait = if needed {
            Duration::from_millis(1000)
        } else {
            Duration::from_secs(30)
        };
        match inbox.recv_timeout(wait) {
            Ok(Command::Needed) => needed = true,
            Ok(Command::Idle) => needed = false,
            // A timeout is the normal case: it is the moment to poll again.
            Err(RecvTimeoutError::Timeout) => {}
            // The window is gone, so the thread ends.
            Err(RecvTimeoutError::Disconnected) => break,
        }

        if !needed {
            if let Some(client) = client.take() {
                client.stop();
            }
            last = None;
            failed = false;
            retry_at = None;
            continue;
        }

        if retry_at.is_some_and(|at| Instant::now() < at) {
            continue;
        }

        if client.is_none() {
            match Client::start() {
                Ok(started) => {
                    tracing::info!("location provider started");
                    client = Some(started);
                    failed = false;
                }
                Err(reason) => {
                    if !failed {
                        tracing::warn!(%reason, "location provider is not available");
                        let _ = events.send_blocking(GeoEvent::Unavailable(reason));
                        failed = true;
                    }
                    retry_at = Some(Instant::now() + RETRY_AFTER);
                    continue;
                }
            }
        }

        let Some(active) = client.as_ref() else {
            continue;
        };
        match active.position() {
            Ok(Some(position)) => {
                let changed = last.is_none_or(|old| old != position);
                if changed {
                    last = Some(position);
                    let _ = events.send_blocking(GeoEvent::Position(position));
                }
            }
            // The provider is still looking. Nothing to report yet.
            Ok(None) => {}
            Err(reason) => {
                if !failed {
                    tracing::warn!(%reason, "location provider stopped");
                    let _ = events.send_blocking(GeoEvent::Unavailable(reason));
                    failed = true;
                }
                if let Some(client) = client.take() {
                    client.stop();
                }
                retry_at = Some(Instant::now() + RETRY_AFTER);
            }
        }
    }

    if let Some(client) = client {
        client.stop();
    }
}

/// One GeoClue client, on one D-Bus connection.
///
/// The connection must stay open: GeoClue deletes a client when the connection
/// that asked for it goes away, which is why the whole conversation happens on
/// this thread with one connection.
struct Client {
    connection: gio::DBusConnection,
    path: String,
}

impl Client {
    fn start() -> Result<Self, String> {
        let connection = gio::bus_get_sync(gio::BusType::System, gio::Cancellable::NONE)
            .map_err(|error| format!("no system bus: {error}"))?;
        let path = call(
            &connection,
            MANAGER_PATH,
            MANAGER,
            "GetClient",
            None,
            // The reply is a one-element struct, not a bare object path.
            Some(glib::VariantTy::new("(o)").expect("a valid signature")),
        )?
        .get::<(String,)>()
        .ok_or("the location service gave no client")?
        .0;
        // GeoClue records which application asked. Without it the client is
        // anonymous and the service refuses to start.
        call(
            &connection,
            &path,
            "org.freedesktop.DBus.Properties",
            "Set",
            // `Properties.Set` takes (ssv): the interface, the property name and
            // the value as a variant.
            Some(
                &(
                    "org.freedesktop.GeoClue2.Client",
                    "DesktopId",
                    glib::Variant::from(DESKTOP_ID),
                )
                    .to_variant(),
            ),
            None,
        )?;
        call(&connection, &path, CLIENT, "Start", None, None)?;
        Ok(Self { connection, path })
    }

    /// The current position, or `None` while the provider is still looking.
    fn position(&self) -> Result<Option<GeoPosition>, String> {
        let reply = call(
            &self.connection,
            &self.path,
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&("org.freedesktop.GeoClue2.Client", "Location").to_variant()),
            Some(glib::VariantTy::new("(v)").expect("a valid signature")),
        )?;
        let inner: glib::Variant = reply
            .get::<(glib::Variant,)>()
            .ok_or("the location service gave no location")?
            .0;
        let location: String = inner.get().unwrap_or_default();
        if location.is_empty() || location == "/" {
            return Ok(None);
        }

        let reply = call(
            &self.connection,
            &location,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            Some(&(LOCATION,).to_variant()),
            Some(glib::VariantTy::new("(a{sv})").expect("a valid signature")),
        )?;
        let properties: HashMap<String, glib::Variant> = reply
            .get::<(HashMap<String, glib::Variant>,)>()
            .ok_or("the location service gave no properties")?
            .0;

        let latitude = number(&properties, "Latitude")
            .ok_or("the location service gave no latitude")?;
        let longitude = number(&properties, "Longitude")
            .ok_or("the location service gave no longitude")?;
        Ok(Some(GeoPosition {
            latitude,
            longitude,
            accuracy: number(&properties, "Accuracy").unwrap_or(0.0),
            altitude: number(&properties, "Altitude"),
            altitude_accuracy: None,
            heading: number(&properties, "Heading"),
            speed: number(&properties, "Speed"),
        }))
    }

    /// Ends the client. GeoClue stops looking as soon as the last client stops.
    fn stop(&self) {
        let _ = call(&self.connection, &self.path, CLIENT, "Stop", None, None);
        let _ = call(
            &self.connection,
            MANAGER_PATH,
            MANAGER,
            "DeleteClient",
            // `DeleteClient` takes an object path, not a string.
            Some(&glib::Variant::tuple_from_iter([object_path(&self.path)])),
            None,
        );
        tracing::info!("location provider stopped");
    }
}

/// An object path as the `o` type D-Bus expects, not the `s` a plain string
/// would give.
fn object_path(path: &str) -> glib::Variant {
    glib::Variant::parse(Some(glib::VariantTy::OBJECT_PATH), path)
        .unwrap_or_else(|_| glib::Variant::from(path))
}

/// One D-Bus call on the provider thread.
fn call(
    connection: &gio::DBusConnection,
    path: &str,
    interface: &str,
    method: &str,
    parameters: Option<&glib::Variant>,
    reply_type: Option<&glib::VariantTy>,
) -> Result<glib::Variant, String> {
    connection
        .call_sync(
            Some(SERVICE),
            path,
            interface,
            method,
            parameters,
            reply_type,
            gio::DBusCallFlags::NONE,
            CALL_TIMEOUT_MS,
            gio::Cancellable::NONE,
        )
        .map_err(|error| format!("{method}: {error}"))
}

/// A finite number from a property table. GeoClue reports NaN for a value it
/// does not know, and a page must never see that.
fn number(properties: &HashMap<String, glib::Variant>, key: &str) -> Option<f64> {
    properties
        .get(key)
        .and_then(|value| value.get::<f64>())
        .filter(|value| value.is_finite())
}
