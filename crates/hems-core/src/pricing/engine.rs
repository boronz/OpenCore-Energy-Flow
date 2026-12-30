//! Nederlandse tariefmotor.
//!
//! De motor rekent marktprijzen om naar de werkelijke marginale inkoop- en
//! verkoopprijs per kwartier, inclusief:
//!
//! * energiebelasting (2026: € 0,1108/kWh incl. btw, 2027: € 0,1065/kWh),
//! * 21% btw,
//! * leveranciersopslag en inkoopkosten,
//! * terugleververgoeding, wettelijke ondergrens en terugleverkosten,
//! * saldering tot en met 31 december 2026 (lokale tijd),
//! * uurcontracten door middeling van vier kwartierprijzen,
//! * zomer-/wintertijd via een strikt UTC-rooster.

use crate::config::{tax_table_for, HemsConfig};
use crate::domain::{round6, round8, CapacityTariff, ContractType, PriceSeries, PriceSlot, PriceSource, TaxTable};
use crate::timeutil::{
    ceil_to, ensure_utc, local_date, slot_grid, tz_or, QUARTER_MINUTES,
};
use super::providers::{MarketPrice, PriceProviderError, StaticProvider};
use chrono::{DateTime, Datelike, Duration, Utc};
use chrono_tz::Tz;
use serde_json::{Map, Value};

pub static SALDERING_END: std::sync::LazyLock<DateTime<Utc>> =
    std::sync::LazyLock::new(crate::config::saldering_end);

pub struct TariffEngine {
    config: HemsConfig,
    tz: Tz,
}

impl TariffEngine {
    pub fn new(config: &HemsConfig) -> Self {
        let tz = tz_or(&config.site.timezone);
        Self {
            config: config.clone(),
            tz,
        }
    }

    pub fn tz(&self) -> Tz {
        self.tz
    }

    // -- fiscale hulpfuncties -------------------------------------------------

    pub fn tax_table(&self, moment: DateTime<Utc>) -> TaxTable {
        let year = self.config.tariffs.tax_year.unwrap_or_else(|| local_date(moment, self.tz).year());
        let mut table = tax_table_for(year);
        let vat = self.config.tariffs.vat_override_pct;
        let tax = self.config.tariffs.energy_tax_override_eur_kwh_incl_vat;
        if vat.is_none() && tax.is_none() {
            table.year = year;
            return table;
        }
        if let Some(v) = vat {
            table.vat_pct = v;
        }
        if let Some(t) = tax {
            table.energy_tax_electricity_incl_vat = t;
        }
        table.year = year;
        table
    }

    pub fn saldering_active(&self, moment: DateTime<Utc>) -> bool {
        if !self.config.tariffs.saldering_enabled {
            return false;
        }
        if ensure_utc(moment) >= *SALDERING_END {
            return false;
        }
        if matches!(
            self.config.tariffs.contract_type,
            ContractType::DynamicQuarter | ContractType::DynamicHour
        ) {
            return self.config.tariffs.saldering_applies_dynamic;
        }
        true
    }

    // -- tariefberekening -----------------------------------------------------

