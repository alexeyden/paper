mod client;
mod commands;
mod composer;
mod diagrams;
mod history;
mod images;
mod input;
mod interactive;
mod live;
mod login;
mod search;
mod slash;
mod tasks;
mod terminal;
mod toc;
mod vstatus;

use clap::{Args as ClapArgs, Parser, Subcommand, ValueEnum};
use std::{path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(version, about = "Open a Paper session or run a headless turn")]
struct Args {
    #[arg(short = 'p', long = "print", value_name = "PROMPT")]
    prompt: Option<String>,
    #[arg(long, requires = "prompt")]
    resume: Option<String>,
    #[arg(long, value_enum, default_value_t, requires = "prompt")]
    output_format: Output,
    #[command(flatten)]
    selection: Selection,
    #[command(subcommand)]
    command: Option<Operation>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
enum Output {
    #[default]
    Text,
    Json,
    StreamJson,
}

#[derive(Clone, Default, ClapArgs, serde::Serialize)]
struct Selection {
    /// Start a session with a named model preset
    #[arg(long, conflicts_with_all=["resume","model","provider","auth","task_class"])]
    #[serde(skip_serializing_if = "Option::is_none")]
    preset: Option<String>,
    #[arg(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    preset_from: Option<paper_core::ids::SessionId>,
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long, value_enum)]
    auth: Option<AuthMode>,
    #[arg(long)]
    account: Option<String>,
    #[arg(long, value_enum, conflicts_with = "resume")]
    task_class: Option<TaskClass>,
    #[arg(long, conflicts_with = "resume")]
    name: Option<String>,
}

impl Selection {
    fn select_model(&mut self, model: paper_core::route::Selection) {
        self.preset = None;
        self.provider = Some(model.route.provider.name().into());
        self.model = Some(model.model);
        self.auth = Some(match model.route.auth {
            paper_core::route::AuthMode::ApiKey => AuthMode::ApiKey,
            paper_core::route::AuthMode::ChatgptPlan => AuthMode::ChatgptPlan,
        });
        self.account = model.route.account;
    }
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum AuthMode {
    ApiKey,
    ChatgptPlan,
}

#[derive(Clone, Copy, ValueEnum, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum TaskClass {
    Bulk,
    Reasoning,
    PlanningReview,
    LowCost,
    LongContext,
}

#[derive(Subcommand)]
enum Operation {
    Ls,
    Doctor,
    Config {
        #[command(subcommand)]
        operation: Config,
    },
    Auth {
        #[command(subcommand)]
        operation: Auth,
    },
    Attach {
        session: String,
    },
    Logs {
        session: String,
        #[arg(long)]
        tail: Option<u64>,
        #[arg(short, long)]
        follow: bool,
    },
    /// Resolve a waiting question with a JSON array of answers.
    Answer {
        session: String,
        question_id: String,
        answers: String,
    },
    Kill {
        session: String,
    },
    /// Show recorded token usage and the provider's quota state.
    Usage {
        #[arg(long, default_value_t = 7)]
        days: u64,
    },
    /// Save a portable session archive. Treat it as sensitive.
    Export {
        session: String,
        /// Destination file (defaults to SESSION_ID.paper).
        file: Option<PathBuf>,
        #[arg(short, long, conflicts_with = "file")]
        output: Option<PathBuf>,
        /// Include a snapshot of the active Markdown draft.
        #[arg(long)]
        include_draft: bool,
    },
    /// Restore a trusted archive as a new session and print its ID.
    Import {
        file: PathBuf,
        /// Working directory on this machine.
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        /// Override the original session name.
        #[arg(long)]
        name: Option<String>,
    },
    Fork {
        session: String,
        #[arg(long)]
        at: u64,
    },
    Daemon {
        #[command(subcommand)]
        operation: Daemon,
    },
}

#[derive(Subcommand)]
enum Config {
    Get { key: String },
    Set { key: String, value: String },
}

#[derive(Subcommand)]
enum Auth {
    Login {
        provider: String,
        #[arg(long, value_enum)]
        mode: Option<AuthMode>,
        #[arg(long)]
        account: Option<String>,
    },
    Status,
    Logout {
        provider: String,
        #[arg(long, value_enum)]
        mode: Option<AuthMode>,
        #[arg(long)]
        account: Option<String>,
    },
    Cancel,
}

#[derive(Subcommand)]
enum Daemon {
    Start,
    Stop,
    Status,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(diagrams::WORKER.as_ref()) {
        return diagrams::worker();
    }
    let args = Args::parse();
    use clap::CommandFactory as _;
    if args.command.is_some() && args.prompt.is_some() {
        Args::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "--print cannot be combined with a subcommand",
            )
            .exit();
    }
    if args.command.is_some()
        && (args.selection.cwd.is_some()
            || args.selection.preset.is_some()
            || args.selection.model.is_some()
            || args.selection.provider.is_some()
            || args.selection.name.is_some()
            || args.selection.task_class.is_some()
            || args.selection.auth.is_some()
            || args.selection.account.is_some())
    {
        Args::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "Session settings apply when opening a new sheet or running --print",
            )
            .exit();
    }
    let result = match (args.command, args.prompt) {
        (Some(command), _) => commands::run(command, args.selection).await,
        (_, Some(prompt)) => {
            client::run(prompt, args.resume, args.selection, args.output_format).await
        }
        _ => interactive::run(None, args.selection, std::env::args_os().nth(1).is_none()).await,
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            if args.output_format != Output::Text {
                let remote = error.downcast_ref::<client::RemoteError>();
                let code = remote.map(|error| error.0.code);
                let data = remote.and_then(|error| error.0.data.as_ref());
                let kind = if remote.is_some() {
                    "rpc"
                } else if error.downcast_ref::<client::ConnectionError>().is_some() {
                    "connection"
                } else {
                    "client"
                };
                println!(
                    "{}",
                    serde_json::json!({"type":"terminal","outcome":"error","error":{"kind":kind,"code":code,"message":format!("{error:#}"),"data":data}})
                );
            }
            eprintln!("paper: {error:#}");
            ExitCode::FAILURE
        }
    }
}
