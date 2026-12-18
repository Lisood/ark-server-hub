//! Small, decorative images shared by the local and connected-host screens.
use super::theme::UNTINTED;
use eframe::egui::{self, Context, Id, Rect, TextureHandle, Ui, Vec2};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Art {
    FirstServer,
    RemoteHost,
    WorldBackup,
    Mods,
    Actions,
}

#[derive(Clone)]
struct Picture {
    art: Art,
    frame: u64,
    texture: Option<TextureHandle>,
}

// A host dialog and a page can be visible together. Keep a single copy per
// image in this window, even when switching between several connected hosts.
type Pictures = Vec<Picture>;

impl Art {
    fn png(self) -> &'static [u8] {
        match self {
            Self::FirstServer => include_bytes!("../../assets/ui/first-server.png"),
            Self::RemoteHost => include_bytes!("../../assets/ui/remote-host.png"),
            Self::WorldBackup => include_bytes!("../../assets/ui/world-backup.png"),
            Self::Mods => include_bytes!("../../assets/ui/server-mods.png"),
            Self::Actions => include_bytes!("../../assets/ui/actions.png"),
        }
    }

    fn load(self, ctx: &Context) -> Option<TextureHandle> {
        let pixels = image::load_from_memory(self.png()).ok()?.into_rgba8();
        let size = [pixels.width() as usize, pixels.height() as usize];
        let image = egui::ColorImage::from_rgba_unmultiplied(size, pixels.as_raw());
        let options = egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear));
        Some(ctx.load_texture(format!("illustration-{self:?}"), image, options))
    }

    pub(super) fn texture(self, ctx: &Context) -> Option<egui::TextureId> {
        let frame = ctx.cumulative_frame_nr();
        let cached = ctx.data_mut(|data| {
            let pictures = data.get_temp_mut_or_default::<Pictures>(Id::NULL);
            pictures.iter_mut().find(|p| p.art == self).map(|p| {
                p.frame = frame;
                p.texture.as_ref().map(TextureHandle::id)
            })
        });
        if let Some(id) = cached {
            return id;
        }
        // Loading a texture takes the context lock, so do it outside data_mut.
        let texture = self.load(ctx);
        let id = texture.as_ref().map(TextureHandle::id);
        ctx.data_mut(|data| {
            data.get_temp_mut_or_default::<Pictures>(Id::NULL)
                .push(Picture { art: self, frame, texture });
        });
        id
    }

    /// Reserve the right edge of the current section only if the image decoded.
    pub(super) fn beside(self, ui: &mut Ui, side: f32) {
        let Some(id) = self.texture(ui.ctx()) else { return };
        let room = ui.available_width();
        let rect = Rect::from_min_size(ui.cursor().min + egui::vec2(room - side - 8.0, 0.0), Vec2::splat(side));
        ui.set_max_width(room - side - 20.0);
        ui.set_min_height(side);
        paint(ui, rect, id);
    }

    #[cfg(test)]
    pub(super) fn cached(self, ctx: &Context) -> Option<TextureHandle> {
        ctx.data(|data| data.get_temp::<Pictures>(Id::NULL))?
            .into_iter()
            .find(|p| p.art == self)?
            .texture
    }
}

/// The four cells in actions.png share a texture and use the button foreground.
#[derive(Clone, Copy)]
pub(super) enum ActionIcon {
    Send,
    Broadcast,
    Key,
    Edit,
}

impl ActionIcon {
    pub(super) fn button(self, ui: &mut Ui, enabled: bool, label: &str) -> egui::Response {
        let (col, row) = match self {
            Self::Send => (0.0, 0.0),
            Self::Broadcast => (0.5, 0.0),
            Self::Key => (0.0, 0.5),
            Self::Edit => (0.5, 0.5),
        };
        let uv = Rect::from_min_size(egui::pos2(col, row), Vec2::splat(0.5));
        let image = Art::Actions
            .texture(ui.ctx())
            .map(|id| egui::Image::new((id, Vec2::splat(16.0))).uv(uv));
        let response = ui.add_enabled(enabled, super::theme::styled_with_image(label, super::theme::Look::Plain, image));
        super::theme::spoken(response, label)
    }
}

pub(super) fn paint(ui: &Ui, rect: Rect, id: egui::TextureId) {
    ui.painter()
        .image(id, rect, Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)), UNTINTED);
}

pub(super) fn finish_frame(ctx: &Context) {
    let frame = ctx.cumulative_frame_nr();
    ctx.data_mut(|data| data.get_temp_mut_or_default::<Pictures>(Id::NULL).retain(|p| p.frame == frame));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_icons_have_clear_gutters_and_independent_visible_shapes() {
        let sheet = image::load_from_memory(Art::Actions.png()).unwrap().into_rgba8();
        let mut shapes = std::collections::HashSet::new();
        for (x, y) in [(0, 0), (64, 0), (0, 64), (64, 64)] {
            let cell = image::imageops::crop_imm(&sheet, x, y, 64, 64).to_image();
            for (x, y, pixel) in cell.enumerate_pixels() {
                if x < 2 || y < 2 || x >= 62 || y >= 62 {
                    assert_eq!(pixel[3], 0);
                }
            }
            assert!(cell.pixels().filter(|p| p[3] >= 128).count() > 400);
            assert!(shapes.insert(cell.into_raw()));
        }
    }

    #[test]
    fn embedded_images_are_small_transparent_pngs() {
        for (art, side, kib) in [
            (Art::FirstServer, 192, 24),
            (Art::RemoteHost, 192, 24),
            (Art::WorldBackup, 144, 16),
            (Art::Mods, 160, 18),
            (Art::Actions, 128, 2),
        ] {
            assert!(art.png().len() <= kib * 1024);
            let pixels = image::load_from_memory(art.png()).unwrap().into_rgba8();
            assert_eq!(pixels.dimensions(), (side, side));
            assert_eq!(pixels.get_pixel(0, 0)[3], 0);
            assert!(pixels.pixels().any(|p| p[3] == 255));
        }
    }
}
