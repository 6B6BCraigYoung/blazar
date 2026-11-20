use anyhow::Result;
use clap::Parser;

#[derive(Parser)]
#[command(name = "blazar-mcp", version, about = "Blazar 的 MCP server（stdio）")]
struct Cli {
    #[arg(long, env = "BLAZAR_HUB", default_value = "auto")]
    hub: String,

    #[arg(long, requires = "remote_root")]
    remote_node: Option<String>,

    #[arg(long, requires = "remote_node")]
    remote_root: Option<String>,

    #[arg(long)]
    no_images: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    #[cfg(unix)]
    let argv: Vec<String> = std::env::args().collect();
    #[cfg(unix)]
    if argv.get(1).map(String::as_str) == Some(blazar_mcp::workspace::git::SUBCOMMAND) {
        return blazar_mcp::workspace::git::serve(&argv[2..]);
    }
    #[cfg(unix)]
    if argv.get(1).map(String::as_str) == Some(blazar_mcp::workspace::SUBCOMMAND) {
        return blazar_mcp::workspace::serve(&argv[2..]).await;
    }
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "blazar=warn".into()),
        )
        .init();
    let cli = Cli::parse();
    if let (Some(node), Some(root)) = (cli.remote_node.clone(), cli.remote_root.clone()) {
        return blazar_mcp::remote::serve(blazar_mcp::remote::RemoteTarget {
            node,
            root,
            images: !cli.no_images,
        })
        .await;
    }
    blazar_mcp::fleet::serve(&cli.hub).await
}
