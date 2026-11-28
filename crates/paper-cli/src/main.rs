mod client;

use clap::Parser;
use std::process::ExitCode;

#[derive(Parser)]
#[command(version, about = "Run a headless Paper turn")]
struct Args {
    #[arg(short = 'p', long = "print", required = true, value_name = "PROMPT")]
    prompt: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = Args::parse();
    match client::run(args.prompt).await {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("paper: {error:#}");
            ExitCode::FAILURE
        }
    }
}
