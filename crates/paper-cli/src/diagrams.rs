//! Run layout and SVG rasterization outside the interactive process. Diagram
//! input comes from model output and may be malformed or expensive to lay out.
use anyhow::{ensure, Result};
use paper_ui::layout::Diagram;
use resvg::{tiny_skia, usvg};
use std::{
    io::{Read, Write},
    process::{ExitCode, Stdio},
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const WORKER: &str = "--paper-render-mermaid";

pub async fn render(kind: Diagram, source: &str, dark: bool) -> Result<tempfile::TempPath> {
    let output = tempfile::Builder::new()
        .prefix("paper-")
        .suffix(".png")
        .tempfile()?;
    let exe = std::env::current_exe()?;
    let mut command = match kind {
        Diagram::Mermaid => {
            let mut cmd = tokio::process::Command::new(exe);
            cmd.arg(WORKER);
            cmd
        }
        Diagram::Vplot => {
            // Never resolve an automatic renderer from a project's PATH.
            let mut cmd = tokio::process::Command::new(exe.with_file_name("vplot"));
            cmd.env_clear()
                .current_dir("/")
                .args(["--sandbox", "--theme"]);
            cmd
        }
    };
    let mut child = command
        .arg(if dark { "dark" } else { "light" })
        .stdin(Stdio::piped())
        .stdout(output.reopen()?)
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (status, diagnostic) = tokio::time::timeout(Duration::from_secs(8), async {
        let read = async {
            let mut diagnostic = Vec::new();
            stderr.take(4096).read_to_end(&mut diagnostic).await?;
            Ok::<_, std::io::Error>(diagnostic)
        };
        let write = async {
            let _ = input.write_all(source.as_bytes()).await;
            drop(input);
            child.wait().await
        };
        tokio::try_join!(write, read)
    })
    .await
    .map_err(|_| anyhow::anyhow!("render timed out"))??;
    let diagnostic = String::from_utf8_lossy(&diagnostic);
    let diagnostic = diagnostic
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("renderer exited unsuccessfully");
    ensure!(
        status.success(),
        "{}",
        diagnostic.chars().take(240).collect::<String>()
    );
    Ok(output.into_temp_path())
}

pub fn worker() -> ExitCode {
    // Limit this process only. The parent also enforces a wall-clock timeout.
    for (resource, bytes) in [(libc::RLIMIT_CORE, 0), (libc::RLIMIT_AS, 768 * 1024 * 1024)] {
        let limit = libc::rlimit {
            rlim_cur: bytes,
            rlim_max: bytes,
        };
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            return ExitCode::FAILURE;
        }
    }
    match render_png() {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn render_png() -> Result<()> {
    let dark = std::env::args().nth(2).as_deref() == Some("dark");
    let mut source = String::new();
    std::io::stdin()
        .take(paper_ui::layout::MERMAID_LIMIT as u64 + 1)
        .read_to_string(&mut source)?;
    ensure!(
        source.len() <= paper_ui::layout::MERMAID_LIMIT,
        "diagram too large"
    );
    let mut options = mermaid_rs_renderer::RenderOptions::default();
    if dark {
        options.theme = mermaid_rs_renderer::Theme::dark();
    }
    let theme = if dark {
        paper_ui::theme::Theme::DARK
    } else {
        paper_ui::theme::Theme::LIGHT
    };
    let [r, g, b, _] = theme.paper;
    options.theme.background = format!("#{r:02x}{g:02x}{b:02x}");
    options
        .theme
        .edge_label_background
        .clone_from(&options.theme.background);
    let parsed = mermaid_rs_renderer::parse_mermaid_strict(&source)?;
    if parsed.graph.kind == mermaid_rs_renderer::DiagramKind::Flowchart
        && parsed.graph.edges.iter().any(|edge| edge.label.is_some())
    {
        // Leave extra space for branch labels without enlarging unlabeled diagrams.
        options.layout.node_spacing = 70.0;
        options.layout.rank_spacing = 80.0;
    }
    let layout =
        mermaid_rs_renderer::compute_layout(&parsed.graph, &options.theme, &options.layout);
    let svg = mermaid_rs_renderer::render_svg(&layout, &options.theme, &options.layout);
    let mut opts = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    opts.fontdb_mut().load_system_fonts();
    let tree = usvg::Tree::from_str(&svg, &opts)?;
    let size = tree.size();
    let scale = 2.0_f32.min(3072.0 / size.width().max(size.height()));
    let mut pixmap = tiny_skia::Pixmap::new(
        (size.width() * scale).ceil() as u32,
        (size.height() * scale).ceil() as u32,
    )
    .ok_or_else(|| anyhow::anyhow!("invalid diagram size"))?;
    pixmap.fill(tiny_skia::Color::from_rgba8(r, g, b, 255));
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    std::io::stdout().write_all(&pixmap.encode_png()?)?;
    Ok(())
}
