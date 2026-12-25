use anyhow::{anyhow, bail, ensure, Context as _, Result};
use clap::{Parser, ValueEnum};
use rquickjs::{context::intrinsic, CatchResultExt, Context, Runtime};
use serde::Deserialize;
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    time::{Duration, Instant},
};
mod output;
mod sandbox;

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Png,
    Svg,
    Vge,
}
#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum Theme {
    Light,
    Dark,
}

#[derive(Parser)]
#[command(
    version,
    about = "Render a JavaScript illustration from a file or stdin"
)]
struct Args {
    input: Option<PathBuf>,
    /// Restrict system calls before evaluating stdin (Linux x86_64 and arm64)
    #[arg(long, conflicts_with_all = ["input", "output"])]
    sandbox: bool,
    #[arg(short, long)]
    output: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "png")]
    format: Format,
    #[arg(long, value_enum, default_value = "light")]
    theme: Theme,
    /// Override PNG pixel width, preserving aspect ratio
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..=4096))]
    width: Option<u32>,
    #[arg(long)]
    validate: bool,
    #[arg(long, requires = "validate")]
    json: bool,
    #[arg(long)]
    reference: bool,
}

type Point = [f32; 2];
#[derive(Deserialize)]
struct Scene {
    width: u32,
    height: u32,
    commands: Vec<Command>,
}
#[derive(Deserialize)]
#[serde(tag = "kind")]
enum Command {
    Path {
        points: Vec<Point>,
        color: String,
        stroke: f32,
        alpha: f32,
    },
    Text {
        at: Point,
        text: String,
        size: f32,
        color: String,
    },
}

fn evaluate(source: &str) -> Result<Scene> {
    let rt = Runtime::new()?;
    rt.set_memory_limit(24 * 1024 * 1024);
    rt.set_max_stack_size(512 * 1024);
    let deadline = Instant::now() + Duration::from_millis(500);
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    let ctx = Context::custom::<(intrinsic::Eval, intrinsic::Json, intrinsic::MapSet)>(&rt)?;
    let raw = ctx.with(|ctx| -> Result<String> {
        ctx.eval::<(), _>(include_str!("api.js"))
            .catch(&ctx)
            .map_err(|e| anyhow!("API: {e}"))?;
        let source = source
            .trim()
            .strip_suffix("return p;")
            .unwrap_or(source.trim());
        ctx.eval::<(), _>(source)
            .catch(&ctx)
            .map_err(|e| anyhow!("{e}"))?;
        ctx.eval::<String, _>("__scene()")
            .catch(&ctx)
            .map_err(|e| anyhow!("{e}"))
    })?;
    ensure!(raw.len() <= 2_000_000, "scene too large");
    serde_json::from_str(&raw).context("invalid drawing (check for non-finite numbers)")
}

fn run(args: &Args) -> Result<()> {
    if args.reference {
        print!("{}", include_str!("../REFERENCE.md"));
        return Ok(());
    }
    let input: Box<dyn Read> = match &args.input {
        Some(p) if p.as_os_str() != "-" => Box::new(std::fs::File::open(p)?),
        _ => Box::new(io::stdin()),
    };
    let mut source = String::new();
    input.take(65537).read_to_string(&mut source)?;
    ensure!(source.len() <= 65536, "source exceeds 64 KiB");
    let mut opts = resvg::usvg::Options::default();
    let png = matches!(args.format, Format::Png) && !args.validate;
    // Preload in sandbox mode, but fontless hosts can still draw geometry.
    let font = (png && args.sandbox).then(|| output::load_font(&mut opts));
    if args.sandbox {
        sandbox::enter()?;
    }
    let scene = evaluate(&source)?;
    if png
        && scene
            .commands
            .iter()
            .any(|c| matches!(c, Command::Text { .. }))
    {
        font.unwrap_or_else(|| output::load_font(&mut opts))?;
    }
    let warnings = scene.validate()?;
    if args.validate {
        if args.json {
            println!(
                "{}",
                serde_json::json!({"valid":true,"width":scene.width,"height":scene.height,"commands":scene.commands.len(),"warnings":warnings})
            );
        } else {
            println!("Valid: {} commands", scene.commands.len());
            for w in warnings {
                println!("{w}")
            }
        }
        return Ok(());
    }
    for w in warnings {
        eprintln!("warning: {w}")
    }
    let bytes = match args.format {
        Format::Svg => scene.svg(args.theme).into_bytes(),
        Format::Png => scene.png(args.theme, args.width, &opts)?,
        Format::Vge => scene.vge(args.theme),
    };
    if let Some(p) = &args.output {
        std::fs::write(p, bytes)?
    } else {
        io::stdout().lock().write_all(&bytes)?
    }
    Ok(())
}

fn main() {
    let args = Args::parse();
    if let Err(e) = run(&args) {
        if args.json {
            println!(
                "{}",
                serde_json::json!({"valid":false,"error":format!("{e:#}")})
            );
        } else {
            eprintln!("vplot: {e:#}")
        }
        std::process::exit(1)
    }
}
