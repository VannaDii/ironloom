//! Service-owned asynchronous OTLP export and redaction-safe operation instrumentation.
//!
//! Standard OTEL exporter/resource/sampling environment variables configure the upstream SDK.
//! Only the explicit `ironloom.telemetry` target is exported: dependency diagnostics, request
//! bodies, provider output, transport URLs and credentials never enter this pipeline.
use opentelemetry::{KeyValue, trace::TracerProvider};
use opentelemetry_appender_tracing::layer::{OpenTelemetryTracingBridge, TracingSpanAttributes};
use opentelemetry_sdk::{
    Resource, logs::SdkLoggerProvider, metrics::SdkMeterProvider, trace::SdkTracerProvider,
};
use std::time::{Duration, Instant};
use tracing_subscriber::{Layer, layer::SubscriberExt};

/// The only tracing target accepted by the service telemetry exporter.
pub const TARGET: &str = "ironloom.telemetry";
const INSTRUMENTATION: &str = "ironloom";
/// Versioned service-resource semantic conventions; product dimensions use the ironloom namespace.
pub const SEMANTIC_SCHEMA: &str = "https://opentelemetry.io/schemas/1.45.0";
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
// Explicitly copied onto logs even if traces are not sampled. Never include arbitrary arguments,
// transport data, prompts, outputs or credential references in this list.
const LOG_CONTEXT_FIELDS: &[&str] = &[
    "ironloom.project.id",
    "ironloom.project.name",
    "ironloom.assignment.id",
    "ironloom.run.id",
    "ironloom.node.id",
    "ironloom.attempt.instance",
    "ironloom.attempt.fence",
    "ironloom.worker.id",
    "ironloom.worker.role",
    "ironloom.worker.name",
    "ironloom.inference.id",
    "ironloom.turn.id",
    "ironloom.item.id",
    "ironloom.task.id",
    "ironloom.tool.id",
    "http.request.method",
    "http.route",
    "http.response.status_code",
    "ironloom.model.mode",
    "ironloom.model.id",
    "ironloom.model.profile",
    "ironloom.model.provider",
    "ironloom.model.revision",
    "ironloom.model.quantization",
    "ironloom.model.checkpoint_hash",
    "ironloom.model.reasoning",
    "ironloom.model.devices",
    "ironloom.engine.name",
    "ironloom.engine.version",
    "ironloom.engine.backend",
    "ironloom.engine.configuration",
];

/// Initialization failed without exposing exporter endpoints, headers or credentials.
#[derive(Clone, Copy, Debug)]
pub struct TelemetryError;
impl std::fmt::Display for TelemetryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("telemetry initialization failed")
    }
}
impl std::error::Error for TelemetryError {}

/// Original providers retained until service work and durable accounting have settled.
/// Export queues are upstream bounded batch processors; collector failure cannot undo usage.
pub struct Telemetry {
    traces: SdkTracerProvider,
    logs: SdkLoggerProvider,
    metrics: SdkMeterProvider,
}
impl Telemetry {
    /// Builds the standard HTTP/protobuf exporters without connecting to a collector inline.
    /// OTEL environment variables select endpoints, authentication headers, sampling and resources.
    pub fn from_env() -> Result<Self, TelemetryError> {
        let detected = Resource::builder().build();
        let service_name = detected
            .get(&opentelemetry::Key::new("service.name"))
            .filter(|value| value.as_str() != "unknown_service")
            .unwrap_or_else(|| "ironloom".into());
        let resource = Resource::builder()
            .with_service_name(service_name)
            .with_schema_url(Vec::<KeyValue>::new(), SEMANTIC_SCHEMA)
            .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
            .build();
        let traces = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .build()
            .map_err(|_| TelemetryError)?;
        let logs = opentelemetry_otlp::LogExporter::builder()
            .with_http()
            .build()
            .map_err(|_| TelemetryError)?;
        let metrics = opentelemetry_otlp::MetricExporter::builder()
            .with_http()
            .build()
            .map_err(|_| TelemetryError)?;
        Ok(Self {
            traces: SdkTracerProvider::builder()
                .with_resource(resource.clone())
                .with_batch_exporter(traces)
                .build(),
            logs: SdkLoggerProvider::builder()
                .with_resource(resource.clone())
                .with_batch_exporter(logs)
                .build(),
            metrics: SdkMeterProvider::builder()
                .with_resource(resource)
                .with_periodic_exporter(metrics)
                .build(),
        })
    }

