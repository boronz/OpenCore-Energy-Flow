//! Gedragstests voor de tariefengine — port van `tests/test_pricing.py`.
//!
//! Verifiëren dat de Rust-motor identieke bedragen oplevert als de
//! Python-versie voor de belangrijkste tariefsituaties.

use chrono::{DateTime, Duration, TimeZone, Utc};
use hems_core::config::HemsConfig;
use hems_core::domain::{ContractType, PriceSource};
use hems_core::pricing::providers::MarketPrice;
use hems_core::pricing::{PriceService, TariffEngine};

fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
}

fn config(tariff_updates: serde_json::Value) -> HemsConfig {
    let mut config = HemsConfig::default();
    config.tariffs.contract_type = ContractType::DynamicQuarter;
    config.tariffs.supplier_markup_eur_kwh = 0.02;
    config.tariffs.purchase_fee_eur_kwh = 0.0;
    config.tariffs.export_fee_eur_kwh = 0.0;
    config.tariffs.teruglever_kosten_eur_kwh = 0.0;
    // Apply overrides from JSON.
    if let Some(object) = tariff_updates.as_object() {
        for (key, value) in object {
            match key.as_str() {
                "contract_type" => {
                    config.tariffs.contract_type = ContractType::parse_lenient(value.as_str().unwrap_or("")).unwrap();
                }
                "tax_year" => config.tariffs.tax_year = value.as_i64().map(|v| v as i32),
                "fixed_import_eur_kwh" => {
                    config.tariffs.fixed_import_eur_kwh = value.as_f64().unwrap_or(0.30);
                }
                "fixed_export_eur_kwh" => {
                    config.tariffs.fixed_export_eur_kwh = value.as_f64().unwrap_or(0.05);
                }
                "teruglever_kosten_eur_kwh" => {
                    config.tariffs.teruglever_kosten_eur_kwh = value.as_f64().unwrap_or(0.0);
                }
                _ => {}
            }
        }
    }
    config
}

fn quarter_blocks(start: DateTime<Utc>, hours: i64, price: f64) -> Vec<MarketPrice> {
    (0..hours * 4)
        .map(|i| MarketPrice {
            start: start + Duration::minutes(15 * i),
            end: start + Duration::minutes(15 * (i + 1)),
            eur_kwh_excl_vat: price,
            source: PriceSource::Epexprijzen,
            all_in_eur_kwh: None,
            energy_tax_incl_vat: None,
            supplier_charge_incl_vat: None,
        })
        .collect()
}

fn slot(engine: &TariffEngine, start: DateTime<Utc>, market: f64) -> hems_core::domain::PriceSlot {
    engine.price_for(
        start,
        start + Duration::minutes(15),
        market,
        PriceSource::Epexprijzen,
        None,
        None,
        None,
    )
}

#[test]
fn dynamic_import_2026_includes_tax_and_vat() {
    let engine = TariffEngine::new(&config(serde_json::json!({
        "contract_type": "dynamic_quarter",
        "tax_year": 2026,
    })));
    let slot = slot(&engine, utc(2026, 6, 1, 12, 0), 0.10);
    // (0,10 markt + 0,02 opslag + 0,1108/1,21 energiebelasting) * 1,21
    let expected = (0.10 + 0.02 + 0.1108 / 1.21) * 1.21;
    assert!((slot.import_eur_kwh - expected).abs() < 1e-6);
    assert!((slot.import_eur_kwh - 0.2560).abs() < 1e-4);
    let energy_tax = slot.components.get("energy_tax").and_then(|v| v.as_f64()).unwrap();
    assert!((energy_tax - 0.091570).abs() < 1e-6);
    let vat = slot.components.get("vat").and_then(|v| v.as_f64()).unwrap();
    assert!((vat - (0.12 + 0.091570) * 0.21).abs() < 1e-5);
    assert!((slot.export_eur_kwh - 0.10).abs() < 1e-6);
}

#[test]
fn dynamic_import_2027_tax_rate() {
    let engine = TariffEngine::new(&config(serde_json::json!({
        "contract_type": "dynamic_quarter",
        "tax_year": 2027
    })));
    let slot = slot(&engine, utc(2027, 2, 1, 12, 0), 0.10);
    assert!((slot.import_eur_kwh - (0.12 * 1.21 + 0.1065)).abs() < 1e-6);
    let energy_tax = slot.components.get("energy_tax").and_then(|v| v.as_f64()).unwrap();
    assert!((energy_tax - 0.1065 / 1.21).abs() < 1e-6);
}