    /// Retourneert (import, export, components, effective_market).
    fn dynamic_prices(
        &self,
        market_eur_kwh: f64,
        moment: DateTime<Utc>,
        all_in_eur_kwh: Option<f64>,
        energy_tax_incl_vat: Option<f64>,
        supplier_charge_incl_vat: Option<f64>,
    ) -> (f64, f64, Map<String, Value>, f64) {
        let tariffs = &self.config.tariffs;
        let table = self.tax_table(moment);
        let vat = table.vat_factor();

        if let Some(all_in) = all_in_eur_kwh {
            // epexprijzen.nl levert een all-in prijs inclusief btw,
            // energiebelasting en leveranciersopslag. We nemen die prijs één
            // op één over en splitsen haar voor de weergave uit.
            let tax_incl = energy_tax_incl_vat.unwrap_or(table.energy_tax_electricity_incl_vat);
            let charge_incl = supplier_charge_incl_vat.unwrap_or(0.0);
            let tax_excl = tax_incl / vat;
            let charge_excl = charge_incl / vat;
            let market_excl = all_in / vat - tax_excl - charge_excl;
            let import_price = all_in;
            let supply = market_excl + charge_excl;
            let mut export_gross = market_excl + tariffs.export_fee_eur_kwh;
            if let Some(pct) = tariffs.export_fee_pct_of_supply {
                export_gross = export_gross.max(pct * supply);
            }
            if tariffs.enforce_export_minimum && supply > 0.0 {
                export_gross = export_gross.max(tariffs.export_fee_min_pct_of_supply * supply);
            }
            let export_price = export_gross - tariffs.teruglever_kosten_eur_kwh;
            let vat_amount = import_price - (market_excl + charge_excl + tax_excl);
            let mut components = Map::new();
            components.insert("market".into(), Value::from(round6(market_excl)));
            components.insert("supplier_markup".into(), Value::from(round6(charge_excl)));
            components.insert("purchase_fee".into(), Value::from(0.0));
            components.insert("energy_tax".into(), Value::from(round6(tax_excl)));
            components.insert("vat".into(), Value::from(round6(vat_amount)));
            components.insert("export_fee".into(), Value::from(round6(tariffs.export_fee_eur_kwh)));
            components.insert("teruglever_kosten".into(), Value::from(round6(tariffs.teruglever_kosten_eur_kwh)));
            components.insert("all_in".into(), Value::from(round6(all_in)));
            return (round6(import_price), round6(export_price), components, round8(market_excl));
        }

        let supply = market_eur_kwh + tariffs.supplier_markup_eur_kwh + tariffs.purchase_fee_eur_kwh;
        let tax_excl = table.energy_tax_electricity_excl_vat();
        let import_price = (supply + tax_excl) * vat;

        let mut export_gross = market_eur_kwh + tariffs.export_fee_eur_kwh;
        if let Some(pct) = tariffs.export_fee_pct_of_supply {
            export_gross = export_gross.max(pct * supply);
        }
        // De wettelijke ondergrens geldt voor positieve leveringstarieven;
        // bij negatieve marktprijzen moet het teken ongewijzigd doorgaan.
        if tariffs.enforce_export_minimum && supply > 0.0 {
            export_gross = export_gross.max(tariffs.export_fee_min_pct_of_supply * supply);
        }
        let export_price = export_gross - tariffs.teruglever_kosten_eur_kwh;

        let vat_amount = import_price - (supply + tax_excl);
        let mut components = Map::new();
        components.insert("market".into(), Value::from(round6(market_eur_kwh)));
        components.insert("supplier_markup".into(), Value::from(round6(tariffs.supplier_markup_eur_kwh)));
        components.insert("purchase_fee".into(), Value::from(round6(tariffs.purchase_fee_eur_kwh)));
        components.insert("energy_tax".into(), Value::from(round6(tax_excl)));
        components.insert("vat".into(), Value::from(round6(vat_amount)));
        components.insert("export_fee".into(), Value::from(round6(tariffs.export_fee_eur_kwh)));
        components.insert("teruglever_kosten".into(), Value::from(round6(tariffs.teruglever_kosten_eur_kwh)));
        (round6(import_price), round6(export_price), components, round8(market_eur_kwh))
    }

