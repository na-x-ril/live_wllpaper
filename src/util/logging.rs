use tracing_subscriber::EnvFilter;

/// Initialise logging. Logs always go to stderr so `--json` stays parseable.
///
/// Third-party GPU and loader noise is muted by default; it is only useful when
/// explicitly requested with `LWP_LOG`.
pub fn init() {
    const DEFAULT: &str = "warn,wgpu=error,wgpu_core=error,wgpu_hal=error,naga=error,ash=error";

    let filter = std::env::var("LWP_LOG")
        .ok()
        .and_then(|value| EnvFilter::try_new(value).ok())
        .unwrap_or_else(|| EnvFilter::new(DEFAULT));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .try_init();
}
