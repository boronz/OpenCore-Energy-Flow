//! OpenCore Energy Flow — entrypoint.
//!
//! Laadt de configuratie (met HA App-opties), opent het grootboek, start de
//! runtime-lussen en de HTTP-server (REST + WebSocket + static web).

use anyhow::Context as _;
use chrono::Utc;
use hems_adapters::AdapterManager;
use hems_core::config::{self, Settings};
use hems_core::control_plane::ControlPlane;
use hems_core::forecast::ForecastService;
use hems_ledger::{Database, LedgerRecorder, LedgerStore};
use hems_safety::DeadmanSwitch;
use hems_server::{
    api, battery_efficiency, battery_target, control_api, dev_api, ere, runtime, setup,
    state::AppState, state::CoreState, tasks_api, tasks_engine, tasks_runtime, vehicle_soc,
};
use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower_http::services::{ServeDir, ServeFile};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Diagnosen: stderr is een ongebufferd kanaal dat betrouwbaar in de
    // add-on-log terechtkomt (bevestigd door eerdere Error-regels). De
    // eerste marker bevestigt dat het binaireProces überhaupt startte.
    eprintln!("opencore: binary reached main");
    std::panic::set_hook(Box::new(|info| {
        eprintln!("opencore: PANIC: {info}");
    }));

    config::load_dotenv();
    let mut settings = Settings::default();

    // HA App-opties (options.json) zijn leidend voor runtime-instellingen —
    // dezelfde afbeelding als Python `__main__.py`: log_level, safe_mode,
    // dev_api, direct_api en admin_password (het beheerders-token). De
    // HA-App-image zet `HEMS_OPTIONS_FILE`; zonder die variabele blijft de
    // bestaande fallback naar `<data>/options.json` werken.
    let options_path = settings
        .options_file
        .clone()
        .unwrap_or_else(|| settings.data_dir.join("options.json"));
    let options: serde_json::Value = std::fs::read_to_string(&options_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    if let Some(level) = options.get("log_level").and_then(|v| v.as_str()) {
        if !level.is_empty() {
            settings.log_level = level.to_uppercase();
        }
    }
    if let Some(sm) = options.get("safe_mode").and_then(|v| v.as_bool()) {
        settings.safe_mode = sm;
    }
    if let Some(dev) = options.get("dev_api").and_then(|v| v.as_bool()) {
        settings.dev_api = dev;
    }
    if let Some(direct) = options.get("direct_api").and_then(|v| v.as_bool()) {
        settings.direct_api = direct;
    }
    if let Some(pw) = options.get("admin_password").and_then(|v| v.as_str()) {
        // Leeg = legacy/open (iedereen beheerder); gevuld = lezers + beheerder.
        settings.auth_token = pw.trim().to_string();
    }

    // Logging — bewust naar stderr: alle regels moeten de add-on-log halen.
    let filter = if settings.log_level.is_empty() {
        "info,hems_server=debug".to_string()
    } else {
        settings.log_level.to_lowercase()
    };
    hems_server::logging::init(&settings.data_dir, &filter);

    settings
        .ensure_directories()
        .with_context(|| format!("kan mappen niet maken in {}", settings.data_dir.display()))?;
    eprintln!("opencore: mappen OK ({})", settings.data_dir.display());
    tracing::info!("OpenCore Energy Flow start (data-map: {})", settings.data_dir.display());

    // Configuratie laden. HA App-opties zijn alleen het startpunt bij de
    // allereerste installatie; daarna is /data/config.json leidend (zoals
    // Python): een herstart mag instellingen die in de UI zijn gekozen niet
    // overschrijven.
    let config_path = settings.resolved_config_file();
    // Een gestageerde restore (uit `/api/system/restore`) wordt vóór het
    // openen van configuratie en database toegepast — zoals Python.
    let db_path = hems_ledger::database::sqlite_path(&settings.resolved_database_url())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    apply_pending_restore(&settings.data_dir, &config_path, &db_path)?;
    let config_exists = config_path.exists();
    let mut config = config::load_config(Some(&config_path))
        .with_context(|| format!("kan configuratie niet laden uit {}", config_path.display()))?;
    eprintln!("opencore: configuratie geladen");
    if !config_exists {
        config = config::apply_ha_options(&config, &options_path).with_context(|| {
            format!("kan HA-opties niet toepassen uit {}", options_path.display())
        })?;
        config::save_config(&config, Some(&config_path)).with_context(|| {
            format!("kan configuratie niet opslaan naar {}", config_path.display())
        })?;
        eprintln!("opencore: eerste installatie — HA-opties toegepast, configuratie opgeslagen");
    }

    // Grootboek openen (identiek schema aan de Python-versie).
    let database_url = settings.resolved_database_url();
    let database = Arc::new(
        Database::open(&database_url)
            .map_err(|e| anyhow::anyhow!("kan database niet openen op {database_url}: {e}"))?,
    );
    eprintln!("opencore: database open");
    let store = Arc::new(LedgerStore::new(database.clone()));

    let safe_mode = settings.safe_mode;
    let mut core = CoreState {
        config: config.clone(),
        house: Default::default(),
        plan: None,
        optimizer_status: Default::default(),
        safety_status: Default::default(),
        watchdog: Default::default(),
        prices: None,
        safe_mode,
        version: settings.version.clone(),
        adapter_health: BTreeMap::new(),
        adapters: Default::default(),
        warnings: Vec::new(),
        snapshot_warnings: Vec::new(),
        ev_assist_active: false,
        manual_battery_mode: "auto".to_string(),
        ev_status_reason: String::new(),
    };

    // Adapters bouwen en starten (uit config.json; fase 2 voegt plugins toe).
    let mut adapter_manager = AdapterManager::build(&config);
    adapter_manager.set_safe_mode(safe_mode);
    let start_errors = adapter_manager.start_all().await;
    for err in &start_errors {
        tracing::warn!("adapter: {err}");
    }
    // Port van `HemsRuntime.start`: opstartfouten van adapters staan in de
    // waarschuwingen en maken health daardoor degraded.
    core.warnings.extend(start_errors.iter().cloned());
    eprintln!("opencore: adapters gestart ({} meldingen)", start_errors.len());
    let initial_battery_control = adapter_manager.battery_control_status();
    // Python `HemsRuntime.__init__`: de dead-man bewaakt de MPC-cyclus, niet
    // de veiligheidslus. De timeout is altijd ruimer dan een volledige
    // MPC-cyclus plus solver tijd.
    let deadman_timeout = config
        .safety
        .deadman_timeout_s
        .max(config.optimizer.interval_s + 120);
    let deadman = DeadmanSwitch::new(deadman_timeout, config.safety.watchdog_enabled);

    let state = Arc::new(AppState {
        core: Arc::new(tokio::sync::RwLock::new(core)),
        store: store.clone(),
        adapters: Arc::new(tokio::sync::RwLock::new(adapter_manager)),
        recorder: Arc::new(tokio::sync::Mutex::new(LedgerRecorder::new(
            store.clone(),
            config.clone(),
        ))),
        mqtt_cache: Arc::new(std::sync::RwLock::new(serde_json::json!({}))),
        mqtt_exporter: Arc::new(tokio::sync::Mutex::new(None)),
        mqtt_status: Arc::new(tokio::sync::RwLock::new(Default::default())),
        config_path: config_path.clone(),
        started_at: Utc::now(),
        auth_token: settings.auth_token.clone(),
        dev_api: settings.dev_api,
        direct_api: settings.direct_api,
        direct_api_guard: settings.options_file.is_some(),
        trust_ingress: settings.trust_ingress,
        control_plane: Arc::new(ControlPlane::new()),
        forecast: Arc::new(tokio::sync::Mutex::new(ForecastService::new())),
        tasks: Arc::new(tokio::sync::Mutex::new(tasks_engine::TasksEngine::new())),
        data_dir: settings.data_dir.clone(),
        plug_holds: Arc::new(tokio::sync::Mutex::new(tasks_runtime::PlugHoldStore::load(
            &settings.data_dir,
        ))),
        plan_notify: Arc::new(tokio::sync::Notify::new()),
        planner_notify: Arc::new(tokio::sync::Notify::new()),
        deadman: Arc::new(std::sync::Mutex::new(deadman)),
        last_safety_at: Arc::new(std::sync::RwLock::new(None)),
        config_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        battery_target: Arc::new(std::sync::Mutex::new(
            battery_target::BatteryTargetController::new(),
        )),
        vehicle_soc: Arc::new(vehicle_soc::VehicleSocService::new()),
        battery_control: Arc::new(std::sync::RwLock::new(initial_battery_control)),
        active_vehicle_override: Arc::new(std::sync::RwLock::new(None)),
        shutdown: Arc::new(tokio::sync::broadcast::channel(1).0),
    });

    // Net als Python vóór de eerste huisopbouw: auto-SoC één keer geforceerd
    // ophalen (met foutopvang), zodat status en planner direct de juiste bron
    // zien. Een niet-bereikbare HA kost hooguit de HA-timeout.
    {
        let config = state.core.read().await.config.clone();
        state
            .vehicle_soc
            .refresh(&config, config.ev.active_profile(), true)
            .await;
    }

    // Runtime-lussen starten.
    runtime::spawn_runtime(state.clone());

    // HTTP-server.
    let web_dir = std::env::var("HEMS_WEB_DIR").unwrap_or_else(|_| "web".to_string());
    let app = axum::Router::new()
        .route("/api/health", axum::routing::get(api::health))
        .route("/api/status", axum::routing::get(api::status))
        .route("/api/energy-house", axum::routing::get(api::energy_house))
        .route("/api/heatpump", axum::routing::get(api::heatpump))
        .route("/api/config", axum::routing::get(api::get_config).put(api::put_config))
        .route("/api/prices", axum::routing::get(api::get_prices))
        .route("/api/plan", axum::routing::get(api::get_plan))
        .route("/api/forecast", axum::routing::get(api::forecast_status))
        .route("/api/plan/history", axum::routing::get(api::plan_history))
        .route("/api/plan/run", axum::routing::post(api::run_plan))
        .route(
            "/api/plan/evaluation",
            axum::routing::get(api::plan_evaluation),
        )
        .route(
            "/api/plan/execution",
            axum::routing::get(api::plan_execution),
        )
        .route(
            "/api/model-health",
            axum::routing::get(api::model_health),
        )
        .route(
            "/api/model/rollback",
            axum::routing::post(api::model_rollback),
        )
        .route("/api/backtest", axum::routing::get(api::backtest))
        .route(
            "/api/plan/presets",
            axum::routing::get(api::plan_presets),
        )
        .route("/api/ledger/summary", axum::routing::get(api::ledger_summary))
        .route("/api/ledger/overview", axum::routing::get(api::ledger_overview))
        .route("/api/ledger/energy", axum::routing::get(api::ledger_energy))
        .route("/api/ledger/day", axum::routing::get(api::ledger_day))
        .route("/api/ledger/intervals", axum::routing::get(api::ledger_intervals))
        .route("/api/ledger/daily", axum::routing::get(api::ledger_daily))
        .route("/api/battery/history", axum::routing::get(api::battery_history))
        .route(
            "/api/battery/efficiency",
            axum::routing::get(battery_efficiency::efficiency_status),
        )
        .route(
            "/api/battery/efficiency/calibrate",
            axum::routing::post(battery_efficiency::calibrate_efficiency),
        )
        .route("/api/ev/sessions", axum::routing::get(api::ev_sessions))
        .route(
            "/api/ev/sessions/{session_id}",
            axum::routing::get(api::ev_session),
        )
        .route(
            "/api/ev/sessions/{session_id}/finalize",
            axum::routing::post(api::finalize_ev_session),
        )
        .route("/api/devices", axum::routing::get(api::devices))
        .route("/api/meta", axum::routing::get(api::meta))
        .route("/api/mqtt/status", axum::routing::get(api::mqtt_status))
        .route("/api/mqtt/test", axum::routing::post(api::mqtt_test))
        .route("/api/safety/safe", axum::routing::post(api::safety_safe))
        .route("/api/strategy", axum::routing::put(control_api::set_strategy))
        .route("/api/ev/mode", axum::routing::put(control_api::set_ev_mode))
        .route(
            "/api/compensation/enabled",
            axum::routing::post(api::compensation_enabled),
        )
        .route(
            "/api/compensation/remove",
            axum::routing::post(api::compensation_remove),
        )
        .route(
            "/api/compensation/preview",
            axum::routing::post(api::compensation_preview),
        )
        .route("/api/ere", axum::routing::get(ere::ere_status))
        .route("/api/ere/refresh", axum::routing::post(ere::ere_refresh))
        .route("/api/ere/enabled", axum::routing::post(ere::ere_set_enabled))
        .route("/api/ere/disconnect", axum::routing::post(ere::ere_disconnect))
        .route("/api/ere/price", axum::routing::get(ere::ere_price))
        .route(
            "/api/vehicles",
            axum::routing::get(api::vehicles_list).put(api::set_vehicles),
        )
        .route(
            "/api/vehicles/ha-entities",
            axum::routing::get(api::vehicle_ha_entities),
        )
        .route(
            "/api/ev/vehicle",
            axum::routing::put(api::set_ev_vehicle),
        )
        .route("/api/ev/assist", axum::routing::put(control_api::set_ev_assist))
        .route("/api/ev/switch-phases", axum::routing::put(control_api::set_ev_switch_phases))
        .route("/api/battery/manual", axum::routing::post(control_api::battery_manual))
        .route("/api/devices/{asset_id}/command", axum::routing::post(control_api::device_command))
        .route("/api/commands", axum::routing::get(control_api::commands))
        .route("/api/auth/status", axum::routing::get(api::auth_status))
        .route("/api/auth/login", axum::routing::post(api::auth_login))
        .route("/api/auth/logout", axum::routing::post(api::auth_logout))
        .route("/api/system/diagnostics", axum::routing::get(api::system_diagnostics))
        .route("/api/control-plane", axum::routing::get(api::control_plane))
        .route("/api/control-plane/audit", axum::routing::get(api::control_plane_audit))
        .route("/api/v1/status", axum::routing::get(api::status))
        .route("/api/v1/devices", axum::routing::get(api::devices))
        .route(
            "/api/v1/control-plane",
            axum::routing::get(api::control_plane),
        )
        .route(
            "/api/v1/control-plane/audit",
            axum::routing::get(api::control_plane_audit),
        )
        .route(
            "/api/v1/system/diagnostics",
            axum::routing::get(api::system_diagnostics),
        )
        .route("/api/system/backup", axum::routing::get(api::system_backup))
        .route("/api/system/backup/full", axum::routing::get(api::system_backup_full))
        .route(
            "/api/system/restore",
            axum::routing::post(api::system_restore)
                .layer(axum::extract::DefaultBodyLimit::max(api::BACKUP_MAX_BYTES as usize)),
        )
        .route("/api/setup/categories", axum::routing::get(setup::categories))
        .route("/api/plugins", axum::routing::get(setup::plugins_all))
        .route(
            "/api/tasks",
            axum::routing::get(tasks_api::list_tasks).post(tasks_api::create_task),
        )
        .route(
            "/api/tasks/catalog",
            axum::routing::get(tasks_api::task_catalog),
        )
        .route(
            "/api/tasks/templates",
            axum::routing::get(tasks_api::task_templates),
        )
        .route(
            "/api/tasks/notifications",
            axum::routing::get(tasks_api::task_notifications)
                .delete(tasks_api::clear_task_notifications),
        )
        .route(
            "/api/tasks/enabled",
            axum::routing::post(tasks_api::set_tasks_enabled),
        )
        .route(
            "/api/tasks/validate",
            axum::routing::post(tasks_api::validate_task_route),
        )
        .route(
            "/api/tasks/test",
            axum::routing::post(tasks_api::test_task),
        )
        .route(
            "/api/tasks/export.yaml",
            axum::routing::get(tasks_api::export_tasks_yaml),
        )
        .route(
            "/api/tasks/import",
            axum::routing::post(tasks_api::import_tasks_yaml),
        )
        .route(
            "/api/tasks/{task_id}",
            axum::routing::get(tasks_api::get_task)
                .put(tasks_api::update_task)
                .delete(tasks_api::delete_task),
        )
        .route(
            "/api/tasks/{task_id}/trace",
            axum::routing::get(tasks_api::task_trace),
        )
        .route("/api/setup/plugins", axum::routing::get(setup::plugins))
        .route("/api/setup/plugins/{id}/models", axum::routing::get(setup::plugin_models))
        .route("/api/setup/preview", axum::routing::post(setup::preview))
        .route("/api/setup/complete", axum::routing::post(setup::complete))
        .route("/api/setup/devices/{adapter_id}", axum::routing::put(setup::edit_device))
        .route("/api/setup/assets", axum::routing::post(setup::add_assets))
        .route(
            "/api/setup/homeassistant/{adapter_id}/assets",
            axum::routing::post(setup::add_homeassistant_asset),
        )
        .route("/api/adapters/{adapter_id}", axum::routing::delete(setup::delete_adapter))
        .route("/api/assets/{asset_id}", axum::routing::delete(setup::delete_asset))
        .route("/api/discovery", axum::routing::get(setup::discovery_status))
        .route("/api/discovery/scan", axum::routing::post(setup::discovery_scan))
        .route("/api/discovery/pair", axum::routing::post(setup::discovery_pair))
        .route("/api/discovery/add", axum::routing::post(setup::discovery_add))
        .route("/api/diagnostics", axum::routing::get(setup::diagnostics_all))
        .route("/api/diagnostics/{adapter_id}", axum::routing::get(setup::diagnostics_one))
        .route(
            "/api/diagnostics/{adapter_id}/registers",
            axum::routing::post(setup::diagnostics_registers),
        )
        .route("/api/dev/snapshot", axum::routing::get(dev_api::snapshot))
        .route(
            "/api/dev/openapi.json",
            axum::routing::get(dev_api::openapi),
        )
        .route("/api/dev/plan", axum::routing::get(dev_api::plan))
        .route(
            "/api/dev/plan/history",
            axum::routing::get(dev_api::plan_history),
        )
        .route("/api/dev/forecast", axum::routing::get(dev_api::forecast))
        .route(
            "/api/dev/evaluation",
            axum::routing::get(dev_api::evaluation),
        )
        .route("/api/dev/ledger", axum::routing::get(dev_api::ledger))
        .route("/api/dev/prices", axum::routing::get(dev_api::prices))
        .route("/api/dev/samples", axum::routing::get(dev_api::samples))
        .route(
            "/api/dev/ev-sessions",
            axum::routing::get(dev_api::ev_sessions),
        )
        .route("/api/dev/config", axum::routing::get(dev_api::config))
        .route("/ws/status", axum::routing::get(api::ws_status))
        // Python serveert deze twee bestanden expliciet uit `web/static`;
        // de SPA-fallback vanaf de webroot zou anders `index.html` leveren.
        .route_service(
            "/favicon.svg",
            ServeFile::new(
                std::path::Path::new(&web_dir)
                    .join("static")
                    .join("favicon.svg"),
            ),
        )
        .route_service(
            "/manifest.webmanifest",
            ServeFile::new(
                std::path::Path::new(&web_dir)
                    .join("static")
                    .join("manifest.webmanifest"),
            ),
        )
        .fallback_service(
            ServeDir::new(web_dir.clone()).fallback(ServeFile::new(
                std::path::Path::new(&web_dir).join("index.html"),
            )),
        )
        // Directe-poortbewaking (buiten de auth-poort, zoals Python's
        // buitenste `security_and_auth` en binnenste `direct_api_guard`).
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            api::direct_api_gate,
        ))
        // Auth-poort: niet-beheerders mogen alleen lezen (Python-parity).
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            api::auth_gate,
        ))
        // Beveiligingsheaders op alle antwoorden, ook op auth-/poortfouten.
        .layer(axum::middleware::from_fn(api::security_headers))
        .with_state(state.clone());

    let addr = format!("{}:{}", settings.host, settings.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("kan niet binden op {addr}"))?;
    eprintln!("opencore: HTTP-server luistert op {addr}");
    tracing::info!("HTTP-server luistert op http://{addr} (web: {web_dir})");

    // Graceful shutdown op Ctrl+C / SIGTERM. Port van `HemsRuntime.stop`:
    // eerst de lussen stoppen, dan de schrijfbare assets naar een veilige
    // stand brengen en pas daarna de adapters sluiten.
    let shutdown_state = state.clone();
    let shutdown = async move {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("afsluiten aangevraagd; lussen stoppen...");
        let _ = shutdown_state.shutdown.send(());
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let config = shutdown_state.core.read().await.config.clone();
        let results = crate::runtime::safe_defaults_for_restart(&shutdown_state, &config).await;
        for result in &results {
            if !result.applied {
                tracing::warn!(
                    "veilige stand bij afsluiten {}: {}",
                    result.asset_id,
                    result.message
                );
            }
        }
    };

    // ConnectInfo geeft de directe-poortbewaking het echte peer-adres; zonder
    // dat kan zij supervisor- en ingressverkeer niet onderscheiden.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
        .with_graceful_shutdown(shutdown)
        .await
        .context("HTTP-server is plotting gestopt")?;
    state.adapters.write().await.stop_all().await;
    Ok(())
}

