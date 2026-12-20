use anyhow::{Context, Result};
use std::{env, fs, path::Path};
use tokio::{net::TcpListener, signal};

#[tokio::main]
async fn main() -> Result<()> {
    let path = env::args().nth(1).unwrap_or_else(|| "config.toml".into());
    let config = sub2api::Config::parse(&fs::read_to_string(&path).context("read configuration")?)?;
    let addr = config.listen;
    let database = Path::new(&config.database);
    if let Some(dir) = database.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let app = sub2api::application(config, |name| env::var(name).ok()).await?;
    let listener = TcpListener::bind(addr).await?;
    eprintln!("Sub2API Rust listening on {}", listener.local_addr()?);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown())
    .await?;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    {
        let mut term =
            signal::unix::signal(signal::unix::SignalKind::terminate()).expect("SIGTERM");
        tokio::select! { _ = signal::ctrl_c() => (), _ = term.recv() => () }
    }
    #[cfg(not(unix))]
    let _ = signal::ctrl_c().await;
}
