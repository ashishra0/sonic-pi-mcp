//! Command-line interface. `serve` speaks MCP on stdio; the rest are human/script diagnostics.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use rmcp::ServiceExt;
use serde::Serialize;

use crate::config::{Config, RawConfig};
use crate::mcp::SonicPiServer;
use crate::sonic_pi::{SonicPi, diagnostics};

#[derive(Parser)]
#[command(name = "sonic-pi-mcp", version, about = "MCP server for Sonic Pi")]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args)]
pub struct GlobalArgs {
    /// Sonic Pi user directory [default: ~/.sonic-pi]
    #[arg(long, env = "SONIC_PI_HOME", global = true)]
    pub sonic_pi_home: Option<PathBuf>,
    /// Sonic Pi installation (macOS: the .app bundle) [default: platform locations]
    #[arg(long, env = "SONIC_PI_APP", global = true)]
    pub sonic_pi_app: Option<PathBuf>,
    /// Spider OSC port; requires --token and disables automatic discovery
    #[arg(long, env = "SONIC_PI_SPIDER_PORT", global = true)]
    pub spider_port: Option<u32>,
    /// Spider auth token (may be negative); requires --spider-port
    #[arg(
        long,
        env = "SONIC_PI_TOKEN",
        global = true,
        allow_hyphen_values = true,
        hide_env_values = true
    )]
    pub token: Option<i64>,
    /// Don't scan process arguments; use gui.log only
    #[arg(long, global = true)]
    pub no_process_scan: bool,
    /// How long to wait for Sonic Pi to acknowledge a request (200-30000)
    #[arg(
        long,
        env = "SONIC_PI_MCP_ACK_TIMEOUT_MS",
        default_value_t = 3000,
        global = true
    )]
    pub ack_timeout_ms: u64,
    /// Largest accepted code size in bytes (max 4 MiB; above ~55 KB code is sent via a file)
    #[arg(
        long,
        env = "SONIC_PI_MCP_MAX_CODE_BYTES",
        default_value_t = 262_144,
        global = true
    )]
    pub max_code_bytes: usize,
    /// Disable the host-access guard rail for sonic_pi_run (see docs/SECURITY.md)
    #[arg(long, env = "SONIC_PI_MCP_ALLOW_UNRESTRICTED_RUBY", global = true)]
    pub allow_unrestricted_ruby: bool,
    /// Where saved compositions and recordings are stored [default: platform data dir]
    #[arg(long, env = "SONIC_PI_MCP_DATA_DIR", global = true)]
    pub data_dir: Option<PathBuf>,
    /// Log filter for stderr, e.g. info, debug, sonic_pi_mcp=trace
    #[arg(long, env = "SONIC_PI_MCP_LOG", default_value = "warn", global = true)]
    pub log_level: String,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the MCP server over stdio (what MCP clients launch)
    Serve,
    /// Diagnose setup and connectivity
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Show connection status
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Show where Sonic Pi's port/token were found
    Discover {
        #[arg(long)]
        json: bool,
    },
    /// Show version information
    Version {
        #[arg(long)]
        json: bool,
    },
}

impl GlobalArgs {
    fn to_raw(&self) -> RawConfig {
        RawConfig {
            sonic_pi_home: self.sonic_pi_home.clone(),
            sonic_pi_app: self.sonic_pi_app.clone(),
            spider_port: self.spider_port,
            token: self.token,
            no_process_scan: self.no_process_scan,
            ack_timeout_ms: self.ack_timeout_ms,
            max_code_bytes: self.max_code_bytes,
            allow_unrestricted_ruby: self.allow_unrestricted_ruby,
            data_dir: self.data_dir.clone(),
        }
    }
}

fn print<T: Serialize>(json: bool, v: &T, text: impl FnOnce() -> String) {
    if json {
        match serde_json::to_string_pretty(v) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("error: {e}"),
        }
    } else {
        print!("{}", text());
    }
}

pub async fn run(cli: Cli) -> ExitCode {
    if let Command::Version { json } = cli.command {
        let v = serde_json::json!({
            "name": env!("CARGO_PKG_NAME"),
            "version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        });
        print(json, &v, || {
            format!(
                "sonic-pi-mcp {} ({}-{})\n",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::ARCH,
                std::env::consts::OS
            )
        });
        return ExitCode::SUCCESS;
    }

    let cfg = match Config::from_raw(cli.global.to_raw()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let sp = match SonicPi::new(cfg).await {
        Ok(sp) => Arc::new(sp),
        Err(e) => {
            eprintln!("error: cannot open local UDP socket: {e}");
            return ExitCode::FAILURE;
        }
    };

    match cli.command {
        Command::Serve => serve(sp).await,
        Command::Doctor { json } => {
            let report = diagnostics::doctor(&sp, false).await;
            print(json, &report, || report.render_text());
            if report.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Command::Status { json } => {
            let s = sp.status().await;
            print(json, &s, || {
                let mut t = format!("state: {:?}\naudio engine: {:?}\n", s.state, s.audio_engine);
                if let Some(e) = &s.endpoint {
                    t += &format!("spider port: {} (from {:?})\n", e.spider_port, e.source);
                }
                if let Some(r) = &s.runtime {
                    t += &format!(
                        "sonic pi: {} (Ruby {})\n",
                        r.sonic_pi_version, r.ruby_version
                    );
                }
                if let Some(e) = &s.last_error {
                    t += &format!("last error: {e}\n");
                    if let Some(h) = &e.hint {
                        t += &format!("hint: {h}\n");
                    }
                }
                t
            });
            ExitCode::SUCCESS
        }
        Command::Discover { json } => {
            let d = sp.discover().await;
            print(json, &d, || {
                let mut t = match &d.chosen {
                    Some(e) => format!("found: spider port {} via {:?}\n", e.spider_port, e.source),
                    None => "found: nothing\n".into(),
                };
                for n in &d.notes {
                    t += &format!("  - {n}\n");
                }
                t
            });
            if d.chosen.is_some() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Command::Version { .. } => ExitCode::SUCCESS,
    }
}

async fn serve(sp: Arc<SonicPi>) -> ExitCode {
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        "sonic-pi-mcp serving on stdio"
    );
    let server = SonicPiServer::new(sp);
    let recordings = server.recordings();
    // Close out a recording a previous server process left running (it would otherwise grow
    // until the disk is full), without delaying the handshake.
    tokio::spawn({
        let r = recordings.clone();
        async move { r.recover_on_start().await }
    });
    let service = match server.serve(rmcp::transport::stdio()).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("MCP initialization failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    let cancel = service.cancellation_token();
    tokio::select! {
        r = service.waiting() => {
            if let Err(e) = r {
                tracing::error!("MCP service ended with error: {e}");
                return ExitCode::FAILURE;
            }
        }
        _ = shutdown_signal() => {
            tracing::info!("shutdown signal received");
            cancel.cancel();
        }
    }
    // Music keeps playing after we exit, but a recording must not: nothing would enforce its
    // max_seconds any more and the engine would keep writing ~1 GB/h.
    match tokio::time::timeout(std::time::Duration::from_secs(5), recordings.stop()).await {
        Ok(Ok(info)) => tracing::info!("stopped the running recording on exit: {}", info.path),
        Ok(Err(_)) => {} // no recording was running
        Err(_) => tracing::warn!(
            "timed out stopping the recording on exit; it will be recovered on next start"
        ),
    }
    tracing::info!("sonic-pi-mcp stopped");
    ExitCode::SUCCESS
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
