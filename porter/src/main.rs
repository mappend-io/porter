use crate::app_state::AppState;
use crate::config::Config;
use crate::handlers::{
    get_base_globe_terrain_payload, get_child_tileset, get_content_payload, get_content_toplevel,
    get_download_instances, get_download_list, get_download_page, get_download_script,
    get_features_api, get_features_collection, get_features_collections, get_features_conformance,
    get_features_items, get_features_landing, get_layers, get_overlay_tile, get_package_download,
    get_pmtiles, get_properties_schema, get_root_tileset, get_root_tileset_top_node,
    get_terrarium_tile, get_wmts_class_tile, get_wmts_simple_imagery,
};
use crate::middleware::{cache_forever, cache_short, security_headers};
use anyhow::{Context, Result};
use axum::middleware::from_fn;
use axum::{
    Router,
    http::HeaderValue,
    routing::{get, post},
};
use moka::future::Cache;
use resource_io::{ResourceLoader, ResourceLoaderConfig};
use std::sync::Arc;
use tokio::net::TcpListener;
use tower_http::CompressionLevel;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{And, DefaultPredicate, NotForContentType, Predicate};
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::info;

pub mod app_state;
pub mod config;
pub mod content_encoding;
pub mod download;
pub mod emulation;
pub mod handlers;
pub mod heights;
pub mod inline_owt_referenced_models;
pub mod layer_definition;
pub mod logging;
pub mod middleware;
pub mod model_bundles;
pub mod mvt;
pub mod overlay;
pub mod pmtiles;
pub mod s2_utils;
pub mod tiles3d;
pub mod utils;
pub mod vector_source;
pub mod vector_tiles;

#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "embedded-viewer")]
pub mod viewer;

#[cfg(feature = "embedded-viewer")]
pub mod terrarium_viewer;

/// Compress responses for clients that accept it, preferring zstd. Fastest
/// levels still get most of the ratio on tiles (~4x on combined GLBs and
/// GeoJSON) at a fraction of the CPU. Images and responses that already
/// carry a Content-Encoding are left alone, and so are packages' archives:
/// gigabytes of files that are compressed already.
pub(crate) fn compression() -> CompressionLayer<And<DefaultPredicate, NotForContentType>> {
    let compressible =
        DefaultPredicate::new().and(NotForContentType::const_new("application/x-tar"));
    CompressionLayer::new()
        .quality(CompressionLevel::Fastest)
        .compress_when(compressible)
}

fn main() -> Result<()> {
    // Slurp from .env
    dotenvy::dotenv().ok();

    // Load config
    let config = Config::load();

    // --cpus: that many threads serving requests, and that much CPU-heavy
    // work at once behind them. Otherwise, every core.
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.enable_all();
    if let Some(cpus) = config.cpus {
        resource_io::cpu::set_cpus(cpus.get());
        runtime.worker_threads(cpus.get());
    }
    runtime.build()?.block_on(serve(config))
}

