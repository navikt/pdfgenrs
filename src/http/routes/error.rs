use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use metrics::counter;
use opentelemetry::trace::TraceContextExt;
use tracing::{error, warn};
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::pdf::ImageRejection;
use crate::request_id::current_request_id;
use crate::typst_world::TypstWorldError;

impl From<ImageRejection> for ApiError {
    fn from(rejection: ImageRejection) -> Self {
        let reason = rejection.reason();
        let detail = rejection.to_string();
        if rejection.is_too_large() {
            Self::ImageTooLarge { detail, reason }
        } else {
            Self::InvalidImage { detail, reason }
        }
    }
}

/// Centralized error type for API route handlers.
///
/// Each variant maps to a specific HTTP status code and carries enough context
/// for structured logging while returning a safe message to the client.
///
/// `ApiError` responses use the [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457)
/// Problem Details format (`application/problem+json`).
pub(crate) enum ApiError {
    /// The requested template or application was not found.
    NotFound,
    /// The requested path does not match an API route.
    UnknownPath {
        detail: String,
    },
    /// An internal error occurred during document generation.
    GenerationFailed {
        app_name: String,
        template_name: Option<String>,
        source: anyhow::Error,
        /// When `true`, the error detail is included in the response body.
        dev_mode: bool,
    },
    /// The request body content type is not supported.
    UnsupportedMediaType,
    /// The uploaded image is malformed or contradicts its declared content type.
    ///
    /// The detail is safe to return to the client: it is built from a closed set of
    /// format names and numeric dimensions, never from raw request content.
    InvalidImage {
        detail: String,
        reason: &'static str,
    },
    /// The uploaded image is well-formed but exceeds a configured size limit.
    ImageTooLarge {
        detail: String,
        reason: &'static str,
    },
    RequestBodyTimeout,
    /// The compilation task exceeded the configured timeout.
    RequestTimeout {
        app_name: String,
        template_name: Option<String>,
    },
    /// The server is overloaded and cannot accept more compilation requests right now.
    ServiceOverloaded {
        /// Suggested number of seconds the client should wait before retrying.
        retry_after_seconds: u64,
    },
}

#[cfg(test)]
impl std::fmt::Debug for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "NotFound"),
            Self::UnknownPath { .. } => write!(f, "UnknownPath"),
            Self::GenerationFailed {
                app_name,
                template_name,
                ..
            } => {
                write!(f, "GenerationFailed({app_name}, {template_name:?})")
            }
            Self::UnsupportedMediaType => write!(f, "UnsupportedMediaType"),
            Self::InvalidImage { reason, .. } => write!(f, "InvalidImage({reason})"),
            Self::ImageTooLarge { reason, .. } => write!(f, "ImageTooLarge({reason})"),
            Self::RequestBodyTimeout => write!(f, "RequestBodyTimeout"),
            Self::RequestTimeout {
                app_name,
                template_name,
            } => {
                write!(f, "RequestTimeout({app_name}, {template_name:?})")
            }
            Self::ServiceOverloaded { .. } => write!(f, "ServiceOverloaded"),
        }
    }
}

/// Returns the current OpenTelemetry trace ID if one is active, or `None`.
fn current_trace_id() -> Option<String> {
    let context = tracing::Span::current().context();
    let span_ref = context.span();
    let span_context = span_ref.span_context();
    if span_context.is_valid() {
        Some(format!("{:032x}", span_context.trace_id()))
    } else {
        None
    }
}

/// Builds an RFC 9457 Problem Details JSON response.
///
/// The `type` member is a machine-readable URI identifying the problem type,
/// allowing clients to programmatically distinguish error categories.
fn problem_response(status: StatusCode, problem_type: &str, detail: &str) -> Response {
    let mut body = serde_json::json!({
        "type": problem_type,
        "title": status.canonical_reason().unwrap_or("Error"),
        "status": status.as_u16(),
        "detail": detail,
    });

    if let Some(trace_id) = current_trace_id() {
        body["trace_id"] = serde_json::Value::String(trace_id);
    }

    if let Some(request_id) = current_request_id() {
        body["request_id"] = serde_json::Value::String(request_id);
    }

    (
        status,
        [(
            header::CONTENT_TYPE,
            "application/problem+json; charset=utf-8",
        )],
        body.to_string(),
    )
        .into_response()
}

