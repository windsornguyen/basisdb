#![forbid(unsafe_code)]
//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
#![deny(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod config;
mod data;

use std::path::PathBuf;

use basisdb_core::{fs, install_diagnostics};
use clap::{Parser, Subcommand};
use miette::{Context, IntoDiagnostic, Result};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

#[derive(Debug, Parser)]
#[command(
    name = "bdb",
    author,
    version,
    about = "Run, inspect and query BasisDB",
    propagate_version = true
)]
struct Cli {
    /// Increase logging verbosity (`-vv` enables trace-level logs).
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
    /// Disable ANSI colors in log output.
    #[arg(long, default_value_t = false)]
    no_color: bool,
    /// Disable rendering of progress indicators.
    #[arg(long, default_value_t = false)]
    no_progress: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List SQL tables and document tables on the node.
    Tables(data::ReadOptions),
    /// Show a table's SQL columns and types.
    Describe {
        /// Exact table name.
        name: String,
        #[command(flatten)]
        read: data::ReadOptions,
    },
    /// Read a bounded set of rows from a table.
    Rows {
        /// Exact table name.
        name: String,
        /// Maximum rows to read.
        #[arg(long, default_value_t = basisdb_sql::catalog::DEFAULT_ROW_LIMIT,
            value_parser = clap::value_parser!(u32).range(1..=i64::from(basisdb_sql::catalog::MAX_ROW_LIMIT)))]
        limit: u32,
        #[command(flatten)]
        read: data::ReadOptions,
    },
    /// Interactively find a table, inspect its columns and preview its rows.
    Browse(data::Endpoint),
    /// Open psql on the node's SQL listener.
    #[command(
        after_help = "In another terminal, run bdb tables to list tables and bdb describe <table> to see columns and types."
    )]
    Shell {
        /// SQL listener host.
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// SQL listener port.
        #[arg(long, env = "BASISDB_SQL_PORT", default_value_t = 5433)]
        port: u16,
    },
    /// Boot the BasisDB node using a configuration file.
    #[command(after_help = "Example:\n  bdb start --config examples/single-node.toml")]
    Start {
        /// Path to the config file.
        #[arg(long, default_value = "basisdb.toml")]
        config: PathBuf,
    },
    /// Validate the current configuration and exit.
    #[command(after_help = "Example:\n  bdb check-config --config examples/three-node/node-1.toml")]
    CheckConfig {
        /// Path to the config file.
        #[arg(long, default_value = "basisdb.toml")]
        config: PathBuf,
    },
    /// Rebuild a cluster that lost its quorum from this stopped node's state.
    #[command(
        after_help = "Example:\n  bdb recover --force-new-cluster --config examples/three-node/node-1.toml"
    )]
    Recover {
        /// Make the most advanced Raft state in the data directory a one-voter cluster.
        #[arg(long, required = true)]
        force_new_cluster: bool,
        /// Path to the config file.
        #[arg(long, default_value = "basisdb.toml")]
        config: PathBuf,
    },
    /// Write a new cluster's node configs and its client and admin tokens.
    #[command(
        after_help = "Example:\n  bdb init --cluster logs --host 100.96.0.1 --host 100.96.0.2 \\\n    --host 100.96.0.3 --listen 0.0.0.0 --out ./logs"
    )]
    Init {
        /// Names the cluster; rollback mode keys its incarnation counters by it.
        #[arg(long)]
        cluster: String,
        /// The address of one node, repeated once per node. One host makes a single voter.
        #[arg(long = "host", required = true)]
        hosts: Vec<std::net::IpAddr>,
        /// The address every node binds, such as 0.0.0.0, when it is not the node's host.
        #[arg(long)]
        listen: Option<std::net::IpAddr>,
        /// Each node's data directory.
        #[arg(long, default_value = "/var/lib/basisdb")]
        data_dir: String,
        /// The port every node serves clients on.
        #[arg(long, default_value_t = 19090)]
        client_port: u16,
        /// The port every node serves its peers on.
        #[arg(long, default_value_t = 19091)]
        raft_port: u16,
        /// An s3:// prefix for rollback durability, as on Dedalus Machines; stable when absent.
        #[arg(long)]
        incarnation_store: Option<String>,
        /// Directory to write into, which must not exist yet.
        #[arg(long)]
        out: PathBuf,
    },
    /// Make bearer tokens for the `[auth]` section.
    #[command(subcommand)]
    Token(Token),
    /// Write man pages or shell completions for release archives.
    #[command(hide = true, subcommand)]
    Generate(Generate),
}

#[derive(Debug, Subcommand)]
enum Token {
    /// Print a random 32-byte token as hex and the SHA-256 a config stores for it.
    New,
}

