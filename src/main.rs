use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    let cli = sonic_pi_mcp::cli::Cli::parse();
    // stdout belongs to the MCP protocol in `serve`; logs always go to stderr.
    let filter = match tracing_subscriber::EnvFilter::try_new(&cli.global.log_level) {
        Ok(f) => f,
        Err(e) => {
            eprintln!(
                "error: CONFIG_INVALID: --log-level {:?}: {e}",
                cli.global.log_level
            );
            return ExitCode::from(2);
        }
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: failed to start async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(sonic_pi_mcp::cli::run(cli));
    // Don't wait for the blocking stdin reader after a signal: it would hang until stdin closes.
    runtime.shutdown_timeout(std::time::Duration::from_millis(500));
    code
}