#[test]
fn export_price_is_return_fee_not_import_price() {
    // Saldering is afgeschaft: ook in 2026 wordt export niet meer
    // tegen de inkoopprijs gesaldeerd.
    let engine = TariffEngine::new(&config(serde_json::json!({
        "contract_type": "dynamic_quarter"
    })));
    let slot = slot(&engine, utc(2026, 6, 1, 12, 0), 0.10);
    assert!((slot.export_eur_kwh - 0.10).abs() < 1e-6);
    assert!(slot.import_eur_kwh > slot.export_eur_kwh);
    assert!(!slot.components.contains_key("saldering"));
}

#[test]
fn export_price_in_2027_is_return_fee() {
    let engine = TariffEngine::new(&config(serde_json::json!({
        "contract_type": "dynamic_quarter",
        "tax_year": 2027
    })));
    let slot = slot(&engine, utc(2027, 2, 1, 12, 0), 0.20);
    assert!((slot.export_eur_kwh - 0.20).abs() < 1e-6);
    assert!(slot.import_eur_kwh > slot.export_eur_kwh);
}

#[test]
fn fixed_contract_export_not_netted_against_import() {
    let engine = TariffEngine::new(&config(serde_json::json!({
        "contract_type": "fixed",
        "fixed_import_eur_kwh": 0.30,
        "fixed_export_eur_kwh": 0.05,
        "tax_year": 2027
    })));
    let slot = slot(&engine, utc(2026, 12, 31, 22, 45), 0.05);
    assert!((slot.import_eur_kwh - 0.30).abs() < 1e-9);
    // Export is de terugleververgoeding (met 50%-ondergrens), niet de
    // inkoopprijs: geen saldering meer.
    assert!(slot.export_eur_kwh < slot.import_eur_kwh);
    assert!(slot.export_eur_kwh > 0.05);
}

#[test]
fn fixed_export_floor_fifty_percent() {
    let engine = TariffEngine::new(&config(serde_json::json!({
        "contract_type": "fixed",
        "fixed_import_eur_kwh": 0.30,
        "fixed_export_eur_kwh": 0.01,
        "teruglever_kosten_eur_kwh": 0.02,
        "tax_year": 2027
    })));
    let slot = slot(&engine, utc(2027, 3, 1, 12, 0), 0.05);
    let supply_excl = 0.30 / 1.21 - 0.1065 / 1.21;
    let expected = 0.5 * supply_excl - 0.02;
    assert!((slot.export_eur_kwh - expected).abs() < 1e-6);
}

#[test]
fn dynamic_export_floor_fifty_percent() {
    let engine = TariffEngine::new(&config(serde_json::json!({
        "contract_type": "dynamic_quarter",
        "tax_year": 2027
    })));
    let slot = slot(&engine, utc(2027, 3, 1, 12, 0), 0.01);
    // supply = 0,01 markt + 0,02 opslag; de wettelijke ondergrens is 50%.
    assert!((slot.export_eur_kwh - 0.015).abs() < 1e-6);
}

#[test]
fn negative_market_price_passes_through() {
    let engine = TariffEngine::new(&config(serde_json::json!({
        "contract_type": "dynamic_quarter",
        "tax_year": 2027
    })));
    let slot = slot(&engine, utc(2027, 4, 1, 12, 0), -0.40);
    assert!(slot.import_eur_kwh < 0.0);
    assert!((slot.export_eur_kwh - (-0.40)).abs() < 1e-6);
}

#[test]
fn teruglever_kosten_reduce_export() {
    let engine = TariffEngine::new(&config(serde_json::json!({
        "contract_type": "dynamic_quarter",
        "tax_year": 2027,
        "teruglever_kosten_eur_kwh": 0.03
    })));
    let slot = slot(&engine, utc(2027, 5, 1, 12, 0), 0.09);
    assert!((slot.export_eur_kwh - 0.06).abs() < 1e-6);
    assert!(slot.export_eur_kwh < slot.import_eur_kwh);
}