#[derive(Debug, Subcommand)]
enum Generate {
    /// Write a man page for `bdb` and each of its commands.
    Man {
        /// Directory to write the pages into.
        dir: PathBuf,
    },
    /// Write the completion script for one shell.
    Completions {
        /// Shell to write the script for.
        shell: clap_complete::Shell,
        /// Directory to write the script into.
        dir: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    install_diagnostics()?;

    let cli = Cli::parse();
    init_tracing(cli.verbose, !cli.no_color)?;
    if cli.no_progress {
        tracing::debug!("progress disabled for this run");
    }

    match cli.command {
        Command::Tables(read) => read.tables().await?,
        Command::Describe { name, read } => read.describe(&name).await?,
        Command::Rows { name, limit, read } => read.rows(&name, limit).await?,
        Command::Browse(endpoint) => data::browse(endpoint).await?,
        Command::Shell { host, port } => return data::shell(&host, port),
        Command::Start { config } => {
            let node_config = config::load_node_config(&config)?;
            tracing::info!(path = %config.display(), "booting node");
            // The node's future holds its whole state machine; keep it off main's stack.
            Box::pin(basisdb_node::launch(node_config))
                .await
                .map_err(|error| miette::miette!("{error:#}"))?;
        }
        Command::CheckConfig { config } => {
            config::load_node_config(&config).context("configuration check failed")?;
            tracing::info!(path = %config.display(), "configuration OK");
        }
        Command::Recover { config, .. } => recover(&config).await?,
        Command::Init {
            cluster,
            hosts,
            listen,
            data_dir,
            client_port,
            raft_port,
            incarnation_store,
            out,
        } => {
            let cluster = config::NewCluster {
                name: cluster,
                hosts,
                listen,
                data_dir,
                client_port,
                raft_port,
                incarnation_store,
            };
            print_written(&config::write_cluster(&cluster, &out)?);
        }
        Command::Token(Token::New) => print_new_token()?,
        Command::Generate(generate) => write_generated(&generate)?,
    }

    Ok(())
}

async fn recover(path: &std::path::Path) -> Result<()> {
    let node_config = config::load_node_config(path)?;
    let recovered = basisdb_node::force_new_cluster(&node_config)
        .await
        .map_err(|error| miette::miette!("{error:#}"))?;
    for range in &recovered {
        warn_recovered(range);
    }
    Ok(())
}

#[allow(clippy::print_stderr)]
fn warn_recovered(recovered: &basisdb_node::Recovered) {
    eprintln!(
        "WARNING: forced a new one-voter cluster of member {} from {} (last index {}, term {}).\n\
         WARNING: Acknowledged writes after index {} may be lost.\n\
         Start this node, then start the others so they rejoin as new members.",
        recovered.member,
        recovered.from.display(),
        recovered.last_index,
        recovered.last_term,
        recovered.last_index,
    );
}

#[allow(clippy::print_stdout)]
fn print_written(paths: &[PathBuf]) {
    for path in paths {
        println!("{}", path.display());
    }
}

#[allow(clippy::print_stdout)]
fn print_new_token() -> Result<()> {
    let (token, digest) = basisdb_node::new_token().into_diagnostic()?;
    println!("token: {token}\nsha256: {digest}");
    Ok(())
}

fn write_generated(generate: &Generate) -> Result<()> {
    use clap::CommandFactory;

    let dir = match generate {
        Generate::Man { dir } | Generate::Completions { dir, .. } => dir,
    };
    fs::create_dir_all(dir)
        .into_diagnostic()
        .with_context(|| format!("creating `{}`", dir.display()))?;
    let mut command = Cli::command();
    match generate {
        Generate::Man { .. } => clap_mangen::generate_to(command, dir),
        Generate::Completions { shell, .. } => {
            clap_complete::generate_to(*shell, &mut command, "bdb", dir).map(drop)
        }
    }
    .into_diagnostic()
    .with_context(|| format!("writing into `{}`", dir.display()))
}

fn init_tracing(verbosity: u8, color_enabled: bool) -> Result<()> {
    let default_filter = if verbosity == 0 {
        "info"
    } else if verbosity == 1 {
        "basisdb=debug"
    } else {
        "basisdb=trace"
    };
    let filter = if std::env::var_os("RUST_LOG").is_some() {
        let value = std::env::var("RUST_LOG").into_diagnostic()?;
        EnvFilter::try_new(value).into_diagnostic()?
    } else {
        EnvFilter::new(default_filter)
    };

    let fmt_layer = fmt::layer()
        .with_writer(std::io::stderr)
        .with_target(verbosity > 0)
        .with_ansi(color_enabled)
        .with_timer(fmt::time::UtcTime::rfc_3339());

    tracing_subscriber::registry().with(filter).with(fmt_layer).try_init().into_diagnostic()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invariant_cli_identity_and_default_configuration_agree() {
        use clap::CommandFactory;

        assert_eq!(Cli::command().get_name(), "bdb");
        for command in ["start", "check-config"] {
            let cli = Cli::try_parse_from(["bdb", command]).unwrap();
            let (Command::Start { config }
            | Command::CheckConfig { config }
            | Command::Recover { config, .. }) = cli.command
            else {
                panic!("parsed `{command}` as another command");
            };
            assert_eq!(config, PathBuf::from("basisdb.toml"));
        }
    }
}
