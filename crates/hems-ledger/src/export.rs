//! Declaratie-export naar CSV (Nederlandse conventies).
//!
//! Rust-port van `hems/core/ledger/export.py::declaration_to_csv`: puntkomma
//! als scheidingsteken, CRLF-regeleinden, komma als decimaalteken en een
//! UTF-8-BOM zodat Excel de tekens correct toont.

use crate::reporting::period_bounds;
use chrono::{DateTime, Utc};
use hems_core::domain::DeclarationReport;
use hems_core::timeutil::default_tz;

fn fmt(value: f64, digits: usize) -> String {
    format!("{value:.digits$}").replace('.', ",")
}

fn local(value: Option<DateTime<Utc>>) -> String {
    match value {
        None => String::new(),
        Some(value) => value
            .with_timezone(&default_tz())
            .format("%d-%m-%Y %H:%M")
            .to_string(),
    }
}

fn csv_row(fields: &[String]) -> String {
    if fields.is_empty() {
        return "\r\n".to_string();
    }
    // Python's csv.writer schrijft een rij met één leeg veld als `""`.
    if fields.len() == 1 && fields[0].is_empty() {
        return "\"\"\r\n".to_string();
    }
    let rendered: Vec<String> = fields
        .iter()
        .map(|field| {
            if field.contains(';') || field.contains('"') || field.contains('\n') || field.contains('\r')
            {
                format!("\"{}\"", field.replace('"', "\"\""))
            } else {
                field.clone()
            }
        })
        .collect();
    format!("{}\r\n", rendered.join(";"))
}

/// Zet een declaratierapport om naar CSV-bytes (UTF-8 met BOM).
pub fn declaration_to_csv(report: &DeclarationReport) -> Vec<u8> {
    let mut out = String::new();
    out.push_str(&csv_row(&[
        "KD Energy Control - laaddeclaratie".to_string(),
    ]));
    out.push_str(&csv_row(&["Periode".to_string(), report.period.clone()]));
    out.push_str(&csv_row(&[
        "Werknemer".to_string(),
        report.employee.clone(),
    ]));
    out.push_str(&csv_row(&["Voertuig".to_string(), report.vehicle.clone()]));
    out.push_str(&csv_row(&[
        "Gegenereerd".to_string(),
        local(Some(report.generated_at)),
    ]));
    out.push_str(&csv_row(&[]));
    out.push_str(&csv_row(&[
        "Sessie".to_string(),
        "Start".to_string(),
        "Eind".to_string(),
        "Tag".to_string(),
        "Voertuig".to_string(),
        "MID-meter".to_string(),
        "Beginstand (kWh)".to_string(),
        "Eindstand (kWh)".to_string(),
        "Energie (kWh)".to_string(),
        "Net (kWh)".to_string(),
        "Zon (kWh)".to_string(),
        "Batterij (kWh)".to_string(),
        "Energiekosten (EUR)".to_string(),
        "Vaste kosten (EUR)".to_string(),
        "Integrale kostprijs (EUR)".to_string(),
        "Laadvergoeding (EUR)".to_string(),
        "Netto (EUR)".to_string(),
    ]));
    for session in &report.sessions {
        let mid = session
            .cost
            .detail
            .get("mid_meter")
            .and_then(|value| value.as_f64())
            .map(|value| value != 0.0)
            .or_else(|| {
                session
                    .cost
                    .detail
                    .get("mid_meter")
                    .and_then(|value| value.as_bool())
            })
            .unwrap_or(false);
        out.push_str(&csv_row(&[
            session.session_id.clone(),
            local(Some(session.started_at)),
            local(session.ended_at),
            session.tag.clone(),
            session.vehicle.clone(),
            if mid { "ja".to_string() } else { "nee".to_string() },
            fmt(session.start_meter_kwh.unwrap_or(0.0), 3),
            fmt(session.end_meter_kwh.unwrap_or(0.0), 3),
            fmt(session.energy_kwh, 3),
            fmt(session.cost.grid_kwh, 3),
            fmt(session.cost.solar_kwh, 3),
            fmt(session.cost.battery_kwh, 3),
            fmt(session.cost.energy_cost_eur, 2),
            fmt(session.cost.fixed_cost_eur, 2),
            fmt(session.cost.total_eur, 2),
            fmt(session.compensation_eur, 2),
            fmt(session.cost.net_eur, 2),
        ]));
    }
    out.push_str(&csv_row(&[]));
    out.push_str(&csv_row(&[
        "Totaal kWh".to_string(),
        fmt(report.total_kwh, 3),
    ]));
    out.push_str(&csv_row(&[
        "Integrale kostprijs".to_string(),
        fmt(report.integral_cost_eur, 2),
    ]));
    out.push_str(&csv_row(&[
        "Laadvergoeding".to_string(),
        fmt(report.compensation_eur, 2),
    ]));
    out.push_str(&csv_row(&[
        "Netto kosten".to_string(),
        fmt(report.net_cost_eur, 2),
    ]));
    out.push_str(&csv_row(&[
        "Vaste-kostenregel".to_string(),
        report.fixed_cost_rule.clone(),
    ]));
    out.push_str(&csv_row(&[]));
    for note in &report.notes {
        out.push_str(&csv_row(&["Toelichting".to_string(), note.clone()]));
    }
    let mut bytes = Vec::with_capacity(out.len() + 3);
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(out.as_bytes());
    bytes
}

/// Houd de periodeparser bereikbaar voor exporttests (zelfde semantiek als
/// de declaratie-API).
pub fn is_valid_period(period: &str) -> bool {
    period_bounds(period, default_tz()).is_ok()
}
