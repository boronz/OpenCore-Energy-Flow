//! Ingebouwde taaksjablonen (port van `hems/core/tasks/templates.py`).
//!
//! De sjablonen zijn data: ze zijn 1-op-1 uit de Python-versie geëxtraheerd
//! naar `templates.json`. De gebruiker voegt ze toe en kan ze daarna vrij
//! aanpassen.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::OnceLock;

const TEMPLATES_JSON: &str = include_str!("templates.json");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskTemplate {
    pub id: String,
    pub name: String,
    pub description: String,
    pub task: Value,
}

pub fn templates() -> &'static Vec<TaskTemplate> {
    static TEMPLATES: OnceLock<Vec<TaskTemplate>> = OnceLock::new();
    TEMPLATES.get_or_init(|| {
        serde_json::from_str(TEMPLATES_JSON).expect("taaksjablonen zijn geldige JSON")
    })
}

pub fn template_by_id(id: &str) -> Option<&'static TaskTemplate> {
    templates().iter().find(|template| template.id == id)
}

/// Port van `template_payload`: lijst met id, naam, omschrijving en taak.
pub fn template_payload() -> Vec<Value> {
    templates()
        .iter()
        .map(|template| {
            json!({
                "id": template.id,
                "name": template.name,
                "description": template.description,
                "task": template.task,
            })
        })
        .collect()
}
