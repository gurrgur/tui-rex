use anyhow::Result;
use clap::Parser;
use rtui::config::Config;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "rtui", version, about = "Herdr-like TUI client for Rex")]
struct Cli {
    /// Rex server endpoint (unix://..., ws://..., wss://...) or "local"
    #[arg(short = 'S', long)]
    server: Option<String>,

    /// Preferred Rex session ID or label to attach
    #[arg(short = 's', long)]
    session: Option<String>,

    /// Explicit config file path
    #[arg(short = 'c', long)]
    config: Option<PathBuf>,

    /// Print effective configuration as TOML and exit
    #[arg(long)]
    print_config: bool,

    /// Validate configuration and exit
    #[arg(long)]
    check: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load(cli.config.as_deref())?;
    if cli.check {
        cfg.validate()?;
        println!("config ok");
        return Ok(());
    }
    if cli.print_config {
        print!("{}", toml::to_string_pretty(&cfg)?);
        return Ok(());
    }
    let _ = (cli.server, cli.session);
    Ok(())
}
