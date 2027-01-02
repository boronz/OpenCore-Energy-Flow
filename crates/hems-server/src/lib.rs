//! OpenCore Energy Flow — serverbibliotheek.
//!
//! De bin (`main.rs`) orkesteert de runtime; deze modules bevatten de
//! onderdelen (state, API, MQTT, simulatie, lussen) die ook afzonderlijk
//! getest kunnen worden.

pub mod api;
pub mod battery_efficiency;
pub mod battery_target;
pub mod backtest;
pub mod control_api;
pub mod discovery;
pub mod dev_api;
pub mod ere;
pub mod ev;
pub mod heatpump;
pub mod logging;
pub mod mqtt;
pub mod runtime;
pub mod setup;
pub mod state;
pub mod tasks_api;
pub mod tasks_engine;
pub mod tasks_runtime;
pub mod vehicle_soc;
pub mod zero_export;
