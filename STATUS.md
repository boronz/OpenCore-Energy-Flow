# Status: wat is klaar, wat volgt

Dit document beschrijft de stand van de Rust-herschrijving van KD Energy
Control. De scope was bewust gekozen: **eerst de kern** (tarieven, planner,
veiligheidslus, grootboek, configuratie) met dezelfde API-contracten, zodat
de Home Assistant-app blijft werken; webinterface-details en
hardware-adapters volgen.

## Klaar (fase 1) — getest

| Onderdeel | Python-bron | Rust | Gedragstests |
| --- | --- | --- | --- |
| Domeinmodellen | `hems/core/domain.py` | `hems-core/src/domain.rs` | JSON-vorm identiek |
| Tijd (UTC-roosters, DST, 92/96/100 kwartieren) | `hems/core/timeutil.py` | `hems-core/src/timeutil.rs` | 4 tests |
| Configuratie + migraties (`config.json`, HA-opties) | `hems/config.py` | `hems-core/src/config.rs` | 6 tests |
| Tariefengine (EPEX, belasting 2026/2027, saldering, uurcontracten) | `hems/core/pricing/` | `hems-core/src/pricing/` | 12 tests (geport) |
| Leverancierscatalogus | `hems/core/pricing/catalog.py` | `hems-core/src/pricing/catalog.rs` | — |
| MPC-planner: MILP op HiGHS | `hems/core/optimizer/milp.py` | `hems-optimizer/src/milp.rs` | 7 tests (geport) |
| Heuristische fallback | `hems/core/optimizer/heuristic.py` | `hems-optimizer/src/heuristic.rs` | in 7 tests |
| Strategieprofielen + batterijbeleid | `strategies.py`, `battery_policy.py` | `hems-optimizer/src/` | in 7 tests |
| Grootboek: SQLite-schema + store + recorder + toerekening | `hems/storage/`, `hems/core/ledger/` | `hems-ledger/src/` | schema-identiek |
| Veiligheidscurves (B/C/D/gG), netlimieten, meetkwaliteit | `protection.py`, `limits.py`, `measurements.py` | `hems-core/src/` | — |
| 1s DLB + noodafschakeling + herstel + commando-poort + dead-man | `runtime/safety.py`, `deadman.py` | `hems-safety/src/` | 9 tests |
| Runtime-lussen (prijzen, planner, veiligheid, grootboek, simulatie) | `runtime/engine.py` (deel) | `hems-server/src/runtime.rs` | smoke-test |
| REST/WebSocket-API (kernset) + static web | `api/app.py` (deel) | `hems-server/src/api.rs` | — |
| MQTT-export met HA-discovery | `runtime/mqtt.py` | `hems-server/src/mqtt.rs` | — |
| HA App-packaging | `ha-app/` | `ha-app/`, `Dockerfile`, `repository.yaml` | — |

## Nog niet (fase 2)

- **Hardware-adapters**: HomeWizard P1, DSMR, Deye, Solis, Marstek,
  RAEDIAN/Alfen, Weheat, Zigbee2MQTT, generieke Modbus, SG-Ready,
  Home Assistant-entiteiten. Zonder deze adapters is de app read-only/demo:
  de simulator-adapter levert demo-data, maar echte apparaten worden nog
  niet gelezen bestuurd.
- **Volledige REST-API**: de Python-app heeft ~90 endpoints; de Rust-server
  dekt de kernset (health, status, config, prijzen, plan, grootboek,
  apparaten, MQTT, WebSocket). Setup-wizard-endpoints, backtest, ERE,
  EV-declaratie (CSV/PDF), tasks-API en v1-endpoints volgen.
- **Taken-engine** (visueel canvas, YAML-import/export).
- **Forecastlaag** (Open-Meteo PV/temperatuur) en geleerde profielen.
- **EV-laadbeleid** (vijf modi, sessies, laadvergoeding, ERE/Joulo).
- **EV-kostprijs en declaraties** in het grootboek.
- **TLS voor MQTT** (rustls-integratie).
- **Multi-arch Docker-builds** via GitHub Actions (Dockerfile staat klaar;
  de workflow moet nog worden toegevoegd).

## Compatibel gebleven

- `config.json`: dezelfde velden, dezelfde migraties (oude strategieën,
  ERE→compensation, legacy-contractaliassen, BOM-lezen).
- `hems.db`: identiek SQLite-schema, inclusief legacy-migraties
  (`ere_eur` → `compensation_eur`, `ere_credits` → `compensation_credits`).
- MQTT: dezelfde topic-prefixed (`kden/...`), dezelfde discovery-config en
  entity-unique-ids; Home Assistant hoeft niet opnieuw te worden geconfigureerd.
- Webinterface: ongewijzigd megeleverd en static geserveerd; werkt onder
  HA Ingress (relatieve paden).
- App-opties: `log_level`, `safe_mode`, `admin_password`, `dev_api`,
  `direct_api` uit `/data/options.json`.