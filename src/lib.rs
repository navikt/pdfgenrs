//! Public library API for configuring and running `pdfgenrs`.
//!
//! This crate exposes configuration and rendering building blocks and a
//! ready-to-use Axum router for the HTTP API.

/// Runtime server configuration sourced from environment variables.
pub mod config;
mod http;
/// Prometheus metrics middleware and recorder setup.
pub mod metrics;
mod rendering;
/// Process, Tokio runtime, and compilation saturation metrics.
pub mod runtime_metrics;
/// Shared application state and liveness/readiness primitives.
pub mod state;
#[cfg(test)]
mod testutil;

pub(crate) use http::{http_tracing, request_id, routes};
/// Typst-to-HTML rendering functions.
pub use rendering::html;
/// PDF generation functions: Typst-to-PDF, HTML-to-PDF, and image-to-PDF.
pub use rendering::pdf;
/// Template and development data loading helpers.
pub use rendering::template;
/// Typst world, font loading, and compilation utilities.
pub use rendering::typst_world;

use crate::http::routes::error::{ApiError, framework_error_response};
use axum::extract::DefaultBodyLimit;
use axum::{Router, extract::State, middleware, routing::post};
use metrics_exporter_prometheus::PrometheusHandle;
use state::AppState;
use tower_http::limit::RequestBodyLimitLayer;

/// Builds a pre-configured HTML-to-PDF converter with font aliases.
///
/// The converter is built once at startup and shared across requests.
pub use pdf::build_html_converter;