/// Pas een gestageerde back-up-restore toe vóór config en database worden
/// geopend (port van Python `apply_pending_restore`).
fn apply_pending_restore(
    data_dir: &Path,
    config_path: &Path,
    db_path: &Path,
) -> anyhow::Result<()> {
    let marker_path = data_dir.join("restore-pending.json");
    if !marker_path.exists() {
        return Ok(());
    }
    let marker: serde_json::Value = match std::fs::read_to_string(&marker_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
    {
        Some(marker) => marker,
        None => {
            eprintln!(
                "opencore: WAARSCHUWING: restore-pending.json is onleesbaar; markering opgeruimd"
            );
            let _ = std::fs::remove_file(&marker_path);
            return Ok(());
        }
    };
    let staging_raw = marker
        .get("staging")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let staging = PathBuf::from(&staging_raw);
    let config_source = staging.join("config.json");
    let db_source = staging.join("hems.db");
    let mut head = [0u8; 16];
    let staging_valid = !staging_raw.trim().is_empty()
        && staging.is_absolute()
        && config_source.is_file()
        && db_source.is_file()
        && std::fs::File::open(&db_source)
            .and_then(|mut file| file.read_exact(&mut head))
            .is_ok()
        && head == *b"SQLite format 3\0";
    if !staging_valid {
        // Een onvolledige of beschadigde staging mag de add-on niet blokkeren.
        // De bestaande configuratie en database blijven dan ongemoeid.
        eprintln!(
            "opencore: WAARSCHUWING: restore-staging is onvolledig of ongeldig; back-up niet toegepast"
        );
        remove_dir_recursive(&staging);
        let _ = std::fs::remove_file(&marker_path);
        return Ok(());
    }
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(&config_source, config_path)?;
    if db_path.exists() {
        std::fs::copy(db_path, db_path.with_extension("db.pre-restore"))?;
    }
    std::fs::copy(&db_source, db_path)?;
    let stem = db_path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(db_path.with_file_name(format!("{stem}{suffix}")));
    }
    remove_dir_recursive(&staging);
    let _ = std::fs::remove_file(&marker_path);
    eprintln!("opencore: gestagede back-up hersteld ({})", staging.display());
    Ok(())
}

