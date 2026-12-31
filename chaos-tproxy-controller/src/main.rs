use std::process::exit;

use chaos_tproxy_proxy::proxy_main;
use chaos_tproxy_proxy::signal::Signals;
use tokio::signal::unix::SignalKind;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};

use crate::cmd::command_line::{get_config_from_opt, Opt};
use crate::cmd::interactive::handler::ConfigServer;
use crate::proxy::exec::{Proxy, ReloadStatus};

pub mod cmd;
pub mod proxy;
pub mod raw_config;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let opt = match Opt::from_args_checked() {
        Err(e) => {
            if let Some(error) = e.downcast_ref::<clap::Error>() {
                // Keep exit status 1 for invalid arguments and 0 for help and version.
                error.print()?;
                exit(i32::from(error.use_stderr()));
            }
            eprintln!("{}", e);
            exit(1)
        }
        Ok(o) => o,
    };
    tracing_subscriber::registry()
        .with(fmt::layer().with_writer(std::io::stderr))
        .with(EnvFilter::from_default_env().add_directive(opt.get_level_filter().into()))
        .with(EnvFilter::from_default_env().add_directive("chaos_tproxy".parse().unwrap()))
        .init();

    if opt.proxy {
        proxy_main(opt.ipc_path.expect("validated --ipc-path")).await?;
        return Ok(());
    }

    if opt.input.is_some() {
        let cfg = get_config_from_opt(&opt).await?;
        let mut proxy = Proxy::new(opt.verbose).await;
        let mut signals = Signals::from_kinds(&[SignalKind::interrupt(), SignalKind::terminate()])?;
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let signal_task = tokio::spawn(async move {
            let result = signals.wait().await;
            let _ = cancel_tx.send(true);
            result
        });
        match proxy.reload_with_cancel(cfg.proxy_config, cancel_rx).await {
            Ok(ReloadStatus::Started) => {
                signal_task.await??;
                proxy.stop().await?;
                return Ok(());
            }
            Ok(ReloadStatus::Cancelled) => {
                signal_task.await??;
                return Ok(());
            }
            Err(error) => {
                signal_task.abort();
                return Err(error);
            }
        }
    }

    if opt.interactive {
        let mut config_server = ConfigServer::new(Proxy::new(opt.verbose).await);
        let mut signals = Signals::from_kinds(&[SignalKind::interrupt(), SignalKind::terminate()])?;
        config_server.serve_interactive();

        let wait_result = tokio::select! {
            result = signals.wait() => result,
            result = config_server.wait() => result,
        };
        // Tokio cannot cancel a pending blocking stdin read during runtime shutdown.
        if let Err(error) = config_server.stop().await.and(wait_result) {
            eprintln!("{error:#}");
            exit(1);
        }
        exit(0);
    }
    Ok(())
}
