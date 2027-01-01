//! Herbruikbare schrijfbegrenzer voor hardware-adapters.
//!
//! Rust-port van `hems/adapters/write_guard.py`: een batterij of laadpaal mag
//! niet bij elke MPC-cyclus een nieuw setpoint krijgen. De guard combineert
//! vier regels: alleen bij wijziging, een minimaal interval, een
//! hysteresis/dode band en een maximum aantal schrijfacties per uur.

use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct WriteAuditEntry {
    pub key: String,
    pub value: f64,
    pub ts: f64,
    pub allowed: bool,
    pub reason: String,
    pub accepted_at: Option<f64>,
}

impl WriteAuditEntry {
    pub fn as_dict(&self) -> Value {
        json!({
            "key": self.key,
            "value": self.value,
            "ts": self.ts,
            "allowed": self.allowed,
            "reason": self.reason,
        })
    }
}

#[derive(Debug, Default)]
struct KeyState {
    last_value: Option<f64>,
    last_write_s: Option<f64>,
    writes: VecDeque<f64>,
}

#[derive(Debug)]
struct Inner {
    states: HashMap<String, KeyState>,
    audit: VecDeque<WriteAuditEntry>,
    audit_size: usize,
}

/// Begrens schrijfacties per sleutel met interval, hysteresis en quotum.
#[derive(Debug)]
pub struct WriteGuard {
    min_interval_s: f64,
    hysteresis: f64,
    max_per_hour: i64,
    inner: Mutex<Inner>,
}

impl WriteGuard {
    pub fn new(min_interval_s: f64, hysteresis: f64, max_per_hour: i64) -> Self {
        Self::with_audit_size(min_interval_s, hysteresis, max_per_hour, 500)
    }

    pub fn with_audit_size(
        min_interval_s: f64,
        hysteresis: f64,
        max_per_hour: i64,
        audit_size: usize,
    ) -> Self {
        Self {
            min_interval_s: min_interval_s.max(0.0),
            hysteresis: hysteresis.abs(),
            max_per_hour,
            inner: Mutex::new(Inner {
                states: HashMap::new(),
                audit: VecDeque::new(),
                audit_size: audit_size.max(1),
            }),
        }
    }