    /// Owns explicit supported SDK providers, including in-memory exporters for deterministic hosts.
    /// Provider shutdown remains owned by this value; this does not install global state.
    pub fn new(
        traces: SdkTracerProvider,
        logs: SdkLoggerProvider,
        metrics: SdkMeterProvider,
    ) -> Self {
        Self {
            traces,
            logs,
            metrics,
        }
    }

    /// Constructs an isolated dispatch, also used by tests without touching global subscribers.
    pub fn dispatch(&self) -> tracing::Dispatch {
        let accepted =
            tracing_subscriber::filter::filter_fn(|metadata| metadata.target() == TARGET);
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_opentelemetry::layer()
                    .with_tracer(self.traces.tracer(INSTRUMENTATION))
                    .with_filter(accepted.clone()),
            )
            .with(
                OpenTelemetryTracingBridge::builder(&self.logs)
                    .with_tracing_span_attributes(TracingSpanAttributes::allowlist(
                        LOG_CONTEXT_FIELDS.iter().copied(),
                    ))
                    .build()
                    .with_filter(accepted.clone()),
            );
        tracing::Dispatch::new(subscriber)
    }

    /// Installs the service pipeline once; tests should use `dispatch` instead.
    pub fn install(&self) -> Result<(), TelemetryError> {
        tracing::dispatcher::set_global_default(self.dispatch()).map_err(|_| TelemetryError)?;
        opentelemetry::global::set_meter_provider(self.metrics.clone());
        Ok(())
    }

    /// Requests bounded SDK export settlement after actual service cleanup, never domain release.
    /// Exporter failures are deliberately independent from the original operation's outcome.
    pub fn shutdown(self) {
        let _ = self.traces.shutdown_with_timeout(SHUTDOWN_TIMEOUT);
        let _ = self.logs.shutdown_with_timeout(SHUTDOWN_TIMEOUT);
        let _ = self.metrics.shutdown_with_timeout(SHUTDOWN_TIMEOUT);
    }
}

/// An operation's monotonic timing and bounded metric labels; IDs belong on traces/logs only.
pub struct Operation {
    name: &'static str,
    started: Instant,
}
impl Operation {
    /// Starts timing a named code-owned operation, without request-derived metric dimensions.
    pub fn start(name: &'static str) -> Self {
        Self {
            name,
            started: Instant::now(),
        }
    }
    /// Records actual completion separately from errors' sensitive display strings.
    pub fn finish(self, succeeded: bool) {
        self.settle(if succeeded { "ok" } else { "error" }, None);
    }
    /// Records a code-owned redacted failure class; never pass external text or raw errors.
    pub fn failed(self, class: &'static str) {
        self.settle("error", Some(class));
    }
    /// Records a requested cancellation; this is not proof of external termination.
    pub fn cancelled(self) {
        self.settle("cancelled", None);
    }
    fn settle(self, outcome: &'static str, error_class: Option<&'static str>) {
        let labels = [
            KeyValue::new("ironloom.operation", self.name),
            KeyValue::new("ironloom.outcome", outcome),
        ];
        let meter = opentelemetry::global::meter(INSTRUMENTATION);
        meter
            .u64_counter("ironloom.operation.count")
            .build()
            .add(1, &labels);
        let duration_s = self.started.elapsed().as_secs_f64();
        meter
            .f64_histogram("ironloom.operation.duration")
            .with_unit("s")
            .build()
            .record(duration_s, &labels);
        tracing::info!(target: TARGET, operation = self.name, outcome, error_class, duration_s, "operation settled");
    }
}