fn remove_dir_recursive(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        let _ = std::fs::remove_dir(dir);
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            remove_dir_recursive(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    let _ = std::fs::remove_dir(dir);
}

#[cfg(test)]
mod restore_tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "opencore-restore-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn incomplete_staging_does_not_block_startup() {
        let dir = temp_dir("incomplete");
        let staging = dir.join("restore-staging");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(
            dir.join("restore-pending.json"),
            serde_json::json!({"staging": staging.to_string_lossy()}).to_string(),
        )
        .unwrap();
        let config_path = dir.join("config.json");
        std::fs::write(&config_path, "{}").unwrap();
        let db_path = dir.join("hems.db");
        std::fs::write(&db_path, "bestaande database").unwrap();

        apply_pending_restore(&dir, &config_path, &db_path).unwrap();

        assert!(!dir.join("restore-pending.json").exists());
        assert!(!staging.exists());
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), "{}");
        assert_eq!(
            std::fs::read_to_string(&db_path).unwrap(),
            "bestaande database"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_marker_is_removed_without_blocking_startup() {
        let dir = temp_dir("marker");
        std::fs::write(dir.join("restore-pending.json"), "geen json").unwrap();
        let config_path = dir.join("config.json");
        std::fs::write(&config_path, "{}").unwrap();
        let db_path = dir.join("hems.db");
        std::fs::write(&db_path, "bestaande database").unwrap();

        apply_pending_restore(&dir, &config_path, &db_path).unwrap();

        assert!(!dir.join("restore-pending.json").exists());
        assert_eq!(
            std::fs::read_to_string(&db_path).unwrap(),
            "bestaande database"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
