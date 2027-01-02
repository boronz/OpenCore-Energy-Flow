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
| Configuratie + migraties (`config.json`, HA-opties) | `hems/config.py` | `hems-core/src/config.rs` | 9 tests |
| Tariefengine (EPEX, belasting 2026/2027, terugleververgoeding, uurcontracten; saldering afgeschaft per 1-1-2027) | `hems/core/pricing/` | `hems-core/src/pricing/` | 13 tests (geport) |
| Leverancierscatalogus (momentopname 2027-01-02, 36 leveranciers, tarieven per 1-1-2027) | `hems/core/pricing/catalog.py` | `hems-core/src/pricing/catalog.rs` | 3 tests |
| MPC-planner: MILP op HiGHS | `hems/core/optimizer/milp.py` | `hems-optimizer/src/milp.rs` | 7 tests (geport) |
| Heuristische fallback | `hems/core/optimizer/heuristic.py` | `hems-optimizer/src/heuristic.rs` | in 7 tests |
| Strategieprofielen + batterijbeleid (CT-loop in zelfconsumptie én kostenoptimalisatie, CT-SOC-voorspelling, EV-taakgrens) | `strategies.py`, `battery_policy.py` | `hems-optimizer/src/` | in 15 optimizer-paritytests |
| Grootboek: SQLite-schema + store + recorder + toerekening | `hems/storage/`, `hems/core/ledger/` | `hems-ledger/src/` | schema-identiek |
| Veiligheidscurves (B/C/D/gG), netlimieten, meetkwaliteit | `protection.py`, `limits.py`, `measurements.py` | `hems-core/src/` | — |
| 1s DLB + noodafschakeling + herstel + commando-poort + dead-man | `runtime/safety.py`, `deadman.py` | `hems-safety/src/` | 9 tests |
| Runtime-lussen (prijzen, planner, veiligheid, grootboek, simulatie) | `runtime/engine.py` (deel) | `hems-server/src/runtime.rs` | smoke-test |
| REST/WebSocket-API (kernset) + static web | `api/app.py` (deel) | `hems-server/src/api.rs` | — |
| Directe-poortbewaking en HA-ingressvertrouwen (`HEMS_OPTIONS_FILE`, Host-poort 8098, `direct_api` + token, loopback/supervisor-netwerken, WebSocket-bewaking, ingressheaders alleen van vertrouwde peers) | `api/app.py::direct_api_guard`, `_is_supervisor_peer` | `hems-server/src/api.rs`, `main.rs`, `state.rs` | 8 tests |
| MQTT-export met HA-discovery (TLS via rustls, Last Will/offline, `kden_ev_*`-identiteit, volledige payload, statuspolling en foutmeldingen) | `runtime/mqtt.py` | `hems-server/src/mqtt.rs`; `hems-adapters/src/mqtt_tls.rs` | 4 tests + TLS-moduletest |
| HA App-packaging en multi-arch images (HA-App-image amd64/arm64, standalone container amd64/arm64, QEMU, smoke-tests op beide architecturen) | `ha-app/`, `Dockerfile`, `.github/workflows/` | `ha-app/`, `Dockerfile`, `repository.yaml`, `.github/workflows/addon-image.yml`, `.github/workflows/container.yml` | workflow-smoke-test |
| Read-only dev-API (`/api/dev/snapshot|plan|plan/history|forecast|evaluation|ledger|prices|samples|ev-sessions|config`, admin-gate, redactie, periodevalidatie) en statische favicon/manifest | `api/dev.py`, `api/app.py` | `hems-server/src/dev_api.rs`, `main.rs` | 3 tests + e2e |
| Config- en health-API (publieke config, redactie voor niet-beheerders, ERE-tokenbehoud, dynamische health, MQTT-testbody) | `api/app.py` | `hems-server/src/api.rs`, `hems-ledger/src/store.rs`, `state.rs` | 2 tests + e2e |
| ERE/Joulo-koppeling (Joulo-client voor positie en energie, publieke marktprijs, tokenopslag met normalisatie en afscherming, `GET /api/ere`, `POST /api/ere/refresh|enabled|disconnect`, `GET /api/ere/price`) | `core/ere/`, `api/app.py` | `hems-server/src/ere.rs`, `api.rs`, `hems-core/src/config.rs` | 5 tests + e2e |

## Fase 2 — adaptatielaag (bezig)

