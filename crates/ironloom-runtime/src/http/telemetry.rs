//! HTTP header-phase timing with matched route templates, never URLs, bodies or credentials.
use crate::backend::telemetry::HTTP_REQUEST;
use axum::{
    extract::{MatchedPath, Request},
    middleware::Next,
    response::Response,
};
use tracing::Instrument;

/// Records only bounded route/header-phase facts while preserving the original response body.
pub(super) async fn observe(request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
        .unwrap_or("unmatched");
    let method = match request.method().as_str() {
        "GET" => "GET",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "PATCH" => "PATCH",
        "HEAD" => "HEAD",
        "OPTIONS" => "OPTIONS",
        "TRACE" => "TRACE",
        "CONNECT" => "CONNECT",
        _ => "_OTHER",
    };
    let span = tracing::info_span!(target: ironloom_observability::telemetry::TARGET, HTTP_REQUEST,
        "http.request.method" = method,
        "http.route" = route,
        "http.response.status_code" = tracing::field::Empty);
    async {
        let timing = ironloom_observability::telemetry::Operation::start(HTTP_REQUEST);
        let response = next.run(request).await;
        let status = response.status();
        tracing::Span::current().record("http.response.status_code", status.as_u16());
        if status.is_server_error() {
            timing.failed("server_error");
        } else if status.is_client_error() {
            timing.failed("request_rejected");
        } else {
            timing.finish(true);
        }
        // Streaming bodies remain owned by their existing execution/drain path. This measures
        // response headers only and never claims that SSE or external work has terminated.
        response
    }
    .instrument(span)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, http::StatusCode, routing::get};
    use tower_service::Service;
    use tracing::instrument::WithSubscriber;

    #[tokio::test]
    async fn matched_route_context_excludes_request_path_query_headers_and_body() {
        let spans = opentelemetry_sdk::trace::InMemorySpanExporter::default();
        let traces = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_simple_exporter(spans.clone())
            .build();
        let logs = opentelemetry_sdk::logs::InMemoryLogExporter::default();
        let logger = opentelemetry_sdk::logs::SdkLoggerProvider::builder()
            .with_simple_exporter(logs.clone())
            .build();
        ironloom_test_support::keep_log_points_on();
        let telemetry = ironloom_observability::telemetry::Telemetry::new(
            traces.clone(),
            logger.clone(),
            opentelemetry_sdk::metrics::SdkMeterProvider::builder().build(),
        );
        let mut router = Router::new()
            .route(
                "/records/{id}",
                get(|| async {
                    ironloom_observability::telemetry::Operation::start("handler").finish(true);
                    StatusCode::OK
                }),
            )
            .layer(axum::middleware::from_fn(observe));
        let response = router
            .call(
                Request::builder()
                    .uri("/records/private-id?token=private-query")
                    .header("authorization", "Bearer private-token")
                    .body(Body::from("private-body"))
                    .unwrap(),
            )
            .with_subscriber(telemetry.dispatch())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        traces.force_flush().unwrap();
        logger.force_flush().unwrap();
        let spans = spans.get_finished_spans().unwrap();
        let span = spans
            .iter()
            .find(|span| span.name == "http.request")
            .unwrap();
        assert!(
            span.attributes
                .iter()
                .any(|field| field.key.as_str() == "http.route"
                    && field.value.as_str() == "/records/{id}")
        );
        assert!(
            span.attributes
                .iter()
                .any(|field| field.key.as_str() == "http.response.status_code"
                    && field.value.as_str() == "200")
        );
        let logs = logs.get_emitted_logs().unwrap();
        assert_eq!(logs.len(), 2);
        assert!(logs.iter().all(
            |log| log.record.trace_context().unwrap().trace_id == span.span_context.trace_id()
        ));
        let exported = format!("{spans:?}{logs:?}");
        for private in [
            "private-id",
            "private-query",
            "private-token",
            "private-body",
        ] {
            assert!(!exported.contains(private));
        }
        telemetry.shutdown();
    }
}
