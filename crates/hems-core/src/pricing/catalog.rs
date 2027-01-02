//! Catalogus van epexprijzen.nl-leveranciers (gecontroleerd 2027-01-02,
//! tarieven per 1 januari 2027).
//!
//! De open API levert alleen de all-in importprijs, energy_tax en
//! provider_charge. Deze momentopname vult de setup-wizard vooraf met
//! leveranciersnaam, standaardafrekeninterval en de teruglevercomponent.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderEntry {
    pub id: &'static str,
    pub name: &'static str,
    pub product: &'static str,
    /// "15m" of "60m"
    pub interval: &'static str,
    /// positief = terugleverkosten, negatief = bonus
    pub feed_in_fee_excl_vat: f64,
    pub supplier_charge_excl_vat: f64,
    pub monthly_fee_eur: f64,
}

pub const VERIFIED_ON: &str = "2027-01-02";

/// Momentopname van de actuele (2027) tarieven. Veel leveranciers wijzigden
/// per 1 januari 2027 hun teruglever- en inkoopvergoeding; de terugleverfee
/// hieronder is de waarde die op 2027-01-02 geldt.
/// Momentopname van de actuele (2027) tarieven. Veel leveranciers wijzigden
/// per 1 januari 2027 hun teruglever- en inkoopvergoeding; de terugleverfee
/// hieronder is de waarde die op 2027-01-02 geldt.
pub fn providers() -> Vec<ProviderEntry> {
    vec![
        ProviderEntry { id: "anwb-energie", name: "ANWB Energie", product: "", interval: "60m", feed_in_fee_excl_vat: 0.0, supplier_charge_excl_vat: 0.01404959, monthly_fee_eur: 8.5 },
        ProviderEntry { id: "budget-energie", name: "Budget Energie", product: "", interval: "60m", feed_in_fee_excl_vat: 0.0, supplier_charge_excl_vat: 0.01479339, monthly_fee_eur: 6.99 },
        ProviderEntry { id: "coolblue-energie", name: "Coolblue Energie", product: "", interval: "15m", feed_in_fee_excl_vat: 0.016528, supplier_charge_excl_vat: 0.0165281, monthly_fee_eur: 7.49 },
        ProviderEntry { id: "delta-energie", name: "DELTA Energie", product: "", interval: "60m", feed_in_fee_excl_vat: 0.0, supplier_charge_excl_vat: 0.01037025, monthly_fee_eur: 8.4942 },
        ProviderEntry { id: "easyenergy", name: "easyEnergy", product: "", interval: "15m", feed_in_fee_excl_vat: 0.018, supplier_charge_excl_vat: 0.018, monthly_fee_eur: 7.0 },
        ProviderEntry { id: "eneco", name: "Eneco", product: "", interval: "60m", feed_in_fee_excl_vat: 0.01783471, supplier_charge_excl_vat: 0.00504959, monthly_fee_eur: 8.99 },
        ProviderEntry { id: "energie-vanons", name: "Energie VanOns", product: "", interval: "60m", feed_in_fee_excl_vat: 0.02396694, supplier_charge_excl_vat: 0.02396694, monthly_fee_eur: 6.99 },
        ProviderEntry { id: "energiedirect", name: "Energiedirect", product: "", interval: "60m", feed_in_fee_excl_vat: 0.01694215, supplier_charge_excl_vat: 0.01182645, monthly_fee_eur: 6.994 },
        ProviderEntry { id: "energiek", name: "Energiek", product: "", interval: "15m", feed_in_fee_excl_vat: 0.0149, supplier_charge_excl_vat: 0.0149, monthly_fee_eur: 5.9895 },
        ProviderEntry { id: "energyzero", name: "EnergyZero", product: "", interval: "15m", feed_in_fee_excl_vat: 0.00938843, supplier_charge_excl_vat: 0.00938843, monthly_fee_eur: 7.5 },
        ProviderEntry { id: "engie", name: "Engie", product: "", interval: "60m", feed_in_fee_excl_vat: 0.0157, supplier_charge_excl_vat: 0.0157, monthly_fee_eur: 6.95 },
        ProviderEntry { id: "essent", name: "Essent", product: "", interval: "60m", feed_in_fee_excl_vat: 0.01789256, supplier_charge_excl_vat: 0.01231405, monthly_fee_eur: 7.99 },
        ProviderEntry { id: "frank-energie", name: "Frank Energie", product: "", interval: "60m", feed_in_fee_excl_vat: 0.01049587, supplier_charge_excl_vat: 0.01504132, monthly_fee_eur: 7.0 },
        ProviderEntry { id: "frank-energie-slim", name: "Frank Energie", product: "Slim terugleveren", interval: "60m", feed_in_fee_excl_vat: -0.015, supplier_charge_excl_vat: 0.01504132, monthly_fee_eur: 7.25 },
        ProviderEntry { id: "greenchoice", name: "Greenchoice", product: "", interval: "15m", feed_in_fee_excl_vat: 0.00938843, supplier_charge_excl_vat: 0.00938843, monthly_fee_eur: 7.5 },
        ProviderEntry { id: "groenpand", name: "Groenpand", product: "", interval: "60m", feed_in_fee_excl_vat: 0.02, supplier_charge_excl_vat: 0.02, monthly_fee_eur: 8.47 },
        ProviderEntry { id: "hegg", name: "Hegg", product: "", interval: "15m", feed_in_fee_excl_vat: 0.00938843, supplier_charge_excl_vat: 0.00938843, monthly_fee_eur: 7.5 },
        ProviderEntry { id: "holland-energie", name: "Holland Energie", product: "", interval: "15m", feed_in_fee_excl_vat: 0.014, supplier_charge_excl_vat: 0.014, monthly_fee_eur: 12.0875 },
        ProviderEntry { id: "innova", name: "Innova", product: "", interval: "60m", feed_in_fee_excl_vat: -0.005, supplier_charge_excl_vat: 0.0148843, monthly_fee_eur: 6.9575 },
        ProviderEntry { id: "liveenergy", name: "LiveEnergy", product: "", interval: "15m", feed_in_fee_excl_vat: 0.02, supplier_charge_excl_vat: 0.02, monthly_fee_eur: 6.05 },
        ProviderEntry { id: "mega", name: "Mega", product: "", interval: "15m", feed_in_fee_excl_vat: 0.025, supplier_charge_excl_vat: 0.015, monthly_fee_eur: 6.05 },
        ProviderEntry { id: "nextenergy", name: "NextEnergy", product: "", interval: "60m", feed_in_fee_excl_vat: 0.0, supplier_charge_excl_vat: 0.01809917, monthly_fee_eur: 7.99 },
        ProviderEntry { id: "noord-energie", name: "Noord Energie", product: "", interval: "15m", feed_in_fee_excl_vat: 0.015, supplier_charge_excl_vat: 0.02, monthly_fee_eur: 4.8275 },
        ProviderEntry { id: "oxxio", name: "Oxxio", product: "", interval: "60m", feed_in_fee_excl_vat: 0.01783471, supplier_charge_excl_vat: 0.00504959, monthly_fee_eur: 8.49 },
        ProviderEntry { id: "powerpeers", name: "PowerPeers", product: "", interval: "15m", feed_in_fee_excl_vat: 0.00826446, supplier_charge_excl_vat: 0.00826446, monthly_fee_eur: 6.25 },
        ProviderEntry { id: "pure-energie", name: "Pure Energie", product: "", interval: "60m", feed_in_fee_excl_vat: 0.01549, supplier_charge_excl_vat: 0.016, monthly_fee_eur: 6.9942 },
        ProviderEntry { id: "quatt-energy", name: "Quatt Energy", product: "", interval: "15m", feed_in_fee_excl_vat: 0.015, supplier_charge_excl_vat: 0.015, monthly_fee_eur: 7.5 },
        ProviderEntry { id: "samenom", name: "SamenOm", product: "", interval: "15m", feed_in_fee_excl_vat: 0.02066116, supplier_charge_excl_vat: 0.02066116, monthly_fee_eur: 8.5708 },
        ProviderEntry { id: "samsam", name: "SamSam", product: "", interval: "15m", feed_in_fee_excl_vat: 0.00938843, supplier_charge_excl_vat: 0.00938843, monthly_fee_eur: 7.99 },
        ProviderEntry { id: "sunergy", name: "Sunergy", product: "", interval: "15m", feed_in_fee_excl_vat: 0.0185124, supplier_charge_excl_vat: 0.0185124, monthly_fee_eur: 7.5 },
        ProviderEntry { id: "tibber", name: "Tibber", product: "", interval: "15m", feed_in_fee_excl_vat: 0.0, supplier_charge_excl_vat: 0.01487603, monthly_fee_eur: 6.99 },
        ProviderEntry { id: "tinqe", name: "TinQE", product: "DynamischSlim", interval: "15m", feed_in_fee_excl_vat: 0.0, supplier_charge_excl_vat: 0.01239669, monthly_fee_eur: 5.75 },
        ProviderEntry { id: "vandebron", name: "VandeBron", product: "", interval: "60m", feed_in_fee_excl_vat: 0.0176281, supplier_charge_excl_vat: 0.01239669, monthly_fee_eur: 7.0 },
        ProviderEntry { id: "vattenfall", name: "Vattenfall", product: "", interval: "60m", feed_in_fee_excl_vat: 0.0, supplier_charge_excl_vat: 0.01239008, monthly_fee_eur: 5.99 },
        ProviderEntry { id: "ventum", name: "Ventum", product: "", interval: "60m", feed_in_fee_excl_vat: 0.0709, supplier_charge_excl_vat: 0.0496, monthly_fee_eur: 24.2 },
        ProviderEntry { id: "zonneplan", name: "Zonneplan", product: "", interval: "15m", feed_in_fee_excl_vat: 0.0, supplier_charge_excl_vat: 0.01652893, monthly_fee_eur: 6.25 },
    ]
}

