mod tracing_setup;

use anyhow::{Context, Result};
use clap::Parser;
use pdfgenrs::metrics;
use pdfgenrs::runtime_metrics::{self, RuntimeMetricsCollector};
use pdfgenrs::state::{AppAliveness, AppState};
use pdfgenrs::{build_html_converter, build_router, config, template, typst_world};
use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::{RwLock, Semaphore};
use tracing::{info, warn};
use typst::{Feature, Features};

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = config::Config::parse();

    let tracer_provider = tracing_setup::setup_tracing().context("Failed to initialise tracing")?;

    cfg.warn_degenerate_values();

    info!(path = %cfg.templates_dir.display(), "Loading templates");
    let templates = Arc::new(
        template::load_templates_from_dir(&cfg.templates_dir).map_err(|e| {
            tracing::error!(
                error = %e,
                path = %cfg.templates_dir.display(),
                "Failed to load templates"
            );
            e
        })?,
    );
    let data = if cfg.dev_mode {
        info!(path = %cfg.data_dir.display(), "Loading test data");
        let result = template::load_test_data(&cfg.data_dir);
        for diagnostic in &result.diagnostics {
            warn!(
                path = %diagnostic.path.display(),
                kind = ?diagnostic.kind,
                error = %diagnostic.message,
                "Failed to load test data file"
            );
        }
        let summary = result.error_summary();
        if !summary.is_empty() {
            warn!(?summary, "Test data loading completed with errors");
        }
        result.data
    } else {
        HashMap::new()
    };

    let font_dir = cfg.font_dir();
    info!(path = %font_dir.display(), "Loading fonts");
    let fonts = Arc::new(typst_world::load_fonts(&font_dir).map_err(|e| {
        tracing::error!(
            error = %e,
            path = %font_dir.display(),
            "Failed to load fonts"
        );
        e
    })?);

    let aliveness = AppAliveness::new();
    let aliveness_clone = aliveness.clone();

    let (html_converter, html_font_count) = build_html_converter(&cfg.font_dir(), &cfg.root_dir);
    let html_converter = Arc::new(html_converter);
    info!(
        count = html_font_count,
        "Built HTML converter with font aliases"
    );

    if cfg.max_concurrent_compilations > Semaphore::MAX_PERMITS {
        anyhow::bail!(
            "MAX_CONCURRENT_COMPILATIONS must not exceed {}",
            Semaphore::MAX_PERMITS
        );
    }

    let compile_semaphore = if cfg.max_concurrent_compilations > 0 {
        Some(Arc::new(Semaphore::new(cfg.max_concurrent_compilations)))
    } else {
        None
    };

    let state = AppState {
        templates,
        data: Arc::new(RwLock::new(data)),
        aliveness: aliveness.clone(),
        root_dir: Arc::new(cfg.root_dir.clone()),
        resources_dir: Arc::new(cfg.resource_root()),
        config: cfg.clone(),
        fonts,
        pdf_library: Arc::new(typst_world::build_library(Features::default())),
        html_library: Arc::new(typst_world::build_library(
            [Feature::Html].into_iter().collect(),
        )),
        html_converter,
        compile_semaphore,
    };

    let template_count = state.templates.len();
    let font_count = state.fonts.fonts.len();

    let metrics_handle = metrics::setup_metrics_recorder()?;
    ::metrics::gauge!("comemo_eviction_threshold").set(cfg.comemo_eviction_threshold as f64);

    let runtime_metrics = RuntimeMetricsCollector::new(
        state.compile_semaphore.clone(),
        cfg.max_concurrent_compilations,
    )
    .spawn(Duration::from_secs(
        runtime_metrics::DEFAULT_COLLECTION_INTERVAL_SECONDS,
    ));

    let app = build_router(state, metrics_handle);

    let addr = SocketAddr::from(([0, 0, 0, 0], cfg.port));
    info!(
        address = %addr,
        template_count,
        font_count,
        dev_mode = cfg.dev_mode,
        max_concurrent_compilations = cfg.max_concurrent_compilations,
        compile_timeout_seconds = cfg.compile_timeout_seconds,
        request_body_limit_bytes = cfg.request_body_limit_bytes,
        request_body_timeout_seconds = cfg.request_body_timeout_seconds,
        comemo_eviction_threshold = cfg.comemo_eviction_threshold,
        "Starting pdfgenrs server"
    );

    aliveness_clone.set_alive(true);
    aliveness_clone.set_ready(true);

    let listener = tokio::net::TcpListener::bind(addr).await.map_err(|e| {
        tracing::error!(error = %e, address = %addr, "Failed to bind TCP listener");
        aliveness_clone.set_ready(false);
        aliveness_clone.set_alive(false);
        e
    })?;

    let aliveness_for_shutdown = aliveness_clone.clone();
    let drain_seconds = cfg.shutdown_drain_seconds;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            if let Err(e) = shutdown_signal(aliveness_for_shutdown.clone(), drain_seconds).await {
                tracing::error!(error = %e, "Shutdown signal handler failed");
                aliveness_for_shutdown.set_ready(false);
                aliveness_for_shutdown.set_alive(false);
            }
        })
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Server error");
            e
        })?;

    // Flush and export any remaining spans buffered by the batch processor.
    if let Err(e) = tracer_provider.shutdown() {
        warn!(error = %e, "OpenTelemetry tracer provider shutdown error");
    }

    runtime_metrics.shutdown().await;

    Ok(())
}

