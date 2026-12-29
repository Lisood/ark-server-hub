//! Pictures of the real window with no window on screen: its own frames, filled in triangle by triangle.
//! `HUB_PICTURES` names a folder to keep them in; without it only the smallest is drawn.
use super::Window;
use eframe::egui::{self, epaint, Color32, ColorImage, Pos2, Vec2};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Painter {
    textures: HashMap<egui::TextureId, ColorImage>,
    shown: Vec<epaint::ClippedShape>,
    scale: f32,
}

impl Painter {
    /// Keeps what a frame changed, to be filled in when a picture is asked for.
    pub(super) fn take(&mut self, output: &mut egui::FullOutput) {
        for (id, deltas) in output.textures_delta.set.drain() {
            for delta in deltas {
                let egui::ImageData::Color(image) = delta.image;
                let Some([left, top]) = delta.pos else {
                    self.textures.insert(id, (*image).clone());
                    continue;
                };
                let whole = self.textures.get_mut(&id).expect("a texture before its patch");
                for y in 0..image.size[1] {
                    let to = (top + y) * whole.size[0] + left;
                    let from = y * image.size[0];
                    whole.pixels[to..to + image.size[0]].copy_from_slice(&image.pixels[from..from + image.size[0]]);
                }
            }
        }
        self.scale = output.pixels_per_point;
        self.shown = std::mem::take(&mut output.shapes);
    }

    fn picture(&self, ctx: &egui::Context, size: Vec2) -> ColorImage {
        let (width, height) = (size.x.round() as usize, size.y.round() as usize);
        let mut out = ColorImage::filled([width, height], Color32::BLACK);
        for piece in ctx.tessellate(self.shown.clone(), self.scale) {
            let epaint::Primitive::Mesh(mesh) = &piece.primitive else {
                continue;
            };
            let texture = &self.textures[&mesh.texture_id];
            let clip = piece.clip_rect * self.scale;
            let clip = [
                clip.min.x.round().max(0.0),
                clip.min.y.round().max(0.0),
                clip.max.x.round().min(width as f32),
                clip.max.y.round().min(height as f32),
            ];
            for corners in mesh.triangles() {
                let corners = corners.map(|at| {
                    let mut vertex = mesh.vertices[at as usize];
                    vertex.pos = (vertex.pos.to_vec2() * self.scale).to_pos2();
                    vertex
                });
                fill(&mut out, texture, clip, corners);
            }
        }
        out
    }
}