    fn fixed_prices(&self, moment: DateTime<Utc>) -> (f64, f64, Map<String, Value>) {
        let tariffs = &self.config.tariffs;
        let table = self.tax_table(moment);
        let vat = table.vat_factor();
        let tax_excl = table.energy_tax_electricity_excl_vat();
        let import_price = tariffs.fixed_import_eur_kwh;
        let supply_excl = (import_price / vat - tax_excl).max(0.0);

        let mut export_price = tariffs.fixed_export_eur_kwh;
        if let Some(pct) = tariffs.export_fee_pct_of_supply {
            export_price = export_price.max(pct * supply_excl);
        }
        if tariffs.enforce_export_minimum {
            export_price = export_price.max(tariffs.export_fee_min_pct_of_supply * supply_excl);
        }
        export_price -= tariffs.teruglever_kosten_eur_kwh;

        let mut components = Map::new();
        components.insert("energy_tax".into(), Value::from(round6(tax_excl)));
        components.insert("vat".into(), Value::from(round6(import_price - import_price / vat)));
        components.insert("supply".into(), Value::from(round6(supply_excl)));
        components.insert("export_fee".into(), Value::from(round6(export_price + tariffs.teruglever_kosten_eur_kwh)));
        components.insert("teruglever_kosten".into(), Value::from(round6(tariffs.teruglever_kosten_eur_kwh)));
        (round6(import_price), round6(export_price), components)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn price_for(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        market_eur_kwh: f64,
        source: PriceSource,
        all_in_eur_kwh: Option<f64>,
        energy_tax_incl_vat: Option<f64>,
        supplier_charge_incl_vat: Option<f64>,
    ) -> PriceSlot {
        let start = ensure_utc(start);
        let end = ensure_utc(end);
        let mut effective_market = market_eur_kwh;
        let (import_price, mut export_price, mut components);
        if self.config.tariffs.is_dynamic() {
            let (i, e, c, m) = self.dynamic_prices(
                market_eur_kwh,
                start,
                all_in_eur_kwh,
                energy_tax_incl_vat,
                supplier_charge_incl_vat,
            );
            import_price = i;
            export_price = e;
            components = c;
            effective_market = m;
        } else {
            let (i, e, c) = self.fixed_prices(start);
            import_price = i;
            export_price = e;
            components = c;
        }

        let saldering = self.saldering_active(start);
        if saldering {
            components.insert("saldering".into(), Value::from(round6(import_price - export_price)));
            export_price = import_price;
        }

        PriceSlot {
            start,
            end,
            import_eur_kwh: round6(import_price),
            export_eur_kwh: round6(export_price),
            market_eur_kwh: Some(round6(effective_market)),
            components,
            source,
            saldering,
            confidence: 1.0,
        }
    }

    // -- series ---------------------------------------------------------------

    fn match_market<'a>(slot_start: DateTime<Utc>, market: &'a [MarketPrice]) -> Option<&'a MarketPrice> {
        market.iter().find(|p| p.start <= slot_start && slot_start < p.end)
    }

    fn average_market(blocks: &[MarketPrice], start: DateTime<Utc>, end: DateTime<Utc>) -> MarketPrice {
        let avg = |values: Vec<f64>| -> Option<f64> {
            if values.is_empty() {
                None
            } else {
                Some(values.iter().sum::<f64>() / values.len() as f64)
            }
        };
        MarketPrice {
            start,
            end,
            eur_kwh_excl_vat: blocks.iter().map(|b| b.eur_kwh_excl_vat).sum::<f64>() / blocks.len() as f64,
            source: blocks[0].source,
            all_in_eur_kwh: avg(blocks.iter().filter_map(|b| b.all_in_eur_kwh).collect()),
            energy_tax_incl_vat: avg(blocks.iter().filter_map(|b| b.energy_tax_incl_vat).collect()),
            supplier_charge_incl_vat: avg(blocks.iter().filter_map(|b| b.supplier_charge_incl_vat).collect()),
        }
    }

    /// Bouw een complete, aaneengesloten prijsreeks voor `[start, end)`.
    pub fn build(
        &self,
        market: &[MarketPrice],
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        fallback_market_eur_kwh: Option<f64>,
        source: Option<PriceSource>,
    ) -> Result<PriceSeries, PriceProviderError> {
        let begin = ceil_to(ensure_utc(start), QUARTER_MINUTES);
        let finish = ensure_utc(end);
        if finish <= begin {
            return Err(PriceProviderError("einde moet na start liggen".into()));
        }
        let starts = slot_grid(begin, finish, QUARTER_MINUTES);

        let known: Vec<f64> = market.iter().map(|m| m.eur_kwh_excl_vat).collect();
        let fallback = match fallback_market_eur_kwh {
            Some(v) => v,
            None => {
                if !known.is_empty() {
                    median(&known)
                } else {
                    let table = self.tax_table(start);
                    (self.config.tariffs.fixed_import_eur_kwh / table.vat_factor()
                        - table.energy_tax_electricity_excl_vat())
                        .max(0.0)
                }
            }
        };
        if market.is_empty() {
            return Err(PriceProviderError("geen marktprijzen beschikbaar".into()));
        }

        let hourly = self.config.tariffs.contract_type == ContractType::DynamicHour;

        // Uurcontract: groepeer per lokaal klokuur en gemiddeld.
        let mut hour_prices: std::collections::BTreeMap<i64, MarketPrice> = Default::default();
        if hourly {
            let mut grouped: std::collections::BTreeMap<i64, Vec<&MarketPrice>> = Default::default();
            for slot_start in &starts {
                if let Some(block) = Self::match_market(*slot_start, market) {
                    let hour = crate::timeutil::hour_key(*slot_start, self.tz);
                    grouped.entry(hour.timestamp()).or_default().push(block);
                }
            }
            for (hour_ts, blocks) in grouped {
                let hour = DateTime::from_timestamp(hour_ts, 0).unwrap();
                let owned: Vec<MarketPrice> = blocks.into_iter().cloned().collect();
                hour_prices.insert(
                    hour_ts,
                    Self::average_market(&owned, hour, hour + Duration::hours(1)),
                );
            }
        }

        let mut slots: Vec<PriceSlot> = Vec::with_capacity(starts.len());
        let mut missing = 0usize;
        let mut warnings: Vec<String> = Vec::new();

        for slot_start in starts.iter().copied() {
            let block = Self::match_market(slot_start, market);
            let metadata: Option<&MarketPrice>;
            let market_price: f64;
            let covered: bool;
            if hourly {
                let hour_key = crate::timeutil::hour_key(slot_start, self.tz).timestamp();
                metadata = hour_prices.get(&hour_key);
                market_price = metadata.map(|m| m.eur_kwh_excl_vat).unwrap_or(fallback);
                covered = metadata.is_some();
            } else if let Some(b) = block {
                metadata = Some(b);
                market_price = b.eur_kwh_excl_vat;
                covered = true;
            } else {
                metadata = None;
                market_price = fallback;
                covered = false;
            }
            if !covered {
                missing += 1;
            }
            let effective_source = match source {
                Some(s) => s,
                None => metadata.map(|m| m.source).unwrap_or(PriceSource::Fallback),
            };
            slots.push(self.price_for(
                slot_start,
                slot_start + Duration::minutes(QUARTER_MINUTES),
                market_price,
                effective_source,
                metadata.and_then(|m| m.all_in_eur_kwh),
                metadata.and_then(|m| m.energy_tax_incl_vat),
                metadata.and_then(|m| m.supplier_charge_incl_vat),
            ));
        }

        if missing > 0 {
            warnings.push(format!(
                "{missing} van {} kwartieren hadden geen marktprijs; terugvalprijs € {fallback:.4}/kWh gebruikt.",
                starts.len()
            ));
        }
        if hourly {
            warnings.push("Uurcontract: vier kwartierprijzen zijn per lokaal klokuur gemiddeld.".to_string());
        }
        if self.config.tariffs.saldering_remaining_kwh.is_some() {
            warnings.push(
                "Jaarcap voor saldering is geconfigureerd maar wordt niet per kwartier afgekapt; de optimizer ziet de volledige periode tot 1 januari 2027."
                    .to_string(),
            );
        }

        let series_source = source.unwrap_or_else(|| market[0].source);
        let mut series = PriceSeries::new(slots, series_source)
            .map_err(|e| PriceProviderError(e.to_string()))?;
        series.warnings = warnings;
        Ok(series)
    }

    pub fn capacity_tariff(&self, year: Option<i32>) -> Option<CapacityTariff> {
        let chosen = year.or(self.config.tariffs.tax_year).unwrap_or_else(|| Utc::now().year());
        crate::config::capacity_tariff_for(&self.config.grid.operator, chosen)
    }

    pub fn standing_charges_year(&self, year: Option<i32>) -> f64 {
        let tariff = match self.capacity_tariff(year) {
            Some(t) => t,
            None => return 0.0,
        };
        let value = if self.config.grid.heavy_connection {
            tariff.heavy_connection_eur_year_excl_vat
        } else {
            tariff.light_connection_eur_year_excl_vat
        };
        let tax_year = year.unwrap_or_else(|| Utc::now().year());
        let moment = chrono::TimeZone::with_ymd_and_hms(&Utc, tax_year, 1, 2, 0, 0, 0)
            .single()
            .unwrap_or_else(Utc::now);
        let table = self.tax_table(moment);
        value * (1.0 + table.vat_pct / 100.0)
    }
}