async fn shutdown_signal(aliveness: AppAliveness, drain_seconds: u64) -> Result<()> {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .context("Failed to install Ctrl+C handler")?;
        Ok::<(), anyhow::Error>(())
    };

    #[cfg(unix)]
    let terminate = async {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .context("Failed to install SIGTERM handler")?;
        sigterm.recv().await;
        Ok::<(), anyhow::Error>(())
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<Result<()>>();

    tokio::select! {
        result = ctrl_c => result?,
        result = terminate => result?,
    }

    drain_shutdown(&aliveness, Duration::from_secs(drain_seconds)).await;
    Ok(())
}

async fn drain_shutdown(aliveness: &AppAliveness, drain_duration: Duration) {
    info!("Shutdown signal received, stopping server...");
    aliveness.set_ready(false);
    if !drain_duration.is_zero() {
        info!(?drain_duration, "Draining existing connections...");
        tokio::time::sleep(drain_duration).await;
    }
    aliveness.set_alive(false);
}

#[cfg(test)]
mod tests {
    use super::drain_shutdown;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::extract::Request;
    use axum::http::StatusCode;
    use axum::middleware::{Next, from_fn};
    use axum_test::TestServer;

    use pdfgenrs::config;
    use pdfgenrs::state::{AppAliveness, AppState};
    use pdfgenrs::{build_html_converter, build_router, metrics, typst_world};
    use tokio::sync::{Notify, RwLock};
    use typst::{Feature, Features};

    fn make_state_with_body_limit(
        templates: HashMap<(String, String), String>,
        data: HashMap<(String, String), Arc<serde_json::Value>>,
        dev_mode: bool,
        request_body_limit_bytes: usize,
    ) -> anyhow::Result<AppState> {
        let templates = templates
            .into_iter()
            .map(|(k, v)| (k, Arc::from(v)))
            .collect();
        let cfg = config::Config {
            port: 8080,
            root_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR")),
            templates_dir: PathBuf::from("templates"),
            resources_dir: PathBuf::from("resources"),
            data_dir: PathBuf::from("data"),
            fonts_dir: PathBuf::from("fonts"),
            dev_mode,
            request_body_limit_bytes,
            request_body_timeout_seconds: config::DEFAULT_REQUEST_BODY_TIMEOUT_SECONDS,
            compile_timeout_seconds: 30,
            shutdown_drain_seconds: 5,
            max_concurrent_compilations: 0,
            semaphore_acquire_timeout_seconds: 10,
            comemo_eviction_threshold: config::DEFAULT_COMEMO_EVICTION_THRESHOLD,
            max_image_dimension_pixels: config::DEFAULT_MAX_IMAGE_DIMENSION_PIXELS,
            max_image_pixels: config::DEFAULT_MAX_IMAGE_PIXELS,
        };
        Ok(AppState {
            templates: Arc::new(templates),
            data: Arc::new(RwLock::new(data)),
            aliveness: AppAliveness::new(),
            root_dir: Arc::new(cfg.root_dir.clone()),
            resources_dir: Arc::new(cfg.resource_root()),
            config: cfg,
            fonts: Arc::new(typst_world::load_fonts(
                &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fonts"),
            )?),
            pdf_library: Arc::new(typst_world::build_library(Features::default())),
            html_library: Arc::new(typst_world::build_library(
                [Feature::Html].into_iter().collect(),
            )),
            compile_semaphore: None,
            html_converter: Arc::new(
                build_html_converter(
                    &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fonts"),
                    &PathBuf::from(env!("CARGO_MANIFEST_DIR")),
                )
                .0,
            ),
        })
    }