pub fn provider_entry(provider_id: &str) -> Option<ProviderEntry> {
    let wanted = provider_id.trim().to_lowercase();
    providers().into_iter().find(|entry| entry.id == wanted)
}

pub fn provider_name(provider_id: &str) -> String {
    provider_entry(provider_id)
        .map(|entry| entry.name.to_string())
        .unwrap_or_else(|| provider_id.to_string())
}

/// JSON-veilige catalogus voor /api/meta en de webinterface.
pub fn provider_payload() -> serde_json::Value {
    serde_json::to_value(providers()).unwrap_or_else(|_| serde_json::Value::Array(Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_2027_has_all_current_providers_once() {
        let providers = providers();
        assert_eq!(providers.len(), 36);
        let mut ids: Vec<&str> = providers.iter().map(|entry| entry.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), providers.len());
        assert!(providers.iter().any(|entry| entry.id == "holland-energie"));
        assert!(providers.iter().any(|entry| entry.id == "ventum"));
        assert!(providers
            .iter()
            .all(|entry| matches!(entry.interval, "15m" | "60m")));
        assert_eq!(VERIFIED_ON, "2027-01-02");
    }

    #[test]
    fn tibber_has_no_feed_in_costs_in_2027() {
        let tibber = provider_entry("tibber").unwrap();
        assert_eq!(tibber.interval, "15m");
        assert_eq!(tibber.feed_in_fee_excl_vat, 0.0);
        assert!((tibber.supplier_charge_excl_vat - 0.018 / 1.21).abs() < 1e-8);
        assert_eq!(tibber.monthly_fee_eur, 6.99);
    }

    #[test]
    fn feed_in_fees_reflect_2027_changes() {
        let fee = |id: &str| provider_entry(id).unwrap().feed_in_fee_excl_vat;
        assert!((fee("eneco") - 0.02158 / 1.21).abs() < 1e-6);
        assert!((fee("essent") - 0.02165 / 1.21).abs() < 1e-6);
        assert!((fee("energyzero") - 0.01136 / 1.21).abs() < 1e-6);
        assert!((fee("greenchoice") - 0.01136 / 1.21).abs() < 1e-6);
        assert!((fee("vandebron") - 0.02133 / 1.21).abs() < 1e-6);
        assert!((fee("pure-energie") - 0.01549).abs() < 1e-6);
        assert!((fee("sunergy") - 0.0224 / 1.21).abs() < 1e-6);
        assert_eq!(fee("zonneplan"), 0.0);
        assert_eq!(fee("tinqe"), 0.0);
        assert_eq!(fee("tibber"), 0.0);
    }
}
