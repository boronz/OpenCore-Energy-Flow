//! OpenCore Energy Flow — entrypoint.
//!
//! Laadt de configuratie (met HA App-opties), opent het grootboek, start de
//! runtime-lussen en de HTTP-server (REST + WebSocket + static web).

use chrono::Utc;
use hems_adapters::AdapterManager;
use hems_core::config::{self, Settings};
use hems_ledger::{Database, LedgerRecorder, LedgerStore};
use hems_server::{api, runtime, state::AppState, state::CoreState};
use std::collections::BTreeMap;
use std::sync::Arc;
use tower_http::services::{ServeDir, ServeFile};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Logging.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("info,hems_server=debug")
            }),
        )
        .init();

    let settings = Settings::default();
    settings.ensure_directories()?;
    tracing::info!("OpenCore Energy Flow start (data-map: {})", settings.data_dir.display());

    // Configuratie laden + HA App-opties toepassen.
    let config_path = settings.resolved_config_file();
    let mut config = config::load_config(Some(&config_path))?;
    let options_path = settings
        .options_file
        .clone()
        .unwrap_or_else(|| settings.data_dir.join("options.json"));
    config = config::apply_ha_options(&config, &options_path)?;
    config::save_config(&config, Some(&config_path))?;

    // Grootboek openen (identiek schema aan de Python-versie).
    let database_url = settings.resolved_database_url();
    let database = Arc::new(Database::open(&database_url)?);
    let store = Arc::new(LedgerStore::new(database.clone()));

    let safe_mode = settings.safe_mode;
    let core = CoreState {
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
    };

    // Adapters bouwen en starten (uit config.json; fase 2 voegt plugins toe).
    let mut adapter_manager = AdapterManager::build(&config);
    adapter_manager.set_safe_mode(safe_mode);
    let start_errors = adapter_manager.start_all().await;
    for err in &start_errors {
        tracing::warn!("adapter: {err}");
    }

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
        shutdown: Arc::new(tokio::sync::broadcast::channel(1).0),
    });

    // Runtime-lussen starten.
    runtime::spawn_runtime(state.clone());

    // HTTP-server.
    let web_dir = std::env::var("HEMS_WEB_DIR").unwrap_or_else(|_| "web".to_string());
    let app = axum::Router::new()
        .route("/api/health", axum::routing::get(api::health))
        .route("/api/status", axum::routing::get(api::status))
        .route("/api/config", axum::routing::get(api::get_config).put(api::put_config))
        .route("/api/prices", axum::routing::get(api::get_prices))
        .route("/api/plan", axum::routing::get(api::get_plan))
        .route("/api/plan/run", axum::routing::post(api::run_plan))
        .route("/api/ledger/summary", axum::routing::get(api::ledger_summary))
        .route("/api/ledger/day", axum::routing::get(api::ledger_day))
        .route("/api/ledger/intervals", axum::routing::get(api::ledger_intervals))
        .route("/api/devices", axum::routing::get(api::devices))
        .route("/api/meta", axum::routing::get(api::meta))
        .route("/api/mqtt/status", axum::routing::get(api::mqtt_status))
        .route("/api/mqtt/test", axum::routing::post(api::mqtt_test))
        .route("/api/safety/safe", axum::routing::post(api::safety_safe))
        .route("/ws/status", axum::routing::get(api::ws_status))
        .fallback_service(
            ServeDir::new(web_dir.clone()).fallback(ServeFile::new(
                std::path::Path::new(&web_dir).join("index.html"),
            )),
        )
        .with_state(state.clone());

    let addr = format!("{}:{}", settings.host, settings.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("HTTP-server luistert op http://{addr} (web: {web_dir})");

    // Graceful shutdown op Ctrl+C / SIGTERM.
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("afslaan aangevraagd; lussen stoppen...");
        let _ = state.shutdown.send(());
    });

    axum::serve(listener, app).await?;
    Ok(())
}