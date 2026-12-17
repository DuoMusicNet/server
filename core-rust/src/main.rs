mod binding;
use duomusic_protocol as relay;
mod auth;
mod bridge;
mod catalog;
mod cli;
mod connect;
mod db;
mod entry;
mod error;
mod library;
mod music_ref;
mod recovery;
mod server;
mod setup;

use std::time::Duration;

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|s| s == "backup") {
        return recovery::command(&args[1..]);
    }
    if args.first().is_some_and(|s| s == "user") {
        return cli::user(&args[1..]).await;
    }
    if args.first().is_some_and(|s| s == "setup-code") {
        if args.len() > 2 || args.get(1).is_some_and(|s| s != "--json") {
            return Err("Usage: duomusic-core setup-code [--json]".into());
        }
        return setup::code(args.len() == 2).await;
    }
    let config = server::Config::from_env()?;
    match args.first().map(String::as_str) {
        Some("--capabilities") => {
            println!(
                "{}",
                serde_json::json!({"nativeConnect":true,"runtime":"rust","oidc":false,
                "version":env!("CARGO_PKG_VERSION"),"buildId":env!("DOUBLEMUSIC_BUILD_ID"),
                "service":"music","adminPortal":entry::HAS_UI,"adminApi":true, "catalog":if config.catalog_origin.is_some(){"node"}else{"rust"},"moduleApiVersion":1})
            );
            return Ok(());
        }
        Some("--healthcheck") => {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(4))
                .build()?;
            let health: serde_json::Value = client
                .get(format!(
                    "http://{}/health",
                    config.listen.replace("0.0.0.0", "127.0.0.1")
                ))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if health["status"] != "ok" || health["apiVersion"] != 1 || health["service"] != "music"
            {
                return Err("Readiness failed".into());
            }
            return Ok(());
        }
        None => {}
        _ => {
            return Err(
                "Usage: duomusic-core [setup-code | user ... | backup ... | --healthcheck | --capabilities]"
                    .into(),
            );
        }
    }
    let listener = tokio::net::TcpListener::bind(&config.listen).await?;
    let (app, connect) = server::application(config).await?;
    #[cfg(unix)]
    {
        let mut signal =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined2())?;
        let draining = connect.clone();
        tokio::spawn(async move {
            while signal.recv().await.is_some() {
                draining.drain().await;
            }
        });
    }
    println!(
        "[DuoMusic] Rust core listening on {}",
        listener.local_addr()?
    );
    let (done, stopped) = tokio::sync::oneshot::channel();
    let running = std::future::IntoFuture::into_future(
        axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = stopped.await;
        }),
    );
    tokio::pin!(running);
    tokio::select! {
        result=&mut running=>result?,
        _=shutdown()=>{
            connect.close().await;
            let _=done.send(());
            if let Ok(result)=tokio::time::timeout(Duration::from_secs(15),&mut running).await{result?}
        }
    }
    Ok(())
}
async fn shutdown() {
    let terminate = async {
        #[cfg(unix)]
        {
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .unwrap()
                .recv()
                .await;
        }
        #[cfg(not(unix))]
        std::future::pending::<()>().await;
    };
    tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate => {} }
}