fn median(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 0 {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    } else {
        sorted[mid]
    }
}

/// Haalt prijzen op bij de geconfigureerde bron en valt gecontroleerd terug.
pub struct PriceService {
    config: HemsConfig,
    tz: Tz,
    engine: TariffEngine,
}

impl PriceService {
    pub fn new(config: &HemsConfig) -> Self {
        let tz = tz_or(&config.site.timezone);
        let engine = TariffEngine::new(config);
        Self {
            config: config.clone(),
            tz,
            engine,
        }
    }

    pub async fn get_prices(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<PriceSeries, PriceProviderError> {
        let mut warnings: Vec<String> = Vec::new();
        let mut market: Vec<MarketPrice> = Vec::new();
        let mut source: Option<PriceSource> = None;

        match self.config.tariffs.price_source {
            PriceSource::Epexprijzen => {
                let interval = if self.config.tariffs.contract_type == ContractType::DynamicHour {
                    "hourly"
                } else {
                    "quarterly"
                };
                match super::providers::EpexPrijzenProvider::new(
                    &self.config.tariffs.epexprijzen_api_url,
                    &self.config.tariffs.epexprijzen_provider,
                    interval,
                ) {
                    Ok(provider) => match provider.fetch(start, end).await {
                        Ok(prices) => market = prices,
                        Err(err) => warnings.push(format!("epexprijzen.nl mislukt: {err}")),
                    },
                    Err(err) => warnings.push(format!("epexprijzen.nl mislukt: {err}")),
                }
            }
            PriceSource::Manual => {
                // Bij een handmatig vast contract zijn de vaste all-in tarieven
                // leidend; de marktwaarde dient alleen als tijdlijn voor het
                // grootboek en de grafiek.
                let table = self.engine.tax_table(start);
                let fallback_market = (self.config.tariffs.fixed_import_eur_kwh / table.vat_factor()
                    - table.energy_tax_electricity_excl_vat())
                    .max(0.0);
                market = StaticProvider::new(fallback_market).fetch(start, end);
                source = Some(PriceSource::Manual);
                warnings.push("Handmatig vast tarief actief; er wordt geen dynamische marktprijs gebruikt.".to_string());
            }
            PriceSource::Fallback => {}
        }

        if market.is_empty() {
            let table = self.engine.tax_table(start);
            let fallback_market = (self.config.tariffs.fixed_import_eur_kwh / table.vat_factor()
                - table.energy_tax_electricity_excl_vat())
                .max(0.0);
            market = StaticProvider::new(fallback_market).fetch(start, end);
            warnings.push("Geen marktprijzen beschikbaar; statische terugvalprijs gebruikt.".to_string());
        }

        let mut series = self.engine.build(&market, start, end, None, source)?;
        let mut combined = warnings;
        combined.extend(series.warnings);
        series.warnings = combined;
        Ok(series)
    }
}