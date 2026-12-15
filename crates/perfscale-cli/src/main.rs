mod cli;
mod commands;
mod error;
mod update;
mod version;
#[cfg(test)]
mod version_format;

use clap::Parser;

use cli::{Cli, Commands};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() {
    perfscale_report::install();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();

    // `self-update` manages versions explicitly — no passive notice there.
    let notify_updates = !matches!(cli.command, Commands::SelfUpdate(_));

    let result = match cli.command {
        Commands::Run(args) => commands::run::run(*args).await,
        Commands::Serve(args) => commands::serve::serve(args).await,
        Commands::Lint(args) => commands::lint::run(args).await,
        Commands::Install(args) => commands::install::run(args).await,
        Commands::Burn(args) => commands::burn::run(args).await,
        Commands::Convert(args) => commands::convert::run(args),
        Commands::Metrics => commands::metrics::run().await,
        Commands::Schema(args) => commands::schema::run(args).await,
        Commands::Man(args) => commands::man::run(args).await,
        Commands::SelfUpdate(args) => commands::self_update::self_update(args).await,
        Commands::Cache(args) => match args.action {
            crate::cli::CacheAction::Clean(clean) => commands::cache::run(clean).await,
        },
        Commands::InitSkills(args) => commands::init_skills::run(args).await,
        Commands::InitAgents(args) => commands::init_agents::run(args).await,
    };

    if notify_updates {
        update::maybe_print_update_notice().await;
    }

    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