fn fill(out: &mut ColorImage, texture: &ColorImage, clip: [f32; 4], mut v: [epaint::Vertex; 3]) {
    let edge = |a: Pos2, b: Pos2, p: Pos2| (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
    let mut area = edge(v[0].pos, v[1].pos, v[2].pos);
    if area == 0.0 {
        return;
    }
    if area < 0.0 {
        v.swap(1, 2);
        area = -area;
    }
    // A pixel on an edge two triangles share belongs to one of them only, or it would be blended twice.
    let owns = |a: Pos2, b: Pos2| (a.y == b.y && b.x > a.x) || b.y < a.y;
    let span = |all: [f32; 3], low: f32, high: f32| {
        let least = all.iter().copied().fold(f32::MAX, f32::min).max(low);
        let most = all.iter().copied().fold(f32::MIN, f32::max).min(high);
        least.floor() as usize..most.ceil().max(0.0) as usize
    };
    for y in span(v.map(|v| v.pos.y), clip[1], clip[3]) {
        for x in span(v.map(|v| v.pos.x), clip[0], clip[2]) {
            let p = Pos2::new(x as f32 + 0.5, y as f32 + 0.5);
            let sides = [(1, 2), (2, 0), (0, 1)].map(|(a, b)| (edge(v[a].pos, v[b].pos, p), owns(v[a].pos, v[b].pos)));
            if sides.iter().any(|(side, own)| *side < 0.0 || (*side == 0.0 && !own)) {
                continue;
            }
            let share = sides.map(|(side, _)| side / area);
            let mix = |of: [f32; 3]| of[0] * share[0] + of[1] * share[1] + of[2] * share[2];
            let texel = sample(texture, mix(v.map(|v| v.uv.x)), mix(v.map(|v| v.uv.y)));
            let source: [f32; 4] = std::array::from_fn(|c| mix(v.map(|v| f32::from(v.color.to_array()[c]))) * texel[c] / 255.0);
            let under = &mut out.pixels[y * out.size[0] + x];
            let left = 1.0 - source[3] / 255.0;
            let mixed: [u8; 3] = std::array::from_fn(|c| (source[c] + f32::from(under.to_array()[c]) * left).round().min(255.0) as u8);
            *under = Color32::from_rgb(mixed[0], mixed[1], mixed[2]);
        }
    }
}

fn sample(texture: &ColorImage, u: f32, v: f32) -> [f32; 4] {
    let [width, height] = texture.size;
    let (x, y) = (u * width as f32 - 0.5, v * height as f32 - 0.5);
    let at = |x: f32, y: f32| {
        let x = (x.max(0.0) as usize).min(width - 1);
        let y = (y.max(0.0) as usize).min(height - 1);
        texture.pixels[y * width + x].to_array().map(f32::from)
    };
    let (left, top) = (x.floor(), y.floor());
    let (across, down) = (x - left, y - top);
    let corners = [at(left, top), at(left + 1.0, top), at(left, top + 1.0), at(left + 1.0, top + 1.0)];
    std::array::from_fn(|c| {
        let upper = corners[0][c] * (1.0 - across) + corners[1][c] * across;
        let lower = corners[2][c] * (1.0 - across) + corners[3][c] * across;
        upper * (1.0 - down) + lower * down
    })
}

/// The sizes every changed screen is looked at in: the smallest window, a usual one and a wide one, then large text.
const LOOKS: [(&str, Vec2, f32); 5] = [
    ("860", Vec2::new(860.0, 620.0), 1.0),
    ("1280", Vec2::new(1280.0, 800.0), 1.0),
    ("1920", Vec2::new(1920.0, 1080.0), 1.0),
    ("860-text175", Vec2::new(860.0, 620.0), 1.75),
    ("1920-text175", Vec2::new(1920.0, 1080.0), 1.75),
];

impl Window {
    /// Draws in a window of `size` screen pixels, as eframe does with large text, and waits for the disk.
    pub(super) fn settle_at(&mut self, size: Vec2, text: f32) {
        self.painter.get_or_insert_with(Default::default);
        self.app.engine.config().ui_scale = text;
        for _ in 0..25 {
            self.size = size / self.ctx.zoom_factor();
            self.frame(Vec::new());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Keeps a picture of the last frame as `name`, when a folder is given for them.
    pub(super) fn picture(&self, name: &str) {
        let Some(folder) = std::env::var_os("HUB_PICTURES") else { return };
        let painter = self.painter.as_ref().expect("settle_at comes first");
        let image = painter.picture(&self.ctx, self.size * self.ctx.zoom_factor());
        crate::ui::write_png(&std::path::Path::new(&folder).join(format!("{name}.png")), &image).expect("the picture is saved");
    }

    /// In each of `LOOKS`: settles, has `arrange` put the screen up, and keeps a picture of it.
    pub(super) fn looks(&mut self, name: &str, mut arrange: impl FnMut(&mut Self)) {
        // A plain run makes do with the smallest window, as all of them take minutes.
        let looks = if std::env::var_os("HUB_PICTURES").is_some() {
            LOOKS.len()
        } else {
            1
        };
        for (look, size, text) in LOOKS.into_iter().take(looks) {
            self.settle_at(size, text);
            arrange(self);
            self.settle_at(size, text);
            self.picture(&format!("{name}-{look}"));
        }
        self.settle_at(LOOKS[0].1, LOOKS[0].2);
    }

    /// Settles in each of `LOOKS`, keeps a picture of it and hands it to `check` with its name.
    pub(super) fn looks_checked(&mut self, name: &str, mut check: impl FnMut(&mut Self, &str)) {
        for (look, size, text) in LOOKS {
            self.settle_at(size, text);
            self.picture(&format!("{name}-{look}"));
            check(self, look);
        }
    }
}

/// The README's own pictures, drawn again with `HUB_PICTURES` set to a folder.
#[test]
fn readme_screens_show_sample_data() {
    use crate::ui::Page;
    let root = crate::paths::own_dir("readme");
    for (name, preview, page) in [
        ("stats-running", "stats-running", None),
        ("game-settings", "home", Some(Page::GameSettings)),
        ("mod-updates", "mod-updates", None),
        ("restore", "restore", None),
    ] {
        let mut w = Window::new();
        for (map, server) in [("Aberration_WP", "Aberration"), ("ScorchedEarth_WP", "Scorched Earth")] {
            w.app.engine.add_server(crate::config::Server {
                name: server.into(),
                map: map.into(),
                ..Default::default()
            });
        }
        for (i, server) in w.app.engine.config().servers.iter_mut().enumerate() {
            server.folder = root.join(i.to_string()).to_string_lossy().into_owned();
            for file in [server.server_exe(), server.ini_dir().join("GameUserSettings.ini")] {
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, "[ServerSettings]\nDifficultyOffset=1\nOverrideOfficialDifficulty=5\n").unwrap();
            }
        }
        // A picture run never goes online.
        w.app.screenshot = Some("unused.png".into());
        w.app.preview(preview);
        if let Some(page) = page {
            w.app.open_server(0);
            w.app.open_page(page);
        }
        w.settle_at(Vec2::new(1280.0, 800.0), 1.0);
        w.picture(name);
        assert!(w.find("The Island PvE").is_some(), "{name}");
    }
}
