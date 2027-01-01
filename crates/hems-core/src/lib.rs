//! OpenCore Energy Flow — kernbibliotheek.
//!
//! Rust-port van de Python-kern (`hems/core` + `hems/config`):
//! * [`timeutil`] — UTC-eerst tijdhulpen (kwartierroosters, DST, lokale dagen)
//! * [`domain`] — canonieke domeinmodellen (geen I/O)
//! * [`config`] — omgevingsinstellingen,NL-tarieftabellen en `config.json`
//! * [`pricing`] — Nederlandse tariefmotor + prijsbronnen (epexprijzen.nl)
//!
//! Conventies (ongewijzigd t.o.v. de Python-versie): alle bedragen zijn euro's,
//! alle energie kWh, alle vermogens watt, alle tijdstempels UTC. Positief
//! vermogen = verbruik/inkoop; negatief = opwek/levering. Batterij: positief =
//! laden, negatief = ontladen.

pub mod config;
pub mod control_plane;
pub mod device_registry;
pub mod domain;
pub mod energy_house;
pub mod evaluation;
pub mod forecast;
pub mod home_model;
pub mod limits;
pub mod load_profile;
pub mod plan_validation;
pub mod pricing;
pub mod protection;
pub mod timeutil;
pub mod tasks;

pub use config::HemsConfig;
pub use domain::{Plan, PlanSlot, PriceSeries, PriceSlot};
