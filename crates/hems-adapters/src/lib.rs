//! OpenCore Energy Flow — hardware-adapters.
//!
//! Rust-port van `hems/adapters/base.py`, `hems/runtime/manager.py`,
//! `hems/runtime/battery_group.py` (toestand/verdeling) en de pluginmap
//! `hems/plugins/`. Een adapter is de enige laag die met de buitenwereld
//! praat; de rest van de app ziet uitsluitend [`AdapterSnapshot`],
//! [`AdapterEvent`] en [`hems_core::domain::CommandResult`].
//!
//! Twee harde afspraken (ongewijzigd t.o.v. Python):
//! * `read()` en `apply()` gooien **nooit** een fout; bij een fout komt er
//!   een lege snapshot met warning respectievelijk een `CommandResult` met
//!   `ok=false` terug.
//! * Vermogensconventie volgt `hems.core.domain`: positief = verbruik/inkoop,
//!   negatief = opwek/levering; batterij: positief = laden.

pub mod base;
pub mod house;
pub mod manager;
pub mod modbus;
pub mod mqtt_tls;
pub mod plugins;
pub mod registry;
pub mod setup;
pub mod ha_discovery;
pub mod ha_mapping;
pub mod write_guard;

pub use base::{Adapter, AdapterCore, AdapterEvent, AdapterSnapshot};
pub use manager::{AdapterManager, AggregatedSnapshot};
