use opentelemetry::KeyValue;
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{BatchSpanProcessor, RandomIdGenerator, Sampler, TracerProvider};
use opentelemetry_sdk::Resource;
use std::time::Duration;
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

pub struct OtelGuard {
    #[allow(dead_code)]
    provider: Option<TracerProvider>,
}
impl OtelGuard {
    #[allow(dead_code)]
    pub fn shutdown(&self) {
        if let Some(p) = &self.provider {
            let _ = p.force_flush();
            let _ = p.shutdown();
        }
    }
}

fn sampler_from_env() -> Sampler {
    let raw = std::env::var("OTEL_TRACES_SAMPLER").unwrap_or_default();
    let ratio: f64 = std::env::var("OTEL_TRACES_SAMPLER_ARG")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1.0);
    match raw.as_str() {
        "always_on" => Sampler::AlwaysOn,
        "always_off" => Sampler::AlwaysOff,
        "traceidratio" => Sampler::TraceIdRatioBased(ratio),
        "parentbased_traceidratio" => {
            Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(ratio)))
        }
        _ => Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
    }
}

fn resource(service: &str) -> Resource {
    let mut kvs = vec![
        KeyValue::new("service.name", service.to_string()),
        KeyValue::new("service.version", crate::metrics::version().to_string()),
    ];
    if let Ok(extra) = std::env::var("OTEL_RESOURCE_ATTRIBUTES") {
        for part in extra.split(',') {
            if let Some((k, v)) = part.split_once('=') {
                let k = k.trim();
                let v = v.trim().trim_matches('"');
                if !k.is_empty() && k != "service.name" {
                    kvs.push(KeyValue::new(k.to_string(), v.to_string()));
                }
            }
        }
    }
    Resource::new(kvs)
}

fn otel_provider() -> Option<TracerProvider> {
    let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let proto_raw = std::env::var("OTEL_EXPORTER_OTLP_PROTOCOL")
        .unwrap_or_else(|_| "http/protobuf".to_string());
    let is_grpc = proto_raw.eq_ignore_ascii_case("grpc");
    let endpoint = endpoint.trim().to_string();
    let exporter_builder = SpanExporter::builder();
    let exporter = if is_grpc {
        exporter_builder
            .with_tonic()
            .with_endpoint(endpoint)
            .with_timeout(Duration::from_secs(10))
            .build()
            .ok()?
    } else {
        exporter_builder
            .with_http()
            .with_endpoint(endpoint)
            .with_timeout(Duration::from_secs(10))
            .build()
            .ok()?
    };
    let service = std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "cue-store".to_string());
    let processor =
        BatchSpanProcessor::builder(exporter, opentelemetry_sdk::runtime::Tokio).build();
    let provider = TracerProvider::builder()
        .with_resource(resource(&service))
        .with_span_processor(processor)
        .with_sampler(sampler_from_env())
        .with_id_generator(RandomIdGenerator::default())
        .build();
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
    opentelemetry::global::set_tracer_provider(provider.clone());
    Some(provider)
}

pub fn init_tracing(log_format: &str) -> OtelGuard {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::try_new(std::env::var("LOG_LEVEL").unwrap_or_else(|_| "info".to_string()))
            .unwrap_or_else(|_| EnvFilter::new("info"))
    });
    let provider = otel_provider();
    if log_format.eq_ignore_ascii_case("pretty") {
        tracing_subscriber::registry()
            .with(filter)
            .with(fmt::layer().with_target(true))
            .init();
    } else {
        tracing_subscriber::registry()
            .with(filter)
            .with(
                fmt::layer()
                    .json()
                    .flatten_event(true)
                    .with_current_span(true)
                    .with_span_list(true)
                    .with_timer(fmt::time::UtcTime::rfc_3339())
                    .with_target(true),
            )
            .init();
    }
    OtelGuard { provider }
}
