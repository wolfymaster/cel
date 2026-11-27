//! Renders one focus of a canvas model to a standalone SVG file with the page stylesheet, so a
//! drawing can be checked with a rasteriser instead of a browser. Every loaded layer is active, and the rule violations of the base's rules are drawn.
//!
//! cargo run -p canvas-server --example export_svg -- --base DIR [--layer NAME=SOURCE]... [--focus ID] --out FILE

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use canvas_app::{AppConfig, NamedSource, SourceSpec};
use canvas_core::Id;
use canvas_server::{LayoutConfig, ServerState, StreamConfig, View};
use clap::Parser;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    base: SourceSpec,
    #[arg(long = "layer")]
    layers: Vec<NamedSource>,
    /// Node to drill into; the top level when left out.
    #[arg(long)]
    focus: Option<String>,
    #[arg(long)]
    out: PathBuf,
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let app = Arc::new(canvas_app::live_app(&args.base, &args.layers, AppConfig::default())?);
    let state = ServerState::new(app, LayoutConfig::default(), StreamConfig::default())?;
    let focus = args.focus.map(Id::new).transpose()?;
    let view = View::new(focus, args.layers.iter().map(|l| l.name.clone()).collect(), true);
    let started = Instant::now();
    let document = state.render_document(&view)?;
    eprintln!("rendered in {:?}", started.elapsed());
    std::fs::write(&args.out, document)?;
    Ok(())
}
