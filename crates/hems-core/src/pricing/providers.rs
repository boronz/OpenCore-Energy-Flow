//! Prijsbronnen: epexprijzen.nl en statische terugval.
//!
//! epexprijzen.nl levert een all-in consumentenprijs inclusief btw,
//! energiebelasting en leveranciersopslag; die wordt samen met de losse
//! componenten doorgegeven, zodat de tariefmotor niets dubbel optelt.

use crate::domain::PriceSource;
use crate::timeutil::{ceil_to, duration_hours, slot_grid, QUARTER_MINUTES};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct PriceProviderError(pub String);

/// Marktprijsblok. `eur_kwh_excl_vat` is benaderd; de motor gebruikt
/// `all_in_eur_kwh` en de aparte componenten voor de exacte berekening.
#[derive(Debug, Clone)]
pub struct MarketPrice {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub eur_kwh_excl_vat: f64,
    pub source: PriceSource,
    pub all_in_eur_kwh: Option<f64>,
    pub energy_tax_incl_vat: Option<f64>,
    pub supplier_charge_incl_vat: Option<f64>,
}

fn dedupe_and_sort(mut prices: Vec<MarketPrice>) -> Result<Vec<MarketPrice>, PriceProviderError> {
    let mut by_start: BTreeMap<i64, MarketPrice> = BTreeMap::new();
    for price in prices.drain(..) {
        by_start.insert(price.start.timestamp(), price);
    }
    let ordered: Vec<MarketPrice> = by_start.into_values().collect();
    for pair in ordered.windows(2) {
        if pair[0].end > pair[1].start {
            return Err(PriceProviderError("prijsblokken overlappen".into()));
        }
    }
    Ok(ordered)
}

#[derive(Deserialize)]
struct EpexBlock {
    t: String,
    price: f64,
}

#[derive(Deserialize)]
struct EpexPayload {
    #[serde(default)]
    today: Vec<EpexBlock>,
    #[serde(default)]
    tomorrow: Vec<EpexBlock>,
    #[serde(default)]
    energy_tax: Option<f64>,
    #[serde(default)]
    provider_charge: Option<f64>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

/// Open API van epexprijzen.nl.
///
/// Endpoint: `/api/v1/prices/{provider}/{quarterly|hourly}`. Geen account of
/// API-sleutel nodig.
pub struct EpexPrijzenProvider {
    pub base_url: String,
    pub provider: String,
    pub interval: String,
    pub timeout_s: f64,
}

impl EpexPrijzenProvider {
    pub fn new(base_url: &str, provider: &str, interval: &str) -> Result<Self, PriceProviderError> {
        let provider = provider.trim().to_lowercase();
        if provider.is_empty() {
            return Err(PriceProviderError("epexprijzen.nl vereist een leveranciersnaam".into()));
        }
        if interval != "quarterly" && interval != "hourly" {
            return Err(PriceProviderError("interval moet 'quarterly' of 'hourly' zijn".into()));
        }
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            provider,
            interval: interval.to_string(),
            timeout_s: 15.0,
        })
    }

    pub async fn fetch(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<MarketPrice>, PriceProviderError> {
        let begin = ceil_to(start, QUARTER_MINUTES);
        let finish = end;
        let url = format!("{}/{}/prices/{}/{}", self.base_url, "v1", self.provider, self.interval);
        // base_url bevat al /api/v1; bouw robuust: als de URL al op /api/v1
        // eindigt niet dubben.
        let url = if self.base_url.ends_with("/api/v1") {
            format!("{}/prices/{}/{}", self.base_url, self.provider, self.interval)
        } else {
            url
        };

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs_f64(self.timeout_s))
            .user_agent("OpenCore-Energy-Flow/1.0")
            .build()
            .map_err(|e| PriceProviderError(format!("epexprijzen.nl niet bereikbaar: {e}")))?;
        let response = client
            .get(&url)
            .send()
            .await
            .map_err(|e| PriceProviderError(format!("epexprijzen.nl niet bereikbaar: {e}")))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(PriceProviderError(format!(
                "epexprijzen.nl kent leverancier {:?} niet",
                self.provider
            )));
        }
        if !status.is_success() {
            return Err(PriceProviderError(format!("epexprijzen.nl niet bereikbaar: HTTP {status}")));
        }
        let payload: EpexPayload = response
            .json()
            .await
            .map_err(|_| PriceProviderError("epexprijzen.nl gaf geen geldige JSON".into()))?;

        let tax = payload.energy_tax.unwrap_or(0.0);
        let charge = payload.provider_charge.unwrap_or(0.0);
        let step = if self.interval == "quarterly" {
            Duration::minutes(15)
        } else {
            Duration::hours(1)
        };

        let mut prices: Vec<MarketPrice> = Vec::new();
        for blocks in [payload.today, payload.tomorrow] {
            for block in blocks {
                let block_start = crate::timeutil::parse_datetime(&block.t)
                    .map_err(|e| PriceProviderError(format!("ongeldig prijsblok in epexprijzen.nl-antwoord: {e}")))?;
                let block_end = block_start + step;
                if block_end <= begin || block_start >= finish {
                    continue;
                }
                // Benadering exclusief btw; de motor gebruikt all_in en de
                // aparte componenten voor de exacte berekening.
                let market_excl_vat = crate::domain::round8((block.price - tax - charge) / 1.21);
                prices.push(MarketPrice {
                    start: block_start,
                    end: block_end,
                    eur_kwh_excl_vat: market_excl_vat,
                    source: PriceSource::Epexprijzen,
                    all_in_eur_kwh: Some(block.price),
                    energy_tax_incl_vat: Some(tax),
                    supplier_charge_incl_vat: Some(charge),
                });
            }
        }
        let result = dedupe_and_sort(prices)?;
        if result.is_empty() {
            return Err(PriceProviderError(
                "epexprijzen.nl leverde geen prijzen voor de gevraagde periode".into(),
            ));
        }
        Ok(result)
    }
}

/// Terugvalprijs voor periodes waarin de marktprijs (nog) niet bekend is.
pub struct StaticProvider {
    pub price: f64,
}

impl StaticProvider {
    pub fn new(price: f64) -> Self {
        Self { price }
    }

    pub fn fetch(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> Vec<MarketPrice> {
        let begin = ceil_to(start, QUARTER_MINUTES);
        slot_grid(begin, end, QUARTER_MINUTES)
            .into_iter()
            .map(|slot| MarketPrice {
                start: slot,
                end: slot + Duration::minutes(15),
                eur_kwh_excl_vat: self.price,
                source: PriceSource::Fallback,
                all_in_eur_kwh: None,
                energy_tax_incl_vat: None,
                supplier_charge_incl_vat: None,
            })
            .collect()
    }
}

/// Prijsbron voor handmatig ingevoerde of uit een bestand geladen prijzen.
pub struct ManualPriceProvider {
    pub prices: Vec<MarketPrice>,
}

impl ManualPriceProvider {
    pub fn new(prices: Vec<MarketPrice>) -> Result<Self, PriceProviderError> {
        Ok(Self {
            prices: dedupe_and_sort(prices)?,
        })
    }

    pub fn fetch(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> Vec<MarketPrice> {
        let begin = ceil_to(start, QUARTER_MINUTES);
        self.prices
            .iter()
            .filter(|p| p.end > begin && p.start < end)
            .cloned()
            .collect()
    }
}

/// Hulp: aantal uur in een blok (voor test/compatibiliteit).
pub fn block_hours(price: &MarketPrice) -> f64 {
    duration_hours(price.start, price.end)
}