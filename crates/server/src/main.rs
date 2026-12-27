//! Process startup. The port opens first and the slow parts load behind it.

use std::{error::Error, process::ExitCode, sync::Arc, thread::available_parallelism};

use coldseek_embed::Embedder;
use coldseek_engine::{Engine, EngineConfig};
use coldseek_server::{AppState, Backend, Config, meter::MeteredStore, router, serve, startup, telemetry};
use prometheus_client::metrics::counter::Counter;
use tokio::{net::TcpListener, runtime::Handle, task::JoinHandle};

type Failure = Box<dyn Error + Send + Sync>;

fn main() -> ExitCode {
    telemetry::init();
    let runtime = startup::runtime(available_parallelism().map_or(1, usize::from));
    match runtime.map_err(Failure::from).and_then(|runtime| runtime.block_on(run())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error, "stopped by an error");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Failure> {
    // Registered before anything slow. As process 1 in a container we would
    // otherwise ignore SIGTERM until this line ran.
    let stop = stop_signal()?;
    let config = Config::from_env()?;
    let state = AppState::new(&config);
    let app = router(state.clone(), &config);
    let listener = TcpListener::bind(("0.0.0.0", config.port)).await?;
    let threads = Handle::current().metrics().num_workers();
    tracing::info!(port = config.port, writes = config.admin_token.is_some(), threads, "listening");

    let connections = config.limits.connections;
    let reads = state.metrics().storage_reads().clone();
    let loading = tokio::task::spawn_blocking(move || load(&config, reads));
    tokio::select! {
        result = serve::serve(listener, app, stop, serve::DRAIN_TIME, connections) => {
            startup::close_books(&state).await;
            Ok(result?)
        }
        error = finish_loading(loading, &state) => Err(error),
    }
}

/// Returns only if loading failed.
async fn finish_loading(loading: JoinHandle<Result<Backend, Failure>>, state: &AppState) -> Failure {
    match loading.await {
        Ok(Ok(backend)) => {
            state.set_backend(backend);
            tracing::info!("ready");
            startup::open_namespace(state).await;
            startup::keep_books(state).await
        }
        Ok(Err(error)) => error,
        Err(panic) => panic.into(),
    }
}

fn load(config: &Config, reads: Counter) -> Result<Backend, Failure> {
    let embedder = Embedder::load(&config.model_dir, config.dim)?;
    let store = Arc::new(MeteredStore::new(coldseek_storage::store_from_env()?, reads));
    let engine = Engine::new(
        store.clone(),
        EngineConfig { dim: config.dim, cache_bytes: config.cache_bytes, ..Default::default() },
    );
    Ok(Backend { service: Arc::new(engine), embedder: Arc::new(embedder), usage: store })
}

#[cfg(unix)]
fn stop_signal() -> std::io::Result<impl Future<Output = ()> + Send + 'static> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

#[cfg(windows)]
fn stop_signal() -> std::io::Result<impl Future<Output = ()> + Send + 'static> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        interrupt.recv().await;
    })
}
