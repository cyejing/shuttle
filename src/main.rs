use clap::Parser;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    shuttle::run(shuttle::Args::parse()).await
}
