//! Headed mode (`feature = "sim"` only): `copyit --simulate <journey> [--seed N]`
//! runs a journey against the real eframe window, captures a PNG screenshot via
//! `ViewportCommand::Screenshot`, and writes it into the report bundle.
//!
//! The journey itself is executed by the same headless harness used by the test
//! suite (identical event stream per seed), so correctness gates never depend
//! on the window. This module exists so a human can watch the real window once
//! and eyeball the result; it is never part of CI.

use crate::sim::harness::{run_dir_for, SimApp};
use crate::sim::journey;
use crate::sim::report;
use eframe::egui;
use std::path::PathBuf;

/// Parses `--simulate <journey> [--seed N]` from argv. Returns `None` when the
/// flag is absent (the default app path runs). Exits with an error on
/// unrecognized flags or missing values.
pub struct Options {
    journey: String,
    seed: u64,
    size: [f32; 2],
    capture_only: bool,
}

pub fn parse() -> Option<Options> {
    let mut args = std::env::args().skip(1);
    let mut journey = None;
    let mut seed = 0u64;
    let mut size = [1000.0, 700.0];
    let mut capture_only = false;
    while let Some(arg) = args.next() {
        if arg == "--simulate" {
            journey = Some(args.next().unwrap_or_else(|| {
                eprintln!("error: --simulate requires a journey name");
                std::process::exit(1);
            }));
        } else if arg == "--seed" {
            let val = args.next().unwrap_or_else(|| {
                eprintln!("error: --seed requires a numeric value");
                std::process::exit(1);
            });
            seed = val.parse().unwrap_or_else(|_| {
                eprintln!("error: --seed value must be a number, got '{val}'");
                std::process::exit(1);
            });
        } else if arg == "--min-window" {
            size = [560.0, 400.0];
        } else if arg == "--capture-only" {
            capture_only = true;
        } else {
            eprintln!("error: unrecognized argument '{arg}'");
            eprintln!(
                "usage: copyit --simulate <journey> [--seed N] [--min-window] [--capture-only]"
            );
            std::process::exit(1);
        }
    }
    if journey.is_none() && std::env::args_os().len() > 1 {
        eprintln!("error: simulation options require --simulate <journey>");
        std::process::exit(1);
    }
    journey.map(|journey| Options {
        journey,
        seed,
        size,
        capture_only,
    })
}

/// Runs the named journey in a real window.
pub fn run_headed(options: Options) -> eframe::Result<()> {
    let Options {
        journey: journey_name,
        seed,
        size,
        capture_only,
    } = options;
    let journey = match journey::by_name(&journey_name) {
        Some(j) => j,
        None => {
            eprintln!("unknown journey: {journey_name}");
            std::process::exit(1);
        }
    };
    eprintln!(
        "running journey '{}' with persona '{}' (seed {seed})",
        journey.name, journey.persona.name
    );
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(size)
            .with_min_inner_size([560.0, 400.0])
            .with_title("CopyIt — simulation"),
        ..Default::default()
    };
    eframe::run_native(
        "CopyIt — simulation",
        native_options,
        Box::new(move |cc| Box::new(SimDriver::new(journey, seed, &cc.egui_ctx, capture_only))),
    )
}

/// eframe app driving the journey in the real window.
pub struct SimDriver {
    sim: SimApp,
    journey: journey::Journey,
    started: bool,
    screenshot_path: Option<PathBuf>,
    capture_only: bool,
    frames_waiting: u16,
}

impl SimDriver {
    fn new(journey: journey::Journey, seed: u64, ctx: &egui::Context, capture_only: bool) -> Self {
        // The same temp-store build path as the headless suite — the isolation
        // guard enforces it, so a headed run can never touch real data.
        let run_dir = run_dir_for(journey.name, seed);
        let store = journey::materialize(&run_dir, &journey.fixtures)
            .expect("materialize journey fixtures");
        let sim = SimApp::build(journey.name, store, journey.persona, run_dir, seed)
            .expect("build simulated app");
        ctx.set_visuals(sim.ctx.style().visuals.clone());
        SimDriver {
            sim,
            journey,
            started: false,
            screenshot_path: None,
            capture_only,
            frames_waiting: 0,
        }
    }
}

impl eframe::App for SimDriver {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.started {
            self.started = true;
            // Execute the whole journey headlessly through the same harness the
            // tests use; the window then shows the final app state.
            if let Err(e) = journey::run_into(&mut self.sim, &self.journey) {
                eprintln!(
                    "journey failed: {} (report: {})",
                    e.message,
                    e.report_dir.display()
                );
                std::process::exit(1);
            }
            ctx.set_visuals(self.sim.ctx.style().visuals.clone());
            self.sim.app.ui(ctx);
            if self.sim.app.sim_contains_open_secret() {
                eprintln!("screenshot omitted: protected editor is open");
                if self.capture_only {
                    std::process::exit(1);
                }
            } else {
                self.screenshot_path =
                    Some(self.sim.report.report_dir.join("screenshot-final.png"));
                ctx.request_repaint();
            }
        } else {
            self.sim.app.ui(ctx);
            // Only consume the screenshot path when the Screenshot event actually
            // arrives; otherwise keep the path for the next frame.
            if let Some(path) = &self.screenshot_path {
                self.frames_waiting += 1;
                if self.frames_waiting == 1 {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot);
                }
                let events = ctx.input(|i| i.events.clone());
                for event in events {
                    if let egui::Event::Screenshot { image, .. } = event {
                        match report::write_png(path, &image) {
                            Ok(()) => eprintln!("screenshot saved to {}", path.display()),
                            Err(e) => {
                                eprintln!("couldn't save screenshot: {e}");
                                if self.capture_only {
                                    std::process::exit(1);
                                }
                            }
                        }
                        self.screenshot_path = None;
                        if self.capture_only {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        break;
                    }
                }
            }
            if self.screenshot_path.is_some() {
                if self.frames_waiting > 100 {
                    eprintln!("couldn't capture screenshot (timed out)");
                    if self.capture_only {
                        std::process::exit(1);
                    }
                    self.screenshot_path = None;
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_millis(30));
                }
            }
        }
    }
}