/// Converts framework-generated HTTP errors to RFC 9457 Problem Details responses.
pub(crate) async fn framework_error_response(response: Response) -> Response {
    if response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/problem+json"))
    {
        return response;
    }

    let (problem_type, detail) = match response.status() {
        StatusCode::BAD_REQUEST => (
            "urn:pdfgenrs:error:invalid-request",
            "Request body is invalid",
        ),
        StatusCode::METHOD_NOT_ALLOWED => (
            "urn:pdfgenrs:error:method-not-allowed",
            "Method not allowed",
        ),
        StatusCode::PAYLOAD_TOO_LARGE => (
            "urn:pdfgenrs:error:payload-too-large",
            "Request body exceeds the configured size limit",
        ),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => (
            "urn:pdfgenrs:error:unsupported-media-type",
            "Unsupported media type",
        ),
        _ => return response,
    };

    let allow = response.headers().get(header::ALLOW).cloned();
    let mut response = problem_response(response.status(), problem_type, detail);
    if let Some(allow) = allow {
        response.headers_mut().insert(header::ALLOW, allow);
    }
    response
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            Self::NotFound => problem_response(
                StatusCode::NOT_FOUND,
                "urn:pdfgenrs:error:not-found",
                "Template or application not found",
            ),
            Self::UnknownPath { ref detail } => problem_response(
                StatusCode::NOT_FOUND,
                "urn:pdfgenrs:error:not-found",
                detail,
            ),
            Self::GenerationFailed {
                ref app_name,
                ref template_name,
                ref source,
                dev_mode,
            } => {
                if let Some(tmpl) = template_name {
                    error!(app_name = %app_name, template_name = %tmpl, error = %source, "Document generation failed");
                } else {
                    error!(app_name = %app_name, error = %source, "Document generation failed");
                }
                let detail = if dev_mode {
                    format!("{source:#}")
                } else if let Some(export_error) = source.chain().find(|error| {
                    matches!(
                        error.downcast_ref::<TypstWorldError>(),
                        Some(TypstWorldError::CompilationFailed {
                            context: "PDF export",
                            ..
                        })
                    )
                }) {
                    export_error.to_string()
                } else {
                    "Internal server error".to_string()
                };
                problem_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "urn:pdfgenrs:error:generation-failed",
                    &detail,
                )
            }
            Self::UnsupportedMediaType => problem_response(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "urn:pdfgenrs:error:unsupported-media-type",
                "Unsupported media type",
            ),
            Self::InvalidImage { ref detail, reason } => {
                // Client error: logged at warn so it does not burn the 5xx error budget.
                warn!(reason, detail = %detail, "Rejected malformed image upload");
                counter!("image_rejections_total", &[("reason", reason)]).increment(1);
                problem_response(
                    StatusCode::BAD_REQUEST,
                    "urn:pdfgenrs:error:invalid-image",
                    detail,
                )
            }
            Self::ImageTooLarge { ref detail, reason } => {
                warn!(reason, detail = %detail, "Rejected oversized image upload");
                counter!("image_rejections_total", &[("reason", reason)]).increment(1);
                problem_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "urn:pdfgenrs:error:image-too-large",
                    detail,
                )
            }
            Self::RequestBodyTimeout => {
                warn!("Request body timed out");
                problem_response(
                    StatusCode::REQUEST_TIMEOUT,
                    "urn:pdfgenrs:error:request-body-timeout",
                    "Request body upload did not complete in time",
                )
            }
            Self::RequestTimeout {
                ref app_name,
                ref template_name,
            } => {
                let labels = [
                    ("app_name", app_name.clone()),
                    (
                        "template_name",
                        template_name
                            .clone()
                            .unwrap_or_else(|| "unknown".to_owned()),
                    ),
                ];
                counter!("template_compilation_timeout_responses_total", &labels).increment(1);
                if let Some(tmpl) = template_name {
                    error!(app_name = %app_name, template_name = %tmpl, "Compilation timed out");
                } else {
                    error!(app_name = %app_name, "Compilation timed out");
                }
                problem_response(
                    StatusCode::REQUEST_TIMEOUT,
                    "urn:pdfgenrs:error:timeout",
                    "Request timed out",
                )
            }
            Self::ServiceOverloaded {
                retry_after_seconds,
            } => {
                let mut response = problem_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "urn:pdfgenrs:error:overloaded",
                    "Service is overloaded, try again later",
                );
                if let Ok(value) = retry_after_seconds.to_string().parse() {
                    response.headers_mut().insert(header::RETRY_AFTER, value);
                }
                response
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, anyhow};
    use axum::http::StatusCode;
    use http_body_util::BodyExt;

    async fn status_and_body(error: ApiError) -> anyhow::Result<(StatusCode, serde_json::Value)> {
        let response = error.into_response();
        let status = response.status();
        let content_type = response
            .headers()
            .get("content-type")
            .ok_or_else(|| anyhow!("missing content-type header"))?
            .to_str()
            .context("invalid content-type header")?;
        assert_eq!(content_type, "application/problem+json; charset=utf-8");
        let body = response
            .into_body()
            .collect()
            .await
            .context("failed to read response body")?
            .to_bytes();
        let json: serde_json::Value =
            serde_json::from_slice(&body).context("response body must be valid JSON")?;
        Ok((status, json))
    }

    #[tokio::test]
    async fn not_found_returns_404() -> anyhow::Result<()> {
        let (status, body) = status_and_body(ApiError::NotFound).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["type"], "urn:pdfgenrs:error:not-found");
        assert_eq!(body["title"], "Not Found");
        assert_eq!(body["status"], 404);
        assert_eq!(body["detail"], "Template or application not found");
        Ok(())
    }

    #[tokio::test]
    async fn generation_failed_returns_500_with_template() -> anyhow::Result<()> {
        let error = ApiError::GenerationFailed {
            app_name: "myapp".to_string(),
            template_name: Some("template1".to_string()),
            source: anyhow!("render error"),
            dev_mode: false,
        };
        let (status, body) = status_and_body(error).await?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["type"], "urn:pdfgenrs:error:generation-failed");
        assert_eq!(body["title"], "Internal Server Error");
        assert_eq!(body["status"], 500);
        assert_eq!(body["detail"], "Internal server error");
        Ok(())
    }

    #[tokio::test]
    async fn generation_failed_returns_500_without_template() -> anyhow::Result<()> {
        let error = ApiError::GenerationFailed {
            app_name: "myapp".to_string(),
            template_name: None,
            source: anyhow!("render error"),
            dev_mode: false,
        };
        let (status, body) = status_and_body(error).await?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["type"], "urn:pdfgenrs:error:generation-failed");
        assert_eq!(body["title"], "Internal Server Error");
        assert_eq!(body["status"], 500);
        assert_eq!(body["detail"], "Internal server error");
        Ok(())
    }

    #[tokio::test]
    async fn generation_failed_returns_error_detail_in_dev_mode() -> anyhow::Result<()> {
        let error = ApiError::GenerationFailed {
            app_name: "myapp".to_string(),
            template_name: Some("template1".to_string()),
            source: anyhow!("typst compilation error: missing field"),
            dev_mode: true,
        };
        let (status, body) = status_and_body(error).await?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["type"], "urn:pdfgenrs:error:generation-failed");
        assert_eq!(body["detail"], "typst compilation error: missing field");
        Ok(())
    }

    #[tokio::test]
    async fn generation_failed_exposes_pdf_export_diagnostics_in_production() -> anyhow::Result<()>
    {
        let source = crate::pdf::PdfRenderError::from(TypstWorldError::CompilationFailed {
            context: "PDF export",
            messages: vec![
                "first export diagnostic".to_string(),
                "second export diagnostic".to_string(),
            ],
        });
        let error = ApiError::GenerationFailed {
            app_name: "myapp".to_string(),
            template_name: Some("template1".to_string()),
            source: anyhow::Error::new(source).context("private internal context"),
            dev_mode: false,
        };
        let (status, body) = status_and_body(error).await?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["type"], "urn:pdfgenrs:error:generation-failed");
        assert_eq!(
            body["detail"],
            "Typst PDF export failed: first export diagnostic; second export diagnostic"
        );
        Ok(())
    }

    #[tokio::test]
    async fn generation_failed_hides_other_diagnostics_in_production() -> anyhow::Result<()> {
        for context in ["compilation", "HTML export"] {
            let source = TypstWorldError::CompilationFailed {
                context,
                messages: vec!["private diagnostic".to_string()],
            };
            let error = ApiError::GenerationFailed {
                app_name: "myapp".to_string(),
                template_name: None,
                source: anyhow::Error::new(source),
                dev_mode: false,
            };
            let (_, body) = status_and_body(error).await?;
            assert_eq!(body["detail"], "Internal server error");
        }
        let error = ApiError::GenerationFailed {
            app_name: "myapp".to_string(),
            template_name: None,
            source: anyhow!("Typst PDF export failed: unrelated internal error"),
            dev_mode: false,
        };
        let (_, body) = status_and_body(error).await?;
        assert_eq!(body["detail"], "Internal server error");
        Ok(())
    }

    #[tokio::test]
    async fn unsupported_media_type_returns_415() -> anyhow::Result<()> {
        let (status, body) = status_and_body(ApiError::UnsupportedMediaType).await?;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(body["type"], "urn:pdfgenrs:error:unsupported-media-type");
        assert_eq!(body["title"], "Unsupported Media Type");
        assert_eq!(body["status"], 415);
        assert_eq!(body["detail"], "Unsupported media type");
        Ok(())
    }

    #[tokio::test]
    async fn request_timeout_returns_408_with_template() -> anyhow::Result<()> {
        let error = ApiError::RequestTimeout {
            app_name: "myapp".to_string(),
            template_name: Some("template1".to_string()),
        };
        let (status, body) = status_and_body(error).await?;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(body["type"], "urn:pdfgenrs:error:timeout");
        assert_eq!(body["title"], "Request Timeout");
        assert_eq!(body["status"], 408);
        assert_eq!(body["detail"], "Request timed out");
        Ok(())
    }

    #[tokio::test]
    async fn request_timeout_returns_408_without_template() -> anyhow::Result<()> {
        let error = ApiError::RequestTimeout {
            app_name: "myapp".to_string(),
            template_name: None,
        };
        let (status, body) = status_and_body(error).await?;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(body["type"], "urn:pdfgenrs:error:timeout");
        assert_eq!(body["title"], "Request Timeout");
        assert_eq!(body["status"], 408);
        assert_eq!(body["detail"], "Request timed out");
        Ok(())
    }

    #[test]
    fn request_timeout_records_timeout_response_counter() -> anyhow::Result<()> {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let response = ApiError::RequestTimeout {
                app_name: "myapp".to_string(),
                template_name: Some("template1".to_string()),
            }
            .into_response();
            assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);

            let output = handle.render();
            assert!(
                output.contains("template_compilation_timeout_responses_total"),
                "expected timeout response counter in output: {output}"
            );
            Ok::<(), anyhow::Error>(())
        })?;
        Ok(())
    }

    #[tokio::test]
    async fn service_overloaded_returns_503_with_retry_after() -> anyhow::Result<()> {
        let error = ApiError::ServiceOverloaded {
            retry_after_seconds: 10,
        };
        let response = error.into_response();
        let status = response.status();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        let retry_after = response
            .headers()
            .get("retry-after")
            .ok_or_else(|| anyhow!("missing retry-after header"))?
            .to_str()
            .context("invalid retry-after header")?;
        assert_eq!(retry_after, "10");

        let body = response
            .into_body()
            .collect()
            .await
            .context("failed to read response body")?
            .to_bytes();
        let json: serde_json::Value =
            serde_json::from_slice(&body).context("response body must be valid JSON")?;
        assert_eq!(json["type"], "urn:pdfgenrs:error:overloaded");
        assert_eq!(json["title"], "Service Unavailable");
        assert_eq!(json["status"], 503);
        assert_eq!(json["detail"], "Service is overloaded, try again later");
        Ok(())
    }

    #[tokio::test]
    async fn no_request_id_field_without_middleware() -> anyhow::Result<()> {
        let (_, body) = status_and_body(ApiError::NotFound).await?;
        assert!(
            body.get("request_id").is_none(),
            "request_id should be absent when no task-local is set"
        );
        Ok(())
    }

    #[tokio::test]
    async fn request_id_included_when_task_local_set() -> anyhow::Result<()> {
        use crate::request_id::CURRENT_REQUEST_ID;

        let (_, body) = CURRENT_REQUEST_ID
            .scope("test-req-abc".to_string(), async {
                status_and_body(ApiError::NotFound).await
            })
            .await?;
        assert_eq!(
            body["request_id"],
            serde_json::Value::String("test-req-abc".to_string())
        );
        Ok(())
    }
}
