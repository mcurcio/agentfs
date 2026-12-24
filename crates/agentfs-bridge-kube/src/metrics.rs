//! The bridge's OpenTelemetry instruments (docs/telemetry.md, "The files
//! bridge"), exported over OTLP/HTTP when `OTEL_EXPORTER_OTLP_ENDPOINT` or
//! `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` is set, as the `agentfs` binary
//! exports its own. The example alerts read them
//! (deploy/alerts/agentfs.rules.yml, group `agentfs-bridge`).

use agentfs_service::bridge::driver::Signals;
use std::collections::BTreeMap;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Gauge, Meter, MeterProvider as _};
use opentelemetry_sdk::metrics::SdkMeterProvider;

/// The states `agentfs.bridge.requests` counts, each set at every cycle so a
/// state no request is in reads 0.
const STATES: &[&str] = &[
    "published",
    "refused",
    "previewed",
    "validated",
    "check_failed",
    "approved",
    "queued",
    "landed",
    "held",
    "withdrawing",
    "reported",
    "closed",
];

/// Every instrument the bridge sets.
pub struct Metrics {
    requests: Gauge<u64>,
    oldest_approved: Gauge<f64>,
    projection_lag: Gauge<f64>,
    checks: Counter<u64>,
    live_verdicts: Counter<u64>,
    moved_in_a_row: Gauge<u64>,
    forge_reads: Counter<u64>,
    forge_skew: Gauge<f64>,
    reviews_refused: Counter<u64>,
    canary: Gauge<u64>,
    volume_unreadable: Gauge<u64>,
    forge_unreachable: Gauge<u64>,
    files_branch_diverged: Gauge<u64>,
    _provider: Option<SdkMeterProvider>,
}

impl Metrics {
    /// The instruments on `meter`; `provider` is kept so its exporter runs
    /// while the bridge does.
    pub fn new(meter: &Meter, provider: Option<SdkMeterProvider>) -> Self {
        Self {
            requests: meter
                .u64_gauge("agentfs.bridge.requests")
                .with_description("Requests the bridge follows, by state")
                .build(),
            oldest_approved: meter
                .f64_gauge("agentfs.bridge.oldest_approved_seconds")
                .with_unit("s")
                .with_description("How long the oldest approved request has waited to land")
                .build(),
            projection_lag: meter
                .f64_gauge("agentfs.bridge.projection_lag_seconds")
                .with_unit("s")
                .with_description("How long the volume's root has moved without a projection")
                .build(),
            checks: meter
                .u64_counter("agentfs.bridge.checks")
                .with_description("Checks run, by result")
                .build(),
            live_verdicts: meter
                .u64_counter("agentfs.bridge.live_verdicts")
                .with_description("Verdicts of the bridge's live patches, by verdict")
                .build(),
            moved_in_a_row: meter
                .u64_gauge("agentfs.bridge.moved_in_a_row")
                .with_description("The bridge's patches held moved in a row")
                .build(),
            forge_reads: meter
                .u64_counter("agentfs.bridge.forge_reads")
                .with_description("Requests to the forge's API, by answer")
                .build(),
            forge_skew: meter
                .f64_gauge("agentfs.bridge.forge_skew_seconds")
                .with_unit("s")
                .with_description("The forge's clock less the bridge's, from its Date header")
                .build(),
            reviews_refused: meter
                .u64_counter("agentfs.bridge.reviews_refused")
                .with_description("Approval rule refusals, by reason")
                .build(),
            canary: meter
                .u64_gauge("agentfs.bridge.canary")
                .with_description("The check sandbox's last canary, 1 at its result")
                .build(),
            volume_unreadable: meter
                .u64_gauge("agentfs.bridge.volume_unreadable")
                .with_description("1 while the volume's remote or its PV cannot be read")
                .build(),
            forge_unreachable: meter
                .u64_gauge("agentfs.bridge.forge_unreachable")
                .with_description("1 while the forge's API cannot be read")
                .build(),
            files_branch_diverged: meter
                .u64_gauge("agentfs.bridge.files_branch_diverged")
                .with_description("1 while the files branch moved under a projection")
                .build(),
            _provider: provider,
        }
    }

    /// Instruments that record nothing, for tests.
    pub fn noop() -> Self {
        Self::new(&noop_meter(), None)
    }

    pub fn requests(&self, by_state: &BTreeMap<&'static str, u64>) {
        for state in STATES {
            self.requests.record(
                by_state.get(state).copied().unwrap_or(0),
                &[KeyValue::new("state", *state)],
            );
        }
    }