| Onderdeel | Python-bron | Rust | Gedragstests |
| --- | --- | --- | --- |
| Adapter-contract (snapshot, events, safe-mode, diagnostics) | `adapters/base.py`, `plugins/contract.py` | `hems-adapters/src/base.rs` | — |
| Adapter-manager (meterselectie op prioriteit + versheid, apply-poort) | `runtime/manager.py` | `hems-adapters/src/manager.rs` | 3 tests |
| Huismodel-afleiding (PV/baseload/batterij/EV/warmtepomp, batterijgroepen, HA-SoC-override) | `runtime/engine.py::_build_house`, `battery_group.py` | `hems-adapters/src/house.rs` | 9 tests |
| HomeWizard P1 (API v1 + v2, robuuste payload-parsing, tokenaanvraag, CA-validatie, v1→v2-normalisatie) | `plugins/homewizard_p1/` | `hems-adapters/src/plugins/homewizard_p1.rs` | 16 tests |
| RAEDIAN NEO/NEX laadpaal (Modbus TCP + RTU-over-TCP, status/energie/fase-aansturing, EV-sessies, wizardpreview) | `plugins/raedian/` | `hems-adapters/src/plugins/raedian.rs`, `modbus.rs` | 6 tests (incl. mock-Modbus en preview) |
| Deye 3-fase LV/HV (identiteitsdetectie, registerprofielen, Modbus TCP + Solarman V5, Remote Mode met watchdog/SOC/laadlimiter en besturingsstatus via `control_status`, wizardpreview en byte-swap-gateways) | `plugins/deye/` | `hems-adapters/src/plugins/deye.rs`, `modbus.rs` | 15 tests (incl. mock-Modbus, preview en byte-swap) |
| Simulatie-adapter (command-gestuurd, deterministisch; slimme stekkers met schakelaarstand en vermogen) | `adapters/simulator.py` (deel) | `hems-adapters/src/plugins/simulator.rs` | 3 tests |
| Setup-wizard (categorieën, plugins, preview, toevoegen/bewerken/verwijderen, standaard-assets, Deye-batterijconfig/CT-rol; sinds 0.2.26 simulator-opruiming, validatie vóór opslaan en reparatie van primaire apparaatverwijzingen) | `api/app.py` setup-endpoints | `hems-adapters/src/setup.rs`, `hems-server/src/setup.rs` | 9 tests + e2e |
| Netwerkscan (mDNS `_homewizard`/`_hwenergy` + subnetprobe HTTP/HTTPS), koppelen via knop, diagnostics-endpoints | `plugins/homewizard_p1/discovery.py`, `api/app.py` | `hems-server/src/discovery.rs`, `setup.rs` | 5 tests |
| Control-plane (autoriteit per bron, locks per asset, commando-levenscyclus, historie/incidenten, observatie) + sturings-API's (strategy, ev/mode|assist|switch-phases, battery/manual, devices/{id}/command, commands) | `core/control_plane.py`, `api/app.py` | `hems-core/src/control_plane.rs`, `hems-server/src/control_api.rs`, `runtime.rs` | 5 tests |
| EV-runtime (vijf modi off/pv/min_pv/smart/fast, PV enable/disable-hysterese, zekeringgrens, 1↔3-fasewissel, actuator met dode zone/startstroom/fase-guard, assist-tijdens-snel-laden) | `runtime/ev/`, `runtime/engine.py` | `hems-server/src/ev.rs`, `runtime.rs` | 12 tests |
| Back-up/restore-compatibiliteit met Python (zip manifest/config/hems.db, 1 GiB-uploadlimiet en 8 GiB per uitgepakt bestand, gestreamde upload/extractie/back-updownload, configvalidatie vóór herstart, SQLite-schema v3 zonder saldering-kolom, behoud van extra Python-tabellen; sinds 0.2.26 opruimen van een verouderde restore-marker en veilig negeren van onvolledige staging; sinds 0.2.27 `ingress_stream` zodat back-ups >16 MiB via Home Assistant-ingress binnenkomen) | `storage/backup.py`, `storage/database.py` | `hems-server/src/api.rs`, `main.rs`, `hems-ledger/src/database.rs`, `store.rs`, `ha-app/config.yaml` | 3 tests + 2 starttests + e2e |
| Forecastlaag (Open-Meteo PV/temperatuur, uurlijkse interpolatie, cache + stale-fallback, HA-locatie, kwaliteitsstellers, `/api/forecast`, planner-invoer met actuele meting in slot 0) | `core/forecast.py`, `runtime/engine.py` | `hems-core/src/forecast.rs`, `hems-server/src/runtime.rs`, `api.rs` | 5 tests |
| Grootboek-rapportage (`/api/ledger/summary|overview|energy|day|intervals|daily`, `/api/battery/history`; `overview` met vergelijking/delta, inzichten en datakwaliteit; `energy` met buckets en apparaatseries; dagdetail met duurste kwartieren en per-apparaat) | `core/ledger/overview.py`, `api/app.py` | `hems-ledger/src/reporting.rs`, `hems-server/src/api.rs` | 7 tests |
| EV-kostprijs en laadvergoeding (integrale kostprijs uit net/zon/accu, vaste kosten, E-Flux vast/dynamisch met uur- of kwartiergroepering, MID-metercontrole, compensatiecredit, sessie-finalisatie) | `core/ledger/ev.py`, `compensation.py` | `hems-ledger/src/ev_costs.rs`, `compensation.rs`, `api.rs` | 7 tests |
| Compensatie- en voertuigbeheer via de UI (`POST /api/compensation/enabled|remove|preview`: aan/uit, verwijderen en live preview van vast/dynamisch tarief; `GET/PUT /api/vehicles` en `PUT /api/ev/vehicle`: voertuigprofielen en actieve auto) | `api/app.py` | `hems-server/src/api.rs` | e2e |
| Energiehuis-overzicht (`/api/energy-house`: actuele stromen, dagtotalen tot het laatste afgeronde kwartier, slimme stekkers incl. ontbrekende vermogensmeting, restpost, paneelindeling) | `core/energy_house.py`, `api/app.py` | `hems-core/src/energy_house.rs`, `hems-server/src/api.rs` | 4 tests |
| Warmtepomp-overzicht (`/api/heatpump`: dag- en seizoenscijfers, COP, 24-uursreeks, adaptergezondheid/waarschuwingen, correctie van onmogelijke dagcijfers uit teller of vermogensreeks) | `api/app.py` | `hems-server/src/heatpump.rs` | 5 tests |
| Plan-evaluatie (`/api/plan/evaluation`: gepland vs. werkelijk per kwartier, totalen, dekking, kostenverschil en MAE's; `/api/plan/execution`: laatste kwartieren tegen het plan dat toen gold) | `core/evaluation.py`, `api/app.py` | `hems-core/src/evaluation.rs`, `hems-ledger/src/evaluation.rs`, `api.rs` | 5 tests |
| Thuismodel en geleerde profielen (192-bins baseload/PV per weekdag/weekend en kwartier, training uit 28 dagen, status/dekking/confidence/MAE, opslag + rollback, `/api/model-health`, `/api/model/rollback`, automatische training in de runtime, planner gebruikt geleerd profiel/PV-persistentie/14-daagse baseload-fallback) | `core/home_model.py`, `load_profile.py`, `runtime/engine.py` | `hems-core/src/home_model.rs`, `load_profile.rs`, `hems-ledger/src/home_model.rs`, `runtime.rs`, `api.rs` | 12 tests |
| Backtest en plan-presets (`/api/backtest`: perfect-optimization-benchmark met volledige voorkennis, EV/warmtepomp als vaste last, besparing en import/export; `/api/plan/presets`: kostenminimalisatie, zelfconsumptie en nulmeting met deterministische omvormer-accu-simulatie en goedkoop netladen) | `core/backtest.py`, `api/app.py` | `hems-server/src/backtest.rs`, `api.rs` | 5 tests |
| Taken (modellen + migratie van oude kolommen naar graaf, 49-kaartcatalogus + 5 sjablonen, validatie met Nederlandse fouten, CRUD `/api/tasks`, catalogus/validate/test, `enabled`; context + evaluator met voorwaarden/triggers/acties, randen/dwell/cooldown, aangehouden overrides en planner-intents in status, sporen, meldingen, `/api/tasks/test`-uitleg en takenlus) én toepassing op de runtime: planner-intents in de optimizer-parameters, accu-/warmtepomp-overrides in de planuitvoering, EV-pauze/stroomgrens in de EV-regeling, stekker-vasthouding met `plug_holds.json` en herstel, hardware-events `plug_set_on`/`asset_set_power` via de control-plane, foutregistratie en blokkering na 5 mislukte opdrachten, planner-uit-pad en direct opnieuw toepassen bij overridewijziging | `core/tasks/*`, `runtime/tasks_engine.py`, `runtime/engine.py` (taakblokken), `api/tasks_routes.py` | `hems-core/src/tasks/`, `hems-server/src/tasks_api.rs`, `tasks_engine.rs`, `tasks_runtime.rs`, `ev.rs`, `runtime.rs`, `api.rs`; YAML-import/export (`GET /api/tasks/export.yaml`, `POST /api/tasks/import` met `add`/`replace`/`dry_run`, automatische layout, limieten, Nederlandse fouten en audit) | `core/tasks/yaml_io.py`, `api/tasks_routes.py` | `hems-core/src/tasks/yaml_io.rs`, `tasks_api.rs` | 37 tests |
| v1-API en apparaatregister (`/api/v1/status|devices|control-plane|control-plane/audit|system/diagnostics`; `DeviceRegistry` met rollen, primaire apparaten, `writable` en commando-contracten uit plugin-manifesten — RAEDIAN/Deye expliciet, overige uit capabilities; `/api/devices` in Python-vorm `{devices, registry, adapters}`; status met `mode`/`demo`, `data_health` (metergezondheid), `control_plane`, `tasks`, `active_vehicle`, `ev_assist` en live `battery_manual`) | `core/device_registry.py`, `plugins/contract.py`, `api/v1_models.py`, `api/app.py` | `hems-core/src/device_registry.rs`, `hems-server/src/api.rs`, `state.rs`, `main.rs`, `hems-adapters/src/setup.rs` | 3 tests |
| Accu-doelstelling en LFP-kalibratie (dynamisch doelvenster op vermeden kosten × haalbaarheid, harde SoC-doelparameters, kalibratiedag vast of goedkoopste weekdag uit 28 dagen prijzen, hold-periode en completion-check met `calibration_last`, historisch warmtepompvermogen, korte-termijnwaarschuwingen in het plan, `status.battery_target`) | `runtime/engine.py` | `hems-server/src/battery_target.rs`, `runtime.rs`, `api.rs`, `state.rs` | 6 tests |
| SG-Ready-adapter (vier standen via twee Home Assistant-relais, configureerbare `mode_relays`/`services`, `SG_READY` 1..4 en `SET_ON_OFF` → 2/1, gezondheid/status, pluginmanifest met wizardvelden, preview/complete/edit, standaard warmtepomp-asset en automatische primaire warmtepomp) | `adapters/sg_ready.py`, `plugins/sg_ready/plugin.py` | `hems-adapters/src/plugins/sg_ready.rs`, `setup.rs`, `registry.rs`; `hems-server/src/setup.rs` | 4 tests |
| Generieke Modbus-adapter (configureerbare lees-/schrijfregisters holding/input/coil, SunSpec compact/legacy, datatypen uint16..float64 met schaal/woordvolgorde, poll/herverbind/backoff, stale-detectie, batterij-SET_POWER met begrenzing, PV-CURTAIL, `WriteGuard` met audit, netmeter-MeterReading, manifest/setup-API met JSON-punten en asset_kind battery/pv/grid) | `adapters/modbus.py`, `adapters/write_guard.py`, `plugins/modbus/plugin.py` | `hems-adapters/src/plugins/modbus.rs`, `write_guard.rs`, `modbus.rs`, `setup.rs`, `registry.rs`; `hems-server/src/setup.rs` | 7 tests |
| Zigbee2MQTT-adapter (MQTT via rumqttc/rustls, TLS + `tls_insecure`, state-/availability-/bridge-abonnementen, configureerbare veldnamen en rol plug/switch/meter, `SET_ON_OFF` met publicatie en 5 s bevestiging, live preview, manifest/setup-API, standaard stekkerasset, vooraf invullen bij bewerken) | `plugins/zigbee2mqtt/*` | `hems-adapters/src/plugins/zigbee2mqtt.rs`, `setup.rs`, `registry.rs`; `hems-server/src/setup.rs`; `web/static/app.js` | 8 tests |
| Home Assistant-discovery, universele HA-adapter en Weheat/HA-plugins (REST + WebSocket-registry, URL-kandidaten 8123/80, integratie-/apparaatgroepen, entiteiten met staten en diagnostic-filter, Weheat translation-key/naam-mapping, universele mapping voor stekker/meter/EV/warmtepomp, één HA-verbinding voor meerdere assets met eigen entities/services, `/api/states`-cache, `SET_ON_OFF` via services, Weheat als alleen-lezen primaire warmtepomp, wizard discovery/preview/complete/edit, extra HA-asset toevoegen) | `plugins/ha_bridge/discovery.py`, `plugins/ha_bridge/mapping.py`, `adapters/homeassistant.py`, `plugins/weheat/plugin.py`, `plugins/homeassistant/plugin.py` | `hems-adapters/src/ha_discovery.rs`, `ha_mapping.rs`, `plugins/homeassistant.rs`, `setup.rs`, `registry.rs`; `hems-server/src/setup.rs`, `main.rs` | 18 tests |
| Legacy Home Assistant-migratie en compatibiliteitsplugins (`ha_bridge`/`weheat`/`ha_entity` → `homeassistant`, groeperen op URL/token, `_legacy_ha_entities` voor netmeter/PV/accu/EV/stekker/warmtepomp, services naar assets, globale HA-inloggegevens en `verify_tls`; `ha_bridge`- en `ha_entity`-previews, manifesten, assets en toevoegen via de universele adapter) | `hems/config.py::_migrate_home_assistant` en `_legacy_ha_entities`, `adapters/ha_bridge.py` (ter referentie), `plugins/ha_bridge`, `plugins/ha_entity` | `hems-core/src/config.rs`; `hems-adapters/src/plugins/homeassistant.rs`, `setup.rs`, `registry.rs`; `hems-server/src/setup.rs` | 8 tests |
| EV-SoC via Home Assistant, stekkerdetectie en Deye-besturingsstatus (`status.vehicle_soc`, `status.battery_control`, 30s-SoC-lus, `/api/vehicles/ha-entities`, effectief voertuigprofiel in huisstatus en planner, directe SoC-verversing bij profielwissel, gecachete Deye-status zonder `null`-flikkering) | `runtime/vehicle_soc.py`, `runtime/engine.py::_soc_loop/_ev_state/_battery_control_status`, `api/app.py::vehicle_ha_entities` | `hems-server/src/vehicle_soc.rs`, `runtime.rs`, `api.rs`, `state.rs`, `main.rs`; `hems-adapters/src/house.rs`, `manager.rs`, `base.rs`, `plugins/deye.rs`; `hems-core/src/domain.rs`, `config.rs` | 14 tests |
| EV-sessie-events in het grootboek (start/meter/stop, samenvoegkuil) | `storage/recorder.py::handle_event` | `hems-ledger/src/recorder.rs` | 5 tests |
| Runtime-lussen (dead-man/watchdog, kwartierdispatch, planner-uit, veilige standen bij reload/shutdown, optimizerstatus, prijsverversing 300s, discovery 300s, EV-kostprijs 60s) | `runtime/engine.py`, `deadman.py` | `hems-server/src/runtime.rs`, `state.rs`, `main.rs`; `hems-optimizer/src/engine.rs`; `hems-adapters/src/plugins/simulator.rs` | runtime-e2e + 3 tests |
| Zero-export (policy, per-faseregeling, 3s-lus, live aan/uit, SOC- en contractgrenzen) | `runtime/battery_zero_export.py`, `runtime/engine.py` | `hems-server/src/zero_export.rs`, `runtime.rs` | 3 tests + e2e |
| Planner-guards en planvalidatie (setup/lege assets, accu online/SET_POWER, battery-exportguard, `validate_plan`, `plan/run`) | `runtime/engine.py`, `core/plan_validation.py` | `hems-core/src/plan_validation.rs`, `hems-server/src/runtime.rs`, `api.rs` | 3 tests + e2e |
| Live configuratie (safety-controller/gate/interval en plannerinterval), beveiligingsheaders, volledige `/api/meta`, taakstatus 201 en OCPP-migratie | `runtime/engine.py::update_config`, `api/app.py`, `config.py` | `hems-server/src/runtime.rs`, `state.rs`, `api.rs`, `main.rs`, `tasks_api.rs`; `hems-core/src/config.rs` | 1 test + e2e |
| Diagnostiek en platformdiensten (Deye-registeruitlezing, opstart-/snapshotwaarschuwingen, roterend logbestand, `.env`-lezer, HomeWizard TLS-normalisatie) | `api/app.py`, `runtime/engine.py`, `config.py`, `__main__.py` | `hems-server/src/setup.rs`, `logging.rs`, `runtime.rs`, `state.rs`, `main.rs`; `hems-adapters/src/base.rs`, `manager.rs`, `plugins/deye.rs`; `hems-core/src/config.rs` | 3 tests + e2e |
| Dev-OpenAPI en registry-contractvalidatie (`/api/dev/openapi.json`, SET_POWER-contractcheck) | `api/app.py`, `api/dev.py`, `core/plan_validation.py` | `hems-server/src/dev_api.rs`, `hems-core/src/plan_validation.rs`, `runtime.rs`, `api.rs` | e2e |
| Wizardpreview RAEDIAN/Deye, HA-discovery over TLS en Deye byte-swap (`/api/setup/preview` voor beide plugins, `verify_tls` voor REST- en WebSocket-discovery, byte-swap-correctie bij lezen en schrijven) | `plugins/raedian/plugin.py::preview`, `plugins/deye/plugin.py::preview`, `plugins/ha_bridge/discovery.py`, `plugins/deye/transports.py::ByteSwapTransport` | `hems-adapters/src/plugins/raedian.rs`, `deye.rs`, `ha_discovery.rs`, `plugins/homeassistant.rs`; `hems-server/src/setup.rs` | 6 tests + preview-e2e + wss-e2e |
| Simulator-opruiming en primaire apparaatverwijzingen (`strip_simulated_devices` zodra echte adapters/assets bestaan, demo-only simulator blijft; `ev`-/`battery`-/`heat_pump`-verwijzingen naar bestaande assets) | `hems/config.py::strip_simulated_devices` | `hems-core/src/config.rs` | 6 tests + config/restore-e2e |

Bekende bugs gevonden en fixes: `save_prices`/`save_plan` hielden de
database-mutex vast tijdens `set_setting` (deadlock); regressietest toegevoegd.
De MILP-oplossing draait nu in een blocking task (blokkeert geen HTTP-worker).
In `overview.py` gaf `_bucket_label` het daglabel als maand-dag (`12-31`) in
plaats van de bedoelde Nederlandse dag-maand (`31-12`); de Rust-versie geeft
nu `31-12`.
In `backtest.py` verwees de `except`-tak naar `plan.slots` terwijl `plan` dan
niet bestaat; de Rust-backtest valt bij een optimalisatiefout netjes terug op
de werkelijke kosten (solver `mislukt`) in plaats van een 500.
Bij Zigbee2MQTT zijn deze Python-fouten gefixt: `on_connect` markeerde de
verbinding als verbonden ook bij een geweigerde CONNACK; availability/bridge
`offline` liet de gezondheid op Online staan; "Wijzig setup" vulde de eigen
velden niet vooraf, waardoor opslaan ze terugzette; de reviewstap stelde
altijd "Zigbee2MQTT stekker" voor. Daarnaast paniekt
`rumqttc`'s `TlsConfiguration::default()` bij ontbrekende platformcertificaten;
de adapter bouwt de rustls-configuratie daarom zelf met een
Mozilla-roots-fallback.
Bij Home Assistant/Weheat zijn deze Python-fouten gefixt: de universele
HA-plugin stelde bij een nieuwe warmtepomp `config.heat_pump.asset_id` niet in
(de oude/simulator bleef primair); HA-netmeters kregen standaard 1 fase in
plaats van 3; de universele HA-plugin nam `home_assistant.verify_tls` niet
over; een gewijzigde mapping bij bewerken werd alleen op de enige
asset toegepast (zoals Python), maar bij toevoegen stemt de Rust-versie de
capabilities van een slimme stekker direct op de gekozen mapping af. De
WebSocket-discovery gebruikt time-outs en een rustls-client met
systeemcertificaten en Mozilla-fallback, zodat ontbrekende platformcertificaten
geen panic geven.
Bij de legacy HA-adapters zijn deze Python-problemen aangepakt: het
`ha_bridge`-manifest miste `skip_model` (lege modelstap); legacy-adapters
gedroegen zich in de eerste sessie na toevoegen anders dan na de migratie.
Rust migreert `ha_bridge`/`weheat`/`ha_entity` direct naar de universele
adapter, en de legacy-plugins maken die direct aan. De losse `HABridgeAdapter`
is daarom niet geport; de extra legacy-schrijfacties (accu-`SET_POWER`,
EV-stroom, PV-`CURTAIL`) en HABridge-specifieke warmtepompvelden zijn daarmee
verwijderd. In Python verdwijnen die na de eerstvolgende configuratie-laad of
Herstart ook, omdat de migratie dan naar `HomeAssistantAdapter` omzet.
In de Rust-versie werden bij elke taakopslag alle adapters herbouwd, waardoor
lopende adapterverbindingen en simulatorstanden werden gereset; adapters worden
nu net als in Python alleen herbouwd wanneer adapter- of apparaatdefinities
wijzigen. De Rust-simulator ondersteunt slimme stekkers (`switch_on` en
vermogen), zodat taak-events en stekker-vasthouding in demo echt werken; de
Python-simulator ondersteunde die niet.
In `yaml_io.py` ontbrak `run_without_planner` in `task_to_dict`, waardoor een
taak die zonder planner moest draaien die eigenschap bij exporteren en weer
importeren verloor; de Rust-export neemt het veld nu mee. De YAML-import en
-export gebruiken een eigen parser/serializer (geen nieuwe dependency; de
offline omgeving kan geen YAML-crate ophalen) die het PyYAML-exportformaat en
handgeschreven taak-YAML aankan.
In de Rust-versie gaf `/api/devices` een afwijkende vorm
(`{assets, states, adapters, adapter_health}`) in plaats van de Python-vorm
`{devices, registry, adapters}`; dat is gecorrigeerd en het apparaatregister
(`DeviceRegistry`) is geport. `/api/status` had `mode` hardcoded op `dry_run`
en miste `data_health`, `control_plane` en `tasks`; dat is aangevuld (mode
volgt nu simulation/dry_run/live, net als Python). De plugin-manifesten
bevatten geen expliciete `commands` voor RAEDIAN en Deye; die zijn toegevoegd
zodat de commando-contracten (modi, readback) kloppen.
De Rust-planner ondersteunde de doelparameters voor de MILP al, maar de
runtime-afleiding van het dynamische accudoel en de LFP-kalibratiedag ontbrak;
die is in 0.2.11 geport, inclusief `calibration_last`, hold-controle en
`status.battery_target`.
In de Python-SG-Ready-plugin noemde het manifest de standen `0..3` terwijl de
adapter alleen `1..4` accepteert, en de plugin adverteerde `SET_ON_OFF` terwijl
de adapter die actie weigerde. Het Rust-manifest gebruikt `1..4` en de
Rust-adapter vertaalt `SET_ON_OFF` naar stand 2 (aan) of 1 (uit); de planner
stuurt bovendien geen ongeldige stand 0 meer. De Python legacy-plugin had geen
standaardasset/preview; de Rust-plugin levert een warmtepomp-asset en
wizardvelden.
Bij auto-SoC en voertuigkeuze zijn deze Python-problemen gefixt:
`_ha_credentials` negeerde de universele `homeassistant`-adapter en
`ha_entity`, zodat EV-SoC niet werkte met de moderne HA-koppeling; een
expliciete autokeuze wiste de override maar verversde de SoC niet, waardoor de
waarde van de vorige auto kon blijven staan; en `PUT /api/vehicles` wiste de
stekker-override niet. Rust neemt alle HA-adtypes mee (inclusief tekstuele
`verify_tls`), forceert na een keuze een achtergrondverversing en wist de
override bij beide keuze-endpoints. Daarnaast gebruikte de Rust-planner nog de
vlakke EV-velden en plande hij EV ook in snelle modus of zonder aangesloten,
stuurbare laadpaal; sinds 0.2.17 volgt hij de werkelijke EV-toestand en
dezelfde voorwaarden als Python. De Deye-status (`control_status`) en de
30s-SoC-lus zijn toegevoegd; de statuscache van `battery_control` voorkomt
korte `null`-flikkeringen tijdens een Deye-poll.
Bij de MQTT-export is één Python-fout gevonden en gecorrigeerd: een lege
`discovery_prefix` viel door de gedeelde prefix-validator terug op `kden` in
plaats van `homeassistant`. De overige afwijkingen zaten in de Rust-port: TLS
werd geweigerd, de discovery-identiteit gebruikte `oce_ev_*`/`opencore-*` in
plaats van `kden_ev_*`/`kden-*`, de payload miste `connected`, de statusfallback
en de sessiewaarden en rekende de dag in UTC, `last_publish` bleef `null`, de
statuspoller stopte wanneer MQTT bij de start uitstond, en stoppen/herstarten
kon lang hangen. Deze zijn opgelost; de export gebruikt nu dezelfde node-id's,
client-id's, topics, payload en availability (Last Will/offline) als Python.
Bij de directe-poortbewaking zijn twee Python-beveiligingsproblemen aangepakt:
`x-ingress-path`/`x-hass-source` werden van elke client vertrouwd, waardoor een
directe client de Host-poortcontrole kon omzeilen, en de HTTP-middleware
beschermde `/ws/status` niet, zodat de WebSocket-route via de directe poort
bereikbaar bleef. Rust honoreert ingressheaders niet meer van
niet-supervisor-peers en past de bewaking via de router-laag ook op de
WebSocket toe. Daarnaast ontbrak de bewaking in Rust volledig; die is geport,
inclusief `direct_api` + beheerderstoken, Host-poort 8098, loopback,
supervisor-netwerken `172.30.32/33`, publieke `/api/health` en de juiste
middlewarevolgorde. De HA-App-image zet `HEMS_OPTIONS_FILE=/data/options.json`;
`docker compose` wist die voor standalone. De bestaande fallback naar
`<data>/options.json` blijft werken.
Bij de Docker- en HA-App-packaging was de App alleen voor amd64 gebouwd en
werd `io.hass.arch=amd64` vastgezet. De add-on workflow bouwt nu
`linux/amd64` en `linux/arm64` via QEMU, smoke-test beide architecturen en
`ha-app/config.yaml` adverteert `amd64` en `aarch64`. De vaste
architectuurlabel is verwijderd; de architectuur volgt uit het manifest en de
App-configuratie. Daarnaast is er een aparte workflow voor de standalone
container (`ghcr.io/<owner>/opencore-energy-flow`) met metadata-tags en
dezelfde multi-arch smoke-test.
Een route-audit vond daarnaast twee ontbrekende onderdelen: de volledige
read-only `/api/dev`-router en de expliciete favicon-/manifest-routes. De tien
dev-endpoints zijn geport met dezelfde admin-gate, redactie (inclusief
`apikey` en postcode), periodevalidatie en snapshot-/plan-/grootboeksemantiek;
`/favicon.svg` en `/manifest.webmanifest` komen nu uit `web/static`. Ook zijn
de configuratie- en health-API rechtgetrokken: niet-beheerders krijgen geen
tokens meer via `GET /api/config`, `PUT /api/config` behoudt het ERE-token en
geeft de Python-responsvorm, `/api/health` gebruikt een echte databasecheck,
waarschuwingen, optimizerstatus en runtime-modus, en `/api/mqtt/test` test de
meegestuurde configuratie. `GET /api/status` en `/api/health` nemen sinds deze
ronde adapterwaarschuwingen mee (laatste 25, ontdubbeld). De pariteitsaudit
legde daarnaast nog substantiële runtime-, planner- en API-gaten bloot; die
staan hieronder onder **Nog niet** en zijn niet in deze ronde opgelost.

Ronde 26 trok de runtime-kern gelijk: de dead-man kreeg een eigen
watchdoglus met de juiste timeout/formule en touch-momenten; de planuitvoering
dispatcht eenmalig per kwartier of planwijziging, slaat noodtoestand/dry-run/
planner-uit over en hervat na noodtoestand of DLB. De optimizerstatus vult nu
de Python-velden, planner-uit stuurt echte eindopdrachten (accu, SG-Ready,
curtailment, slimme EV), de veiligheids- en reloadpaden gebruiken veilige
standen, en configuratie-/EV-/voertuigwijzigingen wekken de planner direct.
Verder zijn PV-curtailment (inclusief simulator), accutemperatuurgrenzen en
-waarschuwingen, de Deye-herinnering, lokale zelfconsumptie, prijsverversing
met DB-/synthetische fallback, achtergronddiscovery en 60s-kostenverversing
voor actieve EV-sessies toegevoegd. `POST /api/safety/safe` stuurt nu echte
veilige standen. Daarnaast is een Python-bug gefixt: bij planner-uit werd
altijd SG-Ready gestuurd, ook als de warmtepomp alleen SET_ON_OFF ondersteunt.

Ronde 27 voegde de ontbrekende zero-exportregeling toe: een generieke
P1-gebaseerde correctie met deadband, gain, SOC- en vermogensgrenzen, een
per-faseregeling voor meerdere batterijen en live aan-/uitschakelen via de
configuratie. De planner kreeg de vroege guards (setup/lege assets, accu
online en SET_POWER), de battery-exportguard, planvalidatie en de
"batterij niet in plan"-waarschuwing; `POST /api/plan/run` gebruikt dezelfde
controles. Safety-controller, commandogate, safety-interval en
plannerinterval reageren nu direct op configuratiewijzigingen. Verder zijn
`/api/meta` compleet gemaakt, beveiligingsheaders toegevoegd,
`POST /api/tasks` op 201 gezet en oude OCPP-adapters/assets gemigreerd.
Daarnaast is een Python-bug gefixt: een mislukte zero-exportopdracht liet de
policy zijn laatste vermogen onthouden, waardoor dezelfde opdracht bleef
vastzitten; de Rust-versie reset de policy en probeert het opnieuw.

Ronde 28 vulde de platform- en diagnosegaten: de Deye-registeruitlezing
is als adaptermethode en API-route toegevoegd (onbekende adapters 404,
niet-ondersteunde adapters 400, ongeldig aantal 422, leesfout 502),
opstartfouten en de laatste vijf snapshotwaarschuwingen verschijnen in
status en health, de server schrijft een roterend `logs/hems.log` naast
stderr, `.env` wordt gelezen en oude HomeWizard-configuraties krijgen de
juiste `product_type` en `tls_hostname`. De Deye-registeruitlezing is tegen
de simulator op de foutpaden getest; een fysieke Deye was niet beschikbaar.

Ronde 29 voegde de dev-OpenAPI-specificatie toe op
`/api/dev/openapi.json`, met paden die uit de Axum-router worden afgeleid en
dezelfde admin-gate als de overige dev-endpoints. Daarnaast is de laatste
ontbrekende planvalidatieregel geport: een batterij met commando-contracten
zonder SET_POWER-contract levert nu de bijbehorende waarschuwing op. De
OpenAPI-specificatie is compact (paden en generieke responses, geen volledige
FastAPI-schema's).

**Verwijderd (0.2.5)**: de laaddeclaratie-API (`/api/ev/declaration`), de
CSV-export (`/api/ev/declaration.csv`) en het bijbehorende `DeclarationReport`-
model zijn verwijderd. Declaraties zijn niet nodig; compensatie dient alleen
voor het bijhouden van de laadvergoeding in de UI en het grootboek (kostprijs,
vergoeding per sessie en compensatiecredits), niet voor externe uitvoer.

**Beheerdersauthenticatie (0.1.4)**: `admin_password` uit de HA App-opties is
nu het beheerders-token (andersom: env `HEMS_AUTH_TOKEN` blijft de fallback).
Endpoints `/api/auth/status|login|logout` met sessiecookie `hems_auth`
(HttpOnly, SameSite=Strict), plus Bearer- en `x-hems-token`-headers; alle
niet-GET-aanroepen vereisen beheerder (Python-middleware-parity). HA-opties
(`log_level`, `safe_mode`, `dev_api`, `direct_api`, `admin_password`) worden
bij het starten gelezen; `apply_ha_options` geldt alleen bij de eerste
installatie (config.json is daarna leidend, zoals Python). De
directe-poortbewaking (`direct_api` + supervisor-peerherkenning) is sinds
0.2.19 geïmplementeerd.

## Nog niet (fase 2, resterend)

- **Hardware-adapters**: alle niet-uitgestelde plugins zijn geïmplementeerd:
  HomeWizard P1, simulator, RAEDIAN (Modbus TCP/RTU-over-TCP), Deye (Modbus
  TCP/Solarman V5), SG-Ready (twee relais via Home Assistant), de generieke
  Modbus-adapter, Zigbee2MQTT (MQTT inclusief TLS), Weheat (alleen-lezen
  warmtepomp via HA-discovery), de universele Home Assistant-adapter en de
  legacy-compatibiliteitsplugins `ha_bridge` en `ha_entity` (die direct de
  universele adapter gebruiken). Oude `ha_bridge`/`weheat`/`ha_entity`-configs
  worden bij het laden en bij `PUT /api/config` automatisch gemigreerd zoals in
  Python. De losse `HABridgeAdapter` is niet afzonderlijk geport; de legacy
  schrijfacties voor accu-`SET_POWER`, EV-stroom en PV-`CURTAIL` en de extra
  HABridge-warmtepompvelden zijn daarmee verwijderd (zie CHANGELOG 0.2.16).
  De generieke Modbus-adapter wordt via de setup-API of `config.json` met
  JSON-registerpunten geconfigureerd; de bestaande wizardvelden
  (host/poort/unit) zijn niet toereikend voor registerpunten (de Python
  legacy-plugin had hiervoor evenmin wizardondersteuning). Zigbee2MQTT heeft
  wizardvelden en een live preview; Weheat en Home Assistant hebben
  integratie-discovery via de HA WebSocket-registry, automatische mapping, live
  preview en bewerken. Op verzoek uitgesteld: DSMR P1, Solis, Marstek, Alfen,
  directe seriële RS485-poorten (COM/tty) en Deye-testacties via de API.
- **Volledige REST-API**: de Python-app heeft ruim 100 routes; de Rust-server
  dekt de kernset (health, status, config, prijzen, plan, grootboek,
  apparaten, MQTT, WebSocket), de setup-wizard, discovery/koppelen en
  adapter-/assetbeheer, netwerkscan, control-plane, sturings-API's, sinds
  0.2.10 de v1-endpoints (`/api/v1/...`) en sinds 0.2.20 de tien read-only
  `/api/dev`-endpoints plus de favicon-/manifest-routes. Nog open zijn de
  uitgestelde Deye-testacties; de dev-OpenAPI (`/api/dev/openapi.json`) is
  sinds 0.2.24 aanwezig en de Deye-registeruitlezing sinds 0.2.23. De
  ERE/Joulo-koppeling is sinds 0.2.27-beta.7 geïmplementeerd; de verwijderde
  declaratie-export blijft bewust niet opgenomen. De route voor de EV-SoC-
  koppeling (`/api/vehicles/ha-entities`) is sinds 0.2.17 aanwezig. Home
  Assistant-discovery en het toevoegen van extra HA-assets
  (`/api/setup/homeassistant/{adapter_id}/assets`) zijn sinds 0.2.15
  geïmplementeerd; sinds 0.2.16 zijn ook de legacy HA-plugins en de
  configuratiemigratie aanwezig. De wizard biedt alleen de geïmplementeerde
  plugins aan: HomeWizard P1, simulator, RAEDIAN, Deye, SG-Ready, Modbus (via
  setup-API/`config.json`), Zigbee2MQTT, Weheat, Home Assistant (universeel),
  Home Assistant Bridge (`ha_bridge`) en Home Assistant entiteit (`ha_entity`).
  RAEDIAN en Deye hebben sinds 0.2.25 ook een echte testverbinding in de
  reviewstap van de wizard.
- **EV-aanvullingen**: de SoC/voertuigkoppeling via Home Assistant (inclusief stekkerdetectie en `/api/vehicles/ha-entities`) is sinds 0.2.17 geïmplementeerd. EV-sessie-API's, finalisatie, kostprijs,
  laadvergoeding/compensatie, voertuigprofielbeheer en compensatiecredits zijn
  geïmplementeerd; de externe ERE/Joulo-koppeling is sinds 0.2.27-beta.7
  geïmplementeerd (alleen-lezen positie, energie en marktprijs; er worden
  geen ERE-boekingen uitgevoerd). Declaratie-export blijft bewust niet
  opgenomen (compensatie dient alleen voor bijhouding via de UI).
- **Home Assistant-discovery over TLS**: de `wss://`-route (rustls) is sinds
  0.2.25 end-to-end getest tegen een zelfondertekend certificaat met
  `verify_tls=false`, inclusief discovery, mapping, preview en toevoegen. De
  MQTT-export en Zigbee2MQTT zijn sinds 0.2.14/0.2.18 over TLS getest.
- **Tarievencatalogus**: de leverancierscatalogus is een momentopname
  (gecontroleerd 2027-01-02) van epexprijzen.nl. De all-in prijzen komen live
  via de API; standaardinterval en teruglevercomponent komen uit deze
  snapshot. epexprijzen biedt inmiddels een v2-API met `feed_in` per kwartier;
  die wordt nog niet gebruikt. Bij nieuwe tariefwijzigingen moet de catalogus
  opnieuw worden bijgewerkt.
- **CT-loop, SOC-voorspelling en EV-taak (0.2.27-beta.4)**: in
  `cost_minimization` wordt de lokale CT-loop gebruikt voor slots die lokaal
  in balans zijn, mits `battery.local_self_consumption` aan staat en de
  adapter `self_consumption` ondersteunt (Deye/Solis). De plan-SOC in
  zelfconsumptie is een CT-simulatie en daarmee een inschatting; de werkelijke
  SOC komt uit de accu en de voorspelling wordt per herberekening bijgesteld.
  Voor een realistische inschatting moeten reserve-/max-SOC en laad-/ontlaad-
  limieten in het omvormermenu overeenkomen met de configuratie. De taak
  “accu mag de auto niet ondersteunen” wordt zowel in de optimizer als in de
  runtime afgedwongen (geen CT, huis-only setpoint/hold, geen handmatige
  EV-boost); wordt de accu niet door HEMS bestuurd (Deye `control_enabled`
  uit), dan kan HEMS de CT-loop niet uitschakelen. De fysieke Deye- en
  RAEDIAN-validatie staat nog open; de nieuwe paden zijn met mock-Modbus en
  de simulator getest.
- **Deye na herstart/update (0.2.27-beta.5)**: de Deye-adapter herarmt na het
  lezen van de identiteit Remote Mode en zet de accu op hold (0 W), zoals de
  Python-referentie. Voorheen schakelde de Rust-adapter een achtergebleven
  Remote Mode juist uit, waardoor de Deye na een add-on-update lokaal kon
  blijven regelen en bijvoorbeeld de auto kon laden terwijl het plan 0 W
  voorschreef. Een actieve EV-taak forceert nu ook bij een leeg setpoint een
  expliciete hold; een aanhoudende accu-ontlading tijdens EV-laden geeft een
  waarschuwing.
- **Deye-schrijfweg (0.2.27-beta.6)**: de Deye in de live installatie hangt
  via een Waveshare RS485-naar-Ethernet-gateway op 10.0.10.200:4196. Die
  gateway beantwoordt FC06 niet meer maar FC16 wel; de adapter gebruikt nu
  FC16 met automatische terugval op FC06 en onthoudt de laatst werkende
  functie. Remote Mode, hold, setpoints, watchdog en heartbeat werken daardoor
  weer. In de live omgeving is de Deye tijdelijk via FC16 op hold gezet met
  een verlengde watchdog tot beta.6 is geïnstalleerd.
- **ERE/Joulo-koppeling (0.2.27-beta.7)**: de Joulo-client en ERE-routes
  (`GET /api/ere`, `/api/ere/refresh`, `/api/ere/enabled`,
  `/api/ere/disconnect`, `/api/ere/price`) zijn nu in Rust aanwezig. Het
  ERE-token wordt in `config.json` bewaard, genormaliseerd en nooit via de
  publieke API of logs getoond; `api_token_set` geeft aan of er een token is.
  De prijsfeed gebruikt een eigen User-Agent omdat Cloudflare
  standaard-Python-clients blokkeert. De koppeling is alleen-lezen: positie,
  energie en marktprijs; er worden geen ERE-boekingen uitgevoerd. Lokaal
  end-to-end getest met de echte Joulo-API, inclusief herstart en
  ontkoppelen. `cargo test --workspace --offline`: **353 tests groen**.
- **Deye-verliezen en rendement**: de Deye heeft een “Internal Power”-
  register (0x025F laag, 0x02BF hoog) dat het eigen verbruik van de omvormer
  plus AC/DC-conversieverliezen omvat; de “Power losses”-tegel van Solarman
  is een afgeleide waarde. De huidige Deye-profielen lezen dit register nog
  niet. De planner gebruikt de ingestelde batterij-efficiëntie (standaard
  0,95 round-trip), degradatiekosten (€ 0,02/kWh) en het PV-systeemverlies
  (14%); live rendement leren zou eerst dit register en de Deye-
  energiecategorieën moeten uitlezen en valideren, en pas daarna begrensd in
  de planner mogen worden gebruikt.
- **CT-loop en EV-taak (0.2.27-beta.8)**: de CT-loop wordt toegestaan
  zolang de auto alleen aangesloten is en niet laadt. Zodra de EV-laadstroom
  zichtbaar is, schakelt de runtime de CT-loop uit en zet de accu op een
  huis-only setpoint (of hold). Dat setpoint volgt het gemeten huisverbruik
  exclusief EV (inclusief warmtepomp) en wordt bijgewerkt als de huislast in
  stappen van 100 W verandert. Na het stoppen van de auto geeft HEMS de
  omvormer weer vrij voor de CT-loop. Getest met mock-Deye en mock-RAEDIAN:
  CT aan bij een aangesloten, niet-ladende auto; binnen ~8 s CT uit bij 11 kW
  laden met huis-only setpoint; binnen ~7 s CT terug na stoppen. `cargo test
  --workspace --offline`: **354 tests groen**.
- **Niet-aanstuurbare warmtepomp in het plan**: de Weheat warmtepomp in de
  live installatie is via Home Assistant gekoppeld zonder SetOnOff- of
  SG-Ready-capabiliteit. Daardoor telt hij niet mee in de planberekening;
  de CT-loop en het huis-only setpoint dekken dit verbruik wel zodra de accu
  actief is, maar in hold-kwartieren en in geplande setpoint-kwartieren kan
  de accu-inzet lager uitvallen dan het werkelijke huisverbruik. Dit is een
  bekend aandachtspunt voor de planner.
- **Zelfkalibratie batterijrendement (0.2.27-beta.9)**: de planner gebruikt
  gescheiden laad- en ontlaadrendementen. Een nieuwe kalibratie leert uit de
  laatste 30 dagen batterijmonsters de lineaire laad- en ontlaadhelling, de
  vaste offset, het standby-vermogen en de accu-interne round-trip uit
  schone volledige SOC-cycli. De kalibratie draait ~20 s na de start en
  daarna dagelijks; bij voldoende data worden `battery.charge_efficiency` en
  `battery.discharge_efficiency` bijgewerkt en herberekent de planner. De
  oude gecombineerde `battery.efficiency` wordt als product afgeleid en
  blijft voor compatibiliteit bestaan; in de UI zijn er twee aparte velden,
  een schakelaar voor automatisch kalibreren, een statusregel en de knop
  "Nu kalibreren". De vaste offset en standby worden apart geleerd en in de
  diagnostics getoond, niet in de rendementen verwerkt (ze zitten al in de
  baseload). Op de bestaande 14-daagse dataset leerde de eerste run: laad
  0,9245 / ontlaad 0,9149 (round-trip 0,8458), accu-intern 0,9312 over drie
  schone dagcycli, hellingen 0,958/0,9481, offsets −4,3/−61,0 W, standby
  100 W. Alleen PV-vrije monsters (minimaal 150 per richting, R² ≥ 0,90) en
  gatvrije volledige cycli tellen mee; bij onvoldoende data of waarden
  buiten de grenzen blijft de bestaande configuratie staan. `cargo test
  --workspace --offline`: **358 tests groen**.
- **Kalibratie is Deye-specifiek**: de module gebruikt de Deye-velden
  `battery_power`, `output_power` en `pv1/pv2` uit `extra_json`. Andere
  batterijadapters zonder AC-vermogen en PV-informatie in hun samples krijgen
  de status "onvoldoende data" en houden hun bestaande rendementen.

- **Laadsessies: ERE*-schatting en oude winst (0.2.27-beta.10)**: de
  ERE*-kolom gebruikt niet langer de jaarprognose (`total_expected_eur`),
  maar de marktprijs per ERE en het aantal kWh per ERE: 2026 ≈ 3,005
  (gerealiseerd) en 2027 ≈ 2,756 (0,5507 × 183 × 3,6 / 1000 = 0,3628
  ERE/kWh), minus de effectieve Joulo-fee (10%). De actieve 2027-sessie van
  23,872 kWh komt daarmee op 8,66 ERE × € 0,2435 × 90% = € 1,90 netto
  (bruto € 2,11; ≈ 8,0 ct/kWh netto); voor 2026-sessies is dat ≈ 7,3 ct/kWh
  netto. De ERE-prijs (2026) is indicatief en de 2027-factor kan nog worden
  bijgesteld.
  De sessietabel toont nu `Winst excl. ERE*` en `Totaal incl. ERE*`, en de
  detailweergave, totalenregel en dashboard gebruiken dezelfde definities.
  Oude sessies met een ontbrekende of verouderde `profit_eur` (0) worden
  bij het inlezen gecorrigeerd naar vergoeding − kostprijs; de opgeslagen
  kostprijs en vergoeding blijven ongewijzigd. `cargo test --workspace
  --offline`: **359 tests groen**.
- **Batterij-aandeel actieve sessie (achtergrond)**: de kostentoerekening van
  de sessie van 1 januari bevat 15,97 kWh batterij-aandeel. Dat komt uit het
  venster 12:12–13:52 lokaal, waarin de Deye nog met de oude FC06-time-outs
  kampte (vóór beta.6). De taak "geen accu naar auto" stond actief, maar de
  schrijfopdrachten kwamen niet aan; na beta.6 bleef de accu op hold (0 W).
  De toerekening volgt de fysiek geleverde energie en is daarmee consistent;
  dit is historisch en geen rekenfout.

- **Accu-energie in EV-kosten (0.2.27-beta.11)**: de EV-kostprijs gebruikt de
  gemiddelde inkoopprijs van de accu-inhoud uit het grootboek en deelt die
  door het laad- en ontlaadrendement (`battery.charge_efficiency` ×
  `battery.discharge_efficiency`, met terugval op `battery.efficiency`). De
  accu-inkoop blijft onder de marktwaarde, maar de winst wordt realistischer.
  Op de actieve sessie: gemiddelde inkoop € 0,1916/kWh, round-trip 0,8588,
  geleverd € 0,2231/kWh; accukosten € 3,56 en winst excl. ERE* ca. € 3,06.
  De ERE*-schatting (€ 1,90) en de E-Flux-vergoeding blijven ongewijzigd.
  Oude afgeronde sessies met batterij-energie krijgen in het detail een
  herberekenmelding; de nieuwe formule geldt voor de actieve en nieuwe
  sessies. De berekeningen zijn datagedreven: rendementen uit de configuratie,
  inkoopprijzen en toerekeningen uit het eigen grootboek, en ERE-factor,
  marktprijs en fee uit de eigen Joulo-respons. `cargo test --workspace
  --offline`: **361 tests groen**.

- **Runtime, planner en beveiliging (open na ronde 31)** - nog bevestigd open:
  - de OpenAPI-specificatie is compact: paden, methoden en generieke responses,
    maar niet de volledige FastAPI-schema's en queryparameters;
  - de uitgestelde Deye-testacties ontbreken nog; de Deye-registeruitlezing is
    niet tegen een fysieke Deye getest;
  - de per-fase zero-export is unit-getest op meterfasen en policy, maar niet
    end-to-end met meerdere fysieke batterijen op verschillende fasen;
  - de wizardpreview van RAEDIAN en Deye is getest tegen mock-Modbus en via de
    API; de fysieke hardwaretest van beide adapters staat nog open.

## Build, versies en releases

- **Versiebron:** de app-versie in `/api/health`, `/api/meta` en MQTT-discovery
  komt uit `HEMS_BUILD_VERSION` (de Docker-build-arg `APP_VERSION`, gevuld uit
  `ha-app/config.yaml`); lokaal valt dit terug op `CARGO_PKG_VERSION`. Daardoor
  kan een beta-versie stijgen zonder `Cargo.toml`/`Cargo.lock` te wijzigen en
  blijft de dependency-cache geldig.
- **Beta-kanaal:** de `beta`-branch is een aparte add-onrepository-URL
  (`https://github.com/boronz/OpenCore-Energy-Flow#beta`) met een eigen
  `repository.yaml`-naam en versies als `0.2.27-beta.1`. De workflow
  `addon-image-beta.yml` bouwt alleen `linux/amd64` (~5–10 min met warme cache)
  en smoke-test die. De stabiele add-on blijft op `main`.
- **Stabiele releases:** een versiewijziging op `main` bouwt alleen `amd64`;
  een tag `vX.Y.Z` bouwt `linux/amd64` én `linux/arm64` (multi-arch). De
  standalone container (`container.yml`) draait alleen nog bij tags of
  handmatig.

## Compatibel gebleven

- `config.json`: dezelfde velden, dezelfde migraties (oude strategieën,
  ERE→compensation, legacy-contractaliassen, BOM-lezen en sinds 0.2.16 de
  HA-migratie van `ha_bridge`/`weheat`/`ha_entity` naar `homeassistant`).
  Sinds 0.2.26 worden simulator-adapter en -assets opgeruimd zodra er echte
  adapters of assets zijn; een configuratie die alleen uit de simulator bestaat
  blijft als demo intact. Primaire verwijzingen (`ev.asset_id`,
  `battery.asset_id`/`asset_ids`, `heat_pump.asset_id`) worden daarbij naar
  bestaande assets gerepareerd.
- `hems.db`: identiek SQLite-schema, inclusief legacy-migraties
  (`ere_eur` → `compensation_eur`, `ere_credits` → `compensation_credits`).
- MQTT: dezelfde topic-prefix (standaard `kden/...`), discovery-prefix,
  node-/unique-id's (`kden_ev_*`), client-id's, payloadvelden en availability
  (Last Will/offline); bestaande Python-HA-discovery blijft werken. Een
  bestaande config met expliciet `topic_prefix: "opencore"` houdt die prefix;
  nieuwe configuraties gebruiken `kden`.
- `/api/status`: dezelfde velden, inclusief `vehicle_soc`, `battery_control` en
  het effectieve `active_vehicle` (sinds 0.2.17).
- Webinterface: meegeleverd en static geserveerd; werkt onder HA Ingress
  (relatieve paden). Sinds 0.2.14 vult "Wijzig setup" de
  Zigbee2MQTT-velden vooraf in.
- App-opties: `log_level`, `safe_mode`, `admin_password`, `dev_api`,
  `direct_api` uit `/data/options.json`; de HA-App-image zet
  `HEMS_OPTIONS_FILE`, standalone valt terug op `<data>/options.json`. De
  directe-poortbewaking is sinds 0.2.19 actief in HA-App-modus.
