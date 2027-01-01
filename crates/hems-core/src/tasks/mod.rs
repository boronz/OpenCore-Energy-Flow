//! Door de gebruiker programmeerbare taken.
//!
//! Rust-port van `hems/core/tasks/`. Deze module bevat de modellen,
//! kaartcatalogus, validatie, sjablonen, context, evaluator en YAML-
//! uitwisseling.

pub mod cards;
pub mod context;
pub mod evaluate;
pub mod evaluator;
pub mod models;
pub mod templates;
pub mod yaml_io;

pub use cards::{
    catalog, catalog_payload, get_card, is_available, next_occurrence, parse_task_time,
    task_capabilities, validate_card, validate_task, CardArg, CardOption, CardSpec,
    TaskCapabilities,
};
pub use models::{
    CardEffect, CardKind, Port, Task, TaskCard, TaskEdge, TaskKind, TaskNode,
};
pub use templates::{template_by_id, template_payload, templates, TaskTemplate};
pub use context::{build_context, classify_price, local_today, TaskContext, FLAT_SPAN_EUR_KWH};
pub use evaluate::{
    evaluate_condition, rising_edge, falling_edge, changed_edge, trigger_signal,
    trigger_description, plan_reason_label,
};
pub use evaluator::{
    describe_action, describe_condition, explain_task, PlannerIntents, TaskEvent, TaskLimits,
    TaskOverrides, TaskStateStore, TaskStep, TaskTrace, CHARGING_RELEASE_GRACE_S,
};
pub use yaml_io::{
    export_filename, task_to_yaml, tasks_from_yaml, tasks_to_yaml, MAX_TASKS, MAX_YAML_BYTES,
    YAML_VERSION,
};
