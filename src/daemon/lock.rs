//! Watch the login1 session for lock hints.
//!
//! The daemon stops decoding video while the session is locked. Wayland has
//! no standard way to tell a client that the screen is locked, so the state
//! comes from logind over the system bus.
//!
//! The watcher runs in its own thread because the D-Bus connection blocks.
//! It posts every change over a channel and keeps the connection alive for
//! as long as the daemon runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use calloop::channel::Sender;
use dbus::Message;
use dbus::arg::messageitem::MessageItem;
use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::Connection;
use dbus::message::MatchRule;
use dbus::strings::{BusName, Interface, Member, Path};

const LOGIN1: &str = "org.freedesktop.login1";
const SESSION_INTERFACE: &str = "org.freedesktop.login1.Session";
const MANAGER_INTERFACE: &str = "org.freedesktop.login1.Manager";
const AUTO_SESSION: &str = "/org/freedesktop/login1/session/auto";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

/// The property that carries the lock state. It was called `LockHint` before
/// systemd 250 and `LockedHint` after, so both are read.
const LOCK_PROPERTIES: [&str; 2] = ["LockedHint", "LockHint"];

/// How long the watcher waits for a message before it checks the stop flag.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// The lock state of the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    /// The session is locked. The daemon must not decode.
    Locked,
    /// The session is unlocked.
    Unlocked,
}

/// Watch the session lock and report every change.
pub struct LockWatcher {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LockWatcher {
    /// Start the watcher.
    ///
    /// The error is not fatal for the daemon: a session that cannot be found
    /// simply means the lock state stays unknown and the daemon keeps
    /// playing.
    pub fn spawn(sender: Sender<LockState>) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = thread::Builder::new()
            .name("lwp-lock".to_string())
            .spawn(move || {
                if let Err(err) = watch(&sender, &thread_stop) {
                    tracing::debug!("session lock watch stopped: {err:#}");
                }
            })
            .context("cannot start the session lock thread")?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for LockWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Connect to logind and report the lock state until the watcher is stopped.
fn watch(sender: &Sender<LockState>, stop: &AtomicBool) -> Result<()> {
    let connection = Connection::new_system().context("cannot connect to the system bus")?;
    let path = session_path(&connection)?;

    let state = lock_state(&connection, &path)?;
    tracing::debug!("session lock state: {state:?}");
    if sender.send(state).is_err() {
        return Ok(());
    }

    // The match rule has no path, because logind encodes the path of a
    // session. The callback filters on the path of the message.
    let rule = MatchRule::new_signal(PROPERTIES_INTERFACE, "PropertiesChanged");
    let sender = sender.clone();
    let my_path = path.clone();
    connection
        .add_match(
            rule,
            move |args: (String, PropMap, Vec<String>), _, message| {
                let is_mine = match message.path() {
                    Some(path) => path == my_path.as_str(),
                    None => false,
                };
                tracing::trace!(
                    "login1 property change, mine={is_mine}, path={:?}",
                    message.path().map(|path| path.to_string())
                );
                if is_mine && args.0 == SESSION_INTERFACE {
                    if let Some(state) = changed_state(&args.1) {
                        let _ = sender.send(state);
                    }
                }
                true
            },
        )
        .context("cannot watch the session lock")?;

    // The blocking connection only dispatches signals while it processes
    // messages, so the loop has to call `process` instead of sleeping.
    while !stop.load(Ordering::Relaxed) {
        let _ = connection.process(POLL_INTERVAL);
    }
    Ok(())
}

/// The lock state from a changed property set.
fn changed_state(changed: &PropMap) -> Option<LockState> {
    for name in LOCK_PROPERTIES {
        if let Some(value) = changed.get(name) {
            let value: &Variant<Box<dyn RefArg>> = value;
            return Some(state_from_bool(value.0.as_i64().unwrap_or(0) != 0));
        }
    }
    None
}

/// The lock state of a session, read from its properties.
fn lock_state(connection: &Connection, path: &str) -> Result<LockState> {
    for name in LOCK_PROPERTIES {
        let Ok(value) = property(connection, path, SESSION_INTERFACE, name) else {
            continue;
        };
        return Ok(state_from_bool(value.0.as_i64().unwrap_or(0) != 0));
    }
    bail!("the login1 session has no lock hint property")
}

/// Read one property of an object.
fn property(
    connection: &Connection,
    path: &str,
    interface: &str,
    name: &str,
) -> Result<Variant<Box<dyn RefArg>>> {
    let proxy = connection.with_proxy(LOGIN1, path, Duration::from_secs(5));
    let (value,): (Variant<Box<dyn RefArg>>,) = proxy
        .method_call(PROPERTIES_INTERFACE, "Get", (interface, name))
        .with_context(|| format!("cannot read {interface}.{name}"))?;
    Ok(value)
}

fn state_from_bool(locked: bool) -> LockState {
    if locked {
        LockState::Locked
    } else {
        LockState::Unlocked
    }
}

/// The object path of the session that belongs to this process.
///
/// The path is read from the manager because logind encodes it and the
/// `auto` alias only works for method calls.
fn session_path(connection: &Connection) -> Result<String> {
    let id = property(connection, AUTO_SESSION, SESSION_INTERFACE, "Id")?;
    let id =
        id.0.as_str()
            .context("the session id is not a string")?
            .to_string();

    let message = Message::method_call(
        &BusName::from(LOGIN1),
        &Path::new(MANAGER_PATH).map_err(|err| anyhow::anyhow!("{err}"))?,
        &Interface::new(MANAGER_INTERFACE).map_err(|err| anyhow::anyhow!("{err}"))?,
        &Member::new("GetSession").map_err(|err| anyhow::anyhow!("{err}"))?,
    )
    .append1(&id);

    let mut reply = connection
        .channel()
        .send_with_reply_and_block(message, Duration::from_secs(5))
        .context("cannot ask the login1 manager for the session")?;
    let items = reply.as_result()?.get_items();
    match items.first() {
        Some(MessageItem::ObjectPath(path)) => Ok(path.to_string()),
        _ => bail!("the login1 session has no path"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(name: &str, locked: bool) -> PropMap {
        let mut map = PropMap::new();
        map.insert(
            name.to_string(),
            Variant(Box::new(locked) as Box<dyn RefArg>),
        );
        map
    }

    #[test]
    fn reads_the_lock_hint_from_changed_properties() {
        assert_eq!(
            changed_state(&changed("LockedHint", true)),
            Some(LockState::Locked)
        );
        assert_eq!(
            changed_state(&changed("LockedHint", false)),
            Some(LockState::Unlocked)
        );
    }

    #[test]
    fn reads_the_old_property_name() {
        assert_eq!(
            changed_state(&changed("LockHint", true)),
            Some(LockState::Locked)
        );
    }

    #[test]
    fn ignores_other_properties() {
        assert_eq!(changed_state(&changed("IdleHint", true)), None);
    }
}
