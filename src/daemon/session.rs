//! Watch the session state through logind.
//!
//! The daemon stops decoding video while the session is locked and while the
//! machine is about to suspend. Wayland has no standard way to tell a client
//! that the screen is locked, so the state comes from logind over the system
//! bus.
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

/// A change of the session state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    /// The session is locked or unlocked.
    Locked(bool),
    /// The machine is about to suspend, or it woke up.
    Sleeping(bool),
}

/// What the session is doing.
///
/// A locked session and a machine that is about to suspend both stop the
/// decoding. The two causes are tracked apart, because a session can be
/// locked while the machine suspends.
#[derive(Debug, Default, Clone, Copy)]
pub struct SessionState {
    locked: bool,
    sleeping: bool,
}

impl SessionState {
    /// Apply a change and report whether the playback state changed.
    pub fn apply(&mut self, event: SessionEvent) -> bool {
        let before = self.paused();
        match event {
            SessionEvent::Locked(locked) => self.locked = locked,
            SessionEvent::Sleeping(sleeping) => self.sleeping = sleeping,
        }
        before != self.paused()
    }

    /// True when nothing may be decoded.
    pub fn paused(&self) -> bool {
        self.locked || self.sleeping
    }
}

/// Watch the session state and report every change.
pub struct SessionWatcher {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl SessionWatcher {
    /// Start the watcher.
    ///
    /// The error is not fatal for the daemon: a session that cannot be found
    /// simply means the state stays unknown and the daemon keeps playing.
    pub fn spawn(sender: Sender<SessionEvent>) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = thread::Builder::new()
            .name("lwp-session".to_string())
            .spawn(move || {
                if let Err(err) = watch(&sender, &thread_stop) {
                    tracing::debug!("session watch stopped: {err:#}");
                }
            })
            .context("cannot start the session thread")?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for SessionWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Connect to logind and report the session state until the watcher is stopped.
fn watch(sender: &Sender<SessionEvent>, stop: &AtomicBool) -> Result<()> {
    let connection = Connection::new_system().context("cannot connect to the system bus")?;
    let path = session_path(&connection)?;

    let locked = lock_state(&connection, &path)?;
    tracing::debug!("session lock state: {locked:?}");
    if sender.send(SessionEvent::Locked(locked)).is_err() {
        return Ok(());
    }

    // The match rule has no path, because logind encodes the path of a
    // session. The callback filters on the path of the message.
    let rule = MatchRule::new_signal(PROPERTIES_INTERFACE, "PropertiesChanged");
    let lock_sender = sender.clone();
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
                    if let Some(locked) = changed_lock_state(&args.1) {
                        let _ = lock_sender.send(SessionEvent::Locked(locked));
                    }
                }
                true
            },
        )
        .context("cannot watch the session lock")?;

    // The suspend signal comes from the manager.
    let rule = MatchRule::new_signal(MANAGER_INTERFACE, "PrepareForSleep");
    let sender = sender.clone();
    connection
        .add_match(rule, move |args: (bool,), _, message| {
            let is_manager = match message.path() {
                Some(path) => path == MANAGER_PATH,
                None => false,
            };
            if is_manager {
                let _ = sender.send(SessionEvent::Sleeping(args.0));
            }
            true
        })
        .context("cannot watch the suspend signal")?;

    // The blocking connection only dispatches signals while it processes
    // messages, so the loop has to call `process` instead of sleeping.
    while !stop.load(Ordering::Relaxed) {
        let _ = connection.process(POLL_INTERVAL);
    }
    Ok(())
}

/// The lock state from a changed property set.
fn changed_lock_state(changed: &PropMap) -> Option<bool> {
    for name in LOCK_PROPERTIES {
        if let Some(value) = changed.get(name) {
            let value: &Variant<Box<dyn RefArg>> = value;
            return Some(value.0.as_i64().unwrap_or(0) != 0);
        }
    }
    None
}

/// The lock state of a session, read from its properties.
fn lock_state(connection: &Connection, path: &str) -> Result<bool> {
    for name in LOCK_PROPERTIES {
        let Ok(value) = property(connection, path, SESSION_INTERFACE, name) else {
            continue;
        };
        return Ok(value.0.as_i64().unwrap_or(0) != 0);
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
        assert_eq!(changed_lock_state(&changed("LockedHint", true)), Some(true));
        assert_eq!(
            changed_lock_state(&changed("LockedHint", false)),
            Some(false)
        );
    }

    #[test]
    fn reads_the_old_property_name() {
        assert_eq!(changed_lock_state(&changed("LockHint", true)), Some(true));
    }

    #[test]
    fn ignores_other_properties() {
        assert_eq!(changed_lock_state(&changed("IdleHint", true)), None);
    }

    #[test]
    fn the_session_state_pauses_the_playback() {
        let mut state = SessionState::default();
        assert!(!state.paused());

        // Locking stops the playback.
        assert!(state.apply(SessionEvent::Locked(true)));
        assert!(state.paused());
        // The same event again changes nothing.
        assert!(!state.apply(SessionEvent::Locked(true)));

        // Suspending while the session is locked changes nothing.
        assert!(!state.apply(SessionEvent::Sleeping(true)));
        assert!(state.paused());
        // Unlocking does not resume a machine that is about to suspend.
        assert!(!state.apply(SessionEvent::Locked(false)));
        assert!(state.paused());

        // Waking up resumes the playback.
        assert!(state.apply(SessionEvent::Sleeping(false)));
        assert!(!state.paused());
    }
}
