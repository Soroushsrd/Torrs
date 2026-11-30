use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use torrent::{Client, Result, Source};

#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// .torrent file paths, http(s) URLs of .torrent files, or magnet links
    #[arg(required = true, value_name = "SOURCE")]
    sources: Vec<Source>,

    /// Directory to save downloads into
    #[arg(short, long, value_name = "DIR", default_value = ".")]
    output: PathBuf,
}

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let cli = Cli::parse();

    let client = match Client::new() {
        Ok(client) => client,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut failed = false;
    for source in &cli.sources {
        if let Err(e) = fetch(&client, source, &cli.output).await {
            eprintln!("error: {source}: {e}");
            failed = true;
        }
    }

    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

async fn fetch(client: &Client, source: &Source, output: &Path) -> Result<()> {
    let spinner = ProgressBar::new_spinner().with_message(format!("Resolving {source}"));
    spinner.enable_steady_tick(Duration::from_millis(100));
    let resolved = client.resolve(source).await;
    spinner.finish_and_clear();
    let (torrent, peers) = resolved?;

    let style = ProgressStyle::with_template(
        "{msg:30!} [{bar:30}] {bytes}/{total_bytes} {binary_bytes_per_sec} eta {eta} {prefix}",
    )
    .expect("progress template is valid")
    .progress_chars("=> ");
    let progress = ProgressBar::new(torrent.total_length)
        .with_style(style)
        .with_message(torrent.name.clone());

    let result = client.download(&torrent, peers, output, &progress).await;
    progress.finish_and_clear();
    result?;

    println!(
        "{} -> {}",
        torrent.name,
        output.join(&torrent.name).display()
    );
    Ok(())
}
