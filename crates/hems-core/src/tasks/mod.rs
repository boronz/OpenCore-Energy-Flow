//! Door de gebruiker programmeerbare taken.
//!
//! Rust-port van `hems/core/tasks/`. Deze module bevat de modellen,
//! kaartcatalogus, validatie, sjablonen en YAML-uitwisseling; de
//! context/evaluator volgt in een latere fase.

pub mod cards;
pub mod models;
pub mod templates;

pub use cards::{
    catalog, catalog_payload, get_card, is_available, next_occurrence, parse_task_time,
    task_capabilities, validate_card, validate_task, CardArg, CardOption, CardSpec,
    TaskCapabilities,
};
pub use models::{
    CardEffect, CardKind, Port, Task, TaskCard, TaskEdge, TaskKind, TaskNode,
};
pub use templates::{template_by_id, template_payload, templates, TaskTemplate};