    fn make_state(
        templates: HashMap<(String, String), String>,
        data: HashMap<(String, String), Arc<serde_json::Value>>,
        dev_mode: bool,
    ) -> anyhow::Result<AppState> {
        make_state_with_body_limit(templates, data, dev_mode, 2 * 1024 * 1024)
    }

    fn make_empty_state(dev_mode: bool) -> anyhow::Result<AppState> {
        make_state(HashMap::new(), HashMap::new(), dev_mode)
    }

    #[tokio::test]
    async fn build_router_is_alive_route_exists() -> anyhow::Result<()> {
        let server = TestServer::new(build_router(
            make_empty_state(false)?,
            metrics::test_metrics_handle(),
        ));
        let response = server.get("/internal/is_alive").await;
        assert_eq!(response.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_is_ready_route_exists() -> anyhow::Result<()> {
        let server = TestServer::new(build_router(
            make_empty_state(false)?,
            metrics::test_metrics_handle(),
        ));
        let response = server.get("/internal/is_ready").await;
        assert_eq!(response.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_pdf_returns_404_for_missing_template() -> anyhow::Result<()> {
        let server = TestServer::new(build_router(
            make_empty_state(false)?,
            metrics::test_metrics_handle(),
        ));
        let response = server
            .post("/api/v1/genpdf/myapp/mytemplate")
            .json(&serde_json::json!({}))
            .await;
        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_pdf_from_html_returns_pdf() -> anyhow::Result<()> {
        let server = TestServer::new(build_router(
            make_empty_state(false)?,
            metrics::test_metrics_handle(),
        ));
        let response = server
            .post("/api/v1/genpdf/html/myapp")
            .text("<!DOCTYPE html><html><body><h1>Hello</h1></body></html>")
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .ok_or_else(|| anyhow::anyhow!("missing content-type header"))?,
            "application/pdf"
        );
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_pdf_from_image_returns_pdf() -> anyhow::Result<()> {
        let server = TestServer::new(build_router(
            make_empty_state(false)?,
            metrics::test_metrics_handle(),
        ));
        let response = server
            .post("/api/v1/genpdf/image/myapp")
            .content_type("image/png")
            .bytes(axum::body::Bytes::from(std::fs::read(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("resources")
                    .join("NAVLogoRed.png"),
            )?))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .ok_or_else(|| anyhow::anyhow!("missing content-type header"))?,
            "application/pdf"
        );
        Ok(())
    }

    #[tokio::test]
    async fn build_router_get_pdf_returns_405_when_dev_mode_disabled() -> anyhow::Result<()> {
        let server = TestServer::new(build_router(
            make_empty_state(false)?,
            metrics::test_metrics_handle(),
        ));
        let response = server.get("/api/v1/genpdf/myapp/mytemplate").await;
        assert_eq!(response.status_code(), StatusCode::METHOD_NOT_ALLOWED);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_get_pdf_returns_404_when_dev_mode_enabled() -> anyhow::Result<()> {
        let server = TestServer::new(build_router(
            make_empty_state(true)?,
            metrics::test_metrics_handle(),
        ));
        let response = server.get("/api/v1/genpdf/myapp/mytemplate").await;
        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_html_returns_404_for_missing_template() -> anyhow::Result<()> {
        let server = TestServer::new(build_router(
            make_empty_state(false)?,
            metrics::test_metrics_handle(),
        ));
        let response = server
            .post("/api/v1/genhtml/myapp/mytemplate")
            .json(&serde_json::json!({}))
            .await;
        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_get_html_returns_405_when_dev_mode_disabled() -> anyhow::Result<()> {
        let server = TestServer::new(build_router(
            make_empty_state(false)?,
            metrics::test_metrics_handle(),
        ));
        let response = server.get("/api/v1/genhtml/myapp/mytemplate").await;
        assert_eq!(response.status_code(), StatusCode::METHOD_NOT_ALLOWED);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_get_html_returns_404_when_dev_mode_enabled() -> anyhow::Result<()> {
        let server = TestServer::new(build_router(
            make_empty_state(true)?,
            metrics::test_metrics_handle(),
        ));
        let response = server.get("/api/v1/genhtml/myapp/mytemplate").await;
        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_fallback_returns_404_with_template_list() -> anyhow::Result<()> {
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "invoice".to_string()),
            "template".to_string(),
        );
        templates.insert(
            ("otherapp".to_string(), "receipt".to_string()),
            "template".to_string(),
        );
        let state = make_state(templates, HashMap::new(), false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));
        let response = server.get("/unknown/path").await;
        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
        let body = response.text();
        assert!(body.contains("Unknown path. Known templates:"));
        assert!(body.contains("myapp/invoice"));
        assert!(body.contains("otherapp/receipt"));
        Ok(())
    }

    // --- Full HTTP → PDF/HTML integration tests via build_router ---

    #[tokio::test]
    async fn build_router_post_pdf_with_json_data_returns_valid_pdf() -> anyhow::Result<()> {
        let template = r#"#set document(title: "Test", date: auto)
#set page(margin: 1cm)
#let data = json("/data/myapp/mytemplate.json")
= #data.at("title", default: "Untitled")
#data.at("body", default: "")
"#;
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "mytemplate".to_string()),
            template.to_string(),
        );
        let state = make_state(templates, HashMap::new(), false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/myapp/mytemplate")
            .json(&serde_json::json!({
                "title": "Integration Test",
                "body": "This is a full request → PDF flow test"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .ok_or_else(|| anyhow::anyhow!("missing content-type header"))?
                .to_str()?,
            "application/pdf"
        );
        assert!(response.as_bytes().starts_with(b"%PDF"));
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_html_with_json_data_returns_valid_html() -> anyhow::Result<()> {
        let template = "Hello from HTML gen!\n";
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "mytemplate".to_string()),
            template.to_string(),
        );
        let state = make_state(templates, HashMap::new(), false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genhtml/myapp/mytemplate")
            .json(&serde_json::json!({}))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
        let ct = response
            .headers()
            .get("content-type")
            .ok_or_else(|| anyhow::anyhow!("missing content-type header"))?
            .to_str()?;
        assert!(ct.starts_with("text/html"));
        let body = response.text();
        assert!(body.contains("<!DOCTYPE html>"));
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_pdf_from_html_full_flow() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/html/myapp")
            .text("<!DOCTYPE html><html><body><h1>Full flow</h1><p>Test</p></body></html>")
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .ok_or_else(|| anyhow::anyhow!("missing content-type header"))?
                .to_str()?,
            "application/pdf"
        );
        assert_eq!(
            response
                .headers()
                .get("content-disposition")
                .ok_or_else(|| anyhow::anyhow!("missing content-disposition header"))?
                .to_str()?,
            "inline"
        );
        assert!(response.as_bytes().starts_with(b"%PDF"));
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_pdf_from_image_full_flow() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));
        let image_bytes = std::fs::read(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("resources")
                .join("NAVLogoRed.png"),
        )?;

        let response = server
            .post("/api/v1/genpdf/image/myapp")
            .content_type("image/png")
            .bytes(axum::body::Bytes::from(image_bytes))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .ok_or_else(|| anyhow::anyhow!("missing content-type header"))?
                .to_str()?,
            "application/pdf"
        );
        assert!(response.as_bytes().starts_with(b"%PDF"));
        Ok(())
    }

    #[tokio::test]
    async fn build_router_image_endpoint_rejects_gif() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/image/myapp")
            .content_type("image/gif")
            .bytes(axum::body::Bytes::from_static(b"GIF89a..."))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_pdf_empty_json_object() -> anyhow::Result<()> {
        let template = r#"#set document(title: "Test", date: auto)
#set page(margin: 1cm)
Empty JSON test
"#;
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "empty".to_string()),
            template.to_string(),
        );
        let state = make_state(templates, HashMap::new(), false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/myapp/empty")
            .json(&serde_json::json!({}))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
        assert!(response.as_bytes().starts_with(b"%PDF"));
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_pdf_invalid_json_returns_error() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/myapp/mytemplate")
            .content_type("application/json")
            .bytes(axum::body::Bytes::from_static(b"not valid json"))
            .await;

        assert!(
            response.status_code().is_client_error(),
            "Invalid JSON should return a client error, got {}",
            response.status_code()
        );
        Ok(())
    }

    #[tokio::test]
    async fn build_router_get_pdf_with_data_returns_pdf_in_dev_mode() -> anyhow::Result<()> {
        let template = r#"#set document(title: "Dev", date: auto)
#set page(margin: 1cm)
#let data = json("/data/myapp/mytemplate.json")
Dev mode: #data.at("mode", default: "unknown")
"#;
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "mytemplate".to_string()),
            template.to_string(),
        );
        let mut data = HashMap::new();
        data.insert(
            ("myapp".to_string(), "mytemplate".to_string()),
            Arc::new(serde_json::json!({"mode": "dev"})),
        );
        let state = make_state(templates, data, true)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server.get("/api/v1/genpdf/myapp/mytemplate").await;

        assert_eq!(response.status_code(), StatusCode::OK);
        assert!(response.as_bytes().starts_with(b"%PDF"));
        Ok(())
    }

