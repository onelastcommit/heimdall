mod caddy;
mod config;
mod deploy;
mod docker;
mod http;
mod lock;
mod probe;
mod routes;
mod watch;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

#[derive(Parser)]
#[command(
    version,
    about = "Lightweight container orchestration for a single machine: zero-downtime deploys, instant rollbacks and self-healing for Docker apps"
)]
struct Cli {
    #[arg(long, env = "HEIMDALL_STATE", global = true)]
    state_dir: Option<PathBuf>,
    #[arg(
        long,
        env = "HEIMDALL_NETWORK",
        default_value = "imac-tunnel",
        global = true
    )]
    network: String,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    #[command(about = "Start a release beside the live one and switch to it once it is healthy")]
    Deploy {
        config: PathBuf,
        #[arg(long)]
        env: String,
        #[arg(long)]
        release: String,
        #[arg(
            long,
            help = "A human version for this release, such as api-v1.3.0; rollback --to accepts it"
        )]
        version: Option<String>,
    },
    #[command(about = "Switch back to a kept release, without migrating")]
    Rollback {
        config: PathBuf,
        #[arg(long)]
        env: String,
        #[arg(
            long,
            help = "A kept release by commit prefix, version or image digest (sha256:…)"
        )]
        to: Option<String>,
    },
    #[command(about = "Show the live release of each service and the releases kept")]
    Status {
        config: PathBuf,
        #[arg(long)]
        env: String,
    },
    #[command(
        about = "Restart live containers that stop answering their health check, and alert when that does not help"
    )]
    Watch {
        #[arg(long, default_value_t = 15)]
        interval: u64,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("heimdall: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let home = PathBuf::from(std::env::var("HOME").context("HOME is not set")?);
    let state_dir = cli
        .state_dir
        .unwrap_or_else(|| home.join(".local/state/heimdall"));
    let docker = docker::CliDocker;
    let caddy = caddy::SocketCaddy {
        socket: state_dir.join("caddy/admin.sock"),
    };
    let probe = probe::TcpProbe;
    let sleep = |d: Duration| std::thread::sleep(d);
    let tools = deploy::Tools {
        docker: &docker,
        caddy: &caddy,
        probe: &probe,
        sleep: &sleep,
        state_dir,
        network: cli.network,
        drain: Duration::from_secs(10),
        keep: 3,
    };
    match cli.command {
        Cmd::Deploy {
            config,
            env,
            release,
            version,
        } => deploy::deploy(
            &tools,
            &config::load(&config, &env, &home)?,
            &release,
            version.as_deref(),
        ),
        Cmd::Rollback { config, env, to } => {
            let r = deploy::rollback(&tools, &config::load(&config, &env, &home)?, to.as_deref())?;
            println!("rolled back to {r}");
            Ok(())
        }
        Cmd::Watch { interval } => {
            let telegram = (
                std::env::var("HEIMDALL_TELEGRAM_TOKEN"),
                std::env::var("HEIMDALL_TELEGRAM_CHAT_ID"),
            );
            let alert: Box<dyn watch::Alert> = match telegram {
                (Ok(token), Ok(chat_id)) if !token.is_empty() && !chat_id.is_empty() => {
                    Box::new(watch::Telegram { token, chat_id })
                }
                _ => {
                    eprintln!(
                        "HEIMDALL_TELEGRAM_TOKEN or HEIMDALL_TELEGRAM_CHAT_ID is not set, so alerts only go to this log"
                    );
                    Box::new(watch::LogOnly)
                }
            };
            watch::run(
                &docker,
                &caddy,
                &probe,
                alert.as_ref(),
                Duration::from_secs(interval.max(1)),
            )
        }
        Cmd::Status { config, env } => {
            print!(
                "{}",
                deploy::status(&tools, &config::load(&config, &env, &home)?)?
            );
            Ok(())
        }
    }
}
