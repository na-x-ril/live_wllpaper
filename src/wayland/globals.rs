//! Enumerate the compositor's advertised globals without binding anything.
//!
//! This is deliberately side-effect free: `doctor` must work even when no
//! layer-shell is available, and must never leave objects behind.

use serde::Serialize;
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::wl_registry,
};

#[derive(Debug, Clone, Serialize)]
pub struct GlobalInfo {
    pub name: u32,
    pub interface: String,
    pub version: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct Probe {
    pub connected: bool,
    pub error: Option<String>,
    pub globals: Vec<GlobalInfo>,
}

struct Noop;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Noop {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        // The initial list is already collected by `registry_queue_init`.
    }
}

pub fn probe() -> Probe {
    match connect() {
        Ok(globals) => Probe {
            connected: true,
            error: None,
            globals,
        },
        Err(err) => Probe {
            connected: false,
            error: Some(err),
            globals: Vec::new(),
        },
    }
}

fn connect() -> Result<Vec<GlobalInfo>, String> {
    let conn = Connection::connect_to_env()
        .map_err(|err| format!("cannot connect to Wayland (is WAYLAND_DISPLAY set?): {err}"))?;

    let (list, _queue) = registry_queue_init::<Noop>(&conn)
        .map_err(|err| format!("cannot read wl_registry: {err}"))?;

    let mut globals: Vec<GlobalInfo> = list
        .contents()
        .clone_list()
        .into_iter()
        .map(|global| GlobalInfo {
            name: global.name,
            interface: global.interface,
            version: global.version,
        })
        .collect();

    globals.sort_by(|a, b| a.interface.cmp(&b.interface));
    Ok(globals)
}

pub fn version_of(globals: &[GlobalInfo], interface: &str) -> Option<u32> {
    globals
        .iter()
        .find(|global| global.interface == interface)
        .map(|global| global.version)
}