    fn now_seconds(now: Option<f64>) -> f64 {
        now.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs_f64())
                .unwrap_or(0.0)
        })
    }

    fn push_audit(inner: &mut Inner, entry: WriteAuditEntry) {
        if inner.audit.len() >= inner.audit_size {
            inner.audit.pop_front();
        }
        inner.audit.push_back(entry);
    }

    /// Geef `(toegestaan, reden)` zonder de schrijfhistorie te wijzigen.
    pub fn evaluate(&self, key: &str, value: f64, now: Option<f64>) -> (bool, String) {
        let moment = Self::now_seconds(now);
        let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let Some(state) = inner.states.get(key) else {
            return (true, "eerste write".to_string());
        };
        let Some(last_value) = state.last_value else {
            return (true, "eerste write".to_string());
        };
        if value == last_value {
            return (false, "waarde ongewijzigd".to_string());
        }
        if self.hysteresis > 0.0 && (value - last_value).abs() < self.hysteresis {
            return (false, "binnen hysteresis".to_string());
        }
        if let Some(last_write) = state.last_write_s {
            if moment - last_write < self.min_interval_s {
                return (false, "binnen min_interval_s".to_string());
            }
        }
        if self.max_per_hour > 0 {
            let cutoff = moment - 3600.0;
            let recent = state
                .writes
                .iter()
                .filter(|stamp| **stamp >= cutoff)
                .count();
            if recent >= self.max_per_hour as usize {
                return (false, "max_per_hour bereikt".to_string());
            }
        }
        (true, "toegestaan".to_string())
    }

    /// Mag `value` voor `key` nu geschreven worden? Legt de beslissing vast in
    /// het auditlog, maar wijzigt de schrijfhistorie niet.
    pub fn should_write(&self, key: &str, value: f64, now: Option<f64>) -> bool {
        let moment = Self::now_seconds(now);
        let (allowed, reason) = self.evaluate(key, value, now);
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        Self::push_audit(
            &mut inner,
            WriteAuditEntry {
                key: key.to_string(),
                value,
                ts: moment,
                allowed,
                reason,
                accepted_at: None,
            },
        );
        allowed
    }

    /// Registreer een daadwerkelijk uitgevoerde schrijfactie.
    pub fn record(&self, key: &str, value: f64, now: Option<f64>) {
        let moment = Self::now_seconds(now);
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        {
            let state = inner.states.entry(key.to_string()).or_default();
            state.last_value = Some(value);
            state.last_write_s = Some(moment);
            state.writes.push_back(moment);
            let cutoff = moment - 3600.0;
            while state
                .writes
                .front()
                .map(|stamp| *stamp < cutoff)
                .unwrap_or(false)
            {
                state.writes.pop_front();
            }
        }
        Self::push_audit(
            &mut inner,
            WriteAuditEntry {
                key: key.to_string(),
                value,
                ts: moment,
                allowed: true,
                reason: "geschreven".to_string(),
                accepted_at: Some(moment),
            },
        );
    }

    /// Vergeet de historie van één sleutel of van alle sleutels.
    pub fn reset(&self, key: Option<&str>) {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        match key {
            Some(key) => {
                inner.states.remove(key);
            }
            None => inner.states.clear(),
        }
    }

    pub fn last_value(&self, key: &str) -> Option<f64> {
        let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.states.get(key).and_then(|state| state.last_value)
    }

    /// Laatste auditreden (voor een overgeslagen schrijfactie).
    pub fn last_reason(&self) -> String {
        let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner
            .audit
            .back()
            .map(|entry| entry.reason.clone())
            .unwrap_or_else(|| "geblokkeerd".to_string())
    }

    pub fn snapshot(&self) -> Vec<WriteAuditEntry> {
        let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.audit.iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_write_and_unchanged_hysteresis_interval() {
        let guard = WriteGuard::with_audit_size(30.0, 50.0, 0, 10);
        assert!(guard.should_write("battery", 1000.0, Some(1000.0)));
        assert_eq!(guard.last_reason(), "eerste write");
        guard.record("battery", 1000.0, Some(1000.5));
        assert_eq!(guard.last_value("battery"), Some(1000.0));
        // Zelfde waarde.
        assert!(!guard.should_write("battery", 1000.0, Some(1100.0)));
        assert_eq!(guard.last_reason(), "waarde ongewijzigd");
        // Binnen de dode band van 50 W.
        assert!(!guard.should_write("battery", 1030.0, Some(1100.0)));
        assert_eq!(guard.last_reason(), "binnen hysteresis");
        // Grote wijziging maar binnen 30 s.
        assert!(!guard.should_write("battery", 2000.0, Some(1020.0)));
        assert_eq!(guard.last_reason(), "binnen min_interval_s");
        // Na het interval mag het.
        assert!(guard.should_write("battery", 2000.0, Some(1031.0)));
        guard.record("battery", 2000.0, Some(1031.0));
        assert_eq!(guard.last_value("battery"), Some(2000.0));
        // Audit bevat alle beoordelingen (5 should_write + 2 record).
        assert_eq!(guard.snapshot().len(), 7);
        assert!(guard.snapshot().last().unwrap().accepted_at.is_some());
    }

    #[test]
    fn hourly_quota_and_reset() {
        let guard = WriteGuard::with_audit_size(0.0, 0.0, 2, 20);
        guard.record("k", 1.0, Some(100.0));
        guard.record("k", 2.0, Some(200.0));
        assert!(!guard.should_write("k", 3.0, Some(300.0)));
        assert_eq!(guard.last_reason(), "max_per_hour bereikt");
        // Oudste write valt buiten het uurvenster.
        assert!(guard.should_write("k", 3.0, Some(3701.0)));
        guard.reset(Some("k"));
        assert!(guard.should_write("k", 4.0, Some(300.0)));
        assert_eq!(guard.last_value("k"), None);
        guard.record("k", 4.0, Some(300.0));
        guard.reset(None);
        assert_eq!(guard.last_value("k"), None);
    }
}