async fn serve(config: Config) -> Result<()> {
    // Setup logging
    logging::setup_logging(&config.log_level, config.pretty_log);
    info!("Using {} CPU cores", resource_io::cpu::cpus());

    // Setup metrics listener
    let metrics_addr: Option<std::net::SocketAddr> = config
        .metrics_listen_addr
        .as_deref()
        .map(str::parse)
        .transpose()
        .expect("invalid metrics listen address");

    if let Some(addr) = metrics_addr {
        info!("Prometheus metrics listening on {:?}", addr);
        metrics_exporter_prometheus::PrometheusBuilder::new()
            .add_global_label("app", "porter")
            .set_buckets_for_metric(
                metrics_exporter_prometheus::Matcher::Suffix("duration_seconds".into()),
                &[
                    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
                    30.0,
                ],
            )?
            .with_http_listener(addr)
            .install()
            .expect("failed to install Prometheus recorder");
    }

    let prometheus_layer = axum_prometheus::PrometheusMetricLayer::new();

    // Using moka here to get ttl
    let layer_definition_cache = Cache::builder()
        .time_to_live(config.layer_definition_ttl)
        // An instance of a template brings ~175 layers
        .max_capacity(4_096)
        .build();
    let config_file_cache = Cache::builder()
        .time_to_live(config.layer_definition_ttl)
        .max_capacity(1_024)
        .build();

    let resource_loader_config = ResourceLoaderConfig {
        block_cache_bytes: config.block_cache_size.as_u64(),
        entry_cache_bytes: config.entry_cache_size.as_u64(),
        ..Default::default()
    };

    let resource_loader = ResourceLoader::new(resource_loader_config).await;
    let app_state = AppState {
        config: config.clone(),
        base_globe_heights: heights::BaseGlobeHeights::new(resource_loader.clone()),
        resource_loader,
        layer_definition_cache: Arc::new(layer_definition_cache),
        config_file_cache: Arc::new(config_file_cache),
        inline_owt_referenced_models_sources: Default::default(),
        raster_source_cache: terrarium::RasterSourceCache::new(
            config.raster_source_cache_size.as_u64(),
        ),
        overlays: Default::default(),
        downloads: Default::default(),
        vector_tiles: vector_tiles::VectorTiles::new(
            config.vector_source_cache_size.as_u64(),
            config.vector_tile_cache_size.as_u64(),
        ),
    };

    let compat_routes = Router::new()
        .route("/appData", get(emulation::app_data))
        .route("/oauth", get(emulation::oauth))
        .route("/oauth/token", post(emulation::oauth_token))
        .route("/v2/tokens", get(emulation::list_tokens))
        .route("/v1/defaults", get(emulation::get_defaults))
        .route("/v1/me", get(emulation::me))
        .route("/v1/assets", get(emulation::list_assets))
        .route("/v1/assets/{id}", get(emulation::get_asset))
        .route(
            "/v1/assets/{id}/endpoint",
            get(emulation::get_asset_endpoint),
        );

    let short_cache_routes = Router::new()
        .route("/{id}", get(get_root_tileset))
        .route("/layers", get(get_layers))
        .route("/features/collections", get(get_features_collections))
        .route("/features/collections/{id}", get(get_features_collection))
        .route_layer(from_fn(cache_short));

    let long_cache_routes = Router::new()
        .route("/{id}/{hash}/tileset.json", get(get_root_tileset_top_node))
        .route(
            "/{id}/{hash}/properties.schema.json",
            get(get_properties_schema),
        )
        .route(
            "/{id}/{hash}/t/{face}/{level}/{col}/{row}",
            get(get_child_tileset),
        )
        .route(
            "/{id}/{hash}/c/{token}/tileset.json",
            get(get_content_toplevel),
        )
        .route("/{id}/{hash}/c/{token}/{*rest}", get(get_content_payload))
        .route(
            "/{id}/{hash}/bgc/{*rest}",
            get(get_base_globe_terrain_payload),
        )
        .route("/pmtiles/{id}/{file}", get(get_pmtiles))
        .route("/overlay/{id}/{hash}/{zoom}/{x}/{y}", get(get_overlay_tile))
        .route(
            "/overlay/{id}/{hash}/{language}/{zoom}/{x}/{y}",
            get(get_overlay_tile),
        )
        .route("/terrarium/{id}/{zoom}/{x}/{y}", get(get_terrarium_tile))
        .route("/wmts/{id}/{zoom}/{x}/{y}", get(get_wmts_simple_imagery))
        .route(
            "/wmts/{id}/{name}/{hash}/{zoom}/{x}/{y}",
            get(get_wmts_class_tile),
        )
        .route_layer(from_fn(cache_forever));

    let ogc_features_routes = Router::new()
        .route("/features", get(get_features_landing))
        .route("/features/", get(get_features_landing))
        .route("/features/conformance", get(get_features_conformance))
        .route("/features/api", get(get_features_api))
        .route("/features/collections/{id}/items", get(get_features_items));

    // Whole packages, as tar archives: they say themselves how long they're kept
    let download_routes = Router::new().route("/download/{id}/{file}", get(get_package_download));
    // And the page for picking them, and what it reads
    let download_page_routes = Router::new()
        .route("/download", get(get_download_page))
        .route("/download/download.js", get(get_download_script))
        .route("/download/instances.json", get(get_download_instances))
        .route("/download/{id}", get(get_download_list))
        .route_layer(from_fn(cache_short));

    let app = Router::new()
        .merge(compat_routes)
        .merge(download_routes)
        .merge(download_page_routes)
        .merge(ogc_features_routes)
        .merge(short_cache_routes)
        .merge(long_cache_routes)
        .layer(prometheus_layer);

    #[cfg(feature = "embedded-viewer")]
    let app = viewer::root_file_routes(app).fallback(viewer::static_handler);

    #[cfg(feature = "embedded-viewer")]
    let app = app
        .route(
            "/terrarium_viewer/{id}",
            get(terrarium_viewer::index_handler),
        )
        .route(
            "/terrarium_viewer/assets/{*path}",
            get(terrarium_viewer::asset_handler),
        );

    // Opening a base globe reads its whole archive index: do it now, rather
    // than on the first request for a tileset
    tokio::spawn({
        let app_state = app_state.clone();
        async move { app_state.open_base_globes().await }
    });

    let app = app.with_state(app_state.clone());

    // What PMTiles clients read of responses from another origin, besides
    // what browsers always show them
    const EXPOSED_HEADERS: [axum::http::HeaderName; 2] =
        [axum::http::header::ETAG, axum::http::header::CONTENT_RANGE];
    let app = match config.cors_origin.as_deref() {
        None => app,
        Some("*") => app.layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any)
                .expose_headers(EXPOSED_HEADERS),
        ),
        Some(origin) => app.layer(
            CorsLayer::new()
                .allow_origin(origin.parse::<HeaderValue>().context("Bad CORS origin")?)
                .allow_methods(Any)
                .allow_headers(Any)
                .expose_headers(EXPOSED_HEADERS),
        ),
    };

    let app = app
        .layer(compression())
        .layer(from_fn(security_headers))
        .layer(TraceLayer::new_for_http());

    info!("🚀 Listening on {}", app_state.config.listen_addr);

    if let (Some(cert_path), Some(key_path)) = (&config.tls_cert, &config.tls_key) {
        info!("Using TLS (cert: {}, key: {})", cert_path, key_path);
        let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert_path, key_path)
            .await
            .context("Failed to load TLS certificates")?;

        let addr: std::net::SocketAddr = config
            .listen_addr
            .parse()
            .context("Invalid listen_addr for axum_server")?;

        // Finish in-flight requests on ctrl-c, as the plain listener does
        let handle = axum_server::Handle::new();
        tokio::spawn({
            let handle = handle.clone();
            async move {
                shutdown_signal().await;
                handle.graceful_shutdown(Some(std::time::Duration::from_secs(30)));
            }
        });
        axum_server::bind_rustls(addr, tls_config)
            .handle(handle)
            .serve(app.into_make_service())
            .await?;
    } else {
        let listener = TcpListener::bind(&config.listen_addr).await?;

        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await?;
    }

    Ok(())
}

async fn shutdown_signal() {
    tokio::signal::ctrl_c()
        .await
        .expect("failed to listen for ctrl-c");
    tracing::info!("Shutting down...");
}
