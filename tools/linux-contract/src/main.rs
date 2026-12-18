//! The smallest window with the app's options: no frame of its own, glow, an app id.
use eframe::egui;
use std::process::ExitCode;
use std::time::{Duration, Instant};

struct Window {
    shot: Option<String>,
    until: Option<Instant>,
    logic: u32,
    drawn: u32,
}

impl eframe::App for Window {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.logic += 1;
        if self.until.is_some_and(|at| at <= Instant::now()) {
            println!("logic {} drawn {}", self.logic, self.drawn);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            self.until = None;
        }
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        println!("on_exit");
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.drawn += 1;
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Ark Server Hub");
            ui.label(egui::RichText::new(linux_contract::icons().into_iter().collect::<String>()).size(24.0));
        });
        // A few frames in, so the fonts are there.
        if let Some(path) = self.shot.take_if(|_| self.drawn > 3) {
            ui.ctx().request_screenshot(move |image| {
                let [w, h] = image.size;
                let pixels: Vec<u8> = image.pixels.iter().flat_map(|pixel| pixel.to_array()).collect();
                image::save_buffer(path, &pixels, w as u32, h as u32, image::ColorType::Rgba8).unwrap();
                println!("saved {w}x{h}");
            });
            self.until = Some(Instant::now() + Duration::from_secs(2));
        }
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
}

/// Stands for what the app lets go of as main returns: its log flush, its locks.
struct End;

impl Drop for End {
    fn drop(&mut self) {
        println!("main's guard dropped");
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_default();
    let _end = End;
    match mode.as_str() {
        "--version" => {
            println!("linux-contract desktop {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        "--panic" => linux_contract::deliberate_panic(main as *const () as usize),
        "--box" => {
            println!("box {:?}", rfd::MessageDialog::new().set_title("Title").set_description("Text").show());
            return ExitCode::SUCCESS;
        }
        "--pick" => {
            println!("pick {:?}", rfd::FileDialog::new().add_filter("ini", &["ini"]).pick_file());
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    let shot = (mode == "--shot").then(|| args.next().expect("a path"));
    let hidden = mode == "--hidden";
    let until = (hidden || mode == "--seconds").then(|| Instant::now() + Duration::from_secs(args.next().and_then(|s| s.parse().ok()).expect("seconds")));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("Ark Server Hub").with_app_id("ark-server-hub").with_decorations(false).with_inner_size([640.0, 400.0]).with_visible(!hidden),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    let result = eframe::run_native(
        "Ark Server Hub",
        options,
        Box::new(move |cc| {
            use eframe::glow::HasContext;
            if let Some(gl) = cc.gl.as_ref() {
                println!("renderer {}", unsafe { gl.get_parameter_string(eframe::glow::RENDERER) });
            }
            Ok(Box::new(Window { shot, until, logic: 0, drawn: 0 }))
        }),
    );
    match result {
        Ok(()) => {
            println!("closed");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("window error: {error}");
            ExitCode::from(2)
        }
    }
}