#[test]
fn hourly_contract_averages_four_quarters() {
    let engine = TariffEngine::new(&config(serde_json::json!({
        "contract_type": "dynamic_hour",
        "tax_year": 2026
    })));
    let start = utc(2026, 6, 1, 10, 0);
    let prices = [0.10, 0.20, 0.30, 0.40];
    let market: Vec<MarketPrice> = prices
        .iter()
        .enumerate()
        .map(|(i, price)| MarketPrice {
            start: start + Duration::minutes(15 * i as i64),
            end: start + Duration::minutes(15 * (i as i64 + 1)),
            eur_kwh_excl_vat: *price,
            source: PriceSource::Epexprijzen,
            all_in_eur_kwh: None,
            energy_tax_incl_vat: None,
            supplier_charge_incl_vat: None,
        })
        .collect();
    let series = engine.build(&market, start, start + Duration::hours(1), None, None).unwrap();
    assert_eq!(series.slots.len(), 4);
    let unique: std::collections::HashSet<i64> = series
        .slots
        .iter()
        .map(|s| (s.import_eur_kwh * 1e6) as i64)
        .collect();
    assert_eq!(unique.len(), 1);
    let expected = (0.25 + 0.02 + 0.1108 / 1.21) * 1.21;
    assert!((series.slots[0].import_eur_kwh - expected).abs() < 1e-6);
    for s in &series.slots {
        let market_price = s.market_eur_kwh.unwrap();
        assert!((market_price - 0.25).abs() < 1e-6);
    }
}

#[test]
fn static_provider_fallback_builds_series() {
    let engine = TariffEngine::new(&config(serde_json::json!({
        "contract_type": "dynamic_quarter",
        "tax_year": 2026
    })));
    let start = utc(2026, 6, 1, 0, 0);
    let market = quarter_blocks(start, 2, 0.10);
    let series = engine.build(&market, start, start + Duration::hours(2), None, None).unwrap();
    assert_eq!(series.slots.len(), 8);
    assert!(series.warnings.is_empty());
}

#[tokio::test]
async fn price_service_falls_back_to_static() {
    let mut config = config(serde_json::json!({
        "contract_type": "dynamic_quarter",
        "tax_year": 2026
    }));
    // Onbereikbare bron => statische terugval met waarschuwing.
    config.tariffs.price_source = PriceSource::Epexprijzen;
    config.tariffs.epexprijzen_api_url = "http://127.0.0.1:1/api/v1".to_string();
    let service = PriceService::new(&config);
    let start = utc(2026, 6, 1, 0, 0);
    let series = service.get_prices(start, start + Duration::hours(1)).await.unwrap();
    assert_eq!(series.slots.len(), 4);
    assert!(series.warnings.iter().any(|w| w.contains("Geen marktprijzen beschikbaar")));
}

#[test]
fn legacy_saldering_keys_ignored_and_tax_correction_preserved() {
    // Oude config.json-bestanden met salderingsinstellingen moeten blijven
    // laden; de regeling is afgeschaft, dus de keys worden genegeerd.
    // `tax_correction` ("Leverancier past correctie toe") blijft behouden.
    let legacy = serde_json::json!({
        "tariffs": {
            "contract_type": "dynamic_quarter",
            "saldering_enabled": true,
            "saldering_applies_dynamic": true,
            "saldering_remaining_kwh": 1000.0,
            "tax_correction": "supplier",
            "enforce_export_minimum": true
        }
    });
    let loaded = HemsConfig::from_value(legacy).unwrap();
    assert_eq!(loaded.tariffs.tax_correction, "supplier");
    assert!(loaded.tariffs.enforce_export_minimum);

    // Roundtrip: na opslaan/laden blijft de correctie staan en verdwijnen
    // de salderingskeys niet terug in de JSON.
    let json = loaded.to_json().unwrap();
    let tariffs = json.get("tariffs").unwrap().as_object().unwrap();
    assert_eq!(tariffs.get("tax_correction").and_then(|v| v.as_str()), Some("supplier"));
    for key in ["saldering_enabled", "saldering_remaining_kwh", "saldering_applies_dynamic"] {
        assert!(!tariffs.contains_key(key), "salderingskey {key} mag niet terugkomen");
    }
    let reloaded = HemsConfig::from_value(json).unwrap();
    assert_eq!(reloaded.tariffs.tax_correction, "supplier");
}