    #[tokio::test]
    async fn build_router_get_html_with_data_returns_html_in_dev_mode() -> anyhow::Result<()> {
        let template = "Dev mode HTML\n";
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "mytemplate".to_string()),
            template.to_string(),
        );
        let mut data = HashMap::new();
        data.insert(
            ("myapp".to_string(), "mytemplate".to_string()),
            Arc::new(serde_json::json!({})),
        );
        let state = make_state(templates, data, true)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server.get("/api/v1/genhtml/myapp/mytemplate").await;

        assert_eq!(response.status_code(), StatusCode::OK);
        let ct = response
            .headers()
            .get("content-type")
            .ok_or_else(|| anyhow::anyhow!("missing content-type header"))?
            .to_str()?;
        assert!(ct.starts_with("text/html"));
        Ok(())
    }

    // --- Edge case: request body limit enforcement ---

    #[tokio::test]
    async fn build_router_enforces_request_body_limit() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));
        let oversized = format!(r#"{{"data":"{}"}}"#, "x".repeat(3 * 1024 * 1024));

        let response = server
            .post("/api/v1/genpdf/myapp/mytemplate")
            .content_type("application/json")
            .bytes(axum::body::Bytes::from(oversized))
            .await;

        assert_eq!(response.status_code(), StatusCode::PAYLOAD_TOO_LARGE);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_enforces_custom_request_body_limit() -> anyhow::Result<()> {
        // Set limit slightly over axum's implicit DefaultBodyLimit of 2MB
        // (see https://docs.rs/axum/latest/axum/extract/struct.DefaultBodyLimit.html)
        let custom_limit: usize = 1024 + 2 * 1024 * 1024;
        let state =
            make_state_with_body_limit(HashMap::new(), HashMap::new(), false, custom_limit)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        // A request body that exceeds the custom limit should be rejected.
        let oversized = format!(r#"{{"data":"{}"}}"#, "x".repeat(custom_limit));
        let response = server
            .post("/api/v1/genpdf/myapp/mytemplate")
            .content_type("application/json")
            .bytes(axum::body::Bytes::from(oversized))
            .await;
        assert_eq!(response.status_code(), StatusCode::PAYLOAD_TOO_LARGE);

        // A request body within the custom limit should NOT be rejected as too large.
        // (It may fail for other reasons, e.g. template not found, but not 413.)
        let within_limit = format!(r#"{{"data":"{}"}}"#, "x".repeat(custom_limit - 100));
        let response = server
            .post("/api/v1/genpdf/myapp/mytemplate")
            .content_type("application/json")
            .bytes(axum::body::Bytes::from(within_limit))
            .await;
        assert_ne!(
            response.status_code(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request within the body limit should not be rejected as too large"
        );

        Ok(())
    }

    #[tokio::test]
    async fn build_router_zero_request_body_limit_rejects_any_body() -> anyhow::Result<()> {
        // REQUEST_BODY_LIMIT_BYTES=0 is parseable but semantically degenerate: it should
        // cause every request carrying a body to be rejected as too large, not panic or
        // silently accept the request.
        let state = make_state_with_body_limit(HashMap::new(), HashMap::new(), false, 0)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/myapp/mytemplate")
            .content_type("application/json")
            .bytes(axum::body::Bytes::from_static(b"{}"))
            .await;

        assert_eq!(response.status_code(), StatusCode::PAYLOAD_TOO_LARGE);
        Ok(())
    }

    // --- Nais endpoints accessible via full router ---

    #[tokio::test]
    async fn build_router_metrics_endpoint_returns_200() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server.get("/internal/metrics").await;

        assert_eq!(response.status_code(), StatusCode::OK);
        Ok(())
    }

    // --- Error scenario integration tests ---

    #[tokio::test]
    async fn build_router_post_html_invalid_json_returns_error() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genhtml/myapp/mytemplate")
            .content_type("application/json")
            .bytes(axum::body::Bytes::from_static(b"not valid json"))
            .await;

        assert!(
            response.status_code().is_client_error(),
            "Invalid JSON should return a client error, got {}",
            response.status_code()
        );
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_pdf_non_json_content_type_returns_error() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/myapp/mytemplate")
            .content_type("text/plain")
            .bytes(axum::body::Bytes::from_static(b"plain text"))
            .await;

        assert!(
            response.status_code().is_client_error(),
            "Non-JSON content type should return a client error, got {}",
            response.status_code()
        );
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_html_non_json_content_type_returns_error() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genhtml/myapp/mytemplate")
            .content_type("text/plain")
            .bytes(axum::body::Bytes::from_static(b"plain text"))
            .await;

        assert!(
            response.status_code().is_client_error(),
            "Non-JSON content type should return a client error, got {}",
            response.status_code()
        );
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_pdf_invalid_template_returns_500() -> anyhow::Result<()> {
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "broken".to_string()),
            "#this-is-not-valid-typst-syntax(((".to_string(),
        );
        let state = make_state(templates, HashMap::new(), false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/myapp/broken")
            .json(&serde_json::json!({}))
            .await;

        assert_eq!(response.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_html_invalid_template_returns_500() -> anyhow::Result<()> {
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "broken".to_string()),
            "#this-is-not-valid-typst-syntax(((".to_string(),
        );
        let state = make_state(templates, HashMap::new(), false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genhtml/myapp/broken")
            .json(&serde_json::json!({}))
            .await;

        assert_eq!(response.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_image_corrupted_data_returns_400() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/image/myapp")
            .content_type("image/png")
            .bytes(axum::body::Bytes::from_static(b"not a valid png"))
            .await;

        assert_eq!(response.status_code(), StatusCode::BAD_REQUEST);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_image_no_content_type_returns_415() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/image/myapp")
            .bytes(axum::body::Bytes::from_static(b"some bytes"))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_enforces_body_limit_on_html_to_pdf() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));
        let oversized = "x".repeat(3 * 1024 * 1024);

        let response = server
            .post("/api/v1/genpdf/html/myapp")
            .content_type("text/plain")
            .bytes(axum::body::Bytes::from(oversized))
            .await;

        assert_eq!(response.status_code(), StatusCode::PAYLOAD_TOO_LARGE);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_enforces_body_limit_on_image_to_pdf() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));
        let oversized = vec![0u8; 3 * 1024 * 1024];

        let response = server
            .post("/api/v1/genpdf/image/myapp")
            .content_type("image/png")
            .bytes(axum::body::Bytes::from(oversized))
            .await;

        assert_eq!(response.status_code(), StatusCode::PAYLOAD_TOO_LARGE);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_pdf_404_returns_problem_json() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/myapp/nonexistent")
            .json(&serde_json::json!({}))
            .await;

        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .ok_or_else(|| anyhow::anyhow!("missing content-type header"))?
                .to_str()?,
            "application/problem+json; charset=utf-8"
        );
        let body: serde_json::Value = serde_json::from_slice(response.as_bytes())?;
        assert_eq!(body["type"], "urn:pdfgenrs:error:not-found");
        assert_eq!(body["status"], 404);
        assert_eq!(body["detail"], "Template or application not found");
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_html_404_returns_problem_json() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genhtml/myapp/nonexistent")
            .json(&serde_json::json!({}))
            .await;

        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .ok_or_else(|| anyhow::anyhow!("missing content-type header"))?
                .to_str()?,
            "application/problem+json; charset=utf-8"
        );
        let body: serde_json::Value = serde_json::from_slice(response.as_bytes())?;
        assert_eq!(body["type"], "urn:pdfgenrs:error:not-found");
        assert_eq!(body["status"], 404);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_image_415_returns_problem_json() -> anyhow::Result<()> {
        let state = make_empty_state(false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/image/myapp")
            .content_type("image/gif")
            .bytes(axum::body::Bytes::from_static(b"GIF89a..."))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .ok_or_else(|| anyhow::anyhow!("missing content-type header"))?
                .to_str()?,
            "application/problem+json; charset=utf-8"
        );
        let body: serde_json::Value = serde_json::from_slice(response.as_bytes())?;
        assert_eq!(body["type"], "urn:pdfgenrs:error:unsupported-media-type");
        assert_eq!(body["status"], 415);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_post_pdf_500_returns_problem_json() -> anyhow::Result<()> {
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "broken".to_string()),
            "#this-is-not-valid-typst-syntax(((".to_string(),
        );
        let state = make_state(templates, HashMap::new(), false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/myapp/broken")
            .json(&serde_json::json!({}))
            .await;

        assert_eq!(response.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .ok_or_else(|| anyhow::anyhow!("missing content-type header"))?
                .to_str()?,
            "application/problem+json; charset=utf-8"
        );
        let body: serde_json::Value = serde_json::from_slice(response.as_bytes())?;
        assert_eq!(body["type"], "urn:pdfgenrs:error:generation-failed");
        assert_eq!(body["status"], 500);
        assert_eq!(body["detail"], "Internal server error");
        Ok(())
    }

    #[tokio::test]
    async fn build_router_get_pdf_invalid_template_returns_500_in_dev_mode() -> anyhow::Result<()> {
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "broken".to_string()),
            "#this-is-not-valid-typst-syntax(((".to_string(),
        );
        let mut data = HashMap::new();
        data.insert(
            ("myapp".to_string(), "broken".to_string()),
            Arc::new(serde_json::json!({})),
        );
        let state = make_state(templates, data, true)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server.get("/api/v1/genpdf/myapp/broken").await;

        assert_eq!(response.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        Ok(())
    }

    #[tokio::test]
    async fn build_router_get_html_invalid_template_returns_500_in_dev_mode() -> anyhow::Result<()>
    {
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "broken".to_string()),
            "#this-is-not-valid-typst-syntax(((".to_string(),
        );
        let mut data = HashMap::new();
        data.insert(
            ("myapp".to_string(), "broken".to_string()),
            Arc::new(serde_json::json!({})),
        );
        let state = make_state(templates, data, true)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server.get("/api/v1/genhtml/myapp/broken").await;

        assert_eq!(response.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        Ok(())
    }

    #[tokio::test]
    async fn graceful_shutdown_drains_inflight_pdf_and_updates_health() -> anyhow::Result<()> {
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "document".to_string()),
            "#set document(title: \"Test\", date: auto)\n#set page(margin: 1cm)\nHello!"
                .to_string(),
        );
        let state = make_state(templates, HashMap::new(), false)?;
        let aliveness = state.aliveness.clone();
        aliveness.set_alive(true);
        aliveness.set_ready(true);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let started_wait = started.notified();
        let app = build_router(state, metrics::test_metrics_handle()).layer(from_fn({
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            move |request: Request, next: Next| {
                let started = Arc::clone(&started);
                let release = Arc::clone(&release);
                async move {
                    if request.uri().path() == "/api/v1/genpdf/myapp/document" {
                        started.notify_one();
                        release.notified().await;
                    }
                    next.run(request).await
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let shutdown_aliveness = aliveness.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                    drain_shutdown(&shutdown_aliveness, Duration::from_millis(500)).await;
                })
                .await
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/api/v1/genpdf/myapp/document");
        let in_flight = tokio::spawn({
            let client = client.clone();
            let url = url.clone();
            async move { client.post(url).json(&serde_json::json!({})).send().await }
        });

        tokio::time::timeout(Duration::from_secs(5), started_wait).await?;
        shutdown_tx
            .send(())
            .map_err(|_| anyhow::anyhow!("server shutdown receiver closed"))?;

        tokio::time::timeout(Duration::from_secs(5), async {
            while aliveness.is_ready() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(aliveness.is_alive());
        assert_eq!(
            client
                .get(format!("http://{addr}/internal/is_ready"))
                .send()
                .await?
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            client
                .get(format!("http://{addr}/internal/is_alive"))
                .send()
                .await?
                .status(),
            StatusCode::OK
        );
        assert!(!server.is_finished());

        release.notify_one();
        let response = tokio::time::timeout(Duration::from_secs(5), in_flight).await???;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.bytes().await?.starts_with(b"%PDF"));

        tokio::time::timeout(Duration::from_secs(5), server).await???;
        assert!(!aliveness.is_alive());

        let after_shutdown = client.post(url).send().await;
        assert!(after_shutdown.is_err());
        Ok(())
    }
}
