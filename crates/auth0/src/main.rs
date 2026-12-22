use clap::{Parser, Subcommand};
use common::protocol::Request;
use common::{exit_with_error, Result};
use serde_json::json;
use tkauth0::Resource;

#[derive(Parser)]
#[command(
    name = "tkauth0",
    about = "Read-only Auth0 tenant inspection for AI agents"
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
    /// List a resource (summary fields only)
    List {
        resource: Resource,
        /// Lucene search, for users and logs only (e.g. 'type:f' for failed logins)
        #[arg(long)]
        query: Option<String>,
        /// Results per page (max 100)
        #[arg(long, default_value_t = 25)]
        limit: u32,
        /// Page number, from 0
        #[arg(long, default_value_t = 0)]
        page: u32,
    },
    /// Get one object in full, with secrets redacted
    Get {
        resource: Resource,
        #[arg(long)]
        id: String,
    },
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let (op, params) = match &cli.command {
        Commands::List {
            resource,
            query,
            limit,
            page,
        } => (
            "list",
            json!({"resource": resource, "query": query, "limit": limit, "page": page}),
        ),
        Commands::Get { resource, id } => ("get", json!({"resource": resource, "id": id})),
    };
    let result = common::client::send(&Request::new("auth0", cli.conn, op, params))?;
    println!("{result}");
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        exit_with_error(e);
    }
}
