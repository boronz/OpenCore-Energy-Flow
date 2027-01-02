DO NOT USE
# OpenCore Energy Flow

**Modulair Nederlands Home Energy Management System — herschreven in Rust.**

Dit project is een Rust-herschrijving van [KD Energy Control](https://github.com/boronz/KD-Energy-Control)
(MIT). De kernel — tariefengine, MPC-planner, veiligheidslus, grootboek en
configuratie — is 1-op-1 geport en getest met gedragstests die oorspronkelijk
door de Python-suite werden gedekt. De doelfunctie van de planner is een
lineair MILP op HiGHS (via `good_lp`), met dezelfde deterministische
heuristische fallback.

> **Status:** kern compleet en getest; hardware-adapters (P1-meter, Deye,
> Solis, Marstek, RAEDIAN/Alfen, Zigbee2MQTT, …), de volledige REST-API,
> taken-engine, forecastlaag en EV-declaratie-export volgen in fase 2. Zie
> [STATUS.md](STATUS.md).

## Waarom Rust?

| | Python-versie | Rust-versie |
| --- | --- | --- |
| Runtime-geheugen | ~150–300 MB (FastAPI + numpy) | ~10–30 MB |
| Starttijd | seconds (uv/Python-boot) | milliseconden |
| Solver | CVXPY + HiGHS (Python-laag) | HiGHS rechtstreeks |
| Deployment | Python-image + venv | één statische binary |

De JSON-API, `config.json`, het SQLite-grootboek en de MQTT-topics zijn
compatibel met de Python-versie: bestaande `data/`-mappen en Home
Assistant-discovery werken onveranderd verder.

## Snel starten met Docker

```shell
git clone https://github.com/boronz/OpenCore-Energy-Flow.git
cd OpenCore-Energy-Flow
docker compose up -d --build
```

Open http://localhost:8099. De app start zonder apparaten: doorloop eerst
de prijsbron-wizard in de webinterface.

```shell
docker compose logs -f opencore
docker compose down
```

Gegevens staan in `./data` (`config.json`, `hems.db`, `logs/`, `exports/`).

De GitHub-workflows publiceren images naar GHCR:

- `ghcr.io/boronz/opencore-energy-flow-addon` voor de Home Assistant App. Een
  release-tag `vX.Y.Z` bouwt en smoke-test `linux/amd64` én `linux/arm64`;
  een push naar `main` met een nieuwe App-versie bouwt alleen `amd64` (snel);
  een push zonder versiewijziging slaat de build over.
- `ghcr.io/boronz/opencore-energy-flow` voor standalone gebruik; die workflow
  draait alleen bij een release-tag of handmatig (multi-arch).
- De `beta`-branch bouwt alleen `linux/amd64` voor snelle testbuilds.

De image is tevens de Home Assistant App-image en zet daarom
`HEMS_OPTIONS_FILE=/data/options.json`; daarmee is de directe-poortbewaking
actief. `docker compose` maakt die variabele leeg voor standalone gebruik. Bij
een eigen `docker run` geef je `-e HEMS_OPTIONS_FILE=` mee.

## Lokaal bouwen (Windows/Linux/macOS)

Vereist: Rust 1.101+ (MSVC op Windows), cmake, clang/libclang (voor de
HiGHS-bindings) en een C++-compiler.

```shell
cargo build --release -p hems-server
# of, met de webinterface uit dezelfde map:
HEMS_DATA_DIR=./data HEMS_WEB_DIR=./web ./target/release/opencore-energy-flow
```

Tests:

```shell
cargo test --workspace
```

## Home Assistant App

1. Open Home Assistant → **Instellingen → Add-ons → Add-on Store**.
2. **⋮ → Repositories** → voeg toe: `https://github.com/boronz/OpenCore-Energy-Flow`.
3. Zoek **OpenCore Energy Flow** → **Installeren** → starten → open via
   het zijpaneel (Ingress).

De App-leest `config.json` en `options.json` uit `/data`, precies zoals de
Python-app. App-opties (`log_level`, `safe_mode`, `admin_password`,
`dev_api`, `direct_api`) werken ongewijzigd. De directe poort (`8098`) is
standaard geblokkeerd; alleen HA-ingress, loopback en de supervisor-netwerken
mogen erlangs, tenzij `direct_api` aan staat én een beheerderstoken is
ingesteld.

Grote bestanden, zoals een volledige back-up van meer dan 16 MB, worden via
ingress gestreamd (`ingress_stream: true` in `config.yaml`). Zonder die optie
beperkt de Home Assistant Supervisor de upload tot 16 MiB en krijg je HTTP 413.
Een volledige back-up (zip) mag tot 1 GiB zijn; de uitgepakte database daarin
tot 8 GiB. Uploads, uitpakken en het maken/downloaden van een back-up worden
gestreamd, zodat een grote database niet volledig in het geheugen komt.

### Beta-kanaal (snelle testbuilds)

De `beta`-branch is een apart add-onkanaal naast de stabiele add-on. Voeg in
Home Assistant naast de bestaande repository ook deze URL toe:

`https://github.com/boronz/OpenCore-Energy-Flow#beta`

De Supervisor gebruikt dan de `beta`-branch; de beta-add-on verschijnt als
aparte add-on (met eigen `/data`) en kan naast de stabiele add-on draaien. De
beta-versie staat in `ha-app/config.yaml` (bijvoorbeeld `0.2.27-beta.1`); een
push naar `beta` bouwt alleen amd64 en publiceert
`ghcr.io/boronz/opencore-energy-flow-addon:<beta-versie>`.

Releaseflow:

1. Ontwikkel en test op `main` (lokale tests).
2. Merge naar `beta`, verhoog de beta-versie in `ha-app/config.yaml` en beide
   CHANGELOG-bestanden; push naar `beta`. Na enkele minuten kan de beta-add-on
   in HA worden bijgewerkt.
3. Na goedkeuring: verhoog op `main` de stabiele versie in `ha-app/config.yaml`,
   `Cargo.toml` (en `Cargo.lock`) en de changelog; maak een tag `vX.Y.Z` en push
   die. De release-workflow bouwt dan beide architecturen.

De app-versie in de API (`/api/health`, `/api/meta`) komt uit de build-arg
`APP_VERSION` via `HEMS_BUILD_VERSION`; lokaal valt hij terug op de
Cargo-versie. Daardoor hoeven `Cargo.toml`/`Cargo.lock` voor een beta-versie
niet te wijzigen en blijft de dependency-cache geldig.

## Architectuur

```
crates/
  hems-core/       domein, tijd (UTC-roosters, DST), configuratie + migraties,
                   tariefengine (EPEX, belasting, terugleververgoeding), beveiligingscurves
  hems-optimizer/  MPC-planner: MILP (HiGHS), deterministische heuristiek,
                   strategieprofielen, batterijbeleid
  hems-ledger/     SQLite-grootboek: intervallen, toerekening, EV-sessies,
                   plannen, audit (schema identiek aan Python)
  hems-safety/     1s Dynamic Load Balancing, noodafschakeling + gefaseerd
                   herstel, commando-poort, dead-man's switch
  hems-server/     runtime-lussen, REST/WebSocket-API, MQTT-export met
                   HA-discovery, compacte simulatie-adapter, webserver
web/               bestaande webinterface (onveranderd, static geserveerd)
ha-app/            Home Assistant App-packaging
```

### Gedragsgelijkheid

- **Tarieven:** 2026/2027-belastingtabellen, 21% btw, terugleververgoeding
  minus terugleverkosten met terugleverondergrens 50% (salderingsregeling
  afgeschaft per 1 januari 2027), uurcontracten door middeling.
  Geverifieerd door `crates/hems-core/tests/pricing_parity.rs`
  (geport van `tests/test_pricing.py`).
- **Planner:** dezelfde MILP-formulering (accu-SoC, EV-minimumstroom en
  -deadline, warmtepomp-RC-model, per-fase zekering, tie-break), dezelfde
  heuristische fallback met zekeringbewaking. Geverifieerd door
  `crates/hems-optimizer/tests/optimizer_parity.rs`.
- **Veiligheid:** DLB-dode band, noodafschakeling op fuse+2 A, gefaseerd
  herstel met back-off, verouderde-CT-bewaking. Geverifieerd door
  `crates/hems-safety/tests/safety_parity.rs`.
- **Grootboek:** identiek SQLite-schema, inclusief migraties uit oudere
  versies (`ere_eur` → `compensation_eur` etc.). Bestaande `hems.db` is
  leesbaar.

## API (geporteerde set)

```
GET  /api/health            GET  /api/status
GET  /api/config            PUT  /api/config
GET  /api/prices            GET  /api/plan
POST /api/plan/run          GET  /api/ledger/summary
GET  /api/ledger/day        GET  /api/ledger/intervals
GET  /api/devices           GET  /api/meta
GET  /api/mqtt/status       POST /api/mqtt/test
POST /api/safety/safe       WS   /ws/status
```

Met `HEMS_AUTH_TOKEN` zijn schrijfacties (PUT/POST) alleen voor de
beheerder (Bearer-token of `X-Auth-Token`).

Daarnaast is er de read-only ontwikkel-API onder `/api/dev/...` (tien
inspectie-endpoints). Die staat alleen aan met `dev_api` (of
`HEMS_DEV_API=1`) en een beheerderstoken; de OpenAPI-specificatie
(`/api/dev/openapi.json`) volgt in een latere ronde.

## Licentie

MIT — zie [LICENSE](LICENSE).
