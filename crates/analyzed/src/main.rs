use std::{
    env,
    ffi::OsString,
    io::{self, BufRead, Read, Write},
    process::{self, ExitCode},
    thread,
};

use analyzed_ipc::{LSP_SESSION_FINISHED, RuntimePaths};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use ra_ap_rust_analyzer::{cli::flags, driver};

#[derive(Debug, Parser)]
#[command(
    about = "Drop-in rust-analyzer replacement backed by a shared daemon",
    after_help = "With no subcommand, starts an LSP session over stdio through the background daemon.\nUpstream rust-analyzer subcommands (such as diagnostics, analysis-stats, scip, and ssr) are forwarded directly."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Ensure the background daemon is running, or run it in the foreground
    Daemon {
        /// Run the daemon in the current process instead of spawning it in the background
        #[arg(long)]
        foreground: bool,
        #[arg(long, hide = true)]
        startup_lock_owned: bool,
    },
    /// Print daemon and active session state as JSON
    Status,
    /// Stop the running background daemon
    Stop,
    #[command(external_subcommand)]
    Upstream(Vec<OsString>),
}

fn main() -> anyhow::Result<ExitCode> {
    if env::var("RA_RUSTC_WRAPPER").is_ok() {
        return driver::main();
    }

    let matches = Cli::command()
        .version(analyzed_daemon::version())
        .get_matches();
    let cli = Cli::from_arg_matches(&matches)?;

    match cli.command {
        Some(Command::Status) => print_status()?,
        Some(Command::Daemon {
            foreground,
            startup_lock_owned,
        }) => {
            run_daemon(foreground, startup_lock_owned)?;
        }
        Some(Command::Stop) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&analyzed_daemon::stop(RuntimePaths::discover()?)?)?
            );
        }
        Some(Command::Upstream(args)) => return run_upstream_cli(args),
        None => run_stdio()?,
    }

    Ok(ExitCode::SUCCESS)
}

fn run_upstream_cli(args: Vec<OsString>) -> anyhow::Result<ExitCode> {
    let flags = match flags::RustAnalyzer::from_vec(args) {
        Ok(flags) => flags,
        Err(err) => err.exit(),
    };

    driver::run(flags, run_stdio)
}

fn run_stdio() -> anyhow::Result<()> {
    let paths = RuntimePaths::discover()?;
    let mut daemon_reader = analyzed_daemon::connect_lsp_session(paths)?;
    let mut daemon_writer = daemon_reader.try_clone()?;
    _ = thread::spawn(move || {
        let stdin = io::stdin();
        let mut stdin = stdin.lock();
        loop {
            match forward_lsp_frame(&mut stdin, &mut daemon_writer) {
                Ok(true) => {}
                Ok(false) => {
                    _ = daemon_writer.write_all(&[LSP_SESSION_FINISHED, b'\n']);
                    return;
                }
                Err(error) => {
                    eprintln!("analyzed: {error}");
                    process::exit(1);
                }
            }
        }
    });

    let stdout = io::stdout();
    let mut stdout = stdout.lock();
    let mut buffer = [0; 8192];
    loop {
        let count = daemon_reader.read(&mut buffer)?;
        if count == 0 {
            anyhow::bail!("shared daemon disconnected while the LSP session was active");
        }

        let finished = buffer[count - 1] == LSP_SESSION_FINISHED;
        stdout.write_all(&buffer[..count - usize::from(finished)])?;
        stdout.flush()?;
        if finished {
            return Ok(());
        }
    }
}

fn forward_lsp_frame(reader: &mut impl BufRead, writer: &mut impl Write) -> anyhow::Result<bool> {
    let mut header = Vec::new();
    loop {
        let start = header.len();
        if reader.read_until(b'\n', &mut header)? == 0 {
            anyhow::ensure!(header.is_empty(), "LSP header ended unexpectedly");
            return Ok(false);
        }
        anyhow::ensure!(header[start..].ends_with(b"\r\n"), "malformed LSP header");
        if header[start..] == *b"\r\n" {
            break;
        }
    }

    let content_length = std::str::from_utf8(&header)?
        .split("\r\n")
        .filter_map(|line| {
            let (name, value) = line.split_once(": ")?;
            name.eq_ignore_ascii_case("Content-Length").then_some(value)
        })
        .last()
        .ok_or_else(|| anyhow::anyhow!("missing Content-Length"))?
        .parse::<u64>()?;
    writer.write_all(&header)?;
    let copied = io::copy(&mut (&mut *reader).take(content_length), writer)?;
    anyhow::ensure!(copied == content_length, "LSP body ended unexpectedly");
    writer.flush()?;
    Ok(true)
}

fn print_status() -> anyhow::Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(&analyzed_daemon::status(RuntimePaths::discover()?))?
    );

    Ok(())
}

fn run_daemon(foreground: bool, startup_lock_owned: bool) -> anyhow::Result<()> {
    let paths = RuntimePaths::discover()?;

    if foreground {
        if let Err(error) = driver::setup_logging(None) {
            eprintln!("Failed to setup logging: {error:#}");
        }
        analyzed_daemon::run_foreground(paths, startup_lock_owned)?;
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&analyzed_daemon::ensure_daemon(paths)?)?
        );
    }

    Ok(())
}
