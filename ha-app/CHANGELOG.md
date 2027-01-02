# Changelog — OpenCore Energy Flow

Alle noemenswaardige wijzigingen aan de Home Assistant App **OpenCore Energy
Flow**. Opzet volgens [Keep a Changelog](https://keepachangelog.com/nl/1.1.0/)
en semantische versienummering.

Home Assistant toont dit bestand in het tabblad **Changelog** van de App en bij
een update. De versiekoppen (`## 0.2.27-beta.11`) komen exact overeen met `version` in
[`ha-app/config.yaml`](ha-app/config.yaml). Ditzelfde bestand staat in
[`ha-app/CHANGELOG.md`](ha-app/CHANGELOG.md); houd beide kopieën identiek (de
CI controleert dat).

## 0.2.27-beta.11

_2 januari 2027_

### Opgelost

- **Accu-energie in de EV-kostprijs** — de sessiekosten gebruikten al de
  gemiddelde inkoopprijs van de accu-inhoud in plaats van de marktprijs, maar
  rekenden nog geen omzettingsverliezen mee. De accukosten worden nu gedeeld
  door het laad- en ontlaadrendement. Die rendementen komen uit
  `battery.charge_efficiency` en `battery.discharge_efficiency`; ontbreken die,
  dan valt de berekening terug op `battery.efficiency`. Een accu-inkoop van
  € 0,15/kWh wordt bij de huidige kalibratie (laad 0,9312 × ontlaad 0,9222 =
  round-trip 0,8588) ongeveer € 0,1747/kWh geleverd. De accu-inkoop blijft dus
  voordeliger dan de marktwaarde, maar de winst wordt realistischer.
- **Sessiedetail** — de kostenspecificatie toont nu de gebruikte accu-kWh, de
  gemiddelde inkoopprijs, het laad- en ontlaadrendement en de resulterende
  accukosten. Bij de controle op de live data: gemiddelde accu-inkoop
  € 0,1916/kWh, round-trip 0,8588, geleverd € 0,2231/kWh; de accukosten gingen
  van € 3,06 naar € 3,56 en de winst excl. ERE* van ca. € 3,54 naar ca. € 3,06.
  De ERE*-schatting (€ 1,90) en de E-Flux-vergoeding blijven ongewijzigd;
  totaal incl. ERE* wordt ca. € 4,96 (≈ 20,8 ct/kWh).
- **Oude sessies** — de nieuwe formule geldt voor de lopende en nieuwe
  sessies. Bestaande afgeronde sessies met batterij-energie krijgen in het
  sessiedetail de melding dat ze nog met de oude accukostprijs zijn berekend;
  met "Kosten en vergoeding herberekenen" wordt de nieuwe formule toegepast.
- **Datagedreven, niet installatiespecifiek** — de berekeningen gebruiken de
  rendementen uit de configuratie, de inkoopprijzen en toerekeningen uit het
  eigen grootboek en de ERE-factor, marktprijs en fee uit de eigen
  Joulo-respons. Er zijn geen vaste prijzen, rendementen of ERE-percentages
  van deze installatie ingebouwd.

### Getest

- `cargo test --workspace --offline`: **361 tests groen** (was 359), met
  nieuwe tests voor laad-/ontlaadrendement, de legacy-round-tripterugval en
  een geschaalde sessie.
- ERE-schatting gecontroleerd met de eigen data en met andere jaren, prijzen
  en fees; de jaarprognose heeft geen invloed.
- Lokale controle op een kopie van de live database: de actieve sessie kreeg
  het nieuwe accu-detail met 15,96784 kWh × € 0,191615/kWh ÷ 0,8588 =
  € 3,56 accukosten.

## 0.2.27-beta.10

_2 januari 2027_

### Opgelost

- **ERE*-schatting per laadsessie** — de ERE*-kolom deelde de jaarlijkse
  ERE-prognose (`total_expected_eur`, € 348,49) door de historische kWh.
  Daardoor leek een sessie van 23,9 kWh € 4,50 aan ERE op te leveren. De
  schatting gebruikt nu de marktprijs per ERE en het aantal kWh per ERE uit
  de officiële NEa-formule: 2026 ≈ 3,005 kWh/ERE (≈ 0,3327 ERE/kWh) en 2027
  ≈ 2,756 kWh/ERE (≈ 0,3628 ERE/kWh bij een hernieuwbaar aandeel van 0,5507),
  minus de effectieve Joulo-fee (10%). Voor de actieve 2027-sessie van
  23,872 kWh: 8,66 ERE × € 0,2435 × 90% = **€ 1,90 netto** (bruto € 2,11;
  ≈ 8,0 ct/kWh netto). Voor 2026-sessies geldt ≈ 3,005 kWh/ERE (≈ 7,3 ct/kWh
  netto). De gebruikte ERE-prijs is de marktprijs van 2026 en indicatief; ERE
  wordt jaarlijks verrekend en de 2027-factor kan nog worden bijgesteld.
- **Duidelijker onderscheid tussen winst en ERE*** — de sessietabel toont
  **Winst excl. ERE*** (E-Flux − kosten) en **Totaal incl. ERE*** (winst +
  ERE* netto). De sessiedetailpagina, de totalenregel en het dashboard
  gebruiken dezelfde definities; de dashboardkaart heet nu "Winst
  laadsessies excl. ERE*" en "Opbrengst laden incl. ERE*". Het overzicht
  laadt de ERE-gegevens nu ook zonder eerst de EV-pagina te openen. De
  ERE-paneeltekst onderscheidt de jaarprognose van de sessieschatting.
- **Oude laadsessies met € 0,00 winst** — tientallen historische sessies
  hadden in de database een ontbrekende of verouderde `profit_eur` (0),
  terwijl de E-Flux-vergoeding hoger was dan de kostprijs. Bij het inlezen
  wordt de winst nu herberekend als vergoeding − kostprijs en netto als het
  restant na vergoeding. De opgeslagen kostprijs en vergoeding blijven
  ongewijzigd. Zo tonen tabel, totalen en dashboard dezelfde winst.

### Getest

- `cargo test --workspace --offline`: **359 tests groen** (was 358), met een
  nieuwe test voor het normaliseren van oude sessiewinst.
- ERE-berekening gecontroleerd met de live Joulo-data: 2026 = 3,005 kWh/ERE
  (gerealiseerd), 2027 = 2,756 kWh/ERE (0,5507 × 183 × 3,6 / 1000);
  marktprijs € 0,2435/ERE; 10% fee; actieve 2027-sessie 23,872 kWh →
  € 1,90 netto. De jaarprognose heeft geen invloed meer op ERE*.
- JS-syntaxcontrole (`node --check`) groen.

## 0.2.27-beta.9

_2 januari 2027_

### Nieuw

- **Zelfkalibratie van laad- en ontlaadrendement** — de planner gebruikt nu
  gescheiden laad- en ontlaadrendementen. Een nieuwe kalibratie leest de
  laatste 30 dagen batterijmonsters (Deye: DC-accuvermogen, AC-vermogen,
  PV-vermogen en SOC) en leert:
  - de lineaire laadhelling (DC per AC) en ontlaadhelling (AC per DC), elk
    met een vaste offset;
  - het vaste standby-vermogen van de omvormer;
  - de accu-interne round-trip uit schone, gatvrije volledige SOC-cycli
    (SOC begin = SOC eind).
  Daaruit volgen `battery.charge_efficiency` en
  `battery.discharge_efficiency`. De oude gecombineerde
  `battery.efficiency` wordt als product afgeleid en blijft alleen voor
  backwards-compatibiliteit bestaan.
- **Automatisch toepassen** — de kalibratie draait ongeveer 20 seconden na de
  start en daarna dagelijks. Bij voldoende data worden de twee
  rendementsvelden in de configuratie bijgewerkt en herberekent de planner
  direct. Een oudere configuratie met alleen `battery.efficiency` wordt bij
  het laden verdeeld als `sqrt(efficiency)` over laden en ontladen.
- **UI** — het enkele veld "Rendement (0–1)" is vervangen door
  **Laadrendement (0–1)** en **Ontlaadrendement (0–1)**. Daarnaast zijn er een
  schakelaar "Laad- en ontlaadrendement dagelijks automatisch kalibreren",
  een statusregel en de knop **Nu kalibreren**.
- **Status en diagnostics** — `GET /api/battery/efficiency` toont de huidige
  waarden en de laatste kalibratie; `POST /api/battery/efficiency/calibrate`
  voert de kalibratie direct uit. `/api/system/diagnostics` bevat
  `battery_efficiency_calibration`. Het statusbestand
  `battery_efficiency_calibration.json` legt hellingen, offsets, R²,
  monsteraantallen, standby, interne round-trip met de gebruikte cycli en de
  geleerde en vorige waarden vast.

### Veiligheidsgrenzen

- Alleen PV-vrije monsters (PV ≤ 20 W) tellen mee voor de conversiehellingen;
  minimaal 150 punten per richting en R² ≥ 0,90. Een robuuste regressie
  verwijdert uitschieters (meer dan 4 MAD van de mediaan).
- Minimaal 7 dagen data. Voor de accu-interne round-trip zijn schone,
  gatvrije (geen onderbreking > 5 minuten) volledige cycli nodig met
  voldoende DC-energie; eerst dagcycli, anders 2- of 3-daagse vensters.
- Hellingen 0,80–1,00; interne round-trip 0,70–1,00; afgeleide rendementen
  0,70–0,99. Bij onvoldoende data of een waarde buiten de grenzen wordt niets
  aangepast en noemt de status de reden.
- De vaste offset en standby worden geleerd en getoond, maar niet in de
  rendementen verwerkt: die zitten al in de gemeten baseload (de P1-meter
  ziet de omvormer als verbruiker). Zo wordt de ~100 W standby niet dubbel
  geteld.

### Getest

- `cargo test --workspace --offline`: **358 tests groen** (was 354), met
  nieuwe tests voor configmigratie, robuuste lineaire fitting en
  volledige-cyclusdetectie.
- Lokale end-to-end test met 19.802 historische batterijmonsters (14 dagen) in
  een tijdelijke database: de automatische run na 20 seconden leerde
  laadhelling 0,958, ontlaadhelling 0,9481, offsets −4,3 W / −61,0 W,
  standby 100 W en accu-interne round-trip 0,9312 over drie schone
  dagcycli. Toegepast als **laad 0,9245 / ontlaad 0,9149** (round-trip
  0,8458); de tweede, handmatige run meldde "unchanged". Configuratie,
  `/api/battery/efficiency` en de diagnostics waren bijgewerkt.
- De kalibratie gebruikt de nieuwste schone volledige cycli. Eerdere
  schattingen over de hele periode (inclusief oudere, minder efficiënte
  cycli en meetgaten) gaven een lagere round-trip; de mechanic leert de
  actuele waarde en houdt de gebruikte data en vensters in de status vast.

## 0.2.27-beta.8

_2 januari 2027_

### Opgelost

- **De accu ontlaadde na het stoppen van de auto via setpoint in plaats van
  de interne CT-loop** — de optimizer koos voor het lopende kwartier bewust
  `hold` (prijsoptimalisatie) en wilde vanaf het volgende kwartier ontladen.
  Maar de taak "geen accu naar auto" bleef actief zolang de auto **aangesloten**
  was, ook wanneer er geen laadstroom liep. Daardoor was de CT-loop
  geblokkeerd en stuurde de runtime een huis-only setpoint in plaats van de
  lokale CT-regeling. De CT-loop wordt nu alleen nog geblokkeerd wanneer de
  auto **daadwerkelijk laadt**.
- **Automatisch omschakelen bij EV-laden** — zodra de EV-laadstroom zichtbaar
  wordt, schakelt de runtime de CT-loop direct uit en zet de accu op een
  huis-only setpoint (of hold als er geen huisvraag is), zodat de accu de auto
  niet voedt. Zodra de auto stopt met laden, geeft HEMS de omvormer weer vrij
  voor de CT-loop in CT-geschikte kwartieren.
- **Huis-only setpoint volgt het werkelijke huisverbruik** — het setpoint
  tijdens EV-laden wordt gebaseerd op het gemeten huisverbruik exclusief EV
  (inclusief warmtepomp) in plaats van op het lagere geplande CT-vermogen.
  De runtime dispatcht opnieuw wanneer de huislast tijdens het laden in
  stappen van 100 W verandert. Daardoor leidt een tijdelijke metervertraging
  (EV eerder zichtbaar dan de netmeter) niet meer tot een blijvende hold van
  0 W; het setpoint wordt vanzelf bijgesteld.

### Getest

- `cargo test --workspace --offline`: **354 tests groen** (was 353), met
  aangepaste en nieuwe tests voor de CT-loop met een aangesloten, niet-ladende
  auto en voor een auto die daadwerkelijk laadt.
- Mock-e2e met Deye (Modbus) en RAEDIAN: taak "geen accu naar auto" actief en
  auto aangesloten maar niet ladend → het plan bevat CT-slots,
  `battery_control.remote_active = false` en de Deye krijgt "Remote Mode uit;
  lokale regeling hervat". Auto gaat 11 kW laden → binnen ~8 s schakelt de
  runtime naar hold en daarna naar een huis-only setpoint van 900 W
  (`remote_active = true`, reden "alleen huis"). Auto stopt → binnen ~7 s
  staat de CT-loop weer aan (`remote_active = false`). In de mock trad de
  metervertraging op: het eerste huis-only setpoint was 0 W (hold) en werd
  na bijwerken van de huislast automatisch 900 W.

## 0.2.27-beta.7

_2 januari 2027_

### Opgelost

- **Joulo/ERE-koppeling werkte niet in de Rust-app** — de webinterface had de
  ERE-wizard al, maar de Rust-server had geen `/api/ere*`-routes en geen
  Joulo-client. `GET /api/ere` leverde daardoor de SPA (`index.html`) en de
  POST-routes gaven 405 of een gesloten verbinding. Bovendien stond
  `ere.api_token` op `#[serde(skip)]`, waardoor het token niet in
  `config.json` werd bewaard en `api_token_set` altijd `false` bleef. Het
  toevoegen van een API-key leek daardoor te mislukken, ook al was de key
  geldig.
- **ERE-backend toegevoegd** — de Joulo-client leest `/ere-position` (met
  boekjaar) en `/energy`, en de publieke prijsfeed levert `current.mid_eur`.
  De routes `GET /api/ere`, `POST /api/ere/refresh`,
  `POST /api/ere/enabled`, `POST /api/ere/disconnect` en
  `GET /api/ere/price` volgen de Python-API, inclusief cache,
  `enabled`/`configured`/`provider`-payload, `active`-schakelaar en
  foutafhandeling (502 bij een Joulo-fout).
- **Tokenopslag en afscherming** — het ERE-token wordt in `config.json`
  bewaard en bij laden genormaliseerd (spaties en een optionele
  `Bearer `-prefix worden gestript). De publieke API toont alleen
  `api_token_set` en geeft het token nooit terug; ook de serverlogs bevatten
  het token niet. Een leeg token in `PUT /api/config` behoudt het bestaande
  token (zoals de UI dat verstuurt); ontkoppelen wist het token en zet
  `active` uit.
- **Prijsfeed met eigen User-Agent** — `joulo.nl/api/ere-price` blokkeert
  sommige standaard User-Agents (zoals Python-urllib) via Cloudflare. De
  HEMS stuurt daarom een eigen User-Agent mee; de feed levert dan de
  marktprijs.
- **ERE-wizard in de UI** — de statusladers controleerden een niet-bestaand
  veld `ere.enabled`; ze gebruiken nu `ere.active`. Na "Opslaan" test de
  wizard de koppeling direct en toont de status.

### Live vastgesteld en getest

- De Joulo-API met de opgegeven token: `GET /ere-position?year=2027` en
  `GET /energy` leverden geldige JSON; de prijsfeed werkte met de eigen
  User-Agent (en werd met Python-urllib geblokkeerd).
- Lokale end-to-end test tegen de gebouwde server: token opslaan met
  `Bearer `-prefix, ERE-positie/energie/prijs ophalen, verversen,
  tijdelijk uitzetten en inschakelen, herstart met behoud van token,
  `PUT` met leeg token, ontkoppelen, beheerdercontrole op
  `POST /api/ere/disconnect` (403 zonder beheerder) en controle dat het
  token niet in antwoorden, logs of `config.json` na ontkoppelen voorkomt.
- `cargo test --workspace --offline`: **353 tests groen** (was 348), met
  nieuwe tests voor tokenopslag/normalisatie, de Joulo-client (tokenheader,
  boekjaar, energie-wrapping), afgewezen token en de prijsfeed
  (User-Agent en foutpayload).

## 0.2.27-beta.6

_2 januari 2027_

### Opgelost

- **Geen enkele Deye-opdracht kwam meer aan (FC06-time-outs)** — in de live
  installatie bleken de Deye-schrijfacties sinds 12:12 uur allemaal te
  mislukken met “Modbus-antwoord time-out”. De Deye hangt via een Waveshare
  2-CH RS485-naar-PoE-Ethernet-gateway op `10.0.10.200:4196`; die gateway
  beantwoordt **FC06 (write single register)** niet meer, terwijl **FC16
  (write multiple registers)** wel werkt. De HEMS-adapter gebruikte uitsluitend
  FC06. Daardoor bleven plan en taak wel correct (het plan stond op `hold` en
  de taak was actief), maar kon HEMS de Deye niet in Remote Mode zetten of
  houden; de Deye bleef lokaal regelen en ontlaadde de accu voor de auto.
- **Deye-schrijfweg gebruikt nu FC16 met automatische terugval op FC06** — de
  adapter probeert FC16 en valt bij een fout terug op FC06; de laatst werkende
  functie wordt onthouden. Zo werken zowel gateways die alleen FC16 accepteren
  (zoals deze Waveshare) als installaties die alleen FC06 ondersteunen.
  Remote Mode, hold, setpoints, watchdog en heartbeat lopen allemaal via
  dezelfde schrijfweg.

### Live vastgesteld en getest

- Live diagnose via de HEMS-API: plan `hold` (0 W), actieve taak
  “accu mag auto niet ondersteunen”, maar `battery_control.remote_active =
  false` en elke `SET_POWER` faalde met “Deye SET_POWER mislukt:
  Modbus-antwoord time-out”.
- Direct op de Deye gelezen: `1100 = 0` (Remote Mode uit), `1101` telt af,
  `228 = 3819` (Allow_Remote-bits 14-15 op `00`) en `battery_power` ≈ −11,8 kW.
  FC06-schrijfacties time-outten; FC16-schrijfacties werden bevestigd en
  toegepast (met enkele seconden vertraging).
- De Deye is voorlopig via FC16 in Remote Mode hold gezet; de accu ging van
  ongeveer −11,8 kW naar **0 W** (14–15 W gemeten), terwijl de auto via het net
  bleef laden. De watchdog is tijdelijk op 18000 seconden gezet zodat er ruim
  tijd is om beta.6 te installeren; daarna neemt HEMS de bewaking over.
- `cargo test --workspace --offline`: **348 tests groen** (was 347), met een
  extra Deye-test voor de terugval van FC16 naar FC06.

## 0.2.27-beta.5

_2 januari 2027_

### Opgelost

- **De accu ondersteunde de auto na een update/herstart toch** — na een
  herstart of add-on-update valt de Deye terug op zijn eigen lokale
  CT-regeling. De Rust-adapter schakelde een achtergebleven Remote Mode bij de
  start juist uit en herarmde niet, terwijl de Python-referentie na het
  starten expliciet Remote Mode activeert en de accu op hold (0 W) zet.
  Daardoor bleef de Deye lokaal regelen terwijl het plan 0 W voorschreef, en
  kon ook de taak “accu mag de auto niet ondersteunen” dat niet stoppen. De
  Deye-adapter herarmt nu na het lezen van de identiteit net als Python, zet
  de accu direct op hold en meldt een mislukking. Deactiveert de controller
  tijdens bedrijf (bijv. doordat Remote Mode niet terugkomt of een setpoint
  niet gevolgd wordt), dan verschijnt daarover nu een waarschuwing met reden.
- **Een leeg batterijsetpoint leverde geen hold-opdracht op** — wanneer het
  plan 0 W voorschreef (bijvoorbeeld in kostenoptimalisatie zonder
  `local_self_consumption`), stuurde de runtime helemaal geen accucommando.
  Een Deye die lokaal was blijven regelen kon daardoor ongemerkt de accu laten
  ontladen. Bij een actieve EV-taak forceert de runtime nu een expliciete hold
  (0 W) en herarmt zo nodig Remote Mode. De runtime detecteert bovendien dat
  de accu meer ontlaadt dan het huis terwijl de EV laadt en de taak actief is:
  zij forceert een hersynchronisatie van de accu-opdracht en meldt het als de
  situatie na 10 seconden aanhoudt.

### Getest

- `cargo test --workspace --offline`: **347 tests groen** (was 346), waaronder
  een nieuwe Deye-adaptertest voor de herstart-herarm en de hold-opdracht.
- Mock-Deye: na de start schrijft de adapter Remote Mode aan, de watchdog en
  een hold van 0 W; `status.battery_control` staat op `hold`.
- Mock-Deye + mock-RAEDIAN: na een herstart herarmt de Deye en blijft hij op
  hold; zonder taak gaat hij naar CT, met de actieve taak blijft hij op
  hold/setpoint met reden “taak: accu mag auto niet ondersteunen”.

## 0.2.27-beta.4

_2 januari 2027_

### Opgelost

- **Kostenoptimalisatie gebruikt waar dat kan de lokale CT-loop van de
  omvormer** — in de strategie `cost_minimization` worden slots waarin de
  kostenoptimale oplossing lokaal in balans is (eigen verbruik, geen
  netimport/netexport, geen curtailment en geen EV- of warmtepompvermogen)
  nu als `self_consumption` aangestuurd. De Deye geeft Remote Mode dan vrij
  (“Remote Mode uit; lokale regeling hervat”) en zijn eigen CT-loop regelt
  0 op de meter. Netladen, batterij-export, gedeeltelijke ontlading en
  EV-/warmtepompslots blijven expliciete setpoints; slots waarin de accu
  bewust stil moet blijven sturen nu `hold`, zodat een eerder vrijgegeven
  CT-loop niet blijft hangen. Dit werkt alleen als `local_self_consumption`
  aan staat en de adapter de modus `self_consumption` kent (Deye/Solis).
  De kostenoptimalisatie zelf (doelstelling, laad-/ontlaadplan en SOC)
  verandert niet; alleen de uitvoeringsmodus per slot.
- **SOC-voorspelling in zelfconsumptie** — de CT-loop van de omvormer
  ontlaadt voor de woning, maar de optimizer zette de setpoint-ontlading in
  zelfconsumptie op 0 W. Daardoor bleef de SOC-lijn in het plan vlak of
  onrealistisch. Het plan simuleert nu per kwartier het verwachte CT-gedrag
  (PV eerst naar de lasten, overschot naar de accu, tekort uit de accu tot
  de reservevloer) en werkt batterijstromen, netimport/export, curtailment,
  kosten en `soc_pct` bij. Dit geldt voor zowel de MILP als de
  heuristische fallback. Geplande laadblokken (“laadplan”) blijven
  setpoint en worden sequentieel in de SOC meegenomen. De voorspelling is
  een inschatting en wordt bij elke planherberekening bijgesteld.
- **Onhaalbare harde laaddoelen** — een hard dynamisch of kalibratiedoel kon
  in zelfconsumptie tot een infeasible MILP en een onnodige terugval op de
  heuristiek leiden. De MILP probeert nu één keer opnieuw met een zacht doel
  en meldt dat in het plan; een haalbaar hard doel blijft hard.
- **Taak “accu mag de auto niet ondersteunen”** — de beperking gold alleen
  voor geplande slimme EV-laadblokken, maar het taaksjabloon is juist
  bedoeld voor snel laden (`fast`), waarin de EV niet in het plan zit.
  Daardoor kon de accu via de CT-loop of EV-assist toch de auto voeden.
  Nu geldt:
  - de optimizer beperkt de accu-ontlading tot het huis (baseload +
    warmtepomp) zolang de taak actief is en de EV kan laden, in alle
    EV-modi; de CT-loop wordt dan niet toegestaan;
  - de runtime zet een CT-opdracht om in een huis-only setpoint of `hold`,
    begrenst bestaande ontlaadsetpoints tot het huisverbruik, blokkeert de
    handmatige EV-boost en her-dispatcht direct bij EV-start/stop of een
    taakwijziging;
  - de zero-exportregeling en het planner-uit-pad houden rekening met de
    taak; in kostenoptimalisatie wordt CT bovendien uitgezet zodra een
    onvoorziene EV-laadstroom loopt.
- **Planweergave** — CT-slots tonen in de plantabel en tooltip de verwachte
  laad- of ontlaadflow (bijv. “CT · ontladen 922 W”), zodat de
  SOC-inschatting en de verwachte batterij-inzet samen zichtbaar zijn.

### Getest

- `cargo test --workspace --offline`: **346 tests groen** (was 335), met
  nieuwe optimizer- en runtimetests voor CT-classificatie, CT-SOC-voorspelling
  (MILP en heuristiek), harde-doel-retry, EV-taakgrens en de
  runtime-beslisregel voor EV-ondersteuning.
- End-to-end met simulator: zelfconsumptie levert een MILP-plan met een
  dalende CT-SOC (stijgen tijdens geplande laadblokken, dalen tot de
  reservevloer) en de bijbehorende CT-/setpoint-modi.
- End-to-end met mock-Deye (kostenoptimalisatie): 51 CT-slots, 43
  hold-slots en 2 netlaad-setpoints; de Deye ontving “Remote Mode uit;
  lokale regeling hervat”.
- End-to-end met mock-Deye + mock-RAEDIAN en een actieve taak: alle
  CT-slots verdwenen uit het plan, Remote Mode bleef actief en de runtime
  stuurde `hold`/setpoint met reden “taak: accu mag auto niet ondersteunen”.

## 0.2.27-beta.3

_2 januari 2027_

### Opgelost

- **Verouderde leverancierscatalogus in de wizard** — de wizard toonde voor
  Tibber nog de terugleverkosten uit 2026 (€ 0,01487603/kWh). Per 1 januari
  2027 rekent Tibber geen terugleverkosten; je ontvangt de gewogen gemiddelde
  EPEX-kwartierprijs. De catalogus is opnieuw afgeleid uit epexprijzen.nl
  (stand 2027-01-02) en elke teruglevercomponent is gecontroleerd tegen de
  live v2-prijzen-API. Tibber: 15 minuten, terugleverkosten € 0,
  inkoopvergoeding € 0,018 incl. btw (€ 0,01487603 excl. btw), € 6,99 per
  maand. De datum “gecontroleerd” in de wizard is nu 2027-01-02.
- **Overige 2027-wijzigingen** — de catalogus bevat nu 36 leveranciers,
  inclusief de nieuwe Holland Energie en Ventum. Teruglever- en
  inkoopvergoedingen en maandbedragen zijn bijgewerkt voor onder meer Eneco,
  Essent, EnergyZero, Greenchoice, Hegg, SamSam, Oxxio, VandeBron, Pure
  Energie, Sunergy, Zonneplan, TinQE, ANWB, Budget Energie, Delta, Noord
  Energie en NextEnergy.

### Let op

- Bestaande opgeslagen tarieven worden niet automatisch overschreven. Kies in
  de wizard opnieuw de prijsbron/leverancier, of zet bij een bestaande
  Tibber-configuratie **Terugleverkosten** handmatig op **0**.

### Verwijderd

- Niets functioneel verwijderd in deze ronde.

### Nog niet

- De catalogus blijft een momentopname van epexprijzen.nl; epexprijzen biedt
  inmiddels een v2-API met `feed_in` per kwartier, maar de app gebruikt nog de
  v1-prijzen plus deze statische teruglevercomponent. Bij toekomstige
  tariefwijzigingen moet de catalogus opnieuw worden bijgewerkt.
- De fysieke hardwaretest van RAEDIAN en Deye, de uitgestelde Deye-testacties,
  per-fase zero-export met meerdere fysieke batterijen en de compacte
  OpenAPI-specificatie staan nog open (zie STATUS.md).

### Tests

- 335 tests groen (`cargo test --workspace --offline`), waarvan 3 nieuwe
  catalogustests (36 leveranciers, Tibber zonder terugleverkosten, en de
  belangrijkste 2027-wijzigingen).
- Alle 36 teruglevercomponenten zijn kruisgecontroleerd tegen de live
  epexprijzen v2-prijzen-API; geen afwijkingen.
- `/api/meta` gecontroleerd: `epexprijzen_verified` = 2027-01-02, 36
  leveranciers, Tibber `feed_in_fee_excl_vat` = 0.

## 0.2.27-beta.2

_2 januari 2027_

### Opgelost

- **Back-up van de oude app terugzetten gaf HTTP 413** — de Home Assistant
  Supervisor beperkt ingress-uploads standaard tot 16 MiB. De add-on zet nu
  `ingress_stream: true` in `config.yaml`, waardoor de Supervisor de upload
  doorstreamt. Getest met de back-up van de oude Python-app (44,6 MB zip,
  431 MB database): upload 200, herstart geslaagd, 7 adapters en 9 assets terug,
  inclusief 43.489 meter- en 318.504 asset-samples en 66 EV-sessies.
- **Grotere back-ups** — de uploadlimiet is verhoogd van 512 MiB naar 1 GiB en
  de uitgepakte database mag tot 8 GiB zijn (een back-upzip van 500 MB kan tot
  ongeveer 5 GB database uitpakken). Upload, uitpakken en het maken/downloaden
  van een back-up worden nu gestreamd; een back-up van de 445 MB herstelde
  database gaf een piekgeheugen van ongeveer 56 MB in plaats van honderden
  MB's.
- **Verwijzing naar onbestaand `heat_pump_2` in de oude back-up** — de bestaande
  reparatie zet `heat_pump.asset_id` op het aanwezige `heat_pump`-asset.
- De webinterface toont bij een onverwachte 413 een duidelijkere melding.

### Verwijderd

- Niets functioneel verwijderd in deze ronde.

### Nog niet

- De fysieke hardwaretest van RAEDIAN en Deye, de uitgestelde Deye-testacties,
  per-fase zero-export met meerdere fysieke batterijen en de compacte
  OpenAPI-specificatie staan nog open (zie STATUS.md).

### Tests

- 332 tests groen (`cargo test --workspace --offline`).
- Oude Python-back-up (44,6 MB zip, 431 MB database) gestaged, herstart en
  geverifieerd; aansluitend een nieuwe volledige back-up van de herstelde
  database gedownload en gecontroleerd.
- Een kunstmatige upload van 20 MB via `/api/system/restore` gaf 200 en werd
  volledig gestreamd.

## 0.2.27-beta.1

_2 januari 2027_

### Nieuw

- **Beta-kanaal** — deze branch is een aparte add-on naast de stabiele versie.
  Voeg in Home Assistant de repository toe als
  `https://github.com/boronz/OpenCore-Energy-Flow#beta`. De beta-add-on heeft
  een eigen naam, eigen `/data` en eigen versies (`0.2.27-beta.N`).
- **Snelle amd64-builds** — de beta-workflow bouwt alleen `linux/amd64` en
  smoke-test die; de stabiele release (tag `v*`) blijft `linux/amd64` én
  `linux/arm64` bouwen. De losse container-workflow draait alleen nog bij
  releases of handmatig.
- **App-versie uit de build** — `/api/health`, `/api/meta` en MQTT-discovery
  tonen `HEMS_BUILD_VERSION` (de build-arg `APP_VERSION` uit
  `ha-app/config.yaml`); lokaal valt dit terug op de Cargo-versie. Daardoor
  kan een beta-versie stijgen zonder `Cargo.toml`/`Cargo.lock` te wijzigen en
  blijft de dependency-cache van de image geldig.

### Opgelost

- Geen functionele bugs in deze beta; de wijzigingen zijn build- en
  release-infrastructuur.

### Verwijderd

- Niets functioneel verwijderd in deze ronde.

### Nog niet

- De fysieke hardwaretest van RAEDIAN en Deye, de uitgestelde Deye-testacties,
  per-fase zero-export met meerdere fysieke batterijen en de compacte
  OpenAPI-specificatie staan nog open (zie STATUS.md).

### Tests

- 332 tests groen (`cargo test --workspace --offline`), inclusief een test
  voor de versie-override.
- `/api/health` en `/api/meta` tonen met `HEMS_BUILD_VERSION=0.2.27-beta.1`
  respectievelijk `0.2.27-beta.1`; zonder die variabele de Cargo-versie.
- Workflows gevalideerd met `actionlint`.

## 0.2.26

_2 januari 2027_

### Nieuw

- **Simulator-opruiming zoals in Python** — zodra er echte adapters of
  apparaten zijn, verwijdert de configuratie automatisch de simulator-adapter
  en al zijn assets (port van `strip_simulated_devices`). Een configuratie die
  uitsluitend uit de simulator bestaat (demo) blijft intact. Hiermee verdwijnen
  spookapparaten zoals een simulator-laadpaal naast een echte laadpaal.
- **Primaire apparaatverwijzingen worden gerepareerd** — `ev.asset_id`,
  `battery.asset_id`/`battery.asset_ids` en `heat_pump.asset_id` wijzen na het
  opruimen of toevoegen automatisch naar een bestaand apparaat. Is er geen
  passend apparaat meer, dan wordt het bijbehorende onderdeel uitgezet.

### Opgelost

- **Configuratie met simulator en echte laadpaal kon niet meer starten**: de
  wizard (`/api/setup/complete`) valideerde de configuratie niet voordat hij
  werd opgeslagen. Zo ontstonden twee EV-laadpunten (simulator + RAEDIAN) en
  faalde de volgende start met "Meerdere EV-laadpunten worden nog niet
  ondersteund". De wizard ruimt nu eerst simulator-placeholders op en valideert
  vóór opslaan; een tweede échte laadpaal geeft een duidelijke 422-fout in
  plaats van een kapotte configuratie.
- **De eigen back-up werd geweigerd bij terugzetten**: `POST /api/system/restore`
  valideerde de configuratie uit de back-up en gaf bij een back-up met simulator
  plus echte laadpaal `400 configuratie in back-up is ongeldig: Meerdere
  EV-laadpunten...`. Zulke back-ups (ook oude 0.2.24-back-ups) worden nu
  geaccepteerd en na herstart toegepast, met opruiming van de simulator.
- **Een mislukte restore kon de add-on blokkeren**: een zip met een ongeldige
  configuratie verwijderde de staging maar liet de oude `restore-pending.json`
  staan; de volgende start stopte dan met "restore-staging is onvolledig". De
  marker wordt nu in dat geval opgeruimd. Bij het starten wordt een onvolledige
  of onleesbare staging met een waarschuwing genegeerd; de bestaande
  configuratie en database blijven dan ongemoeid.

### Verwijderd

- Niets functioneel verwijderd in deze ronde.

### Nog niet

- De OpenAPI-specificatie is compact: paden, methoden en generieke responses,
  maar niet de volledige FastAPI-schema's en queryparameters.
- De uitgestelde Deye-testacties ontbreken nog; de Deye-registeruitlezing is
  niet tegen een fysieke Deye getest.
- De per-fase zero-export is unit-getest op meterfasen en policy, maar niet
  end-to-end met meerdere fysieke batterijen op verschillende fasen.
- De wizardpreview van RAEDIAN en Deye is getest tegen mock-Modbus en via de
  API; de fysieke hardwaretest van beide adapters staat nog open.

### Tests

- 331 tests groen (`cargo test --workspace --offline`): onder meer tests voor
  simulator-opruiming, het repareren van primaire apparaatverwijzingen en het
  opruimen van een verouderde restore-marker.
- E2E: volledige back-up maken, configuratie en database wijzigen, terugzetten
  en herstarten. Adapters, assets, instellingen en meetwaarden (`meter_samples`,
  `asset_samples`) kwamen exact uit de back-up terug; ook een oude
  0.2.24-back-up met simulator + RAEDIAN + Deye werd geaccepteerd en hersteld.
- De Home Assistant/Weheat-e2e over HTTPS/WSS bleef volledig groen, nu met een
  echte RAEDIAN-adapter voor de stekkerdetectie/auto-SoC in plaats van de
  opgeruimde simulator-laadpaal.

## 0.2.25

_2 januari 2027_

### Nieuw

- **Testverbinding in de wizard voor RAEDIAN en Deye** —
  `POST /api/setup/preview` ondersteunt nu beide plugins, zoals in Python:
  RAEDIAN leest status, vermogen, stromen en spanningen; Deye leest identiteit,
  registerprofiel, telemetrie en de Remote-Mode-status. De reviewstap toont
  daarmee echte meetwaarden of een verbindingsfout in plaats van "Plugin … is
  niet geïmplementeerd in deze versie."
- **TLS-verificatie voor Home Assistant-discovery** — `verify_tls=false` wordt
  nu ook doorgegeven aan de REST- en WebSocket-discovery en -preview. Voorheen
  gebruikte de preview altijd de systeemroots, waardoor `https://`/`wss://` met
  een zelfondertekend certificaat in de wizard niet werkte. De gekozen
  instelling gaat mee in de preview-`options` en belandt zo in de adapter.
- **Deye byte-swap-gateways** — net als Python's `ByteSwapTransport` worden na
  identiteitsdetectie alle registers van een byte-swappende RS485-gateway
  gecorrigeerd, bij zowel lezen als schrijven (inclusief preview en Remote
  Mode).

### Opgelost

- **Wizardfout bij RAEDIAN en Deye**: de reviewstap riep `/api/setup/preview`
  aan, maar de Rust-server kende daarvoor geen takken voor `raedian` en `deye`
  en viel terug op de melding "Plugin … is niet geïmplementeerd in deze
  versie." Dat gebeurde dus ook op 0.2.24, terwijl toevoegen via
  `/api/setup/complete` wel werkte. Beide previews zijn nu geport.
- **Deye-telemetrie op byte-swappende gateways**: de adapter detecteerde de
  swap wel voor de identiteit, maar paste hem daarna niet toe op de telemetrie
  en schrijfacties; nu gebeurt dat wel.

### Verwijderd

- Niets functioneel verwijderd in deze ronde.

### Nog niet

- De OpenAPI-specificatie is compact: paden, methoden en generieke responses,
  maar niet de volledige FastAPI-schema's en queryparameters.
- De uitgestelde Deye-testacties ontbreken nog; de Deye-registeruitlezing is
  niet tegen een fysieke Deye getest.
- `strip_simulated_devices` uit Python `load_config` is nog niet geport; de
  simulator blijft in de Rust-testconfiguratie nodig voor demo- en
  e2e-tests.
- De per-fase zero-export is unit-getest op meterfasen en policy, maar niet
  end-to-end met meerdere fysieke batterijen op verschillende fasen.
- De wizardpreview is getest tegen mock-Modbusapparaten en via de API; de
  fysieke RAEDIAN-/Deye-hardwaretest staat nog open.

### Tests

- 322 tests groen (`cargo test --workspace --offline`): de 316 bestaande tests
  plus 2 RAEDIAN-previewtests en 4 Deye-previewtests (inclusief een
  byte-swappende gateway).
- E2E: `/api/setup/preview` voor RAEDIAN en Deye met mock-Modbus (waarden,
  profiel en foutpaden), `/api/setup/complete` voor beide, en de bestaande
  Home Assistant/Weheat-e2e opnieuw groen over HTTPS/WSS met
  `verify_tls=false`.

## 0.2.24

_1 januari 2027_

### Nieuw

- **Dev-OpenAPI** — `GET /api/dev/openapi.json` levert nu een OpenAPI
  3.1-specificatie. De paden worden bij het starten afgeleid uit de
  geregistreerde Axum-routes, zodat nieuwe routes automatisch meelopen; per
  route staat een generieke response en voor `/api/dev/*` de
  bearer-beveiliging. De route volgt dezelfde dev-gate als de overige
  dev-endpoints: 404 als de dev-API uit staat of geen token is ingesteld,
  403 zonder beheerdersrechten.
- **Registry-contractcheck in `validate_plan`** — de laatste ontbrekende
  validatieregel is geport: als de batterij wel commando-contracten heeft maar
  geen `SET_POWER`-contract, voegt de planner de waarschuwing "Plan bevat
  batterijsturing zonder SET_POWER-contract." toe. De server bouwt daarvoor de
  `DeviceRegistry` met de pluginmanifesten.

### Opgelost

- **OpenAPI ontbrak**: de dev-documentatie beloofde `/api/dev/openapi.json`,
  maar de route bestond niet; hij is toegevoegd met dezelfde beveiliging en
  een uit de router afgeleide padenlijst.
- **Onvolledige planvalidatie**: de registry-contractcheck ontbrak; plannen
  met batterijsturing zonder SET_POWER-contract worden nu gesignaleerd.

### Verwijderd

- Niets functioneel verwijderd in deze ronde.

### Nog niet

- De OpenAPI-specificatie is compact: paden, methoden en generieke responses,
  maar niet de volledige FastAPI-schema's en queryparameters.
- De uitgestelde Deye-testacties ontbreken nog; de Deye-registeruitlezing is
  niet tegen een fysieke Deye getest.
- `strip_simulated_devices` uit Python `load_config` is nog niet geport; de
  simulator blijft in de Rust-testconfiguratie nodig voor demo- en
  e2e-tests.
- De per-fase zero-export is unit-getest op meterfasen en policy, maar niet
  end-to-end met meerdere fysieke batterijen op verschillende fasen.
- Home Assistant-discovery over `wss://` is nog niet end-to-end getest.

### Tests

- 316 tests groen (`cargo test --workspace --offline`): de 315 bestaande tests
  plus een test voor de SET_POWER-contractcheck.
- Dev-API-e2e opnieuw groen in drie fasen (uit, zonder token, met token),
  inclusief de nieuwe OpenAPI-route (404/403/200 en de verwachte paden).
- Runtime-, zero-export- en planner-guard-e2e's opnieuw groen na de
  validatiewijziging.

## 0.2.23

_1 januari 2027_

### Nieuw

- **Deye-registerdiagnostiek** — port van
  `POST /api/diagnostics/{adapter_id}/registers`. De Deye-adapter leest een
  blok holding-registers via de bestaande Modbus/Solarman-verbinding; de
  respons bevat `adapter_id`, `address`, `count`, `registers` en `hex`.
  Onbekende adapters geven 404, niet-ondersteunende adapters 400 met
  "Deze adapter ondersteunt geen registeruitlezing", een ongeldig
  registeraantal 422 en leesfouten 502 met "Registers lezen mislukt: …".
- **Opstart- en snapshotwaarschuwingen** — fouten van `start_all` komen nu in
  `status.warnings` en maken health degraded; de laatste vijf
  snapshotwaarschuwingen van de adapterlus worden bewaard en getoond zolang
  ze actueel zijn. Een herstelde meting ruimt oude meldingen op.
- **Roterend logbestand** — de server schrijft naast stderr naar
  `<data>/logs/hems.log` (5 MB per bestand, drie backups), zoals Python's
  `RotatingFileHandler`. De HA-add-on blijft de stderr-regels in het
  add-on-log zien.
- **`.env`-ondersteuning** — `HEMS_*`-variabelen uit `.env` in de werkmap
  worden bij de start gelezen; bestaande procesvariabelen winnen. Quotes,
  `export`-regels en commentaar worden ondersteund.
- **HomeWizard-configuratienormalisatie** — oude P1-configuraties krijgen
  `product_type: p1dongle` en de certificaathostnaam
  `appliance/p1dongle/<serial>`, zonder het token aan te raken.

### Opgelost

- **Waarschuwingen verdwenen**: opstartfouten van adapters werden alleen
  gelogd en snapshotwaarschuwingen werden niet bewaard; status en health
  tonen ze nu.
- **Geen logbestand en geen `.env`**: de Rust-server logde alleen naar stderr
  en las geen `.env`; beide zijn toegevoegd.
- **Ongeldige HomeWizard TLS-hostnaam**: oude configs werden niet
  genormaliseerd; dat gebeurt nu bij het laden.
- **Deye-registeruitlezing ontbrak** als API-route en als adaptermethode; de
  route en de Deye-implementatie zijn toegevoegd.

### Verwijderd

- Niets functioneel verwijderd in deze ronde.

### Nog niet

- `GET /api/dev/openapi.json` en de uitgestelde Deye-testacties ontbreken nog.
  De Deye-registeruitlezing is end-to-end getest op de 400/404/422-paden; een
  fysieke Deye is in deze sandbox niet getest.
- `validate_plan` mist nog de registry-contractcheck (expliciet
  SET_POWER-contract).
- `strip_simulated_devices` uit Python `load_config` is nog niet geport; de
  simulator blijft in de Rust-testconfiguratie nodig voor demo- en
  e2e-tests.
- De per-fase zero-export is unit-getest op meterfasen en policy, maar niet
  end-to-end met meerdere fysieke batterijen op verschillende fasen.
- Home Assistant-discovery over `wss://` is nog niet end-to-end getest.

### Tests

- 315 tests groen (`cargo test --workspace --offline`): de 312 bestaande tests
  plus tests voor logrotatie, `.env`-parsing en HomeWizard-normalisatie.
- Nieuwe e2e: diagnostics-registers (400 niet-ondersteund, 404 onbekend,
  422 ongeldig aantal) en config/health na de waarschuwingswijzigingen.
- Het roterende logbestand is bij een echte serverstart gecontroleerd
  (`logs/hems.log` gevuld); de rotatie zelf is unit-getest.
- De runtime-, zero-export- en planner-guard-e2e's zijn in ronde 27 groen
  geweest; de volledige suite is na de wijzigingen opnieuw gedraaid.

## 0.2.22

_1 januari 2027_

### Nieuw

- **Zero-export** — port van `battery_zero_export.py`, `_zero_export_loop`,
  `_zero_export_step` en `_zero_export_phase_step`:
  - de regelaar corrigeert binnen het kwartier op de werkelijke P1-meter
    (`gewenst = planvermogen - netafname × gain`), met deadband, SOC-grenzen,
    laad-/ontlaadmaximum en een hysterese van 25 W;
  - hij is alleen actief als `zero_export_enabled` aan staat, `grid_control`
    `hems` is, de accu online is en SET_POWER ondersteunt, de planner niet in
    dry-run staat, de handmatige batterijmodus `auto` is en er geen DLB,
    noodafschakeling of safe mode actief is;
  - per-faseregeling voor meerdere batterij-units op verschillende fasen,
    met `power_lN_w` uit de meting of een fallback via stroom × spanning;
  - live aan-/uitschakelen via de configuratie werkt binnen enkele seconden;
  - een mislukte zero-exportopdracht reset de policy zodat de volgende ronde
    het opnieuw probeert (Python liet de policy dan vastzitten).
- **Planner-guards** — port van de vroege controles in `run_optimizer` en
  `_optimizer_params`:
  - geen plan bij een onvoltooide setup of lege assetlijst; de optimizerstatus
    krijgt `feasible: false` met dezelfde Nederlandse foutmelding;
  - de accu telt alleen mee als die online is en SET_POWER ondersteunt, met de
    waarschuwing "Batterij niet in plan" zolang dat niet zo is;
  - de battery-exportguard schakelt batterij-export uit wanneer geen
    belastingcorrectie is geconfigureerd;
  - `validate_plan` controleert plannen op negatieve waarden, gelijktijdig
    laden en ontladen, contractgrenzen, SOC-grenzen, EV-stroom, warmtepomp,
    netwaarden en geconfigureerde import-/exportmaxima;
  - `POST /api/plan/run` gebruikt dezelfde guards en validatie.
- **Live configuratie** — wijzigingen van safety-config, safety-interval,
  write-throttle en plannerinterval gelden nu direct. De veiligheidslus maakt
  de `SafetyController` en `CommandGate` opnieuw aan na een configuratiewijziging
  (zoals Python `update_config`), en de planner herberekent zijn wachttijd elke
  ronde. Een configuratiegeneratie in `AppState` signaleert de wijziging.
- **`/api/meta`** — nu met dezelfde velden als Python: `strategies` met labels,
  `contract_types`, `tax_tables`, `capacity_tariffs`, `operators`,
  `price_sources`, `demo`, `auth_required`, `restart_required` en `data_dir`.
- **Beveiligingsheaders** — `X-Content-Type-Options: nosniff`,
  `Referrer-Policy: same-origin`, `Cache-Control: no-store` voor `/api/` en
  `no-cache, must-revalidate` voor `/static/`, op alle antwoorden.
- **Taken** — `POST /api/tasks` retourneert nu status 201 zoals Python.
- **OCPP-migratie** — oude OCPP-adapters en bijbehorende assets worden bij het
  laden verwijderd; als er geen EV-laadpaal overblijft, gaat `ev.enabled` uit
  en wordt de demo-banner verborgen.

### Opgelost

- **Zero-export deed niets**: de UI-schakelaar had geen uitvoerende code. De
  regelaar, per-faseregeling en live configuratie zijn nu geport.
- **Onveilige plannen**: de planner plande ook met een offline of niet
  bestuurbare accu en zonder setup/assetlijst; de guards en `validate_plan`
  sluiten dat nu af.
- **Live config werkte alleen na herstart**: safety-instellingen en het
  plannerinterval werden eenmalig bij de start gelezen; nu gelden wijzigingen
  direct.
- **`/api/meta` was incompleet**, beveiligingsheaders ontbraken,
  `POST /api/tasks` gaf 200 in plaats van 201 en oude OCPP-configuraties
  hielden spookadapters. Deze zijn gelijkgetrokken.

### Verwijderd

- Oude OCPP-adapters en hun assets worden tijdens de configuratiemigratie
  verwijderd; OCPP is niet meer beschikbaar, net als in Python. Verder niets
  functioneel verwijderd in deze ronde.

### Nog niet

- `validate_plan` controleert de capability- en configuratiegrenzen, maar de
  registry-contractcheck (een expliciet SET_POWER-contract) is nog niet geport.
- `GET /api/dev/openapi.json`, `POST /api/diagnostics/{adapter_id}/registers`
  en de uitgestelde Deye-testacties ontbreken nog.
- Opstartfouten en de laatste snapshotwaarschuwingen worden nog niet
  afzonderlijk bewaard; bestaande adapter-, temperatuur- en Deye-waarschuwingen
  staan wel in status en health.
- Een roterend logbestand en het lezen van `.env` ontbreken nog.
- De HomeWizard `tls_hostname`-normalisatie en `strip_simulated_devices` uit
  Python `load_config` zijn nog niet geport; de simulator blijft in de
  Rust-testconfiguratie nodig voor demo- en e2e-tests.
- De per-fase zero-export is unit-getest op meterfasen en policy, maar niet
  end-to-end met meerdere fysieke batterijen op verschillende fasen.
- Home Assistant-discovery over `wss://` is nog niet end-to-end getest.

### Tests

- 312 tests groen (`cargo test --workspace --offline`): de 306 bestaande tests
  plus drie zero-exporttests, een planvalidatietest, een guardtest en een
  OCPP-migratietest.
- E2E groen voor: zero-export (nieuwe opdracht, live uitschakelen), planner-
  guards (setup-guard en `plan/run`), live safety-interval, `/api/meta`,
  beveiligingsheaders, `POST /api/tasks` 201, en opnieuw runtime en
  config/health.
- De workflows en Docker-builds zijn deze ronde niet opnieuw gebouwd; daarvoor
  geldt de offline beperking uit eerdere rondes.

## 0.2.21

_1 januari 2027_

### Nieuw

- **Dead-man werkt weer** — port van `_watchdog_loop`, `DeadmanSwitch` en
  `_mpc_loop`:
  - de dead-man heeft een eigen watchdoglus (5 s) los van de veiligheidslus;
  - de timeout is `max(deadman_timeout_s, optimizer.interval_s + 120)`;
  - de planner toucht de dead-man na elke geslaagde run (ook dry-run), in de
    OFF-tak, bij de start en na een adapter-reload;
  - de watchdog bewaakt daarnaast de stilstand van de veiligheidslus
    (`max(30 s, 10 × safety.interval_s)`);
  - bij een trigger worden het plan gewist, de veilige standen toegepast, de
    noodtoestand in de control-plane vastgelegd en een waarschuwing getoond.
- **Planuitvoering gelijk aan Python**:
  - opdrachten worden eenmalig per kwartier verstuurd, en direct opnieuw bij
    een nieuw plan of gewijzigde taak-overrides; niet meer elke 15 s;
  - tijdens noodafschakeling, dry-run en met de planner uit wordt niets
    uitgevoerd; na herstel van noodtoestand of DLB wordt het plan opnieuw
    toegepast;
  - de accu wordt alleen aangestuurd als die online is;
  - `battery.local_self_consumption` wordt gebruikt voor lokale CT-regeling;
  - accutemperatuur blokkeert laden in de planuitvoering en in de handmatige
    laadlus; temperatuurwaarschuwingen en de Deye-zelfconsumptieherinnering
    staan in status en health;
  - PV-curtailment wordt nu daadwerkelijk gestuurd naar een PV-omvormer met
    `CURTAIL`-capability, en opgeheven bij planner-uit;
  - de simulator ondersteunt `CURTAIL` (fractie of absoluut watt), zoals de
    Python-simulator.
- **Volledige planner-uit-overdracht** — port van `_enter_planner_off`: bij de
  start en bij het uitzetten van de planner gaat de accu naar
  `self_consumption` (als de adapter dat kent) of hold, SG-Ready naar normaal
  (of `SET_ON_OFF` als de pomp alleen dat kent), curtailment naar 0 en een
  lopende slimme EV-sessie naar 0 A. Een mislukte accu-overdracht valt terug op
  een expliciete hold van 0 W. Plan en optimizerstatus worden gewist.
- **Optimizerstatus** — `OptimizerStatus` vult nu `last_run`, `next_run`
  (`now + interval_s`), `last_solve_ms`, `solver`, `feasible`, `objective_eur`,
  `strategy`, `error` (leeg of de eerste twee planwaarschuwingen) en `dry_run`
  zoals Python, in plaats van `next_run: null`, `dry_run: true` en alle
  waarschuwingen als fout.
- **Handmatige veilige standen** — `POST /api/safety/safe` schakelt niet langer
  `safe_mode` om, maar stuurt alle schrijfbare assets naar veilige standen en
  retourneert `{results}` zoals Python.
- **Veilige standen bij reload en afsluiten** — vóór een adapter-reload en bij
  een nette shutdown worden EV, accu en warmtepomp naar een veilige stand
  gebracht; de reload stopt eerst de oude adapters en start daarna de nieuwe.
  De HTTP-server stopt nu via `with_graceful_shutdown` in plaats van alleen
  een signaal te versturen.
- **Directe herplanning** — een gewijzigde configuratie, strategie, EV-modus,
  fasewissel, voertuigkeuze of taak-plannerinstelling wekt de planner direct,
  zodat het plan niet op een oud voertuig of oude strategie blijft staan.
- **Prijsverversing** — elke 300 s (was 900 s), met hetzelfde venster als
  Python (een uur terug plus 48 uur horizon en drie uur marge). Bij een
  netwerkfout volgt eerst de opgeslagen prijsreeks en anders een synthetische
  reeks op basis van het vaste importtarief.
- **Achtergronddiscovery** — de netwerkscan draait elke 300 s op de achtergrond;
  de UI ziet resultaten zonder handmatige scan.
- **Actieve EV-sessiekosten** — de kostprijs van lopende sessies wordt elke
  60 s bijgewerkt (port van `_refresh_active_sessions`).

### Opgelost

- **Dead-man was dood**: de veiligheidslus deed `touch()` en direct daarna
  `check()`, waardoor de leeftijd altijd 0 was. De dead-man heeft nu een eigen
  lus en touch-momenten, en de timeoutformule klopt.
- **Gevaarlijke herhaling**: de planuitvoering stuurde elke 15 s dezelfde
  batterij- en warmtepompcommando's en negeerde `emergency_active`. Dat is
  vervangen door dispatch per kwartier/planwijziging met noodtoestand- en
  herstelafhandeling.
- **Stale plan/status**: bij planner-uit bleef een oud plan of een oude
  optimizerstatus staan; de OFF-tak en reload wissen die nu en sturen
  eindopdrachten.
- **`POST /api/safety/safe` was een schakelaar** in plaats van een
  veiligheidsactie; de handler stuurt nu echte commando's en audit de actie.
- **Adapter-reload** startte nieuwe adapters vóór de oude stopten en miste
  veilige standen; de volgorde en veilige standen volgen nu Python.
- **Python-bug**: bij planner-uit stuurde Python altijd `SG_READY` naar de
  warmtepomp, ook als de asset alleen `SET_ON_OFF` ondersteunt; de Rust-versie
  kiest dan `SET_ON_OFF`.

### Verwijderd

- Niets functioneel verwijderd in deze ronde. De onjuiste
  `safe_mode`-schakelaar in `POST /api/safety/safe` is vervangen door de
  veilige-standenactie.

### Nog niet

- zero-export (3s-lus en per-faseregeling) ontbreekt nog volledig.
- Planner-guards ontbreken nog: setup/lege assets, `SET_POWER`-capability,
  battery-exportguard, `validate_plan` en de waarschuwing "batterij niet in
  plan"; `POST /api/plan/run` mist dezelfde controles.
- Live wijzigingen van safety-config en plannerinterval gelden pas na een
  herstart.
- `/api/meta` mist nog velden; OCPP-migratie ontbreekt;
  beveiligingsheaders, een roterend logbestand, `.env`-lezen en
  `POST /api/tasks` met status 201 ontbreken.
- `/api/dev/openapi.json`, `POST /api/diagnostics/{adapter_id}/registers` en de
  uitgestelde Deye-testacties ontbreken; ERE/Joulo en declaratie-export blijven
  bewust buiten scope.
- Opstartfouten en de laatste snapshotwaarschuwingen worden nog niet
  afzonderlijk bewaard; status en health tonen wel bestaande
  adapterwaarschuwingen, temperatuurwaarschuwingen en de Deye-herinnering.
- Home Assistant-discovery over `wss://` is nog niet end-to-end getest.

### Tests

- 306 tests groen (`cargo test --workspace --offline`): de 303 bestaande tests
  plus een simulator-curtailtest en twee optimizerstatustests.
- Nieuwe runtime-e2e groen: planner-uit bij start, direct nieuw plan na
  strategiewijziging, optimizerstatusvelden, batterij/warmtepomp/PV-commando's
  eenmalig per kwartier, `POST /api/safety/safe` en de eindopdrachten bij
  planner-uit.
- De bestaande e2e's voor dev-API, config/health, MQTT-TLS en directe
  poortbewaking zijn in eerdere rondes groen geweest; de volledige suite is
  opnieuw gedraaid. Een echte Docker-build kon offline niet worden uitgevoerd.

## 0.2.20

_1 januari 2027_

### Nieuw

- **Multi-arch Home Assistant App-image** — `.github/workflows/addon-image.yml`
  bouwt nu `linux/amd64` én `linux/arm64` (via QEMU) en publiceert één
  manifest naar GHCR. De App-image draait in de smoke-test op beide
  architecturen; de bestaande placeholder-bewaking blijft actief.
- **HA-App-architectuur** — `ha-app/config.yaml` adverteert nu zowel `amd64`
  als `aarch64`, zodat de Supervisor de App ook op arm64 aanbiedt.
- **Multi-arch standalone container** — nieuwe workflow
  `.github/workflows/container.yml` bouwt en publiceert
  `ghcr.io/<owner>/opencore-energy-flow` voor `linux/amd64` en `linux/arm64`,
  met tags voor branch, tag, semver, volledige commit-SHA en `latest`, plus
  een smoke-test op beide architecturen. De workflow draait alleen bij
  codewijzigingen op `main`, bij `v*`-tags of handmatig.
- **README** noemt de vooraf gebouwde multi-arch images en het verschil tussen
  de standalone container en de HA-App-image.
- **Read-only dev-API** — port van `hems/api/dev.py`: tien `/api/dev`-endpoints
  (`snapshot`, `plan`, `plan/history`, `forecast`, `evaluation`, `ledger`,
  `prices`, `samples`, `ev-sessions`, `config`). De router is alleen actief met
  `dev_api` én een beheerderstoken, eist dat token, redigeert tokens,
  wachtwoorden, secrets, `api_key`/`apikey` en de postcode, valideert
  periodegrenzen en geeft 404/403 zoals Python. `include_plan`,
  `include_config` en `include_ledger` werken; de OpenAPI-specificatie
  (`/api/dev/openapi.json`) volgt in een latere ronde.
- **Favicon en manifest** — `/favicon.svg` en `/manifest.webmanifest` worden nu
  vanaf `web/static` geserveerd. De SPA-fallback leverde eerder `index.html`
  met het verkeerde content-type.

### Opgelost

- **Rust-packaging**: de HA-App was alleen voor amd64 gebouwd en de manifest
  adverteerde alleen `amd64`; daarmee was de belofte van een multi-arch
  Docker-workflow niet ingelost. Beide images worden nu voor amd64 en arm64
  gebouwd en getest.
- **Onjuiste vaste architectuurlabel**: de image zette `io.hass.arch=amd64` en
  de workflow herhaalde dat. Bij een multi-arch manifest is één vaste
  architectuurwaarde misleidend. De label is verwijderd; de architectuur volgt
  uit het image-manifest en `ha-app/config.yaml`.
- **Verouderde Dockerfile-opmerking**: de kop zei dat alleen voor amd64 werd
  gebouwd. Die is aangepast aan de multi-arch workflows.
- **Configuratie lekte geheimen**: `GET /api/config` gaf de volledige
  configuratie inclusief tokens aan elke lezer en meldde altijd
  `mode: dry_run`. Niet-beheerders krijgen nu dezelfde redactie als in Python
  (`token`, `password`, `secret`, `api_key`), iedereen krijgt `api_token_set`
  met een leeg ERE-token en `mode` is de werkelijke runtime-modus.
  `PUT /api/config` retourneert nu `{ok, restart_required, config}` en behoudt
  het bestaande ERE-token wanneer de UI het leeg terugstuurt.
- **`/api/health` was hardcoded**: `database`, `optimizer` en `status` zijn nu
  echt (SQLite-ping, setup/assets/optimizer-feasible en waarschuwingen),
  `mode` volgt de configuratie, `dev_api` vereist net als Python een ingesteld
  token en de uptime wordt op één decimaal afgerond.
- **Adapterwaarschuwingen in status/health**: `GET /api/status` en
  `/api/health` voegen eigen en adapterwaarschuwingen samen (laatste 25,
  ontdubbeld), zoals Python. Opstartfouten en de laatste
  snapshotwaarschuwingen worden nog niet afzonderlijk bewaard; zie `Nog niet`.
- **`POST /api/mqtt/test`** test nu de meegestuurde `MqttConfig` in plaats van
  de opgeslagen configuratie; de TLS-e2e stuurt de configuratie expliciet mee.

### Verwijderd

- De vaste `io.hass.arch=amd64`-label in `Dockerfile` en
  `addon-image.yml`, plus de opmerking "Geen QEMU-stap". De labels
  `io.hass.version` en `io.hass.type` blijven behouden.
- Verder niets in deze ronde; eerdere verwijderingen blijven van kracht.

### Nog niet

- DSMR P1, Solis, Marstek, Alfen, directe seriële RS485-poorten en
  Deye-testacties blijven op verzoek uitgesteld; de ERE/Joulo-koppeling en
  declaratie-export zijn bewust niet opgenomen.
- Home Assistant-discovery gebruikt rustls voor `wss://`, maar is end-to-end
  alleen met `ws://` getest.
- **Pariteitsaudit ronde 25** — de volgende gaten zijn bevestigd en nog open:
  - zero-export (`battery_zero_export.py`, 3s-lus en per-faseregeling)
    ontbreekt volledig; de UI-schakelaar doet niets;
  - PV-curtailment wordt gepland maar niet uitgevoerd (`CURTAIL`/`curtail_w`);
  - accutemperatuur wordt niet afgedwongen, temperatuurwaarschuwingen en de
    Deye-zelfconsumptieherinnering ontbreken; `local_self_consumption` is
    ongebruikt;
  - planner-guards (setup/lege assets, battery_online/SET_POWER,
    battery-exportguard, `validate_plan`, "batterij niet in plan") en de
    volledige planner-uit-overdracht ontbreken; directe herplanning na
    EV-/strategiewijziging ontbreekt; actieve EV-sessiekosten worden niet elke
    60 s bijgewerkt;
  - dead-man: touch/check staan te dicht op elkaar, de timeoutformule wijkt af
    en het wissen van het plan bij een trigger ontbreekt; planuitvoering
    negeert `emergency_active`, herhaalt opdrachten elke 15 s en veilige
    standen bij shutdown/adapter-reload ontbreken;
  - live wijzigingen van safety-config en plannerinterval gelden pas na
    herstart; optimizerstatus (`next_run`, `dry_run`, `error`) en stale
    status/plan bij uit- of configwijziging wijken af;
  - achtergronddiscovery (300 s) ontbreekt; prijsfallback/verversing wijkt af
    (geen DB-/synthetische fallback, 900 s in plaats van 300 s);
  - `POST /api/safety/safe` zet alleen een vlag en stuurt geen veilige standen;
    OCPP-migratie ontbreekt; `/api/meta` mist velden; beveiligingsheaders
    (`X-Content-Type-Options`, `Referrer-Policy`, `Cache-Control`) en een
    roterend logbestand ontbreken; `.env` wordt niet gelezen; `POST /api/tasks`
    geeft 200 in plaats van 201;
  - ontbrekende API's: `GET /api/dev/openapi.json`,
    `POST /api/diagnostics/{adapter_id}/registers` (Deye) en de uitgestelde
    Deye-testacties; ERE/Joulo en declaratie-export blijven bewust buiten
    scope. Zie `STATUS.md` voor de volledige lijst.

### Tests

- 303 tests groen (`cargo test --workspace --offline`): 298 bestaande tests,
  3 dev-API-tests en 2 tests voor configredactie en waarschuwingssamenvoeging.
- E2E groen voor de dev-API in drie fasen (uit, aan zonder token en aan met
  token) inclusief de statische manifest-/favicon-routes, voor configredactie,
  `/api/health` en de MQTT-testbody, en opnieuw voor MQTT-TLS.
- De workflows, Dockerfile, `ha-app/config.yaml` en README zijn statisch
  gecontroleerd op YAML-structuur, action-inputs, platformen, tags en
  architectuurlijsten. Een echte Docker-build kon in deze offline sandbox niet
  worden uitgevoerd; de workflows bouwen en smoke-testen beide architecturen
  zodra ze op GitHub draaien.

## 0.2.19

_1 januari 2027_

### Nieuw

- **Directe-poortbewaking** — port van `direct_api_guard` uit
  `hems/api/app.py`:
  - de bewaking is alleen actief in HA-App-modus (`HEMS_OPTIONS_FILE` is
    ingesteld; de HA-App-image zet `/data/options.json`), niet bij standalone
    gebruik;
  - `direct_api` opent de directe poort alleen samen met een ingesteld
    beheerderstoken (`admin_password`); zonder token blijft de poort dicht;
  - `/api/health` blijft altijd bereikbaar, ook op de directe poort;
  - de gepubliceerde directe poort (`Host: …:8098`) wordt geblokkeerd, ook
    vanaf loopback en met ingressheaders;
  - loopback (`127.0.0.1`, `::1`, ook IPv4-mapped) en de
    supervisor-netwerken `172.30.32.0/24` en `172.30.33.0/24` mogen door;
  - 403-meldingen en de middlewarevolgorde (eerst auth, dan de directe poort)
    komen overeen met Python.
- **Beveiliging van de WebSocket-route** — de router-laag past de
  directe-poortbewaking ook toe op `/ws/status`. Python's HTTP-middleware
  beschermde WebSocket-routes niet, waardoor de statusfeed via de directe poort
  bereikbaar bleef.
- **HA-App-modus en packaging**:
  - de Dockerfile zet `HEMS_OPTIONS_FILE=/data/options.json`, zoals de
    Python-App-image;
  - `docker-compose.yml` maakt die variabele leeg voor standalone gebruik;
    de bestaande fallback naar `<data>/options.json` blijft daar werken;
  - de README beschrijft het verschil tussen standalone en HA-App-modus.
- **Ingressheaders alleen van vertrouwde peers** — `x-ingress-path` en
  `x-hass-source` worden in de draaiende server niet meer als toegangsbewijs
  geaccepteerd van een willekeurige client. Alleen bij ontbrekende peerinformatie
  (bijv. een testopstelling zonder `ConnectInfo`) blijven de headers als
  terugval gelden. In de praktijk komen HA-ingressverzoeken van loopback of de
  supervisor-netwerken en worden die al via het peer-adres toegestaan.
- **Lege ingressheaders** — een lege `x-ingress-path` of `x-hass-source` telt
  niet langer als vertrouwd; Python behandelt een lege headerwaarde ook als
  onwaar.

### Opgelost

- **Rust-bug**: de directe-poortbewaking ontbrak volledig; `direct_api` was
  alleen een ongebruikte instelling. De bewaking, supervisor-peerherkenning,
  Host-poortdetectie en `/api/health`-uitzondering zijn nu geport.
- **Rust-bug**: de server gebruikte geen peer-adres (`ConnectInfo`), waardoor
  loopback- en supervisorverkeer niet te onderscheiden was. De server start nu
  met `into_make_service_with_connect_info`.
- **Rust-bug**: `is_trusted_ingress` behandelde een aanwezige maar lege header
  als vertrouwd. Lege headerwaarden tellen nu niet mee.
- **Python-beveiligingsfout**: `x-ingress-path`/`x-hass-source` werden van elke
  client vertrouwd. Een directe client kon de Host-poortcontrole omzeilen door
  een andere Host-header en een ingressheader mee te sturen. Rust honoreert die
  headers niet meer van niet-supervisor-peers.
- **Python-beveiligingsfout**: de HTTP-middleware `direct_api_guard` beschermde
  `/ws/status` niet, omdat Starlette/FastAPI HTTP-middleware niet op
  WebSocket-routes toepast. Rust blokkeert de WebSocket-upgrade op de directe
  poort wel.
- **Rust-packaging**: de App-image zette `HEMS_OPTIONS_FILE` niet, waardoor
  `direct_api` en de HA-App-modus niet betrouwbaar te onderscheiden waren. De
  variabele is toegevoegd; standalone compose wist hem.

### Verwijderd

- Niets in deze ronde. De eerdere verwijderingen (declaratie-API/-export in
  0.2.5, losse `HABridgeAdapter` in 0.2.16, TLS-weigering en oude
  `oce_ev`/`opencore`-MQTT-identiteit in 0.2.18) blijven van kracht. De
  bestaande `options.json`-fallback buiten HA-App-modus is bewust behouden.

### Nog niet

- De multi-arch Docker-workflow via GitHub Actions (Dockerfile staat klaar; de
  workflow moet nog worden toegevoegd). DSMR P1, Solis, Marstek, Alfen, directe
  seriële RS485-poorten en Deye-testacties blijven op verzoek uitgesteld; de
  ERE/Joulo-koppeling en declaratie-export zijn bewust niet opgenomen.
- Home Assistant-discovery gebruikt rustls voor `wss://`, maar is end-to-end
  alleen met `ws://` getest.

### Tests

- 298 tests groen (`cargo test --workspace`), waaronder 8 nieuwe tests voor de
  directe-poortbewaking: guard uit, publieke health, Host-poort 8098 (ook vanaf
  loopback en met ingressheaders), loopback/supervisor-netwerken inclusief
  IPv4-mapped adressen, ingressheaders van niet-vertrouwde peers,
  `direct_api` met en zonder token, en lege ingressheaders.
- End-to-end in drie serverstanden:
  - **standalone** (geen `HEMS_OPTIONS_FILE`): `Host: example.local:8098` op
    `/api/status` en de WebSocket-upgrade werden toegestaan;
  - **HA-App, `direct_api` uit** (`HEMS_OPTIONS_FILE`, `admin_password`):
    `/api/health` op de directe poort gaf 200; `/api/status` op poort 8098 gaf
    403, ook met `X-Ingress-Path`; loopback en `host:8099` gaven 200; een
    ongeauthenticeerde schrijfactie kreeg eerst de auth-fout, met token kreeg
    de directe poort de 403-melding; WebSocket-upgrade op poort 8098 gaf 403,
    op loopback 101; `PUT /api/strategy` met token via de normale poort gaf
    200;
  - **HA-App, `direct_api` aan + token**: `/api/status` en de WebSocket-upgrade
    op poort 8098 gaven 200/101; schrijven bleef beheerderswerk.

## 0.2.18

_1 januari 2027_

### Nieuw

- **TLS voor de MQTT-export** — `hems-server/src/mqtt.rs` gebruikt nu rustls
  (ring) voor brokers met `tls: true`:
  - systeemcertificaten met een Mozilla-roots-fallback, zodat een ontbrekende
    platformcertificaatstore geen panic geeft;
  - `tls_insecure` volgt paho's `tls_insecure_set(True)`: de handtekening van de
    server wordt nog gecontroleerd, de certificaatketen en hostnaam niet;
  - dezelfde TLS-ondersteuning geldt voor de export én voor `POST /api/mqtt/test`;
  - het gedeelde TLS-transport staat in `hems-adapters/src/mqtt_tls.rs` en wordt
    ook door de Zigbee2MQTT-adapter gebruikt (één implementatie in plaats van
    een kopie).
- **MQTT-compatibiliteit met Python** — de export gebruikt weer dezelfde
  identiteit en topics als de Python-versie:
  - discovery-node `kden_ev_<asset>`, `unique_id`/`object_id` als
    `kden_ev_<asset>_<object>`, topic
    `homeassistant/{sensor|binary_sensor}/kden_ev_<asset>/<object>/config`;
  - state-topic `kden/ev/<asset>/state`, status-topic `kden/status`;
  - client-id's `kden-<device>-<asset>` en `kden-test-<tijd>`;
  - fabrikant `KD Energy Control`, model `HEMS EV-export` en de werkelijke naam
    van het EV-asset als apparaatnaam (in plaats van een vaste naam);
  - testpayload `{"ok":true,"source":"kd-energy-control"}`.
- **Volledige MQTT-statepayload** — de export bevat nu dezelfde velden als
  `_mqtt_payload` in Python: `power_w` (begrensd op ≥ 0), `charging`,
  `connected`, `soc_pct`, `status` (met de terugval `geen laadpaal` → `laden` →
  `verbonden` → `vrij`), `energy_total_kwh`, `energy_today_kwh` (lokale
  kalenderdag tot `now`), `session_energy_kwh` en `session_cost_eur` (meest
  recente sessie, ook een afgeronde; zonder sessie `0.0`). De energiewaarden
  worden niet langer afgerond voordat ze op MQTT verschijnen.
- **MQTT-configuratie zoals Python**:
  - standaard `topic_prefix: kden` en `device_name: KD Energy Control`;
  - prefixen worden getrimd en van omringende slashes ontdaan; een lege
    topic-prefix valt terug op `kden`;
  - `interval_s` wordt op 2–300 seconden begrensd.
- **Availability en levenscyclus**:
  - Last Will: de broker publiceert `offline` (QoS 1, retained) op
    `kden/status` als de verbinding onverwacht wegvalt;
  - bij herstarten, uitschakelen en stoppen publiceert de exporter zelf
    `offline` (retained) voordat hij disconnect;
  - de eventloop stopt nu actief via een disconnect en de publicatielus is
    onderbreekbaar; stoppen duurt normaal enkele tienden van een seconde in
    plaats van te wachten op het volgende brokerbericht of interval;
  - de statuspoller draait altijd, ook als MQTT bij de start uitstaat, en werkt
    `connected`, `last_publish` en `last_error` elke seconde bij. MQTT kan
    daardoor later via `PUT /api/config` worden aangezet zonder herstart;
  - bij uitschakelen gaat de status naar `enabled: false` en
    `connected: false`; de laatst bekende `last_publish` blijft staan.
- **MqttExporter-status** — `last_publish` en `last_error` worden nu echt
  bijgehouden; een mislukte verbinding (inclusief een geweigerd TLS-certificaat)
  verschijnt in `last_error` en verdwijnt weer na een geslaagde ConnAck.

### Opgelost

- **Python-bug**: de gedeelde prefix-validator liet een lege `discovery_prefix`
  terugvallen op `kden` in plaats van `homeassistant`, waardoor discovery naar
  het verkeerde topic zou gaan. Rust gebruikt voor de discovery-prefix nu
  `homeassistant` als terugval; de topic-prefix blijft `kden`.
- **Rust-bug**: de export weigerde `tls: true` volledig. TLS werkt nu, en een
  ongeldige TLS-configuratie levert een duidelijke foutmelding in
  `/api/mqtt/status` in plaats van een generieke weigering.
- **Rust-bug**: de export gebruikte `oce_ev_*`/`opencore-*` en de default
  `topic_prefix: opencore`/`device_name: OpenCore Energy Flow`, terwijl Python
  `kden_ev_*`/`kden-*` en `kden`/`KD Energy Control` gebruikt. Daardoor
  verschenen in Home Assistant dubbele/nieuwe entiteiten en werkte bestaande
  Python-discovery niet onveranderd verder, ondanks de compatibiliteitsclaim.
- **Rust-bug**: de payload miste `connected`, de statusfallback, de
  sessiewaarden bij ontbrekende sessie en gebruikte alleen een lopende sessie in
  plaats van de meest recente. `energy_today_kwh` rekende met UTC-middernacht
  (plus een uur) in plaats van de lokale kalenderdag tot nu.
- **Rust-bug**: `last_publish` bleef altijd `null` en `last_error` werd niet
  bijgewerkt; de statuspoller stopte bovendien wanneer MQTT bij de start uit
  stond, zodat later inschakelen nooit `connected` bijwerkte.
- **Rust-bug**: `MqttExporter.stop` zette alleen een vlag; de eventloop kon
  blijven wachten tot de broker iets stuurde en de publicatielus tot het
  volgende interval. Daardoor kon een configuratiewijziging of het uitzetten
  van MQTT lang hangen. Stoppen verbreekt nu actief de verbinding en is
  onderbreekbaar.
- **Rust-bug**: `POST /api/mqtt/test` gaf succes terug voordat de
  testpublicatie door de eventloop was verzonden; de client werd direct
  afgesloten. De test wacht nu tot de publicatie en disconnect verwerkt zijn.
- **Rust-bug**: `test_connection` en de export gebruikten een afwijkende
  client-id en testpayload; die zijn gelijkgetrokken met Python.

### Verwijderd

- De blokkade die `tls: true` in de MQTT-export weigerde is opgeheven.
- De oude, alleen in de Rust-versie gebruikte MQTT-identiteit `oce_ev_*`,
  client-id `opencore-*` en de oude Rust-defaults `topic_prefix: opencore` /
  `device_name: OpenCore Energy Flow` worden niet langer aangemaakt. Een
  bestaande `config.json` met expliciet `opencore` als topic-prefix wordt niet
  stil aangepast; zet die op `kden` voor dezelfde topics als Python. Nieuwe
  configuraties gebruiken `kden` en `KD Energy Control`.
- Verder is er in deze ronde niets verwijderd. De eerdere verwijderingen
  (declaratie-API/-export in 0.2.5, losse `HABridgeAdapter` in 0.2.16) blijven
  van kracht.

### Nog niet

- Directe-poort-bewaking (`direct_api` + supervisor-peerherkenning) en de
  multi-arch Docker-workflow. DSMR P1, Solis, Marstek, Alfen, directe seriële
  RS485-poorten en Deye-testacties blijven op verzoek uitgesteld; de
  ERE/Joulo-koppeling en declaratie-export zijn bewust niet opgenomen.
- Home Assistant-discovery gebruikt rustls voor `wss://`, maar is end-to-end
  alleen met `ws://` getest.

### Tests

- 290 tests groen (`cargo test --workspace`), waaronder 6 nieuwe tests:
  3 voor de MQTT-export (discovery-identiteit/topics, TLS-opties en
  startfouten), 1 voor de Python-equivalente slug, 1 voor het gedeelde
  rustls-transport en 1 voor de MQTT-configuratienormalisatie.
- End-to-end met een TLS-MQTT-broker (zelfondertekend certificaat):
  - `POST /api/mqtt/test` weigerde het certificaat zonder `tls_insecure`
    (`UnknownIssuer`) en slaagde met `tls_insecure: true`; de testpublicatie
    `{"ok":true,"source":"kd-energy-control"}` kwam op `kden/test`;
  - de exporter verbond met client-id `kden-kd_energy_control-ev`, Last Will
    `kden/status` = `offline` (QoS 1, retained), publiceerde `online`, 8
    discovery-topics onder `homeassistant/.../kden_ev_ev/...` met de juiste
    unique-id, apparaatnaam en fabrikant, en een statepayload op
    `kden/ev/ev/state` die overeenkwam met de actuele huisstatus;
  - `last_publish` en `last_error` werden bijgewerkt; na het uitzetten van
    `tls_insecure` verscheen de TLS-fout in `last_error`, na opnieuw inschakelen
    verdween die en kwam `online` terug;
  - uitschakelen publiceerde `offline`, duurde 0,2 s, zette status op
    `enabled: false`/`connected: false` en behield `last_publish`.

## 0.2.17

_1 januari 2027_

### Nieuw

- **Auto-SoC via Home Assistant** — port van
  `hems/runtime/vehicle_soc.py` en de bijbehorende runtime-integratie:
  - `VehicleSocState` en `VehicleSocService` met SoC, bereik, laadlimiet, bron,
    tijdstip, verouderingsvlag en foutmelding; time-out 10 s, verversingsdrempel
    `max(60 s, soc_refresh_s)` en veroudering na `soc_max_age_s`;
  - duidelijke fouten voor een ontbrekende SoC-entiteit, ontbrekende
    HA-inloggegevens, een geweigerd token, een onbekende entiteit, overige
    HTTP-fouten, een niet-numerieke waarde en een SoC buiten 0–100 %; de laatst
    bekende waarde blijft bewaard en de fout wordt in `status.vehicle_soc`
    getoond;
  - 30s-SoC-lus: leest de SoC van het actieve voertuigprofiel, leest de
    stekkerentiteiten en maakt de eerste aangesloten auto actief (met een
    geforceerde SoC-verversing voor dat profiel);
  - de huishoudstatus neemt een verse HA-SoC over van de laadpaal; een
    verouderde HA-SoC wordt alleen gebruikt als de laadpaal geen eigen SoC
    heeft, en overschrijft dan niet het laadlimiet of bereik. De laadpaal-SoC
    blijft de terugvaloptie;
  - `GET /api/vehicles/ha-entities` voor de EV-wizard: filtert op `%`/`km`,
    `battery`/`distance` en stekker-/laadstatus-binary-sensoren, en sorteert op
    `entity_id`;
  - gedeelde HA-inloggegevens (`HemsConfig::ha_credentials`) voor forecast,
    auto-SoC en de entiteitenlijst.
- **`status.vehicle_soc` en `status.active_vehicle`** — de status vult nu de
  volledige SoC-toestand, en `active_vehicle` volgt de door stekkerdetectie
  gekozen auto. Bij een expliciete keuze via `/api/ev/vehicle` of
  `/api/vehicles` verdwijnt de automatische override en wordt de SoC van de
  gekozen auto direct op de achtergrond opgehaald.
- **Deye-besturingsstatus in `status.battery_control`** — port van
  `DeyePlugin.control_status` en `DeyeRemoteController.status`:
  - velden `enabled`, `control_enabled`, `ready`, `reason`, `state`,
    `remote_active`, `requested_w`, `applied_w`, `last_pct`, `direction`,
    `watchdog_s`, `heartbeat_s`, `last_heartbeat`, `last_write`,
    `charge_limit_w`, `allow_grid_charge`, `mismatch_count`, `last_error` en
    `audit` (laatste 20 gebeurtenissen chronologisch);
  - de Deye-adapter houdt de laatste richting bij (`hold`, `charge`,
    `discharge`); de status kent de toestanden `disabled`, `not_started`,
    `offline`, `degraded`, `hold`, `active` en `idle`;
  - zonder Deye-adapter blijft `battery_control` `null`; de statuscache houdt
    de laatst bekende waarde vast zolang de Deye-adapter bestaat (ook als een
    poll de interne lock even vasthoudt) en wist hem pas als de adapter
    verdwijnt.
  - de Deye-diagnostiek bevat nu ook `control.direction`.
- **Effectief voertuigprofiel in de planner** — de planner gebruikt nu de
  werkelijke EV-toestand (inclusief het door stekkerdetectie gekozen profiel)
  voor laaddoel, minimum-SoC, vertrektijd, deadline en accucapaciteit. EV wordt
  alleen gepland in de slimme modus, met een aangesloten laadpaal die
  `SET_CURRENT` ondersteunt — zoals in Python.

### Opgelost

- **Python-bug**: `_ha_credentials` keek alleen naar de gedeelde HA-instellingen
  en de oude adapters `ha_bridge`/`weheat`. Bij een moderne universele
  `homeassistant`-adapter of `ha_entity` zonder globale HA-instellingen vond
  auto-SoC daardoor geen inloggegevens. Rust neemt alle vier de HA-adtypes mee
  en ondersteunt ook de tekstuele `verify_tls`-waarden (`"false"`, `"0"`,
  `"no"`, `"off"`) uit oude configs.
- **Python-bug**: bij een expliciete autokeuze werd de override wel gewist,
  maar niet de SoC van het nieuwe profiel opgehaald. Door de globale
  verversingsdrempel kon daardoor geruime tijd de SoC van de vorige auto
  worden getoond. Rust forceert na een keuze direct een SoC-verversing.
- **Python-bug**: het opslaan van voertuigprofielen via `PUT /api/vehicles`
  maakte een eerdere stekker-override niet schoon; de automatisch gekozen auto
  kon daardoor de gekozen configuratie-auto blijven overschrijven. Rust wist
  de override bij beide keuze-endpoints.
- **Rust-gat**: de planner gebruikte nog de vlakke `ev.target_soc_pct`,
  `ev.minimum_soc_pct`, `ev.battery_capacity_kwh` en `ev.deadline_hard` in
  plaats van het effectieve voertuigprofiel, en zette de EV-planning niet uit
  in snelle modus of bij een losgekoppelde/onbestuurbare laadpaal. Beide zijn
  gelijkgetrokken met Python.
- **Rust-robuustheid**: `battery_control` kon kort `null` worden wanneer de
  Deye-poll de interne statuslock vasthield. De cache overschrijft een bekende
  status niet meer met een tijdelijke `None`.

### Verwijderd

- Niets in deze ronde. De eerdere verwijderingen (declaratie-API/-export in
  0.2.5 en de losse `HABridgeAdapter` in 0.2.16) blijven van kracht.

### Nog niet

- TLS voor de MQTT-export; directe-poort-bewaking; multi-arch Docker-workflow.
  DSMR P1, Solis, Marstek, Alfen en Deye-testacties blijven op verzoek
  uitgesteld; de ERE/Joulo-koppeling en declaratie-export zijn bewust niet
  opgenomen.
- HA-discovery en de nieuwe HA-entiteitenroute zijn end-to-end getest met
  `http://`; de `wss://`-route (rustls) is aanwezig maar niet tegen een
  TLS-Home-Assistant getest.

### Tests

- 284 tests groen (`cargo test --workspace`), waaronder 14 nieuwe tests:
  7 voor de auto-SoC-service en de HA-entiteitenlijst (lezen, ongeldige
  entiteit, fout met behoud van de laatste waarde en veroudering, rate-limit,
  stekkerdetectie, filtering/sortering en ontbrekende inloggegevens),
  4 voor de HA-SoC in de huishoudstatus (vers, verouderd, laadpaal-SoC en
  bronkeuze), 2 voor de gedeelde HA-inloggegevens en 1 voor de EV-parameters
  van de planner. De Deye-test controleert nu ook de `control_status`-vorm.
- End-to-end met mock-Home-Assistant: `/api/vehicles/ha-entities` gaf de
  9 bruikbare entiteiten; met de Volvo aan de stekker werd die automatisch
  actief met 48,6 % / 120 km / doel 90 % (huisstatus 69 kWh), en na
  loskoppelen en kiezen van de Tesla stond binnen 0,8 s 62 % / 173 km /
  doel 80 % (huisstatus 75 kWh) op de nieuwe auto. Daarna de profielen en
  HA-instellingen hersteld.
- End-to-end met mock-Modbus: Deye toegevoegd met besturing aan; diagnostics
  toonde `ready`, `state: idle`, `direction: hold`, `watchdog_s: 60`,
  `heartbeat_s: 15` en de meting 300 W / 67 %. `status.battery_control` kwam
  binnen 1 s beschikbaar en werd na verwijderen van de Deye-adapter weer
  `null`; de oorspronkelijke accuconfiguratie is hersteld.

## 0.2.16

_1 januari 2027_

### Nieuw

- **Migratie van legacy Home Assistant-adapters** — port van
  `HemsConfig._migrate_home_assistant` (draait bij het laden van de config en
  bij `PUT /api/config`):
  - `ha_bridge`, `weheat` en `ha_entity`-adapters worden omgezet naar de
    universele `homeassistant`-adapter;
  - als de globale `home_assistant.url`/`token` leeg zijn, worden ze gevuld uit
    de eerste legacy-adapter (inclusief `verify_tls`);
  - legacy-adapters met dezelfde URL en hetzelfde token worden samengevoegd
    met een bestaande universele adapter of met elkaar; dubbele adapters
    verdwijnen en hun assets verhuizen naar de doeladapter;
  - adapterbrede `entities` worden per asset omgezet (`_legacy_ha_entities`):
    netmeter `grid_power` → `power`, `grid_import_energy`/`grid_export_energy`
    → `import_energy`/`export_energy`; PV `pv_power` → `power`; accu
    `battery_power`/`battery_soc`; EV `ev_power`/`ev_soc`/`ev_connected`/
    `ev_switch`; stekker `plug_*`; warmtepomp `hp_*` ongewijzigd;
  - adapterbrede `services` worden op de assets overgenomen;
  - adapters zonder URL/token (of zonder assets) blijven ongemoeid, net als in
    Python.
- **Legacy-plugins `ha_bridge` en `ha_entity`** — manifesten, live
  discovery/preview, wizard-assets, toevoegen en bewerken:
  - `ha_bridge`: integratie/apparaat kiezen, automatische warmtepomp-mapping,
    alleen-lezen warmtepomp-asset en automatische primaire warmtepomp;
  - `ha_entity`: apparaat kiezen, automatisch stekkervoorstel
    (`suggest_mapping`), vermogen/energie/schakelaar in de preview,
    mappingkeuze, servicesvoorstel en capability-afstemming op de gekozen
    mapping;
  - beide plugins maken direct de **universele `homeassistant`-adapter** aan
    en gedragen zich daarna als de universele HA-plugin; de bestaande
    frontend werkt ongewijzigd.
- **Configuratie-compatibiliteit**: bestaande `config.json`-bestanden met
  oude HA-adapters werken na het laden direct met de universele adapter; de
  migratie is ook end-to-end getest via `PUT /api/config`.

### Opgelost

- **Python-bug**: het `ha_bridge`-manifest miste `skip_model`, waardoor de
  wizard een lege modelstap toonde zonder keuzes. De Rust-manifest zet
  `skip_model` en slaat die stap over.
- **Python-inconsistentie**: legacy-adapters werkten in de eerste sessie na
  toevoegen via `HABridgeAdapter`, maar na een herstart via de universele
  adapter. Daardoor verschilden toestanden en schrijfacties tussen de eerste
  sessie en daarna. Rust migreert direct, zodat gedrag en configuratie vanaf
  het toevoegen consistent zijn.
- **Veilige modus**: omdat legacy-plugins nu direct de universele adapter
  gebruiken, worden schrijfacties via de vroegere `ha_bridge`/`ha_entity`-route
  ook door de veilige modus geblokkeerd. Python's `HABridgeAdapter` had geen
  `safe_mode`-controle.

### Verwijderd

- **`HABridgeAdapter` niet afzonderlijk geport** (`hems/adapters/ha_bridge.py`,
  ca. 818 regels). De legacy-plugins en oude configs gebruiken in Rust direct
  de universele `homeassistant`-adapter, net als Python na zijn migratie.
  Daarmee zijn de functies komen te vervallen die alleen in de losse
  legacy-adapter bestonden:
  - adapterbrede `entities`/`services` (nu per asset);
  - schrijfacties voor accu-`SET_POWER`, EV-`SET_CURRENT`/
    `SET_CHARGING_PROFILE` en PV-`CURTAIL` via adapterbrede services;
  - extra HABridge-specifieke warmtepompvelden (water in/uit, lucht in/uit,
    debieten en energietellers in `extra`).
  - In Python zijn deze alleen actief in de eerste sessie na toevoegen; bij de
    eerstvolgende configuratie-laad/Herstart migreert Python de adapter zelf
    naar `HomeAssistantAdapter`, die deze schrijfacties en velden evenmin
    ondersteunt. `SET_ON_OFF` voor stekker, warmtepomp en EV blijft via de
    universele adapter werken.

### Nog niet

- `vehicle_soc` (EV-SoC via HA) en `battery_control` (Deye); TLS voor de
  MQTT-export; directe-poort-bewaking; multi-arch Docker-workflow. DSMR P1,
  Solis, Marstek, Alfen en Deye-testacties blijven op verzoek uitgesteld; de
  ERE/Joulo-koppeling en declaratie-export zijn bewust niet opgenomen.
- HA-discovery is end-to-end getest met `http://` en `ws://`; de
  `wss://`-route (rustls) is aanwezig maar niet tegen een TLS-Home-Assistant
  getest.
- De dynamische capability van Python (`set_on_off` weghalen als de HA-URL of
  het token ontbreekt) heeft geen Rust-equivalent: de contracten volgen de
  assetconfiguratie en een commando zonder verbinding geeft een foutmelding.

### Tests

- 270 tests groen (`cargo test --workspace`), waaronder 8 nieuwe tests:
  configuratiemigratie (ha_entity, groeperen op URL/token, globale
  inloggegevens en `verify_tls`, ontbrekende inloggegevens en oude
  Weheat-entities), de previews voor `ha_bridge` en `ha_entity`, de
  manifesten/assets van beide legacy-plugins en het toevoegen van
  `ha_bridge`/`ha_entity` via de setup-API (inclusief primaire warmtepomp en
  capability-afstemming).
- End-to-end met mock-Home-Assistant: `ha_bridge`-discovery en -mapping,
  toevoegen (`ha_eheatwp1`, `heat_pump_3`), meting (812,5 W, COP 3,94) en
  primaire warmtepomp; `ha_entity`-preview (mapping, 50,5 W / 5,7 kWh /
  `on`), toevoegen (`ha_llyplug1`, `plug_2`), meting en `SET_ON_OFF 0` →
  `switch.turn_off`; migratie via `PUT /api/config` van een legacy
  `ha_bridge`-adapter: samengevoegd in de bestaande universele adapter, het
  asset `legacy_grid` kreeg de omgezette entities en services en meting
  1500 W / 1234,5 kWh / 3 fasen; daarna alles opgeruimd en de oorspronkelijke
  HA-instellingen en primaire warmtepomp hersteld.

## 0.2.15

_1 januari 2027_

### Nieuw

- **Home Assistant-discovery** — port van `hems/plugins/ha_bridge/discovery.py`:
  - URL-kandidaten in dezelfde volgorde als Python: `host` → `:8123` en
    poort 80; `http://host` → poort 80 en `:8123`; een expliciete poort of
    `https://` → alleen die URL;
  - integraties en apparaten via de WebSocket-registry
    (`config/entity_registry/list`, `config/device_registry/list`) plus
    `GET /api/states`; groepering per platform/apparaat met `entity_count`,
    apparaatnaam, fabrikant en model, gesorteerd op platform en naam;
  - apparaatdetails met entiteiten (friendly name, `translation_key`,
    `unique_id`, `device_class`, eenheid, staat en `entity_category`);
    diagnostische en configuratie-entiteiten worden uitgesloten;
  - duidelijke fouten bij een geweigerd token, onbereikbare Home Assistant,
    time-outs (10 s) en registryfouten. De WebSocket-client gebruikt
    `tokio-tungstenite` met rustls (systeemcertificaten met
    Mozilla-roots-fallback).
- **Home Assistant-mapping** — port van `mapping.py` en de mappinghulpjes uit
  de HA-plugins:
  - Weheat-`translation_key`s (`power_input`, `power_output`, `cop`,
    temperaturen, …) met terugval op naamwoorden; totalen (COP,
    `electricity_used`, `energy_output`) alleen op een exacte slug of suffix;
  - samenvatting voor de preview (elektrisch/warmtevermogen, COP, aanvoer,
    buiten);
  - universele mapping voor slimme stekker, netmeter, EV en warmtepomp op
    `device_class`/eenheid en Nederlandse of Engelse naamhints, met
    schakelservices voor stekkers.
- **Universele Home Assistant-adapter** (`homeassistant`) — port van
  `hems/adapters/homeassistant.py`:
  - één HA-verbinding voor meerdere assets, elk met eigen `entities` en
    `services` in de asset;
  - één `GET /api/states`-call voor alle entiteiten, cache met
    `min_interval_s` (2 s), `stale_after_s` (60 s), time-out 8 s en
    `verify_tls`;
  - toestanden voor netmeter (inclusief `MeterReading`), PV, accu, EV, slimme
    stekker en warmtepomp (vermogen, COP, seizoens-COP, temperaturen, RPM,
    compressor en toestand);
  - `SET_ON_OFF` via `POST /api/services/{domain}/{service}`: services uit de
    assetconfiguratie of afgeleid uit het entiteitsdomein
    (switch/light/fan/input_boolean); stekker (`plug_switch`), warmtepomp
    (`hp_on`) en EV (`ev_switch`); veilige modus blokkeert; nette fouten bij
    een ontbrekende entiteit/service of HTTP-fout;
  - diagnostiek met URL, gecachete entiteiten en laatste succesvolle poll;
    het token wordt afgeschermd.
- **Weheat-plugin** — port van `hems/plugins/weheat/plugin.py`: alleen
  Weheat-apparaten via Home Assistant, automatische warmtepomp-mapping,
  alleen-lezen warmtepomp (`measure_power`, `measure_energy`,
  `read_temperature`), overnemen van de gedeelde HA-URL/token, primaire
  warmtepomp en een wizard met live discovery en bewerken.
- **Home Assistant-plugin (universeel)** — port van
  `hems/plugins/homeassistant/plugin.py`: kies een integratie/apparaat en een
  apparaattype (slimme stekker, netmeter, EV-lader of warmtepomp), automatische
  entity-mapping met keuzelijst voor correctie, toevoegen en bewerken, plus
  `POST /api/setup/homeassistant/{adapter_id}/assets` om extra apparaten aan
  dezelfde HA-verbinding toe te voegen.
- **Wizard en setup-API**: manifesten met `setup.mode = "discover"`,
  review-assets op basis van de ontdekte apparaatnaam en mapping, en
  preview/complete/edit voor beide plugins. De bestaande frontend
  (`runSetupDiscovery`, mappingkeuze en `openHaAssetWizard`) werkte hiervoor
  al en is ongewijzigd.

### Opgelost

- **Python-bug**: de universele Home Assistant-plugin stelde bij het toevoegen
  van een warmtepomp `config.heat_pump.asset_id` niet in. De primaire
  warmtepomp bleef daardoor de oude (bijvoorbeeld de simulator), zodat
  thermal state, planner en DeviceRegistry de verkeerde pomp gebruikten. Rust
  stelt de eerste HA-warmtepomp als primair in.
- **Python-bug**: HA-assets kregen voor elk type `phases = 1`; een netmeter via
  Home Assistant (P1-meter) werd zo als 1-fase behandeld. Rust geeft
  HA-netmeters 3 fasen; de overige HA-assets blijven op 1 fase.
- **Python-bug**: de universele HA-plugin nam de globale
  `home_assistant.verify_tls` niet over (Weheat deed dat wel), waardoor een
  Home Assistant met een zelfondertekend certificaat en `verify_tls: false`
  via de universele plugin toch faalde. Beide HA-plugins nemen de instelling
  nu bij toevoegen over.
- **Pariteit**: bij het toevoegen van een universele HA-slimme stekker worden
  de capabilities direct op de gekozen mapping afgestemd (alleen
  `measure_power`, `measure_energy` en `set_on_off` die daadwerkelijk gekoppeld
  zijn), net als Python's `configure_config`. Bij bewerken wordt de mapping
  alleen op de enige asset toegepast; bij meerdere assets blijft de mapping per
  asset leidend.
- **Robuustheid**: de WebSocket-discovery gebruikt time-outs en een
  rustls-client met systeemcertificaten en een Mozilla-fallback, zodat
  ontbrekende platformcertificaten geen panic veroorzaken. Token- en
  registryfouten worden als gewone foutmelding teruggegeven.

### Verwijderd

- Niets verwijderd in deze ronde.

### Nog niet

- **`ha_bridge`** (`HABridgeAdapter` met services voor batterij-`SET_POWER`,
  EV-stroom, PV-curtailment en extra accu-/EV-toestanden) en **`ha_entity`**
  (Home Assistant-entiteit voor één slimme stekker) zijn nog niet opgenomen;
  de manifesten en plugins daarvoor ontbreken nog.
- `vehicle_soc` (EV-SoC via HA) en `battery_control` (Deye); TLS voor de
  MQTT-export; directe-poort-bewaking; multi-arch Docker-workflow. DSMR P1,
  Solis, Marstek, Alfen en Deye-testacties blijven op verzoek uitgesteld; de
  ERE/Joulo-koppeling en declaratie-export zijn bewust niet opgenomen.
- HA-discovery is end-to-end getest met `http://` en `ws://`; de
  `wss://`-route (rustls) is aanwezig maar niet tegen een TLS-Home-Assistant
  getest.
- De dynamische capability van Python (`set_on_off` weghalen als HA-URL of
  token ontbreekt) heeft geen Rust-equivalent: de contracten volgen de
  assetconfiguratie en een commando zonder verbinding geeft een foutmelding.

### Tests

- 262 tests groen (`cargo test --workspace`), waaronder 18 nieuwe tests:
  HA-discovery (URL-kandidaten, integraties/apparaten via mock-HA met REST en
  WebSocket, diagnostic-filter, token- en verbindingsfouten), HA-mapping
  (translation keys, naamfallback, exact-only totalen, samenvatting,
  universele mapping/services), de universele HA-adapter (meerdere assets uit
  één `/api/states`-call, netmeter, cache en ontbrekende entiteit,
  `SET_ON_OFF` via services, aangepaste services en HTTP-fout), de previews
  voor Weheat en Home Assistant, de manifesten/assets en de server-setup
  (Weheat toevoegen, universele HA-stekker en -warmtepomp inclusief primaire
  warmtepomp, slimme-stekker-capabilities op basis van de mapping, en het
  bewerken van de mapping).
- End-to-end met een mock-Home-Assistant (REST + WebSocket, 16 entiteiten en
  3 apparaten): plugins en categorieën; Weheat-discovery (9 entiteiten),
  preview (8 velden; 812,5 W / 3200 W / COP 3,94 / 34,6 °C / 8,5 °C), verkeerd
  apparaat en fout token; toevoegen (`weheat_eheatwp1`, `heat_pump_2`),
  meting, primaire/alleen-lezen descriptor en diagnostiek; universele
  HA-stekker (mapping, toevoegen `homeassistant_llyplug1` / `ha_1`, meting
  123,4 W / 5,6 kWh, `SET_ON_OFF` uit en aan → `switch.turn_off`/`turn_on` met
  het juiste `entity_id`); mapping bewerken zonder tokenverlies
  (`set_on_off` verdwijnt, alleen vermogen); extra netmeter toevoegen aan
  dezelfde adapter (`ha_9`, 1500 W / 1234,5 kWh, 3 fasen) terwijl de stekker
  blijft werken; foutpaden (404/400); daarna alles opgeruimd en de
  oorspronkelijke HA-instellingen en primaire warmtepomp hersteld.

## 0.2.14

_1 januari 2027_

### Nieuw

- **Zigbee2MQTT-adapter** — port van `hems/plugins/zigbee2mqtt/`
  (`adapter.py`, `mapping.py`, `plugin.py`):
  - MQTT-verbinding (rumqttc/rustls) met `host`, `port` (standaard 1883),
    optioneel `username`/`password` en `tls`/`tls_insecure`; abonneert op het
    state-topic (`<base_topic>/<friendly_name>`), het availability-topic en
    `<base_topic>/bridge/state` (QoS 1);
  - configureerbare `base_topic` (standaard `zigbee2mqtt`), `friendly_name`,
    `state_topic`, rol `plug`/`switch`/`meter`, veldnamen `state_field`,
    `power_field`, `energy_field`, `current_field` en `stale_after_s`
    (standaard 300 s, minimaal 30 s); waarden uit `assets[0].options` hebben
    voorrang zoals in Python;
  - payloadmapping: JSON-objecten (ongeldige JSON wordt genegeerd), getallen
    en numerieke strings, schakelaarstanden (`true`/`false`, getallen,
    `ON`/`OPEN`/`TRUE`/`1`) en availability/bridge `online`/`offline`;
  - gebeurtenisgestuurde verbinding met automatische herverbinding en
    backoff 1 → 30 s (als paho's `reconnect_delay_set`), gezondheid
    Onbekend → Online/Offline, verouderingsdetectie en een status per asset
    met `values`, `switch_on`, `friendly_name` en `state_topic` in `extra`;
  - `SET_ON_OFF` publiceert `{state_field: "ON"|"OFF"}` met QoS 1 op het
    state-topic en wacht maximaal 5 s op bevestiging in een state-bericht;
    veilige modus blokkeert schakelacties; niet-verbonden of niet-schakelbare
    apparaten geven duidelijke fouten;
  - live preview (`POST /api/setup/preview`): verbindt met de broker,
    abonneert op state + bridge/state, wacht maximaal 4 s en toont state,
    vermogen, energie, spanning, stroom, linkquality en `switch_on`; dezelfde
    meldingen als Python, met een verbindingstimeout van 3 s zodat een
    onbereikbare broker als "preview mislukt" wordt gemeld;
  - pluginmanifest (`smart_plug`, `setup.skip_model`, MQTT-transport 1883,
    capabilities `measure_power`/`measure_energy`/`set_on_off`, contract
    `set_on_off`), standaard slimme-stekkerasset (naam = friendly name, fase 1,
    maximaal 16 A / 3680 W) en setup-API voor preview, toevoegen en bewerken;
    bij rol `meter` verdwijnt `set_on_off` uit de asset-capabilities, bij
    `plug`/`switch` wordt die toegevoegd. Bij bewerken worden rol en velden ook
    op de bestaande assets toegepast.
- **TLS voor Zigbee2MQTT** — rustls (ring) met de systeemcertificaatstore en
  een Mozilla-roots-fallback (`webpki-roots`); `tls_insecure` schakelt de
  certificaatketen- en hostnaamcontrole uit (de handtekeningcontrole blijft
  aan), zoals paho's `tls_insecure_set(True)`.
- **Frontend** — "Wijzig setup" vult bij een bestaande Zigbee2MQTT-adapter nu
  MQTT-gebruiker/wachtwoord, TLS, basis-topic, friendly name, rol en
  state-/vermogens-/energieveld vooraf in; de standaardpoort bij bewerken is
  1883.

### Opgelost

- **Python-bug**: de adapter markeerde de verbinding als verbonden zodra
  paho's `on_connect` werd aangeroepen, dus ook bij een geweigerde CONNACK
  (verkeerde inloggegevens). De Rust-adapter is pas verbonden na een
  geaccepteerde CONNACK.
- **Python-bug**: bij `availability`/`bridge/state` = `offline` bleef de
  adaptergezondheid op Online staan terwijl de meting offline was. De
  Rust-adapter zet de gezondheid dan op Offline ("niet beschikbaar") en
  herstelt die pas bij `online` met recente state.
- **Python-bug**: bij het bewerken van een Zigbee2MQTT-apparaat vulde de
  wizard de eigen velden niet in, waardoor opslaan de friendly name, het
  basis-topic en de rol naar standaardwaarden terugzette. Nu worden ze uit de
  bestaande adapteropties gevuld.
- **Wizard-review**: `POST /api/setup/assets` stelt voor Zigbee2MQTT nu de
  friendly name en rol voor in plaats van altijd "Zigbee2MQTT stekker", zodat
  de reviewstap de juiste apparaatnaam toont en opslaan de friendly name niet
  overschrijft.
- **Crash vermeden**: `rumqttc` 0.24 laat `TlsConfiguration::default()`
  panieken wanneer de platformcertificaten niet geladen kunnen worden
  (bijv. in een sandbox of container). De Rust-adapter bouwt de rustls-config
  zelf, vangt die fout af en gebruikt dan de Mozilla-roots; `tls: true` kan de
  server niet meer laten crashen.
- **Robuustheid**: een verbroken MQTT-verbinding wordt eenmalig als
  waarschuwing gelogd en automatisch hersteld met backoff; de Python-adapter
  logde asynchrone verbindingsfouten niet.

### Verwijderd

- Niets verwijderd in deze ronde.

### Nog niet

- Adapters Weheat en universele HA-entiteiten; `vehicle_soc` (EV-SoC via HA)
  en `battery_control` (Deye); **TLS voor de MQTT-export** (de
  Zigbee2MQTT-adapter heeft sinds deze versie wel TLS); directe-poort-bewaking;
  multi-arch Docker-workflow. DSMR P1, Solis, Marstek, Alfen en
  Deye-testacties blijven op verzoek uitgesteld; de ERE/Joulo-koppeling en
  declaratie-export zijn bewust niet opgenomen.
- De standaard-CA-validatie van TLS is getest via de Mozilla-roots-fallback
  (de sandbox kon de Windows-store niet lezen) en niet tegen een publieke
  broker; een geweigerd zelfondertekend certificaat en `tls_insecure` zijn wel
  end-to-end getest.
- De dynamische capability van Python (`set_on_off` weghalen zolang de broker
  niet verbonden is) heeft geen Rust-equivalent: de apparaatcontracten volgen
  de rol (plug/switch schakelbaar, meter niet) en een commando zonder
  verbinding geeft "Zigbee2MQTT is niet verbonden".

### Tests

- 244 tests groen (`cargo test --workspace`), waaronder 8 nieuwe tests:
  mapping (topics, payload, getallen, schakelaarstanden, availability),
  adapter tegen mock-MQTT-broker (abonneren op drie topics, retained/state,
  availability en bridge offline/online, `SET_ON_OFF` aan/uit met publicatie
  en bevestiging), foutpaden/veilige modus/niet verbonden, start zonder host
  of friendly name, live preview (state, timeout, onbereikbare broker),
  TLS-opties zonder panic, setup/attach met rollen en opties en de
  wizard-review (friendly name/rol in voorgestelde assets).
- End-to-end met mock-MQTT-broker (retained berichten): plugin en categorie
  `smart_plug`, preview met state (812,5 W / 12,5 kWh / 3,2 A) en onbekende
  friendly name ("Geen state ontvangen ..."), toevoegen (`zigbee2mqtt`, asset
  `plug_2` met naam `wasmachine_plug`), meting en diagnostiek, availability
  offline/online, `SET_ON_OFF 1` → publicatie `{"state":"ON"}` en bevestiging
  "Zigbee2MQTT ON", `SET_ON_OFF 0` → `{"state":"OFF"}` en "Zigbee2MQTT OFF",
  bewerken naar rol `meter` (commando afgewezen: "ondersteunt set_on_off niet
  volgens het devicecontract", meten blijft), terug naar `plug` (schakelen
  werkt weer), daarna adapter/assets opgeruimd.
- End-to-end over TLS met een zelfondertekend certificaat: preview zonder
  `tls_insecure` → "invalid peer certificate: UnknownIssuer"; met
  `tls_insecure` → state 700 W; toevoegen, meting, diagnostiek en
  `SET_ON_OFF` → "Zigbee2MQTT ON" over TLS; daarna opgeruimd.

## 0.2.13

_1 januari 2027_

### Nieuw

- **Generieke Modbus-adapter** — port van `hems/adapters/modbus.py` en de
  plugin:
  - configureerbare lees- en schrijfregisters (`read_points`/`write_points`)
    met `holding`- en `input`-registers en coil-schrijfacties, plus
    SunSpec-ondersteuning (compacte `sunspec`, `sunspec_points` en de oude
    `sunspec_power_address`/`sunspec_soc_address`-velden); de SunSpec
    Common-Model-header (`SunS` op 40000) wordt bij verbinden gecontroleerd en
    een afwijkende header geeft alleen een waarschuwing;
  - datatypen `uint16/int16/uint32/int32/uint64/int64/float32/float64`
    (met aliassen) en schaal/woordvolgorde (`big`/`little`), inclusief
    twee-complement en bereikcontrole bij coderen;
  - achtergrondpoll met herverbinden en exponentiële backoff, puntfouten
    zonder de hele meting te verliezen (alleen bij álle falende punten gaat de
    adapter offline), verouderingsdetectie (`stale_after_s`), apparaatstatus
    per asset (`points` in `extra`) en een netmeter-`MeterReading` voor
    `grid_meter`-assets;
  - batterij `SET_POWER` wordt begrensd op `limits.max_charge_w`/
    `max_discharge_w` en via het schrijfregister (`power`/`battery_power`/
    `setpoint`) geschreven; PV `CURTAIL` gebruikt `curtail`/`power_limit`/
    `power`; `SET_ON_OFF` op een batterij wordt met de Python-uitleg geweigerd;
  - **WriteGuard** (port van `write_guard.py`): alleen bij wijziging,
    minimaal interval, hysteresis/dode band en maximum schrijfacties per uur,
    met auditlog en `last_reason` voor overgeslagen schrijfacties;
  - pluginmanifest (capaciteiten `measure_power`, `measure_energy`, `read_soc`,
    `set_power`, `curtail`; contracten `set_power` met `setpoint`/readback en
    `curtail`), apparaatregister, setup-API (`preview`/`complete`/edit) met
    JSON-registerpunten en `asset_kind` (`battery`, `pv_inverter`,
    `grid_meter`), standaard accu-asset en automatische primaire accu-instelling.
- **Modbus-client uitgebreid** met functiecode 04 (input-registers lezen) en
  functiecode 05 (coil schrijven) voor de generieke adapter.

### Opgelost

- Geen Python-fout in dit blok gevonden. De bestaande eigenaardigheden zijn
  overgenomen; als kleine aanvulling worden naast de Python-kinds ook
  `battery_energy_kwh` en `soc`/`temperature`-aliassen als energiewaarde
  herkend.

### Verwijderd

- Niets verwijderd in deze ronde.

### Nog niet

- Adapters Weheat, Zigbee2MQTT en HA-entiteiten; `vehicle_soc`/
  `battery_control`; MQTT-TLS; directe-poort-bewaking; multi-arch
  Docker-workflow. De generieke Modbus-adapter wordt via de setup-API of
  `config.json` met JSON-registerpunten geconfigureerd; de bestaande
  wizardvelden (host/poort/unit) zijn niet toereikend voor registerpunten
  (de Python legacy-plugin had hiervoor evenmin wizardondersteuning).

### Tests

- 236 tests groen (`cargo test --workspace`), waaronder 7 nieuwe tests:
  WriteGuard (interval/hysteresis/quota/reset), decode/encode-round-trip voor
  alle datatypen en woordvolgorde, foutgevallen, SunSpec/point-builders,
  Modbus-adapter tegen mock-Modbus (FC03/FC04/FC05/FC06, begrenzen,
  schrijfguard) en setup/attach van accu- en PV-varianten.
- End-to-end met mock-Modbus: preview (3 lees-, 1 schrijfpunt) en complete
  (`modbus`, asset `battery_2` primair); meting 1500 W / 55,5 % / 25,0 °C uit
  holding- én input-registers; descriptor `set_power` (`setpoint`, readback);
  `SET_POWER 9000` → begrensd 3000 W via FC06; dezelfde waarde opnieuw →
  overgeslagen (`waarde ongewijzigd`); 3020 W → overgeslagen (dode band);
  `-5000 W` → -4000 W (int16 61536); `SET_ON_OFF` op de accu afgewezen;
  daarna adapter/asset opgeruimd en de oorspronkelijke accuconfiguratie
  hersteld.

## 0.2.12

_1 januari 2027_

### Nieuw

- **SG-Ready-adapter** — port van `hems/adapters/sg_ready.py` en de plugin:
  - vier standen via twee potential-vrije relais: 1 blokkeren (uit/uit),
    2 normaal (uit/aan), 3 boost (aan/uit) en 4 nood (aan/aan);
    `mode_relays` is configureerbaar en `services` kan per relais een eigen
    Home Assistant-service kiezen (standaard `switch.turn_on`/`turn_off`);
  - schakelt via `POST {url}/api/services/{domain}/{service}` met
    Bearer-token en `{"entity_id": …}`; ondersteunt `timeout_s` en
    `verify_ssl`; de gezondheid gaat van Onbekend naar Online of Degraded;
    de status toont `sg_ready_state`, `relay_1`, `relay_2` en `configured`;
  - de plugin heeft capabilities `set_on_off`, `sg_ready` en
    `read_temperature`, commandocontracten `set_on_off` en `sg_ready`
    (standen 1..4), categorie `heat_pump`, wizardvelden voor URL, token en
    beide relais, en een standaard warmtepomp-asset;
  - `POST /api/setup/preview` valideert URL/token/relais en levert de
    relais-mapping; `POST /api/setup/complete`, `PUT /api/setup/devices/{id}`
    en het apparaatregister ondersteunen SG-Ready; bij toevoegen wordt de
    SG-Ready-warmtepomp automatisch de primaire warmtepomp;
  - `SET_ON_OFF` wordt naast `SG_READY` ondersteund: aan → stand 2 (normaal),
    uit → stand 1 (blokkeren). Daardoor kunnen planner, dead-man én taken de
    adapter aansturen.

### Opgelost

- **Python-bug**: het SG-Ready-manifest noemde de standen `0..3`, terwijl de
  adapter alleen `1..4` accepteert; het Rust-manifest gebruikt `1..4`.
- **Python-bug**: de plugin adverteert `SET_ON_OFF` in manifest en
  commandocontract, maar de Python-adapter weigerde die actie. De Rust-adapter
  vertaalt aan/uit naar de veilige standen 2/1.
- De Rust-planner stuurde bij een warmtepomp met alleen SG-Ready de ongeldige
  stand `0`; dat is nu `1` (blokkeren) of `2` (normaal).
- De Python legacy-SG-Ready-plugin had geen standaardasset of preview; de
  Rust-plugin levert een warmtepomp-asset en wizardvelden.

### Verwijderd

- Niets verwijderd in deze ronde.

### Nog niet

- Adapters Weheat, Zigbee2MQTT, HA-entiteiten en generieke Modbus;
  `vehicle_soc`/`battery_control`; MQTT-TLS; directe-poort-bewaking;
  multi-arch Docker-workflow.

### Tests

- 229 tests groen (`cargo test --workspace`), waaronder 4 nieuwe tests
  (SG-Ready: modustabel, relais via mock-Home Assistant inclusief
  `SET_ON_OFF`, ongeldige commando's en een niet-geconfigureerde adapter; en
  setup/attach van adapter, opties en primaire warmtepomp).
- End-to-end met mock-Home Assistant: preview en complete (`sg_ready`,
  asset `heat_pump_2` als primaire warmtepomp), descriptor met contracten
  `set_on_off` en `sg_ready` 1..4, begintoestand 2 (relais 0/1);
  `SG_READY 4` → twee `POST /api/services/switch/turn_on` met Bearer-token en
  juiste entity-ID's, status stand 4/relais aan/health online; `SET_ON_OFF 0`
  → twee `turn_off` en stand 1; ongeldige stand 0 afgewezen zonder HA-calls;
  `SET_ON_OFF 1` → stand 2; taak `hp_set_on aan` (zonder planner) →
  SetOnOff-taakcommando en stand 2; taak verwijderen → herstel naar stand 1;
  daarna adapter/asset opgeruimd en de simulator-warmtepomp weer primair.

## 0.2.11

_1 januari 2027_

### Nieuw

- **Accu-doelstelling en LFP-kalibratie** — port van de doel- en
  kalibratielogica uit `runtime/engine.py`:
  - **dynamisch doel**: kiest een venster op vermeden kosten (prijs × netto
    afname × haalbaarheidsdekking), controleert de haalbaarheid met de huidige
    SoC, laadtijd, efficiëntie, toegestane netlading en maximale laadprijs en
    zet harde doelparameters (`battery_target_kwh`, `battery_target_index`,
    `battery_target_hard`, max. laadprijs 0) in de plannerinvoer; respecteert
    `target_window_h`, `target_margin_pct`, `target_include_ev` (energiebehoefte
    van de auto als de vertrektijd in het venster valt) en historisch
    warmtepompvermogen per weekdag/uur/minuut over 14 dagen; zelfconsumptie
    activeert het doel ook zonder de vlag; zonder MILP volgt een duidelijke
    reden; een te koude/warme accu blokkeert het doel;
  - **kalibratie**: `calibration_enabled`, `calibration_interval_days`,
    `calibration_hold_h` en `calibration_day` (vaste weekdag, of automatisch
    de goedkoopste weekdag uit 28 dagen prijzen met dagcache). Laadt naar
    100 %, kiest de deadline op het einde van de goedkoopste laadkwartieren
    plus de hold-periode (begrensd tot de horizon), zet daarna het normale
    max. SoC met een ontlaadgrace en legt `calibration_last` vast nadat de
    accu ≥ 99,5 % gedurende de hold-periode heeft volgehouden; een diepe dip
    breekt de hold af;
  - **waarschuwingen**: niet-gehaald doel (met werkelijke SoC en starttijd),
    verlaagd doel wegens onvoldoende laadcapaciteit en de MILP-vereiste worden
    (zonder dubbele meldingen) aan de planwaarschuwingen toegevoegd;
  - **status**: `battery_target` wordt nu gevuld in `/api/status`,
    `/api/v1/status` en de WebSocket-status zolang het doel niet is verlopen;
    een infeasibele melding zonder eindtijd en een verlopen doel worden er
    niet getoond (net als Python);
  - toegepast in zowel de plannerlus als `POST /api/plan/run`.

### Opgelost

- De Rust-planner ondersteunde de doelparameters al, maar de runtime-afleiding
  van het dynamische doel en de kalibratiedag ontbrak; die is nu geport.
- Geen Python-fout in dit blok gevonden; de bestaande eigenaardigheid dat een
  kalibratiedoel ook de korte-termijnwaarschuwing «Dynamisch laaddoel niet
  gehaald» kan geven, is bewust 1-op-1 overgenomen.

### Verwijderd

- Niets verwijderd in deze ronde.

### Nog niet

- `vehicle_soc` (EV-SoC via Home Assistant) en `battery_control` (Deye) blijven
  `null`; adapters Weheat, Zigbee2MQTT, HA-entiteiten, generieke Modbus en
  SG-Ready; MQTT-TLS; directe-poort-bewaking; multi-arch Docker-workflow.

### Tests

- 225 tests groen (`cargo test --workspace`), waaronder 6 nieuwe tests:
  dynamisch doelvenster en harde doelparameters, MILP/temperatuur/strategie,
  kalibratie naar 100 % met hold en `calibration_last`, automatische
  goedkoopste weekdag met cache, korte-termijnwaarschuwingen en EV-energie in
  het doelvenster.
- End-to-end dynamisch (MILP, 96 slots): `plan/run` in 8 s, `battery_target`
  met `target_kwh=5.6`, `target_soc_pct=56.0`, venster 13:30–17:30 (index 79),
  `score_eur=1.2`, `window_h=4.0`, `feasible=true`, geen doelwaarschuwingen;
  zichtbaar in `/api/status`.
- End-to-end kalibratiedag (`calibration_day` = vandaag, max. SoC 90 %):
  `battery_target` met `target_soc_pct=100.0`, `target_kwh=10.0`, deadline
  21:00, start 17:45, `start_label`/`end_label` lokaal, `feasible=true`;
  planwaarschuwingen «Dynamisch laaddoel niet gehaald: 10% om 17:45 in plaats
  van 100%.» en «Dynamisch laaddoel wordt alleen door de MILP ondersteund.»;
  geen serverfouten.

## 0.2.10

_1 januari 2027_

### Nieuw

- **v1-API** — de vijf versioned endpoints uit `api/app.py`:
  `GET /api/v1/status` (dezelfde status als `/api/status`),
  `GET /api/v1/devices`, `GET /api/v1/control-plane`,
  `GET /api/v1/control-plane/audit` en `GET /api/v1/system/diagnostics`.
- **Apparaatregister** — port van `core/device_registry.py`:
  - elk geconfigureerd apparaat krijgt een descriptor met `role`
    (grid_meter/battery/ev_charger/pv_inverter/heat_pump/smart_load/other),
    `primary` (het hoofdboek van accu/EV/warmtepomp), `writable`,
    capabilities en commando-contracten (`action`, `modes`, `readback`,
    `notes`);
  - expliciete commando-contracten uit plugin-manifesten (RAEDIAN en Deye
    toegevoegd aan de manifesten) en anders de capability-tabel, inclusief
    accu-modi per adaptertype (Deye `setpoint/hold/self_consumption`,
    Solis `setpoint/self_consumption`, Marstek `setpoint/hold`, overig
    `setpoint`);
  - `/api/devices` levert nu de Python-vorm `{devices, registry, adapters}`
    met per apparaat `config`, `state`, `descriptor`, `adapter_health` en
    `writable`; `/api/v1/devices` is identiek;
  - de plugin-manifesten (`/api/plugins`) bevatten nu ook `commands`.
- **Status en diagnostiek verrijkt** — `/api/status`, `/api/v1/status` en de
  WebSocket-status (`/ws/status`) bevatten nu `mode` (simulation/dry_run/live,
  net als Python), `demo`, `data_health` (metergezondheid: kwaliteit,
  leeftijd, sequentie, bron), `control_plane`, `tasks` (takenstatus),
  `active_vehicle`, `ev_assist` en de live `battery_manual`-stand;
  `battery_target`, `vehicle_soc` en `battery_control` zijn als `null`
  aanwezig zolang die functies nog niet zijn geport. `/api/system/diagnostics`
  en `/api/v1/system/diagnostics` gebruiken dezelfde echte `mode` en
  metergezondheid.

### Opgelost

- De Rust-`/api/devices` gaf een afwijkende vorm (`{assets, states, adapters,
  adapter_health}`) in plaats van de Python-vorm; dat is gecorrigeerd.
- `/api/status` had `mode` hardcoded op `dry_run` en miste `data_health`,
  `control_plane` en `tasks`; dat is aangevuld.
- De plugin-manifesten misten de expliciete `commands` voor RAEDIAN en Deye,
  waardoor commando-contracten (modi/readback) afweken; toegevoegd.

### Verwijderd

- Niets verwijderd; de oude, niet-Python-vorm van `/api/devices` is vervangen
  door het Python-contract.

### Nog niet

- Runtime-afleiding van accu-doel en LFP-kalibratie (`battery_target`,
  `vehicle_soc`, `battery_control` blijven `null`); adapters Weheat,
  Zigbee2MQTT, HA-entiteiten, generieke Modbus en SG-Ready; EV-SoC via HA;
  MQTT-TLS; directe-poort-bewaking; multi-arch Docker-workflow.

### Tests

- 219 tests groen (`cargo test --workspace`), waaronder 3 nieuwe tests
  (DeviceRegistry: rollen/primary/contracten en capability-fallback; expliciete
  manifest-commando's voor RAEDIAN/Deye).
- End-to-end: `/api/v1/status` leverde alle typed velden en was gelijk aan
  `/api/status` (op `now`/leeftijd na): `mode=simulation`, `demo=true`,
  `data_health.meter.available=true` (`quality=good`, bron simulator),
  `tasks.valid_count`, `control_plane` en `battery_manual=auto`;
  `/api/v1/control-plane` en audit gelijk aan de bestaande routes;
  `/api/v1/system/diagnostics` met `mode=simulation` en echte metergezondheid;
  `/api/v1/devices` = `/api/devices` met 6 apparaten, rollen, `primary`,
  `writable`, adaptergezondheid en contracten (accu `set_power` met
  `setpoint`/readback, EV `set_current`/`set_on_off`, warmtepomp
  `set_on_off`/`sg_ready`, stekker `set_on_off`/`set_power`, PV `curtail`,
  meter niet schrijfbaar); geen serverfouten.

## 0.2.9

_1 januari 2027_

### Nieuw

- **YAML-import en -export voor taken** — port van `core/tasks/yaml_io.py`:
  - `GET /api/tasks/export.yaml` levert een YAML-bijlage (`application/yaml`,
    `Content-Disposition: attachment; filename="kd-energy-taken.yaml"`) met de
    handleiding-header, `version: 1`, taken met kaarten (inclusief positie,
    `args`, `for_s`, `negate`), poorten en verbindingen; een lege takenlijst
    wordt `tasks: []`;
  - `POST /api/tasks/import` met `{yaml, mode: add|replace, dry_run}`: `add`
    weigert bestaande id's met 409 (`Taak-id bestaat al: …`), `replace`
    vervangt de set; te veel taken (configlimiet) geeft 400; `dry_run` geeft
    de gevalideerde taken terug zonder op te slaan; na opslaan volgt audit
    (`tasks`/`imported`) en live reload van de taken-engine;
  - validatie met dezelfde catalogus- en installatiecontroles als de API;
    ongeldige YAML (leeg, te groot >1 MB, verkeerde versie, syntax, dubbele
    id's, >200 taken, onbekende kaart, ontbrekend apparaat) geeft 400 met een
    Nederlandse melding; kaartfouten worden per taaknaam gebundeld;
  - automatische gelaagde layout voor taken zonder posities (alle `x`/`y` 0):
    wortels links, diepte × 300 px, 150 px verticaal;
  - eigen YAML-subsetparser/serializer (geen nieuwe dependency): blok- en
    flowmappings, blok- en flowlijsten, enkele/dubbele quotes, commentaar,
    block scalars (`|`, `>` met chomping), indentloze lijsten zoals PyYAML die
    schrijft, gewrapte plain/quoted scalars, getallen, booleanen en `null`;
    poorten als `true`/`false` (YAML-boolean) worden geaccepteerd; oude
    kolommenmodellen worden via de bestaande taakmigratie gelezen.

### Opgelost

- **Python-bug**: `task_to_dict` in `yaml_io.py` sloeg `run_without_planner`
  over, waardoor een taak die zonder planner moest draaien die eigenschap na
  export + import verloor. De Rust-export schrijft het veld nu (alleen als het
  `true` is) en de import leest het.
- YAML-import accepteert ongequote `true`/`false` als poort, net als de
  Python-validator.

### Verwijderd

- Niets verwijderd in deze ronde.

### Nog niet

- v1-endpoints; adapters Weheat, Zigbee2MQTT, HA-entiteiten, generieke Modbus
  en SG-Ready; EV-SoC via HA; MQTT-TLS; multi-arch Docker-workflow.

### Tests

- 216 tests groen (`cargo test --workspace`), waaronder 8 nieuwe YAML-tests
  (round-trip inclusief `run_without_planner`, meerregelige teksten en
  `negate`, PyYAML-achtige handgeschreven YAML, enkele taak/top-level lijst,
  foutmeldingen, limieten, block/folded scalars en gewrapte scalars).
- End-to-end: lege export (`tasks: []`, juiste headers); taak met quotes,
  dubbele punt, `cooldown_s`, `for_s` en daglijst → export bevat
  `run_without_planner: true`, `port: 'true'` en bloklijsten; dry-run import
  (2 taken, layout x=340/640) laat de config ongemoeid; add-import → 3 taken
  en `valid_count=3`; duplicaat → 409; leeg/verkeerde versie/syntax/dubbele id
  → 400; ongeldige kaart (`Badcard`) → 400; 23 nieuwe taken (26 totaal) → 400
  (`Maximaal 25 taken toegestaan`); dry-run replace laat 3 taken staan,
  replace zet 2; export → import replace → export is byte-identiek; geen
  serverfouten.

## 0.2.8

_1 januari 2027_

### Nieuw

- **Taken-toepassing op de runtime** — de berekende overrides,
  planner-intents en gebeurtenissen werken nu door in de besturing:
  - **planner**: EV-accu-ondersteuning, netladen (uit), maximale laadprijs
    (strengste van configuratie en taak), reservepercentage en
    reserve-tijdstip gaan mee in de optimizer-parameters, zowel in de
    plannerlus als bij `POST /api/plan/run`;
  - **planuitvoering**: accu-hold, accu-setpoint en geen-ontlading worden op
    het planslot toegepast (ook bij `self_consumption`), de warmtepomp volgt
    `hp_on` uit een taak; de taaknaam staat in de commando-reden
    (`· taak: …`);
  - **EV-regeling**: `ev_pause` zet de laadstroom op 0 A
    (`taak: EV gepauzeerd`), `ev_max_current_a` begrenst de stroom
    (`taak: stroom begrensd`) en respecteert de minimumstroom;
  - **stekkers en warmtepomp**: vastgehouden standen worden bevestigd,
    herhaald met 10 s backoff en na vervallen van de taak hersteld (uit-taak
    naar «aan», aan-taak naar de stand van vóór de taak); de administratie
    staat in `plug_holds.json` en overleeft een herstart;
  - **gebeurtenissen**: `plug_set_on` en `asset_set_power` worden via de
    control-plane uitgevoerd (bron taak, 30 s geldig, vermogen begrensd tot
    `limits.max_power_w`), `notify` registreert de melding; mislukte
    opdrachten tellen mee en blokkeren de taak na vijf fouten;
  - **zonder planner**: bij strategie `off` passen taken met
    `run_without_planner` accu- en warmtepompstanden toe via taakcommando's
    (geldig tot 3× het takeninterval, minstens 60 s); bij een overridewijziging
    wordt de planuitvoering direct opnieuw uitgevoerd; bij `dry_run` wordt
    niets toegepast en verschijnen ook geen meldingen.
- **Simulator**: slimme stekkers met schakelaarstand (`switch_on`) en
  vermogen; `set_on_off` en `set_power` werken in demo, zodat taak-events en
  stekker-vasthouding end-to-end te gebruiken en te testen zijn.

### Verbeterd

- Adapters worden alleen nog herbouwd wanneer adapter- of
  apparaatdefinities wijzigen (net als Python `update_config`). Het opslaan
  of verwijderen van een taak reset lopende adapters en simulatorstanden niet
  meer.
- Accuplancommando's krijgen `allow_grid_charge` (inclusief de
  Taken-intent voor netladen) en `max_soc_pct` mee, gelden tot het einde van
  het planslot en houden de taaknaam in de reden; batterijgroepen worden ook
  bij taak-overrides gesplitst.

### Opgelost

- In de Rust-versie resetten taakopslag en -verwijdering alle adapters
  (simulatorstand, laadpaal, batterij); dat is verholpen. De Python-simulator
  ondersteunde geen slimme stekkers; de Rust-simulator nu wel.

### Verwijderd

- Niets verwijderd in deze ronde.

### Nog niet

- YAML-import/export (`/api/tasks/import`, `/api/tasks/export.yaml`).

### Tests

- 208 tests groen (`cargo test --workspace`), waaronder 7 nieuwe tests
  (taak-accu-overrides, capability-controle, plug_hold-administratie,
  EV-pauze/stroomgrens, planner-intent-mapping, adapterherlaad-criteria).
- End-to-end met simulator: beleidstaak (accu vasthouden, EV pauzeren,
  warmtepomp aan, stekker uit, vier planner-intents) → planner-intents in
  status; `POST /api/plan/run` levert 96 slots; accu-holdcommando met taaknaam
  (`plan: accu-setpoint · taak: Test toepassing`); EV-status
  `taak: EV gepauzeerd` met 0 A-commando; warmtepomp aan; `plug_holds.json`
  met warmtepomp (aan, herstel naar uit) en stekker (uit, herstel naar aan).
  Gebeurtenistaak (intervaltrigger) → melding, stekker aan en 1000 W via
  taakcommando's. Na verwijderen: accu-override weg, EV laadt weer, beide
  herstelcommando's verstuurd (`Taak vervallen: apparaat hersteld`),
  `plug_holds.json` opgeruimd en status leeg; geen serverfouten.
- End-to-end zonder planner (`strategy: off`, `run_without_planner`):
  accu-hold en warmtepomp aan als taakcommando's (`Taak (planner uit) …`),
  overrides na verwijderen gewist; geen serverfouten.

## 0.2.7

_1 januari 2027_

### Nieuw

- **Taken-evaluatie (fase 2a)** — port van `context.py`, `evaluate.py`,
  `evaluator.py` en de taken-engine:
  - context met tijd, prijzen (nu/min/max/gemiddelde/cheapest/level/rank),
    accu, EV, net, huis, plan en apparaatstatussen; ontbrekende data blijft
    onbekend en blokkeert acties;
  - voorwaarden, triggers en acties voor prijs-, tijdvenster-, EV-, accu-,
    net-, PV-, plan- en apparaatkaarten; driewaardige logica, randen
    (opgaand/dalend/gewijzigd), dagelijkse en interval-schema's, dwell
    (`for_s`), 120 s release-grace voor `charging_active` en cooldown;
  - beleidstaken: aangehouden overrides (EV-stroom/pauze, accu
    hold/setpoint/geen-ontlading, warmtepompstand, stekker vasthouden) en
    planner-intents (EV-accu-ondersteuning, netladen, max. laadprijs,
    reserve); strengste grens/hoogste prioriteit wint, verliezer in
    `overruled`;
  - gebeurtenistaken: `notify`, `plug_set_on` en `asset_set_power` als
    events; de engine draait elke `tasks.interval_s`, registreert meldingen
    (max 50, nieuwste eerst), audit van override-/plannerwijzigingen en houdt
    sporen bij;
  - `/api/tasks/test` geeft nu de volledige `explanation` (pad, voorwaarden
    met resultaat, triggersignaal en acties); `/api/tasks/{id}` en
    `/api/tasks/{id}/trace` tonen de laatste trace;
    `/api/tasks/notifications` toont meldingen.

### Nog niet (taken fase 2b)

- De berekende overrides/planner-intents en hardware-events (`plug_set_on`,
  `asset_set_power`) worden nog niet op de runtime toegepast (EV-regeling,
  planuitvoering, planner-parameters, warmtepomp en stekkers). Ook
  YAML-import/export volgt nog.

### Opgelost

- Geen Python-fouten in dit blok gevonden.

### Tests

- 201 tests groen (`cargo test --workspace`), waaronder 18 nieuwe tests
  (14 context-/evaluator-/triggertests en 4 engine-tests).
- End-to-end: beleidstaak (DLB niet actief + EV-stroom 8 A +
  accu-ondersteuning uit) → na een tick `valid_count=1`, `active`,
  `overrides.ev_max_current_a=8.0`, `planner.ev_battery_support=false`, een
  trace met 3 stappen en toegepaste acties; `/api/tasks/test` uitleg
  `matched=true`; detail en trace bevatten de trace; verwijderen wist de
  status.

## 0.2.6

_1 januari 2027_

### Nieuw

- **Taken (fase 1)** — port van de takenmodellen, de kaartcatalogus en de
  sjablonen uit de Python-versie:
  - 49 kaarttypen (triggers, voorwaarden en acties) met labels, argumenten,
    opties, apparaatbeperkingen en beschikbaarheid per installatie, plus
    5 ingebouwde sjablonen — 1-op-1 uit de Python-bron geëxtraheerd;
  - `GET /api/tasks` (taken met `valid`/`errors`, status en sjablonen),
    `GET /api/tasks/catalog`, `GET /api/tasks/templates`,
    `GET`/`DELETE /api/tasks/notifications`;
  - `POST /api/tasks`, `PUT /api/tasks/{id}`, `DELETE /api/tasks/{id}` en
    `GET /api/tasks/{id}`, inclusief automatische migratie van het oude
    kolommenmodel (`triggers`/`conditions`/`actions`) naar een graaf;
  - `POST /api/tasks/validate` en `POST /api/tasks/test` met Nederlandse
    validatiefouten, `POST /api/tasks/enabled`; opslag in `config.json` met
    audit en live reload.
  - Validatie: taak-/kaart-id's, unieke kaart-id's, precies één `Als`-kaart bij
    gebeurtenissen, alleen voorwaarden mogen omgekeerd worden of een minimale
    duur hebben, bereikbaarheid vanaf de start en kaart-specifieke
    argumentcontrole (getallen, enums, tijd `HH:MM`, weekdagen,
    apparaat/capability, tekst).

### Nog niet (taken fase 2)

- Context/evaluator (voorwaarden, triggers en acties daadwerkelijk uitvoeren),
  uitleg in `/api/tasks/test` (nu `explanation: null`), sporen/meldingen en
  runtime-aansturing (overrides, planner-intents, events), plus
  YAML-import/export.

### Opgelost

- Geen Python-fouten in dit blok gevonden.

### Tests

- 183 tests groen (`cargo test --workspace`), waaronder 7 nieuwe takentests
  (catalogus, beschikbaarheid, sjablonen, kolommenmigratie,
  structuurvalidatie, kaartvalidatie en tijden).
- End-to-end: catalogus 49 kaarten / 5 apparaten, 5 sjablonen, taak aangemaakt
  (event, 2 kaarten, 1 edge), duplicaat → HTTP 409, ophalen en bijwerken,
  ongeldige tijd geeft `valid=false` met Nederlandse fout, taken uit/aan,
  verwijderen, 404 bij ontbrekende taak, notificaties leeg.

## 0.2.5

_1 januari 2027_

### Nieuw

- **Compensatiebeheer via de UI** — `POST /api/compensation/enabled`,
  `POST /api/compensation/remove` en `POST /api/compensation/preview`: de
  laadvergoeding aan- of uitzetten, verwijderen (terug naar vast 0) en een
  live preview van het vaste of dynamische E-Flux-tarief (uur- of
  kwartiergroepering, marktprijs, back-upvlag) op basis van de lopende of
  opgeslagen prijzen. Wijzigingen worden opgeslagen, direct toegepast en
  geaudit.
- **Voertuigprofielen** — `GET/PUT /api/vehicles` en `PUT /api/ev/vehicle`:
  profielen beheren (naam, capaciteit, doel- en ondergrens-SoC,
  Home Assistant-entiteiten, weekschema) en de actieve auto kiezen. Minimaal
  één auto; een onbekende actieve auto valt terug op de eerste; een onbekend
  auto-id geeft 404.

### Verwijderd

- **Laaddeclaratie en export** — de declaratie-API (`/api/ev/declaration`),
  de CSV-export (`/api/ev/declaration.csv`) en het `DeclarationReport`-model
  zijn verwijderd. Declaraties/PDF zijn niet nodig; de compensatie dient
  alleen voor het bijhouden van de laadvergoeding in de UI en het grootboek
  (kostprijs, vergoeding per sessie en compensatiecredits), niet voor externe
  uitvoer.

### Opgelost

- Geen Python-fouten in dit blok gevonden.

### Tests

- 176 tests groen (`cargo test --workspace`; de declaratietest is vervallen).
- End-to-end: twee voertuigprofielen aangemaakt, actieve auto gewisseld,
  onbekende auto → HTTP 404, lege lijst → HTTP 400, onbekende `active_vehicle`
  valt terug op de eerste; compensatie uit/aan/verwijderd en previews voor
  vast (€0,25) en dynamisch (marktprijs + toeslagen) met één prijsslot; geen
  serverfouten.

## 0.2.4

_1 januari 2027_

### Nieuw

- **Backtest** — `GET /api/backtest?days=1..90`: herspeelt de historie met
  werkelijke PV, baseload en kwartierprijzen (EV en warmtepomp als vaste last)
  en zet de accu met volledige voorkennis optimaal in. Levert werkelijke vs.
  geoptimaliseerde kosten, besparing (€ en %), import/export, solver en
  notities. Start-SoC 50%; tarieven uit het grootboek of de tariefengine.
- **Plan-presets** — `GET /api/plan/presets?days=1..14`: vergelijkt
  kostenminimalisatie, zelfconsumptie en "geen slimme sturing" op dezelfde
  historie. De nulmeting en zelfconsumptie gebruiken een deterministische
  accu-simulatie (omvormer-zelfconsumptie; optioneel goedkoop netladen tot
  `max_charge_price_eur_kwh`), met besparing en percentage ten opzichte van de
  nulmeting en Nederlandse labels.

### Opgelost

- **Latente Python-fout in het backtest-foutpad** — in `core/backtest.py`
  verwijst de `except`-tak naar `plan.slots` terwijl `plan` dan niet bestaat;
  bij een solverfout zou de API een 500 geven. De Rust-versie valt in dat geval
  netjes terug op de werkelijke kosten met solver `mislukt`.

### Tests

- 177 tests groen (`cargo test --workspace`), waaronder 5 nieuwe backtesttests
  (accu-simulatie met/zonder netladen, configgrenzen, backtest/presets op
  grootboekdata, netlaaddrempel).
- End-to-end: `/api/backtest?days=7` → 6 kwartieren, werkelijke kosten €1,08
  vs. geoptimaliseerd €0,038 (besparing €1,042); `/api/plan/presets?days=2` →
  3 presets met labels en besparing t.o.v. de nulmeting; ongeldige `days` →
  HTTP 400.

## 0.2.3

_1 januari 2027_

### Nieuw

- **Plan-evaluatie** — `GET /api/plan/evaluation` vergelijkt het laatst
  opgeslagen plan met de afgesloten grootboekintervallen: geplande vs.
  werkelijke import/export/accu, kosten, kostenverschil, dekking en MAE's per
  kwartier. `GET /api/plan/execution?slots=N` vergelijkt de laatste kwartieren
  met het plan dat toen van kracht was (netto, accu, EV, warmtepomp, kosten en
  planreden).
- **Thuismodel** — `GET /api/model-health` en `POST /api/model/rollback`: een
  per woning geleerd model met 192 bins (weekdag/weekend × kwartier) voor
  baseload en PV, getraind uit 28 dagen grootboek, met status
  (`insufficient`/`preliminary`/`ready`), dekking, confidence, MAE en
  notities; versiebeheer met rollback in de instellingen.
- **Automatisch trainen en leren in de planner** — de runtime laadt of traint
  het thuismodel automatisch (max. eens per 24 uur). Zonder (bruikbare)
  forecast gebruikt de planner het geleerde PV-profiel (bij
  `use_learned_pv_profile`), anders de PV-vorm van gisteren, en voor baseload
  het geleerde profiel of een 14-daagse historische gemiddelde per
  weekdag/weekend/kwartier, met het vaste huishoudprofiel als terugval. Het
  eerste kwartier blijft altijd de actuele meting (baseload alleen bij een
  positieve meting).

### Opgelost

- Geen Python-fouten in dit blok gevonden.

### Tests

- 172 tests groen (`cargo test --workspace`), waaronder 17 nieuwe tests voor
  plan-evaluatie, thuismodel, profielindeling en planner-integratie.
- End-to-end: geseede planning → `/api/plan/evaluation` (2/2 kwartieren, 100%
  dekking, geplande import 1,125 kWh vs. werkelijk 1,2 kWh),
  `/api/model-health` (model + evaluatie + vorige versie),
  `/api/model/rollback` (7 → 5 → 7 dagen), ongeldige `slots` → HTTP 400.

## 0.2.2

_1 januari 2027_

### Nieuw

- **Energiehuis-overzicht** — `GET /api/energy-house` levert de actuele stromen
  (net, zon, accu, EV, warmtepomp, slimme stekkers, huis en restpost), de
  dagtotalen tot en met het laatste afgeronde kwartier, de stekkerlijst en de
  paneelindeling. Slimme stekkers zonder vermogensmeting (`plug_power_w: null`)
  tellen niet als 0 W; ontbrekende metingen markeren het overzicht als
  `estimated`.
- **Warmtepomp-pagina** — `GET /api/heatpump` levert de warmtepompconfiguratie
  en -status, adaptergezondheid en laatste waarschuwingen, dagcijfers
  (elektrisch, warmte, kosten, COP), seizoenscijfers uit `extra`, een
  24-uursreeks (gedownsampled) en de read-only-vlag. Onmogelijk hoge
  dagwaarden uit een cumulatieve teller worden gecorrigeerd uit de
  vermogensreeks of meterstand; te hoge kosten worden tegen de kwartierprijzen
  gecontroleerd.
- **Adapterdiagnostiek per apparaat** — de adaptermanager kan gezondheid en de
  laatste vijf waarschuwingen van één adapter leveren.

### Opgelost

- Geen Python-fouten in dit blok gevonden; de Python-implementatie was leidend.

### Tests

- 155 tests groen (`cargo test --workspace`), waaronder 9 nieuwe tests voor het
  Energiehuis, de paneelindeling, warmtepompintegraties en de warmtepomp-payload.
- End-to-end: `/api/energy-house` met live simulatorstatus (net, zon, accu,
  EV, warmtepomp, restpost) en `/api/heatpump` (asset, health, today, season,
  series, warnings).

## 0.2.1

_1 januari 2027_

### Nieuw

- **Grootboek-rapportage** — de Kosten-tab werkt nu met dezelfde contracten als
  Python: `GET /api/ledger/overview` (groepering per uur/dag/week/maand/jaar,
  vergelijking met de vorige periode, inzichten en datakwaliteit),
  `GET /api/ledger/energy` (energieverloop per bucket en per apparaat),
  `GET /api/ledger/day` (dagdetail met de duurste kwartieren en kosten per
  apparaat), `GET /api/ledger/summary?period=...` (vaste kosten, namen en
  capaciteitstarief), `GET /api/ledger/intervals` (`{intervals, allocations}`),
  `GET /api/ledger/daily` en `GET /api/battery/history`.
- **EV-sessies en kostprijs** — `GET /api/ev/sessions`,
  `GET /api/ev/sessions/{id}` en `POST /api/ev/sessions/{id}/finalize`. De
  integrale kostprijs wordt berekend uit net, zon (marginale kostprijs) en
  accu (gemiddelde inkoopprijs), plus vaste kosten. De EV-kostprijs wordt nu
  ook automatisch berekend wanneer een sessie stopt.
- **E-Flux-laadvergoeding** — vast of dynamisch tarief met uur- of
  kwartiergroepering, back-up-tarief bij ontbrekende marktprijs, MID-meter-
  controle en een compensatiecredit in het grootboek.
- **Laaddeclaratie** — `GET /api/ev/declaration` (JSON) en
  `GET /api/ev/declaration.csv` (puntkomma's, CRLF, UTF-8-BOM, Nederlandse
  decimalen) met periode `YYYY-MM`, `YYYY-MM-DD` of een datumbereik.

### Opgelost

- **Daglabel in de kostenrapportage** — de Python-versie toonde maand-dag
  (`12-31`) waar dag-maand (`31-12`) bedoeld was; Rust toont nu `31-12`.
- **Contracten van bestaande endpoints** — `/api/ledger/summary` accepteert
  nu `period` (today/yesterday/month/week/30d/maand) en levert
  `per_asset_names` en `capacity_tariff`; `/api/ledger/day` verwacht `day` en
  levert totals/intervals/per_asset; `/api/ledger/intervals` levert
  `{intervals, allocations}`; `/api/ledger/daily` levert `{days}`.

### Tests

- 146 tests groen (`cargo test --workspace`), waaronder 15 nieuwe tests voor
  rapportage, vergoeding, kostprijs en CSV.
- End-to-end: gevulde database → overview/energy/day/intervals/summary/daily/
  battery-history, EV-sessie finaliseren (totaal €0,156, vergoeding €0,20,
  winst €0,044) en declaratie-JSON/CSV; ongeldige periode geeft HTTP 400.

## 0.2.0

_1 januari 2027_

### Nieuw

- **HomeWizard P1 (API v2)** — adapter opnieuw opgebouwd: strikte
  v2-authenticatie (`X-Api-Version: 2` en Bearer-token), robuuste
  payload-parsing zonder stille nulmetingen, tokenaanvraag via
  `POST /api/user`, apparaatinfo, ruwe payload in de diagnostiek en volledige
  v1-compatibiliteit.
- **Setup-wizard** — categorieën, plugins, preview, standaard-assets,
  toevoegen/bewerken/verwijderen van adapters en assets, discovery-koppelen en
  diagnostics. De wizard biedt alleen geïmplementeerde plugins aan.
- **RAEDIAN NEO/NEX-laadpaal** — Modbus TCP en RTU-over-TCP, status-,
  vermogens-, energie- en faseregisters, SetCurrent/SetOnOff/SetPhaseMode/
  SetChargingProfile, EV-sessie-events naar het grootboek en diagnostics.
- **Deye 3-fase batterij (LV/HV)** — identiteitsdetectie (inclusief
  byte-swap-detectie), registerprofielen, Modbus TCP en Solarman V5, Remote
  Mode met watchdog-heartbeat, SOC-grenzen, zero-export-laadlimiter en
  effectiviteitsbewaking; standaard read-only.
- **Netwerkscan** — mDNS voor `_homewizard._tcp.local` en
  `_hwenergy._tcp.local` (PTR/SRV/TXT/A met compressie) plus subnetprobe via
  HTTP/HTTPS. Nieuwe endpoints `GET /api/discovery` en
  `POST /api/discovery/scan`.
- **Control-plane en sturings-API's** — autoriteitsniveaus per bron (adapter,
  optimizer, taak, gebruiker, safety, dead-man), locks per asset,
  capability-validatie, commando-levenscyclus, historie, incidenten en
  audit-events. Nieuwe API's: `PUT /api/strategy`,
  `PUT /api/ev/mode|assist|switch-phases`, `POST /api/battery/manual`,
  `POST /api/devices/{asset_id}/command`, `GET /api/commands`,
  `GET /api/plan/history` en `GET /api/plugins`. De dead-man is de hoogste
  autoriteit in de sturing.
- **EV-runtime** — vijf laadmodi (`off`, `pv`, `min_pv`, `smart`, `fast`),
  PV-hysterese, doel-SoC-stop, zekeringgrens, 1↔3-fasewissel, actuator met
  dode zone (0,4 A), minimumstartstroom, fase-guard (60 s), retry en
  back-off. De EV-regellus is de enige EV-schrijver; batterij-assist tijdens
  snelladen loopt via de control-plane.
- **Forecastlaag (Open-Meteo)** — PV- en temperatuurforecast met lineaire
  interpolatie van uur- naar kwartierwaarden, PV-model uit GTI en temperatuur,
  cache, stale-fallback, throttling na fout en kwaliteitsstellers (MAE/bias).
  Nieuwe API `GET /api/forecast`. De planner gebruikt de forecast voor PV per
  kwartier en voor de thermische vraag; het eerste kwartier blijft de actuele
  meting.

### Verwijderd

- **Salderingsregeling** — per 1 januari 2027 afgeschaft en volledig
  verwijderd: de salderingstak in de tariefmotor, de configuratievelden
  (`saldering_enabled`, `saldering_remaining_kwh`,
  `saldering_applies_dynamic`) en de salderingsopties in de webinterface.
  Teruglevering wordt nu altijd verrekend tegen de terugleververgoeding minus
  terugleverkosten, met de wettelijke 50%-ondergrens. Bestaande configuraties
  worden automatisch gemigreerd; de databasekolom `tariff_slots.saldering`
  verdwijnt uit nieuwe schema's (schema v3) maar oude databases blijven
  leesbaar. `tariffs.tax_correction` en de plannerpoort
  `grid_charge_tax_ack` blijven behouden.

### Opgelost

- **Back-ups uit de Python-versie restaureren** — het Rust-schema gebruikt nu
  SQLite-schema v3 zonder `saldering`-kolom, zodat prijsopslag na een
  Python-restore niet meer faalt. De restore-uploadlimiet is verhoogd van de
  Axum-standaard 2 MB naar 512 MB (zoals Python), de configuratie wordt vóór
  de herstart gevalideerd en gemigreerd, en onschadelijke zip-mapentries worden
  genegeerd. Extra Python-tabellen en -kolommen blijven behouden.
- **API-contracten** — `GET /api/config` en `PUT /api/config` leveren de
  wrapper `{config, restart_required, mode}`; `GET /api/prices` levert
  `{series, current, negative_slots}`; `GET /api/plan` levert
  `{plan, optimizer}`; `POST /api/plan/run` levert
  `{ok, plan, optimizer, message}` en respecteert strategie `off`.
- **Onleesbare configuratie** — valt terug op de veilige standaardconfiguratie
  zonder simulator (zoals Python) in plaats van de demo-standaard.

### Verbeterd

- `setup/complete` schakelt de globale batterij-, EV- en warmtepompconfiguratie
  in en zet de EV-fase.
- De EV-planuitvoering stuurt de laadpaal niet meer direct; de EV-regellus is
  de enige schrijver van EV-stroom en -fase.
- De MILP-oplossing draait in een blocking taak, zodat een lange solve geen
  HTTP-worker blokkeert.

### Compatibiliteit

- `config.json`, `hems.db` en het MQTT-topic-/discovery-contract blijven
  compatibel met de Python-versie. De datalaag is gemigreerd naar schema v3
  (gelijk aan de nieuwste Python-versie).
- Hardware-adapters die nog niet zijn geport (Solis, Marstek, Alfen, Weheat,
  Zigbee2MQTT, Home Assistant, DSMR P1, generieke Modbus, SG-Ready, directe
  seriële RS485) blijven in configuratie en historische data behouden.

### Tests

- 131 tests groen (`cargo test --workspace`), waaronder 5 forecasttests,
  12 EV-tests, 4 backup/restore-regressietests en de mock-Modbus-tests voor
  RAEDIAN en Deye.
- End-to-end geverifieerd: een Python-achtige back-up van 4,2 MB uploaden →
  herstart → configuratie, extra tabellen en prijsopslag intact; forecast en
  planning tegen een mock-Open-Meteo.

## 0.1.6

_31 december 2026_

- **Beheerpagina werkend** — de endpoints die de webinterface aanklikt bestaan
  nu echt: `GET /api/system/diagnostics`, `GET /api/control-plane`,
  `GET /api/control-plane/audit`, `GET /api/system/backup`,
  `GET /api/system/backup/full` en `POST /api/system/restore`.
- **Volledige back-up** — zip met `manifest.json`, `config.json` en een
  consistente `hems.db` (VACUUM INTO), hetzelfde formaat als Python.
- **Configuratie-back-up** — JSON met manifest en redactie van tokens,
  wachtwoorden en secrets.
- **Restore** — zip valideren, stagen en bij de volgende start toepassen vóór
  configuratie en database worden geopend, met een `.pre-restore`-kopie.

## 0.1.5

_31 december 2026_

- **Placeholder-binaire in de image opgelost** — bronbestanden worden nu
  getoucht vóór de build, zodat cargo de workspace-crates echt compileert.
- **Buildbewaking** — de image-build faalt als de binaire kleiner is dan 5 MB.
- **Betrouwbare buildmarker** — versie via build-arg `APP_VERSION` in de
  entrypoint-log; de workflow-smoke-test controleert health en logregels van de
  gepushte image.

## 0.1.4

_31 december 2026_

- **Beheerdersauthenticatie** — `admin_password` uit de HA-appopties werkt nu
  als beheerders-token; `/api/auth/status`, `/api/auth/login` (sessiecookie
  `hems_auth`, HttpOnly, SameSite=Strict) en `/api/auth/logout`.
- **Tokenheaders** — Bearer-token en `x-hems-token` worden geaccepteerd;
  niet-beheerders mogen alleen lezen (GET/HEAD/OPTIONS).
- **HA-opties** — `log_level`, `safe_mode`, `dev_api` en `direct_api` worden bij
  de eerste installatie gemapt; daarna is `config.json` leidend.
- Workspace-versie en add-onversie synchroon.

## 0.1.3

_30 december 2026_

- **Startdiagnostiek** — alle opstartstappen worden gelogd via stderr; tracing
  schrijft naar stderr, panics worden expliciet gemeld en elke fout krijgt
  context (mappen, configuratie, opties, database, adapters, binden).

## 0.1.2

_30 december 2026_

- **App draait als root** — voorkomt `Permission denied` op het door de
  Supervisor aangehangen `/data`-volume.
- **Startdiagnostiek** — entrypoint logt buildmarker, uid en een schrijftest op
  `/data`.

## 0.1.1

_30 december 2026_

- **Adaptatielaag (fase 2)** — adapter-contract, manager met meterselectie op
  prioriteit/versheid, huismodel-afleiding, HomeWizard P1-adapter (v1/v2),
  simulatie-adapter en EV-sessie-events in het grootboek.
- **Runtime** — adapter-lus (1 s), planuitvoering via de adapter-manager,
  dead-man past veilige standen toe en live config-reload herbouwt adapters en
  MQTT-export. De MILP-oplossing draait in een blocking taak.
- **Opgelost:** deadlock in `save_prices`/`save_plan` (database-mutex werd
  vastgehouden tijdens `set_setting`).
- **Add-on** — root-entrypoint met `/data`-chown en privilege-drop;
  Docker-dependency-cachelaag; build alleen voor amd64; CI-acties bijgewerkt
  naar Node 24-compatibele majors.

## 0.1.0

_30 december 2026_

- Eerste Rust-versie van de kern: domeinmodellen, tijd/UTC-roosters,
  configuratie met migraties, tariefengine (EPEX, belasting 2026/2027,
  terugleververgoeding, destijds nog saldering — verwijderd in 0.2.0),
  veiligheids-/beveiligingscurves, MPC-planner als MILP op HiGHS met
  heuristische fallback, SQLite-grootboek met Python-compatibel schema,
  1s-veiligheidslus met DLB en dead-man, runtime-lussen, REST/WebSocket-API,
  MQTT-export met Home Assistant-discovery en HA-appverpakking.
- 39 gedragstests geport uit de Python-suite.