/// Exports only already-durable usage; unknown values remain absent rather than becoming zero.
/// Call only for a newly committed original accounting observation, never a replay.
pub fn record_usage(usage: &crate::factory::Usage) {
    record_usage_with(&opentelemetry::global::meter(INSTRUMENTATION), usage);
}
fn record_usage_with(meter: &opentelemetry::metrics::Meter, usage: &crate::factory::Usage) {
    let basis = match usage.basis {
        crate::factory::UsageBasis::Reported => "reported",
        crate::factory::UsageBasis::Estimated => "estimated",
        crate::factory::UsageBasis::Unknown => "unknown",
    };
    let billing = match usage.billing {
        crate::factory::BillingMode::ApiKey => "api_key",
        crate::factory::BillingMode::Account => "account",
        crate::factory::BillingMode::LocalEstimate => "local_estimate",
    };
    for (name, value) in [
        ("ironloom.usage.input_tokens", usage.input_tokens.as_ref()),
        ("ironloom.usage.output_tokens", usage.output_tokens.as_ref()),
        ("ironloom.usage.cached_tokens", usage.cached_tokens.as_ref()),
    ] {
        if let Some(value) = value {
            meter.u64_counter(name).build().add(
                value.get(),
                &[
                    KeyValue::new("ironloom.usage.basis", basis),
                    KeyValue::new("ironloom.billing", billing),
                ],
            );
        }
    }
    if let (Some(cost), Some(currency)) = (usage.cost_micros, usage.currency.as_ref()) {
        meter.u64_counter("ironloom.usage.cost_micros").build().add(
            cost.get(),
            &[
                KeyValue::new("ironloom.usage.basis", basis),
                KeyValue::new("ironloom.billing", billing),
                KeyValue::new("ironloom.currency", currency.as_str().to_owned()),
            ],
        );
    }
    tracing::info!(target: TARGET, { "ironloom.inference.id" = usage.inference_id.as_str(),
        "ironloom.usage.basis" = basis, "ironloom.billing" = billing,
        "ironloom.usage.input_tokens" = usage.input_tokens.map(|v| v.get()),
        "ironloom.usage.output_tokens" = usage.output_tokens.map(|v| v.get()),
        "ironloom.usage.cached_tokens" = usage.cached_tokens.map(|v| v.get()),
        "ironloom.usage.cost_micros" = usage.cost_micros.map(|v| v.get()),
        "ironloom.usage.currency" = usage.currency.as_ref().map(|v| v.as_str()),
        "ironloom.usage.calculation_basis" = usage.calculation_basis.as_ref().map(|v| v.as_str()),
        }, "durable usage observed");
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_sdk::{
        logs::InMemoryLogExporter,
        trace::{InMemorySpanExporter, Sampler},
    };
    use tracing::{Instrument, instrument::WithSubscriber};

    #[tokio::test]
    async fn isolated_pipeline_correlates_owned_tasks_and_rejects_dependency_secrets() {
        let spans = InMemorySpanExporter::default();
        let logs = InMemoryLogExporter::default();
        let telemetry = Telemetry {
            traces: SdkTracerProvider::builder()
                .with_simple_exporter(spans.clone())
                .build(),
            logs: SdkLoggerProvider::builder()
                .with_simple_exporter(logs.clone())
                .build(),
            metrics: SdkMeterProvider::builder().build(),
        };
        let dispatch = telemetry.dispatch();
        async {
            let parent = tracing::info_span!(target: TARGET, "assignment", "ironloom.assignment.id" = "assignment-actual");
            async {
                let task = tokio::spawn(async {
                    tracing::info!(target: "provider.transport", authorization = "Bearer secret", url = "https://private.invalid?token=secret", "not exported");
                    let span = tracing::info_span!(target: TARGET, "cleanup", "ironloom.assignment.id" = "assignment-actual");
                    async {
                        tokio::task::yield_now().await;
                        tracing::info!(target: TARGET, outcome = "ok", "original work settled");
                    }.instrument(span).await;
                }.in_current_span().with_current_subscriber());
                task.await.unwrap();
            }.instrument(parent).await;
        }.with_subscriber(dispatch).await;
        telemetry.traces.force_flush().unwrap();
        telemetry.logs.force_flush().unwrap();
        let spans = spans.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 2);
        let parent = spans.iter().find(|span| span.name == "assignment").unwrap();
        let cleanup = spans.iter().find(|span| span.name == "cleanup").unwrap();
        assert_eq!(cleanup.parent_span_id, parent.span_context.span_id());
        assert_eq!(
            cleanup.span_context.trace_id(),
            parent.span_context.trace_id()
        );
        let logs = logs.get_emitted_logs().unwrap();
        assert_eq!(logs.len(), 1);
        let context = logs[0].record.trace_context().unwrap();
        assert_eq!(context.trace_id, cleanup.span_context.trace_id());
        assert_eq!(context.span_id, cleanup.span_context.span_id());
        let exported = format!("{logs:?}{spans:?}");
        assert!(!exported.contains("Bearer secret"));
        assert!(!exported.contains("private.invalid"));
        telemetry.shutdown();
    }

    #[test]
    fn sampling_does_not_disable_correlated_logs() {
        let logs = InMemoryLogExporter::default();
        let spans = InMemorySpanExporter::default();
        let telemetry = Telemetry {
            traces: SdkTracerProvider::builder()
                .with_sampler(Sampler::AlwaysOff)
                .with_simple_exporter(spans.clone())
                .build(),
            logs: SdkLoggerProvider::builder()
                .with_simple_exporter(logs.clone())
                .build(),
            metrics: SdkMeterProvider::builder().build(),
        };
        tracing::dispatcher::with_default(&telemetry.dispatch(), || {
            let span = tracing::info_span!(target: TARGET, "inference",
                "ironloom.project.id" = "project-original", "ironloom.project.name" = tracing::field::Empty,
                "ironloom.assignment.id" = "assignment-original", "ironloom.attempt.instance" = "instance-original",
                "ironloom.attempt.fence" = 9_u64, "ironloom.worker.id" = "worker-original",
                "ironloom.worker.role" = "reviewer", "ironloom.worker.name" = "Release reviewer",
                "ironloom.model.mode" = "remote", "ironloom.model.id" = "selected-model",
                "ironloom.model.provider" = "configured-provider", raw_arguments = "private argument payload",
                authorization = "Bearer hidden-token");
            span.record("ironloom.project.name", "Current display name");
            let _entered = span.enter();
            Operation::start("inference").finish(false);
        });
        telemetry.logs.force_flush().unwrap();
        assert!(spans.get_finished_spans().unwrap().is_empty());
        let logs = logs.get_emitted_logs().unwrap();
        assert_eq!(logs.len(), 1);
        assert!(logs[0].record.trace_context().is_some());
        let attributes = logs[0]
            .record
            .attributes_iter()
            .map(|(key, value)| (key.as_str(), value))
            .collect::<std::collections::BTreeMap<_, _>>();
        for (key, expected) in [
            ("ironloom.project.id", "project-original"),
            ("ironloom.project.name", "Current display name"),
            ("ironloom.assignment.id", "assignment-original"),
            ("ironloom.attempt.instance", "instance-original"),
            ("ironloom.worker.id", "worker-original"),
            ("ironloom.worker.role", "reviewer"),
            ("ironloom.worker.name", "Release reviewer"),
            ("ironloom.model.mode", "remote"),
            ("ironloom.model.id", "selected-model"),
            ("ironloom.model.provider", "configured-provider"),
        ] {
            assert_eq!(
                attributes.get(key).copied(),
                Some(&opentelemetry::logs::AnyValue::from(expected)),
                "missing actual log context {key}"
            );
        }
        assert_eq!(
            attributes.get("ironloom.attempt.fence").copied(),
            Some(&opentelemetry::logs::AnyValue::Int(9))
        );
        let exported = format!("{logs:?}");
        assert!(!exported.contains("private argument payload"));
        assert!(!exported.contains("hidden-token"));
        telemetry.shutdown();
    }
    #[test]
    fn usage_metrics_retain_known_totals_without_fabricating_unknown_zero() {
        use crate::factory::{BillingMode, Usage, UsageBasis, UsageData};
        use ironloom_core::{Counter, InferenceId};
        use opentelemetry::metrics::MeterProvider;
        use opentelemetry_sdk::metrics::{
            InMemoryMetricExporter,
            data::{AggregatedMetrics, MetricData},
        };
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        let meter = provider.meter(INSTRUMENTATION);
        let mut data = UsageData {
            inference_id: InferenceId::new("original-request").unwrap(),
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            basis: UsageBasis::Unknown,
            billing: BillingMode::ApiKey,
            cost_micros: None,
            currency: None,
            calculation_basis: None,
        };
        record_usage_with(&meter, &Usage::new(data.clone()).unwrap());
        data.basis = UsageBasis::Reported;
        data.input_tokens = Some(Counter::new(19));
        data.output_tokens = Some(Counter::new(7));
        record_usage_with(&meter, &Usage::new(data).unwrap());
        provider.force_flush().unwrap();
        let exported = exporter.get_finished_metrics().unwrap();
        let metrics = exported
            .iter()
            .flat_map(|r| r.scope_metrics())
            .flat_map(|s| s.metrics())
            .collect::<Vec<_>>();
        assert_eq!(metrics.len(), 2);
        for (name, expected) in [
            ("ironloom.usage.input_tokens", 19),
            ("ironloom.usage.output_tokens", 7),
        ] {
            let metric = metrics.iter().find(|metric| metric.name() == name).unwrap();
            let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                panic!("expected monotonic usage counter")
            };
            let points = sum.data_points().collect::<Vec<_>>();
            assert_eq!(points.len(), 1);
            assert_eq!(points[0].value(), expected);
            assert!(
                points[0]
                    .attributes()
                    .all(|kv| !kv.key.as_str().contains("id"))
            );
        }
        provider.shutdown().unwrap();
    }
}