#[cfg(test)]
pub(crate) fn memory_sensitive_test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Builds the full HTTP router for the PDF/HTML generation API.
pub fn build_router(state: AppState, metrics_handle: PrometheusHandle) -> Router {
    let request_body_limit = RequestBodyLimitLayer::new(state.config.request_body_limit_bytes);
    let admission = middleware::from_fn_with_state(
        routes::RenderAdmission::new(&state.config),
        routes::RenderAdmission::admit,
    );
    let mut template_pdf = post(routes::pdf::post_pdf);
    let mut template_html = post(routes::html::post_html);
    if state.config.dev_mode {
        template_pdf = template_pdf.get(routes::pdf::get_pdf);
        template_html = template_html.get(routes::html::get_html);
    }

    let pdf_router = Router::new()
        .route(
            "/html/{app_name}",
            post(routes::pdf::post_pdf_from_html).route_layer(admission.clone()),
        )
        .route(
            "/image/{app_name}",
            post(routes::pdf::post_pdf_from_image).route_layer(admission.clone()),
        )
        .route(
            "/{app_name}/{template}",
            template_pdf.route_layer(admission.clone()),
        );
    let html_router = Router::new().route(
        "/{app_name}/{template}",
        template_html.route_layer(admission),
    );

    let api_routes = Router::new()
        .nest("/api/v1/genpdf", pdf_router)
        .nest("/api/v1/genhtml", html_router)
        .fallback(fallback_handler)
        .layer(request_body_limit)
        .layer(middleware::map_response(framework_error_response));

    let api_routes = http_tracing::apply_http_tracing_layer(api_routes);
    let nais_routes = routes::nais::nais_router(metrics_handle).layer(request_body_limit);

    api_routes
        .merge(nais_routes)
        .layer(middleware::from_fn(request_id::request_id_middleware))
        .layer(middleware::from_fn(metrics::track_metrics))
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

/// Fallback handler that returns 404 with a list of all known templates.
async fn fallback_handler(State(state): State<AppState>) -> ApiError {
    let mut template_names: Vec<String> = state
        .templates
        .keys()
        .map(|(app, tmpl)| format!("{app}/{tmpl}"))
        .collect();
    template_names.sort();

    let body = format!(
        "Unknown path. Known templates:\n{}",
        template_names
            .iter()
            .map(|name| format!("  - {name}"))
            .collect::<Vec<_>>()
            .join("\n")
    );

    ApiError::UnknownPath { detail: body }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{HeaderValue, Request, StatusCode, header};
    use axum::response::Response;
    use axum_test::TestServer;
    use http_body_util::{BodyExt, Full};
    use metrics_exporter_prometheus::PrometheusBuilder;
    use tokio::sync::{Notify, Semaphore};
    use tokio::time::timeout;

    use super::*;
    use crate::testutil::make_state;

    #[tokio::test]
    async fn fallback_returns_404_with_template_list() -> anyhow::Result<()> {
        let mut templates = HashMap::new();
        templates.insert(
            ("appa".to_string(), "doc".to_string()),
            "Hello\n".to_string(),
        );
        templates.insert(
            ("appb".to_string(), "letter".to_string()),
            "World\n".to_string(),
        );
        let state = make_state(templates, HashMap::new(), false)?;
        let metrics_handle = metrics::test_metrics_handle();
        let router = build_router(state, metrics_handle);
        let server = TestServer::new(router);

        let response = server.get("/nonexistent/path").await;

        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
        assert_problem_response(
            &response,
            StatusCode::NOT_FOUND,
            "urn:pdfgenrs:error:not-found",
        )?;
        let body: serde_json::Value = serde_json::from_str(&response.text())?;
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("Unknown path. Known templates:"))
        );
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("appa/doc"))
        );
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("appb/letter"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn fallback_returns_404_with_empty_template_list() -> anyhow::Result<()> {
        let state = make_state(HashMap::new(), HashMap::new(), false)?;
        let metrics_handle = metrics::test_metrics_handle();
        let router = build_router(state, metrics_handle);
        let server = TestServer::new(router);

        let response = server.get("/does-not-exist").await;

        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
        assert_problem_response(
            &response,
            StatusCode::NOT_FOUND,
            "urn:pdfgenrs:error:not-found",
        )?;
        let body: serde_json::Value = serde_json::from_str(&response.text())?;
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("Unknown path. Known templates:"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn invalid_json_returns_problem_details() -> anyhow::Result<()> {
        let state = make_state(HashMap::new(), HashMap::new(), false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server
            .post("/api/v1/genpdf/myapp/mytemplate")
            .content_type("application/json")
            .bytes(axum::body::Bytes::from_static(b"{"))
            .await;

        assert_problem_response(
            &response,
            StatusCode::BAD_REQUEST,
            "urn:pdfgenrs:error:invalid-request",
        )
    }

    #[tokio::test]
    async fn generation_errors_hide_details_in_production_and_expose_them_in_development()
    -> anyhow::Result<()> {
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "broken".to_string()),
            "#this-is-not-valid-typst-syntax(((".to_string(),
        );
        for path in [
            "/api/v1/genpdf/myapp/broken",
            "/api/v1/genhtml/myapp/broken",
        ] {
            for dev_mode in [false, true] {
                let state = make_state(templates.clone(), HashMap::new(), dev_mode)?;
                let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));
                let response = server.post(path).json(&serde_json::json!({})).await;

                assert_problem_response(
                    &response,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "urn:pdfgenrs:error:generation-failed",
                )?;
                let body: serde_json::Value = serde_json::from_slice(response.as_bytes())?;
                let detail = body["detail"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("missing error detail"))?;
                if dev_mode {
                    assert!(!detail.is_empty());
                    assert_ne!(detail, "Internal server error");
                } else {
                    assert_eq!(detail, "Internal server error");
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn malformed_content_types_return_problem_details() -> anyhow::Result<()> {
        let state = make_state(HashMap::new(), HashMap::new(), false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));
        let malformed = HeaderValue::from_bytes(b"image/png\xff")?;

        let image = server
            .post("/api/v1/genpdf/image/myapp")
            .add_header(header::CONTENT_TYPE, malformed)
            .bytes(axum::body::Bytes::from_static(b"not an image"))
            .await;
        assert_problem_response(
            &image,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "urn:pdfgenrs:error:unsupported-media-type",
        )?;

        for path in [
            "/api/v1/genpdf/myapp/mytemplate",
            "/api/v1/genhtml/myapp/mytemplate",
        ] {
            let response = server
                .post(path)
                .content_type("application/json, text/plain")
                .bytes(axum::body::Bytes::from_static(b"{}"))
                .await;
            assert_problem_response(
                &response,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "urn:pdfgenrs:error:unsupported-media-type",
            )?;
        }
        Ok(())
    }

    async fn dispatch_request(
        mut router: impl axum::ServiceExt<Request<Body>, Response = Response, Error = Infallible>,
        request: Request<Body>,
    ) -> Result<Response, Infallible> {
        router.call(request).await
    }

    #[tokio::test]
    async fn render_admission_rejects_before_buffering_and_recovers_on_cancellation()
    -> anyhow::Result<()> {
        let templates = HashMap::from([(
            ("myapp".to_owned(), "document".to_owned()),
            "Hello".to_owned(),
        )]);
        let mut state = make_state(templates, HashMap::new(), true)?;
        let compile_semaphore = Arc::new(Semaphore::new(1));
        let _held_compile_permit = compile_semaphore.acquire().await?;
        state.compile_semaphore = Some(Arc::clone(&compile_semaphore));
        state.config.max_concurrent_compilations = 1;
        state.config.semaphore_acquire_timeout_seconds = 30;
        state.aliveness.set_ready(true);
        let router = build_router(state, metrics::test_metrics_handle());
        let server = TestServer::new(router.clone());
        let deadline = Duration::from_secs(5);

        let mut admitted = Vec::new();
        for (path, complete_body) in [
            ("/api/v1/genpdf/myapp/document", true),
            ("/api/v1/genhtml/myapp/document", false),
        ] {
            let reading_body = Arc::new(Notify::new());
            let signal = Arc::clone(&reading_body);
            let body = Full::new(axum::body::Bytes::from_static(b"{}"))
                .inspect_frame(move |_| signal.notify_one());
            let body = if complete_body {
                Body::new(body)
            } else {
                Body::new(body.with_trailers(std::future::pending()))
            };
            let request = Request::post(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)?;
            admitted.push(tokio::spawn(dispatch_request(router.clone(), request)));
            timeout(deadline, reading_body.notified()).await?;
        }

        for (path, content_type) in [
            ("/api/v1/genpdf/myapp/document", "application/json"),
            ("/api/v1/genhtml/myapp/document", "application/json"),
            ("/api/v1/genpdf/html/myapp", "text/html"),
            ("/api/v1/genpdf/image/myapp", "image/png"),
        ] {
            let polled = Arc::new(AtomicBool::new(false));
            let polled_in_body = Arc::clone(&polled);
            let body = Full::new(axum::body::Bytes::from_static(b"{}"))
                .inspect_frame(move |_| polled_in_body.store(true, Ordering::Relaxed));
            let request = Request::post(path)
                .header(header::CONTENT_TYPE, content_type)
                .header("x-request-id", "overloaded-request")
                .body(Body::new(body))?;

            let response = timeout(deadline, dispatch_request(router.clone(), request)).await??;

            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert!(!polled.load(Ordering::Relaxed), "body read for {path}");
            assert_eq!(
                response.headers().get(header::RETRY_AFTER),
                Some(&HeaderValue::from_static("30"))
            );
            let bytes = response.into_body().collect().await?.to_bytes();
            let problem: serde_json::Value = serde_json::from_slice(&bytes)?;
            assert_eq!(problem["type"], "urn:pdfgenrs:error:overloaded");
            assert_eq!(problem["request_id"], "overloaded-request");
        }

        assert_problem_response(
            &server.get("/api/v1/genhtml/myapp/document").await,
            StatusCode::SERVICE_UNAVAILABLE,
            "urn:pdfgenrs:error:overloaded",
        )?;
        assert_eq!(
            server.get("/api/v1/genpdf/image/myapp").await.status_code(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        for path in ["/internal/is_ready", "/internal/metrics"] {
            assert_eq!(server.get(path).await.status_code(), StatusCode::OK);
        }

        let upload = admitted
            .pop()
            .ok_or_else(|| anyhow::anyhow!("missing admitted upload"))?;
        upload.abort();
        assert!(upload.await.is_err_and(|err| err.is_cancelled()));

        for _ in 0..2 {
            let response = server
                .post("/api/v1/genpdf/myapp/missing")
                .json(&serde_json::json!({}))
                .await;
            assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
        }

        for request in admitted {
            request.abort();
            assert!(request.await.is_err_and(|err| err.is_cancelled()));
        }
        Ok(())
    }

    #[tokio::test]
    async fn stalled_render_bodies_time_out_and_release_admission_slots() -> anyhow::Result<()> {
        let mut state = make_state(HashMap::new(), HashMap::new(), false)?;
        state.config.max_concurrent_compilations = 1;
        state.config.request_body_timeout_seconds = 1;
        let router = build_router(state, metrics::test_metrics_handle());

        let stalled_request = |(path, content_type): (&str, &str)| {
            let body = Full::new(axum::body::Bytes::from_static(b"{}"))
                .with_trailers(std::future::pending());
            Request::post(path)
                .header(header::CONTENT_TYPE, content_type)
                .header("x-request-id", "stalled-upload")
                .body(Body::new(body))
        };

        for [first, second] in [
            [
                ("/api/v1/genpdf/myapp/document", "application/json"),
                ("/api/v1/genhtml/myapp/document", "application/json"),
            ],
            [
                ("/api/v1/genpdf/html/myapp", "text/html"),
                ("/api/v1/genpdf/image/myapp", "image/png"),
            ],
        ] {
            let first = stalled_request(first)?;
            let second = stalled_request(second)?;
            let (first, second) = timeout(Duration::from_secs(5), async {
                tokio::join!(
                    dispatch_request(router.clone(), first),
                    dispatch_request(router.clone(), second),
                )
            })
            .await?;

            for response in [first?, second?] {
                assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
                assert_eq!(
                    response.headers().get(header::CONTENT_TYPE),
                    Some(&HeaderValue::from_static(
                        "application/problem+json; charset=utf-8"
                    ))
                );
                assert_eq!(
                    response.headers().get("x-request-id"),
                    Some(&HeaderValue::from_static("stalled-upload"))
                );
                let bytes = response.into_body().collect().await?.to_bytes();
                let problem: serde_json::Value = serde_json::from_slice(&bytes)?;
                assert_eq!(problem["type"], "urn:pdfgenrs:error:request-body-timeout");
                assert_eq!(problem["status"], 408);
                assert_eq!(problem["request_id"], "stalled-upload");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn render_body_deadline_does_not_cover_waiting_for_compilation() -> anyhow::Result<()> {
        let templates = HashMap::from([(
            ("myapp".to_owned(), "document".to_owned()),
            "Hello".to_owned(),
        )]);
        let mut state = make_state(templates, HashMap::new(), false)?;
        let semaphore = Arc::new(Semaphore::new(1));
        let _permit = Arc::clone(&semaphore).acquire_owned().await?;
        state.compile_semaphore = Some(semaphore);
        state.config.max_concurrent_compilations = 1;
        state.config.semaphore_acquire_timeout_seconds = 2;
        state.config.request_body_timeout_seconds = 1;
        let router = build_router(state, metrics::test_metrics_handle());
        let server = TestServer::new(router);

        let response = timeout(
            Duration::from_secs(5),
            server
                .post("/api/v1/genpdf/myapp/document")
                .json(&serde_json::json!({})),
        )
        .await?;
        assert_problem_response(
            &response,
            StatusCode::SERVICE_UNAVAILABLE,
            "urn:pdfgenrs:error:overloaded",
        )
    }

    #[tokio::test]
    async fn client_timeout_cancels_queued_compilation_without_stealing_permit()
    -> anyhow::Result<()> {
        let mut templates = HashMap::new();
        templates.insert(
            ("myapp".to_string(), "document".to_string()),
            "#set document(title: \"Test\", date: auto)\n#set page(margin: 1cm)\nHello!"
                .to_string(),
        );
        let mut state = make_state(templates, HashMap::new(), false)?;
        let semaphore = Arc::new(Semaphore::new(1));
        state.compile_semaphore = Some(Arc::clone(&semaphore));
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));
        let held = Arc::clone(&semaphore).acquire_owned().await?;

        let canceled = timeout(
            Duration::from_millis(100),
            server
                .post("/api/v1/genpdf/myapp/document")
                .json(&serde_json::json!({})),
        )
        .await;
        assert!(canceled.is_err(), "request should wait for the held permit");

        drop(held);
        let permit = timeout(
            Duration::from_secs(5),
            Arc::clone(&semaphore).acquire_owned(),
        )
        .await
        .map_err(|_| anyhow::anyhow!("canceled request retained the compilation permit"))??;
        drop(permit);

        let response = server
            .post("/api/v1/genpdf/myapp/document")
            .json(&serde_json::json!({}))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        assert!(response.as_bytes().starts_with(b"%PDF"));
        Ok(())
    }

    #[tokio::test]
    async fn method_not_allowed_returns_problem_details() -> anyhow::Result<()> {
        let state = make_state(HashMap::new(), HashMap::new(), false)?;
        let server = TestServer::new(build_router(state, metrics::test_metrics_handle()));

        let response = server.get("/api/v1/genpdf/myapp/mytemplate").await;

        assert_problem_response(
            &response,
            StatusCode::METHOD_NOT_ALLOWED,
            "urn:pdfgenrs:error:method-not-allowed",
        )
    }

    fn assert_problem_response(
        response: &axum_test::TestResponse,
        expected_status: StatusCode,
        expected_type: &str,
    ) -> anyhow::Result<()> {
        assert_eq!(response.status_code(), expected_status);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .ok_or_else(|| anyhow::anyhow!("missing content-type header"))?
                .to_str()?,
            "application/problem+json; charset=utf-8"
        );
        let body: serde_json::Value = serde_json::from_str(&response.text())?;
        assert_eq!(body["type"], expected_type);
        assert_eq!(body["status"], expected_status.as_u16());
        Ok(())
    }

    #[tokio::test]
    async fn body_limit_allows_request_within_limit() -> anyhow::Result<()> {
        use crate::testutil::make_state_with_body_limit;

        let limit: usize = 1024;
        let state = make_state_with_body_limit(HashMap::new(), HashMap::new(), false, limit)?;
        let metrics_handle = metrics::test_metrics_handle();
        let router = build_router(state, metrics_handle);
        let server = TestServer::new(router);

        let within_limit = vec![b'a'; limit - 1];
        let response = server
            .post("/api/v1/genpdf/myapp/mytemplate")
            .content_type("application/json")
            .bytes(axum::body::Bytes::from(within_limit))
            .await;

        assert_ne!(
            response.status_code(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request within body limit should not be rejected as 413"
        );
        Ok(())
    }

    #[tokio::test]
    async fn body_limit_allows_request_exactly_at_limit() -> anyhow::Result<()> {
        use crate::testutil::make_state_with_body_limit;

        let limit: usize = 1024;
        let state = make_state_with_body_limit(HashMap::new(), HashMap::new(), false, limit)?;
        let metrics_handle = metrics::test_metrics_handle();
        let router = build_router(state, metrics_handle);
        let server = TestServer::new(router);

        let exactly_at_limit = vec![b'a'; limit];
        let response = server
            .post("/api/v1/genpdf/myapp/mytemplate")
            .content_type("application/json")
            .bytes(axum::body::Bytes::from(exactly_at_limit))
            .await;

        assert_ne!(
            response.status_code(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request exactly at body limit should not be rejected as 413"
        );
        Ok(())
    }

    #[test]
    fn body_limit_rejections_return_problem_details_and_emit_http_metrics() -> anyhow::Result<()> {
        use crate::testutil::make_state_with_body_limit;

        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        ::metrics::with_local_recorder(&recorder, || -> anyhow::Result<()> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async {
                let limit: usize = 1024;
                let state =
                    make_state_with_body_limit(HashMap::new(), HashMap::new(), false, limit)?;
                let metrics_handle = metrics::test_metrics_handle();
                let router = build_router(state, metrics_handle);
                let server = TestServer::new(router);
                let oversized = axum::body::Bytes::from(vec![b'a'; limit + 1]);
                let request_id = HeaderValue::from_static("oversized-request");
                for declared_length in [None, Some(oversized.len())] {
                    let request = server
                        .post("/api/v1/genpdf/myapp/mytemplate")
                        .content_type("application/json")
                        .add_header("x-request-id", request_id.clone());
                    let response = match declared_length {
                        Some(length) => request.add_header(header::CONTENT_LENGTH, length),
                        None => request.bytes(oversized.clone()),
                    }
                    .await;

                    assert_problem_response(
                        &response,
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "urn:pdfgenrs:error:payload-too-large",
                    )?;
                    assert_eq!(response.headers().get("x-request-id"), Some(&request_id));
                    let body: serde_json::Value = serde_json::from_slice(response.as_bytes())?;
                    assert_eq!(body["request_id"], request_id.to_str()?);
                }
                Ok::<(), anyhow::Error>(())
            })?;
            Ok(())
        })?;

        let output = handle.render();
        assert!(
            output
                .lines()
                .any(|line| line.starts_with("http_requests_total{")
                    && line.contains(r#"status="413""#)
                    && line.ends_with(" 2")),
            "expected both 413 responses to be counted: {output}"
        );
        Ok(())
    }

    #[test]
    fn non_rejected_requests_still_emit_http_metrics() -> anyhow::Result<()> {
        use crate::testutil::make_state_with_body_limit;

        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        ::metrics::with_local_recorder(&recorder, || -> anyhow::Result<()> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async {
                let limit: usize = 1024;
                let state =
                    make_state_with_body_limit(HashMap::new(), HashMap::new(), false, limit)?;
                let metrics_handle = metrics::test_metrics_handle();
                let router = build_router(state, metrics_handle);
                let server = TestServer::new(router);
                let within_limit = vec![b'a'; limit - 1];
                let response = server
                    .post("/api/v1/genpdf/myapp/mytemplate")
                    .content_type("application/json")
                    .bytes(axum::body::Bytes::from(within_limit))
                    .await;

                assert_eq!(response.status_code(), StatusCode::BAD_REQUEST);
                Ok::<(), anyhow::Error>(())
            })?;
            Ok(())
        })?;

        let output = handle.render();
        assert!(output.contains("http_requests_total"));
        assert!(output.contains(r#"status="400""#));
        Ok(())
    }
}
