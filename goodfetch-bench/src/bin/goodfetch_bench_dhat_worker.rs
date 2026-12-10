//! Dedicated `std::alloc::System`-allocated worker binary used exclusively for
//! Valgrind DHAT heap-measurement runs (spec #4660, ticket #4717).
//!
//! `goodfetch-bench` links Goodfetch's production `MiMalloc` allocator for
//! wall-time benchmark trials. Valgrind DHAT intercepts standard libc
//! `malloc`/`free` calls rather than `MiMalloc` slabs, so DHAT heap profiling
//! invokes this separate `System`-allocated worker binary.
#![expect(
    clippy::print_stderr,
    reason = "standalone worker binary prints errors to stderr (STYLE.md)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "standalone worker binary resolves current_exe and writes worker output JSON synchronously (STYLE.md)"
)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use goodfetch_bench::ablation::{AblationProduct, run_ablation_worker};
use goodfetch_bench::runner::execute_worker_to_file;
use goodfetch_bench::schema::TrialMode;
use goodfetch_engine::heap::Counting;

/// Wraps the OS `System` allocator so Valgrind DHAT intercepts every heap
/// allocation while preserving exact `goodfetch_engine::heap::live()` counts.
#[global_allocator]
static ALLOCATOR: Counting<std::alloc::System> = Counting::new(std::alloc::System);

const WORKER_ALLOCATOR: &str = "system";

#[derive(Parser)]
#[command(name = "goodfetch-bench-dhat-worker")]
struct DhatCli {
    #[command(subcommand)]
    subcommand: DhatSubcommand,
}

#[derive(Subcommand)]
enum DhatSubcommand {
    #[command(name = "__worker", hide = true)]
    Brick(DhatBrickArgs),
    #[command(name = "__ablation-worker", hide = true)]
    Ablation(DhatAblationArgs),
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DhatTrialMode {
    Counted,
    Wall,
}

#[derive(Args)]
struct DhatBrickArgs {
    #[arg(long)]
    brick: String,
    #[arg(long, value_enum)]
    mode: DhatTrialMode,
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    scale: Option<u64>,
}

#[derive(Args)]
struct DhatAblationArgs {
    #[arg(long, value_enum)]
    product: AblationProduct,
    #[arg(long)]
    row: String,
    #[arg(long)]
    page: Option<String>,
    #[arg(long)]
    proving_ground_addr: SocketAddr,
    #[arg(long, default_value_t = 10)]
    pages: u64,
    #[arg(long)]
    browsers_root: Option<PathBuf>,
    #[arg(long)]
    out: Option<PathBuf>,
}

fn main() -> ExitCode {
    match DhatCli::parse().subcommand {
        DhatSubcommand::Brick(args) => {
            let mode = match args.mode {
                DhatTrialMode::Counted => TrialMode::Counted,
                DhatTrialMode::Wall => TrialMode::Wall,
            };
            match execute_worker_to_file(&args.brick, mode, args.scale, &args.out, WORKER_ALLOCATOR)
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        DhatSubcommand::Ablation(args) => run_dhat_ablation(&args),
    }
}

fn run_dhat_ablation(args: &DhatAblationArgs) -> ExitCode {
    let result = std::env::current_exe()
        .map_err(|err| format!("resolving current exe: {err}"))
        .and_then(|exe| {
            run_ablation_worker(
                args.product,
                &args.row,
                args.page.as_deref(),
                args.proving_ground_addr,
                args.pages,
                args.browsers_root.as_deref(),
                &exe,
            )
            .map_err(|err| err.to_string())
        })
        .and_then(|output| {
            if let Some(path) = args.out.as_deref() {
                let json = serde_json::to_string(&output)
                    .map_err(|err| format!("serializing ablation worker output: {err}"))?;
                std::fs::write(path, json)
                    .map_err(|err| format!("writing `{}`: {err}", path.display()))?;
            }
            Ok(())
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
