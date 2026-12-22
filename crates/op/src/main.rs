use clap::{Parser, Subcommand};
use common::protocol::Request;
use common::{exit_with_error, Result};
use serde_json::json;

#[derive(Parser)]
#[command(
    name = "tkop",
    about = "1Password metadata for AI agents: find items and their op:// references, never their values"
)]
struct Cli {
    /// Named connection from config. Required if multiple connections are configured.
    #[arg(long, global = true)]
    conn: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// List vaults the service account can see
    Vaults,
    /// List items (title, category, tags)
    Items {
        /// Vault name or ID. Required if the service account can see several vaults.
        #[arg(long)]
        vault: Option<String>,
        /// Only items with this tag
        #[arg(long)]
        tag: Option<String>,
    },
    /// Show an item's fields and op:// references, without values
    Describe {
        /// Item name or ID
        #[arg(long)]
        item: String,
        /// Vault name or ID. Required if the service account can see several vaults.
        #[arg(long)]
        vault: Option<String>,
    },
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let (op, params) = match &cli.command {
        Commands::Vaults => ("vaults", json!({})),
        Commands::Items { vault, tag } => ("items", json!({"vault": vault, "tag": tag})),
        Commands::Describe { item, vault } => ("describe", json!({"item": item, "vault": vault})),
    };
    let result = common::client::send(&Request::new("op", cli.conn, op, params))?;
    println!("{result}");
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        exit_with_error(e);
    }
}