    pub fn oldest_approved(&self, seconds: f64) {
        self.oldest_approved.record(seconds, &[]);
    }

    pub fn projection_lag(&self, seconds: f64) {
        self.projection_lag.record(seconds, &[]);
    }

    pub fn check(&self, passed: bool) {
        let result = if passed { "pass" } else { "fail" };
        self.checks.add(1, &[KeyValue::new("result", result)]);
    }

    pub fn live_verdict(&self, verdict: &'static str) {
        self.live_verdicts
            .add(1, &[KeyValue::new("verdict", verdict)]);
    }

    pub fn moved_in_a_row(&self, count: u32) {
        self.moved_in_a_row.record(u64::from(count), &[]);
    }

    pub fn forge_read(&self, answer: &'static str) {
        self.forge_reads.add(1, &[KeyValue::new("answer", answer)]);
    }

    pub fn forge_skew(&self, seconds: i64) {
        #[expect(clippy::cast_precision_loss, reason = "a skew of seconds")]
        self.forge_skew.record(seconds as f64, &[]);
    }

    pub fn review_refused(&self, reason: &'static str) {
        self.reviews_refused
            .add(1, &[KeyValue::new("reason", reason)]);
    }

    /// The canary's result: `closed`, `open` or `failed` (it could not run).
    pub fn canary(&self, result: &'static str) {
        for each in ["closed", "open", "failed"] {
            self.canary
                .record(u64::from(each == result), &[KeyValue::new("result", each)]);
        }
    }

    pub fn volume_unreadable(&self, unreadable: bool) {
        self.volume_unreadable.record(u64::from(unreadable), &[]);
    }

    pub fn forge_unreachable(&self, unreachable: bool) {
        self.forge_unreachable.record(u64::from(unreachable), &[]);
    }

    pub fn files_branch_diverged(&self, diverged: bool) {
        self.files_branch_diverged.record(u64::from(diverged), &[]);
    }
}

/// The loop's signals, as these instruments.
impl Signals for Metrics {
    fn requests(&self, by_state: &BTreeMap<&'static str, u64>) {
        Metrics::requests(self, by_state);
    }
    fn oldest_approved(&self, seconds: f64) {
        Metrics::oldest_approved(self, seconds);
    }
    fn projection_lag(&self, seconds: f64) {
        Metrics::projection_lag(self, seconds);
    }
    fn check(&self, passed: bool) {
        Metrics::check(self, passed);
    }
    fn live_verdict(&self, verdict: &'static str) {
        Metrics::live_verdict(self, verdict);
    }
    fn moved_in_a_row(&self, count: u32) {
        Metrics::moved_in_a_row(self, count);
    }
    fn review_refused(&self, reason: &'static str) {
        Metrics::review_refused(self, reason);
    }
    fn volume_unreadable(&self, unreadable: bool) {
        Metrics::volume_unreadable(self, unreadable);
    }
    fn forge_unreachable(&self, unreachable: bool) {
        Metrics::forge_unreachable(self, unreachable);
    }
    fn files_branch_diverged(&self, diverged: bool) {
        Metrics::files_branch_diverged(self, diverged);
    }
}

/// The API's no-op meter.
#[expect(
    clippy::disallowed_methods,
    reason = "the bridge binary makes its one meter here or in `init`"
)]
fn noop_meter() -> Meter {
    opentelemetry::metrics::NoopMeterProvider::new().meter("agentfs-bridge")
}

/// The bridge's instruments, exported over OTLP/HTTP (protobuf) when an
/// endpoint is set in the environment, else recording nothing.
#[expect(
    clippy::disallowed_methods,
    reason = "the bridge binary makes its one meter here"
)]
pub fn init() -> Metrics {
    let set = |name: &str| std::env::var(name).is_ok_and(|v| !v.is_empty());
    if !set("OTEL_EXPORTER_OTLP_ENDPOINT") && !set("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT") {
        return Metrics::noop();
    }
    match opentelemetry_otlp::MetricExporter::builder()
        .with_http()
        .build()
    {
        Ok(exporter) => {
            let resource = opentelemetry_sdk::Resource::builder()
                .with_service_name("agentfs-bridge")
                .build();
            let provider = SdkMeterProvider::builder()
                .with_periodic_exporter(exporter)
                .with_resource(resource)
                .build();
            let meter = provider.meter("agentfs-bridge");
            Metrics::new(&meter, Some(provider))
        }
        Err(e) => {
            eprintln!("warning: telemetry: metrics exporter: {e}; metrics not exported");
            Metrics::noop()
        }
    }
}
