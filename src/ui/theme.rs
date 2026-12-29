//! Colours, type and the small reusable pieces every page is built from.
use crate::engine::State;
use eframe::egui::containers::menu::{self, MenuConfig, MenuState, SubMenu, SubMenuButton};
use eframe::egui::text::{ByteIndex, LayoutJob, LayoutSection, TextWrapping};
use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Frame, Margin, Response, RichText, Sense, Stroke, TextStyle, Ui, Vec2,
};
use eframe::egui::{Popup, PopupCloseBehavior, Role, SetOpenCommand, UiKind, UiStackInfo, WidgetInfo};

pub const RAIL: Color32 = Color32::from_rgb(6, 8, 11);
pub const SIDE: Color32 = Color32::from_rgb(10, 12, 15);
pub const MAIN: Color32 = Color32::from_rgb(13, 16, 19);
pub const CARD: Color32 = Color32::from_rgb(21, 25, 28);
pub const INPUT: Color32 = Color32::from_rgb(9, 11, 14);
const INPUT_HOVER: Color32 = Color32::from_rgb(17, 20, 24);
pub const POPUP: Color32 = Color32::from_rgb(28, 32, 36);
/// Behind a row or button under the pointer.
pub const HOVER: Color32 = Color32::from_rgb(38, 43, 48);
pub const LINE: Color32 = Color32::from_rgb(45, 49, 53);
/// The edge of anything that can be pressed or typed in: 3:1 or more against every fill it sits on, as WCAG
/// asks of a control's only boundary.
const EDGE: Color32 = Color32::from_rgb(108, 114, 121);
const EDGE_HOVER: Color32 = Color32::from_rgb(130, 136, 143);
/// Yellow identifies navigation and actions; warnings have their own orange.
pub const ACCENT: Color32 = Color32::from_rgb(247, 184, 61);
/// The accent as a quiet fill, under normal text.
const ACCENT_SOFT: Color32 = Color32::from_rgb(74, 56, 21);
/// Dark ink keeps text legible on the light accent.
const ON_ACCENT: Color32 = Color32::from_rgb(28, 14, 0);
pub const LINK: Color32 = Color32::from_rgb(124, 202, 255);
pub const MUTED: Color32 = Color32::from_rgb(156, 161, 167);
pub const TEXT: Color32 = Color32::from_rgb(236, 239, 242);
pub const GOOD: Color32 = Color32::from_rgb(108, 220, 177);
pub const WARN: Color32 = Color32::from_rgb(255, 145, 77);
pub const BAD: Color32 = Color32::from_rgb(255, 139, 148);
/// Windows' own red behind a hovered close button, so it reads as the close button people know.
pub const CLOSE_HOVER: Color32 = Color32::from_rgb(196, 43, 28);
/// Behind white text, where the lighter red wouldn't be readable.
const BAD_FILL: Color32 = Color32::from_rgb(176, 42, 45);
/// Server badges take one of these from their name, so servers can be told apart at a glance.
const BADGES: [Color32; 8] = [
    Color32::from_rgb(166, 179, 241),
    Color32::from_rgb(124, 193, 233),
    Color32::from_rgb(131, 202, 164),
    Color32::from_rgb(210, 179, 115),
    Color32::from_rgb(234, 160, 170),
    Color32::from_rgb(201, 168, 227),
    Color32::from_rgb(107, 202, 201),
    Color32::from_rgb(231, 167, 131),
];
/// Corners of panels, and of the buttons and boxes inside them.
pub const PANEL_RADIUS: u8 = 12;
const CONTROL_RADIUS: u8 = 8;
const CHIP_RADIUS: u8 = 4;
/// Only what floats over the page casts a shadow, so it can be told from what's under it.
pub const LIFT: egui::Shadow = egui::Shadow {
    offset: [0, 8],
    blur: 24,
    spread: 0,
    color: Color32::from_black_alpha(140),
};

/// Drop shadow for floating surfaces: omitted in software drawing, where a wide blur is heavy overdraw.
pub fn lift_shadow() -> egui::Shadow {
    if software() {
        egui::Shadow::NONE
    } else {
        LIFT
    }
}
/// Keep inactive labels near the muted text colour on dark surfaces.
const DISABLED_ALPHA: f32 = 2.0 / 3.0;
/// A picture that isn't the one in use, such as a mod's logo when the mod is off.
pub const FADED: Color32 = Color32::from_gray(110);
/// A picture shown as it is.
pub const UNTINTED: Color32 = Color32::WHITE;

/// The type scale, at a ratio of about 1.15. Every text size in the app is one of these, and a
/// test keeps sizes written as numbers out of the pages so the scale can't drift.
pub mod scale {
    pub const SMALL: f32 = 12.0;
    /// Logs and console output.
    pub const CODE: f32 = 13.0;
    pub const BODY: f32 = 14.0;
    /// Names in lists, card titles and figures in tiles.
    pub const LEAD: f32 = 16.0;
    /// Pop-up titles and headline figures.
    pub const TITLE: f32 = 18.0;
    pub const PAGE: f32 = 22.0;
    /// The large mark over an empty list.
    pub const GLYPH: f32 = 32.0;
    /// The window buttons' glyphs, at the size Windows draws them.
    pub const CHROME: f32 = 10.0;
}

pub(super) use super::illustrations::{ActionIcon, Art};
pub use crate::fonts::icon;

/// The heavier type for names and headings.
pub fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn apply(ctx: &egui::Context) {
    // The panels use fixed dark fills. Keep egui on the matching style even if
    // the window reports a light system theme after this setup runs.
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_fonts(crate::fonts::definitions(semibold()));
    let mut style = (*ctx.global_style()).clone();
    style.text_styles = [
        (TextStyle::Small, FontId::new(scale::SMALL, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(scale::BODY, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(scale::BODY, FontFamily::Proportional)),
        (TextStyle::Heading, FontId::new(scale::PAGE, semibold())),
        (TextStyle::Monospace, FontId::new(scale::CODE, FontFamily::Monospace)),
    ]
    .into();
    let v = &mut style.visuals;
    *v = egui::Visuals::dark();
    v.panel_fill = MAIN;
    v.window_fill = POPUP;
    v.disabled_alpha = DISABLED_ALPHA;
    v.menu_corner_radius = CornerRadius::same(PANEL_RADIUS);
    v.popup_shadow = lift_shadow();
    if software() {
        v.window_shadow = egui::Shadow::NONE;
    }
    v.window_stroke = Stroke::new(1.0, LINE);
    v.window_corner_radius = CornerRadius::same(PANEL_RADIUS);
    v.extreme_bg_color = INPUT;
    v.text_edit_bg_color = Some(INPUT);
    v.override_text_color = Some(TEXT);
    v.selection.bg_fill = ACCENT_SOFT;
    // Also the edge of the text box being typed in, so it has to stand out.
    v.selection.stroke = Stroke::new(1.5, ACCENT);
    v.hyperlink_color = LINK;
    let radius = CornerRadius::same(CONTROL_RADIUS);
    for widget in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
        &mut v.widgets.noninteractive,
    ] {
        widget.corner_radius = radius;
    }
    // Buttons use the weak fill, and the edge also outlines text boxes against a card.
    v.widgets.inactive.bg_fill = LINE;
    v.widgets.inactive.weak_bg_fill = POPUP;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, EDGE);
    v.widgets.hovered.bg_fill = EDGE;
    v.widgets.hovered.weak_bg_fill = HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, EDGE_HOVER);
    v.widgets.active.bg_fill = ACCENT;
    v.widgets.active.weak_bg_fill = ACCENT_SOFT;
    v.widgets.active.bg_stroke = Stroke::new(1.5, ACCENT);
    v.widgets.open.weak_bg_fill = HOVER;
    v.widgets.open.bg_stroke = Stroke::new(1.0, EDGE_HOVER);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    style.spacing.item_spacing = Vec2::new(10.0, 10.0);
    style.spacing.button_padding = Vec2::new(14.0, 6.0);
    style.spacing.interact_size.y = BUTTON_HEIGHT;
    style.spacing.icon_spacing = 8.0;
    // A bar of its own, as a floating one sat on top of the cards' right edge.
    style.spacing.scroll = egui::style::ScrollStyle::solid();
    style.spacing.scroll.bar_width = 8.0;
    style.spacing.menu_margin = Margin::same(6);
    let sw = software();
    if crate::process::animations_off() || sw {
        style.animation_time = 0.0;
        // A blinking cursor redraws the window twice a second while a box has focus; with software
        // drawing that is the whole window each time (reported in egui-based apps on WARP).
        style.visuals.text_cursor.blink = false;
    }
    if sw {
        // Programmatic scroll animations, kinetic coasting/rubber-banding and alpha edge fades all
        // add software-rasterized frames and overdraw on GPU-less servers / RDP.
        style.scroll_animation = egui::style::ScrollAnimation::none();
        style.spacing.scroll.kinetic = egui::style::KineticScrollStyle {
            decay_time: 0.0,
            stop_distance: 0.5,
            rubber_band: false,
        };
        style.spacing.scroll.fade = egui::style::ScrollFadeStyle { strength: 0.0, size: 0.0 };
    }
    ctx.set_global_style(style);
    // Feathering roughly doubles shape triangles with alpha-blended edges (text AA is unaffected).
    ctx.tessellation_options_mut(|options| options.feathering = !sw);
}

/// The part in view of what the keyboard is on, unless it's a box that shows that itself. Once it is scrolled away
/// there is none, or its ring would lie over the page's heading.
fn focused_rect(ctx: &egui::Context) -> Option<egui::Rect> {
    let id = ctx.memory(|memory| memory.focused())?;
    ctx.read_response(id)
        .filter(|response| !response.sense.senses_drag())
        .map(|response| response.interact_rect)
        .filter(egui::Rect::is_positive)
}

/// One ring for every widget, as filled and hand-painted ones have no edge of their own to light up.
pub fn focus_ring(ctx: &egui::Context) {
    if let Some(rect) = focused_rect(ctx) {
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("focus-ring")));
        painter.rect_stroke(
            rect.expand(2.0),
            CONTROL_RADIUS,
            Stroke::new(1.5, ACCENT),
            egui::StrokeKind::Outside,
        );
    }
}

/// What a screen reader says for a widget whose text also holds an icon's private code point.
pub fn spoken(response: Response, text: &str) -> Response {
    response.ctx.accesskit_node_builder(response.id, |node| {
        // A bare area that takes clicks has no role of its own.
        if node.role() == Role::Unknown && response.sense.senses_click() {
            node.set_role(Role::Button);
        }
        // A label is named by its value.
        if node.role() == Role::Label {
            node.set_value(text);
        } else {
            node.set_label(text);
        }
    });
    response
}

/// Makes a widget one of a set of tabs to a screen reader, with its name and whether it is the one shown.
pub fn spoken_tab(response: &Response, text: &str, selected: bool) {
    response.widget_info(|| WidgetInfo::labeled(Role::Tab, response.enabled(), text));
    response.ctx.accesskit_node_builder(response.id, |node| {
        // What it said before it was a tab.
        node.clear_value();
        node.set_label(text);
        node.set_selected(selected);
    });
}

pub fn state_colour(state: State) -> Color32 {
    match state {
        State::Running => GOOD,
        State::Starting | State::Stopping | State::Busy => WARN,
        State::Updating | State::Installing => LINK,
        State::Stopped => MUTED,
    }
}

/// A server's state as a small mark, told apart by its shape as well as its colour: a ring when stopped, an
/// arrow while SteamCMD works on it, a half while it changes and a full dot when running. `back` is what it is on.
pub fn state_mark(painter: &egui::Painter, centre: egui::Pos2, state: State, back: Color32) {
    const RADIUS: f32 = 5.5;
    let colour = state_colour(state);
    painter.circle_filled(centre, RADIUS + 1.5, back);
    match state_shape(state) {
        Mark::Dot => drop(painter.circle_filled(centre, RADIUS, colour)),
        Mark::Ring => drop(painter.circle_stroke(centre, RADIUS - 1.0, Stroke::new(2.0, colour))),
        Mark::Half => {
            painter.circle_stroke(centre, RADIUS - 0.75, Stroke::new(1.5, colour));
            let half = egui::Rect::from_min_max(centre - Vec2::splat(RADIUS), centre + Vec2::new(0.0, RADIUS));
            painter
                .with_clip_rect(half.intersect(painter.clip_rect()))
                .circle_filled(centre, RADIUS - 0.75, colour);
        }
        Mark::Arrow => {
            let point = |x: f32, y: f32| centre + Vec2::new(x, y) * RADIUS;
            painter.add(egui::Shape::convex_polygon(
                vec![point(-1.0, -0.7), point(1.0, -0.7), point(0.0, 1.0)],
                colour,
                Stroke::NONE,
            ));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mark {
    Dot,
    Ring,
    Half,
    Arrow,
}

fn state_shape(state: State) -> Mark {
    match state {
        State::Running => Mark::Dot,
        State::Starting | State::Stopping | State::Busy => Mark::Half,
        State::Updating | State::Installing => Mark::Arrow,
        State::Stopped => Mark::Ring,
    }
}

const MENU_WIDTH: f32 = 220.0;
const MENU_ROW: f32 = 32.0;
const MENU_TEXT_AT: f32 = 10.0;

fn menu_look(style: &mut egui::Style) {
    menu::menu_style(style);
    style.spacing.item_spacing = Vec2::new(0.0, 1.0);
}

/// Menus stay open for switches, so every action row closes the menu itself.
pub fn menu_config() -> MenuConfig {
    MenuConfig::new()
        .style(menu_look)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .submenu_gap(4.0)
}

fn styled_menu(popup: Popup<'_>) -> Popup<'_> {
    let config = menu_config();
    popup
        .style(config.style.clone())
        .close_behavior(config.close_behavior)
        .info(UiStackInfo::new(UiKind::Menu).with_tag_value(MenuConfig::MENU_CONFIG_TAG, config))
}

/// A right click menu for one widget.
pub fn context_menu(response: &Response, add: impl FnOnce(&mut Ui)) {
    styled_menu(Popup::context_menu(response)).show(add);
}

/// The same menu behind a "..." button, so it can be found, and reached without a mouse.
/// `row` tells the rows apart, as those out of view aren't drawn.
pub fn row_menu(ui: &mut Ui, row: impl std::hash::Hash + std::fmt::Debug, name: &str, add: impl FnOnce(&mut Ui)) {
    let (button, menu) = ui
        .push_id(("row-menu", row), |ui| {
            menu::MenuButton::new("•••").config(menu_config()).ui(ui, add)
        })
        .inner;
    if menu.is_some() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        button.request_focus();
    }
    button.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), format!("More for {name}")));
}

/// A right click menu for a whole area, including the buttons inside it.
pub fn area_menu(response: &Response, add: impl FnOnce(&mut Ui)) {
    let command = if response.container_secondary_clicked() {
        Some(SetOpenCommand::Bool(true))
    } else if response.container_clicked() {
        Some(SetOpenCommand::Bool(false))
    } else {
        None
    };
    styled_menu(Popup::menu(response).open_memory(command).at_pointer_fixed()).show(add);
}

pub(super) fn one_line(ui: &Ui, text: &str, size: f32, colour: Color32, width: f32) -> std::sync::Arc<egui::Galley> {
    let mut job = LayoutJob::simple_singleline(text.to_string(), FontId::proportional(size), colour);
    job.wrap = TextWrapping::truncate_at_width(width);
    ui.painter().layout_job(split_ways(job))
}

struct Row<'a> {
    text: &'a str,
    mark: Option<&'a str>,
    danger: bool,
    enabled: bool,
    open: bool,
}

/// One menu line. It lights up on hover and on keyboard focus.
fn menu_row(ui: &mut Ui, row: &Row) -> (Response, Color32) {
    let sense = if row.enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(MENU_WIDTH, MENU_ROW), sense);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, row.enabled, row.text));
    let lit = row.enabled && (response.hovered() || response.has_focus() || row.open);
    if lit {
        ui.painter()
            .rect_filled(rect, CONTROL_RADIUS, if row.danger { BAD_FILL } else { HOVER });
    }
    let colour = match (row.enabled, lit, row.danger) {
        (false, ..) => MUTED.gamma_multiply(0.55),
        (_, true, _) => Color32::WHITE,
        (_, _, true) => BAD,
        _ => TEXT,
    };
    let middle = rect.center().y;
    let mut left = MENU_TEXT_AT;
    if let Some(mark) = row.mark {
        ui.painter().text(
            egui::pos2(rect.left() + left + 8.0, middle),
            egui::Align2::CENTER_CENTER,
            mark,
            FontId::proportional(scale::LEAD),
            if lit { colour } else { MUTED },
        );
        left += 24.0;
    }
    let galley = one_line(ui, row.text, scale::BODY, colour, MENU_WIDTH - left - 30.0);
    ui.painter()
        .galley(egui::pos2(rect.left() + left, middle - galley.size().y / 2.0), galley, colour);
    (response, colour)
}

pub fn menu_item(ui: &mut Ui, text: &str) -> bool {
    menu_item_if(ui, true, text, "")
}

pub fn menu_destination(ui: &mut Ui, text: &str, mark: &str) -> bool {
    action_row(
        ui,
        &Row {
            text,
            mark: Some(mark),
            danger: false,
            enabled: true,
            open: false,
        },
        "",
    )
}

/// A row that can be greyed out, saying why when hovered.
pub fn menu_item_if(ui: &mut Ui, enabled: bool, text: &str, why_not: &str) -> bool {
    action_row(
        ui,
        &Row {
            text,
            mark: None,
            danger: false,
            enabled,
            open: false,
        },
        why_not,
    )
}

pub fn menu_danger(ui: &mut Ui, enabled: bool, text: &str, why_not: &str) -> bool {
    action_row(
        ui,
        &Row {
            text,
            mark: None,
            danger: true,
            enabled,
            open: false,
        },
        why_not,
    )
}

fn action_row(ui: &mut Ui, row: &Row, why_not: &str) -> bool {
    let (response, _) = menu_row(ui, row);
    let clicked = response.clicked();
    if !row.enabled && !why_not.is_empty() {
        response.on_hover_text(why_not);
    }
    if clicked {
        ui.close();
    }
    clicked
}

/// A switch with its tick on the right. The menu stays open so the change can be seen.
pub fn menu_toggle(ui: &mut Ui, text: &str, on: &mut bool) -> bool {
    let (response, _) = menu_row(
        ui,
        &Row {
            text,
            mark: None,
            danger: false,
            enabled: true,
            open: false,
        },
    );
    let clicked = response.clicked();
    if clicked {
        *on = !*on;
    }
    let rect = egui::Rect::from_center_size(
        egui::pos2(response.rect.right() - 18.0, response.rect.center().y),
        Vec2::splat(16.0),
    );
    let painter = ui.painter();
    if *on {
        tick_mark(painter, rect, ACCENT, ON_ACCENT);
    } else {
        painter.rect_stroke(rect, 4, Stroke::new(1.5, MUTED), egui::StrokeKind::Inside);
    }
    clicked
}

fn tick_mark(painter: &egui::Painter, rect: egui::Rect, fill: Color32, mark: Color32) {
    painter.rect_filled(rect, 4, fill);
    let points = [
        rect.left_center() + Vec2::new(4.0, 0.0),
        rect.center_bottom() + Vec2::new(-1.0, -4.5),
        rect.right_top() + Vec2::new(-3.5, 4.5),
    ];
    painter.line(points.to_vec(), Stroke::new(2.0, mark));
}

const SWITCH: Vec2 = Vec2::new(36.0, 20.0);

fn paint_switch(ui: &Ui, rect: egui::Rect, on: bool, response: &Response) {
    let slide = ui.ctx().animate_bool_responsive(response.id, on);
    let lit = response.hovered() || response.has_focus();
    let off = if lit { EDGE_HOVER } else { EDGE };
    let painter = ui.painter();
    painter.rect_filled(rect, rect.height() / 2.0, off.lerp_to_gamma(ACCENT, slide));
    let travel = rect.width() - rect.height();
    let knob = rect.left_center() + Vec2::new(rect.height() / 2.0 + travel * slide, 0.0);
    painter.circle_filled(knob, rect.height() / 2.0 - 3.0, Color32::WHITE.lerp_to_gamma(ON_ACCENT, slide));
}

/// An on or off switch with its label. Clicking the label works too.
pub fn tick(ui: &mut Ui, on: &mut bool, text: impl Into<egui::WidgetText>) -> Response {
    tick_if(ui, true, on, text)
}

/// The same, greyed out when `enabled` is false.
pub fn tick_if(ui: &mut Ui, enabled: bool, on: &mut bool, text: impl Into<egui::WidgetText>) -> Response {
    let text = text.into();
    ui.add_enabled(enabled, |ui: &mut Ui| {
        let gap = ui.spacing().icon_spacing + 2.0;
        let room = (ui.available_width() - SWITCH.x - gap).max(40.0);
        let galley = text.into_galley(ui, None, room, TextStyle::Body);
        let height = galley.size().y.max(ui.spacing().interact_size.y);
        let (rect, mut response) = ui.allocate_exact_size(Vec2::new(SWITCH.x + gap + galley.size().x, height), Sense::click());
        if response.clicked() {
            *on = !*on;
            response.mark_changed();
        }
        response.widget_info(|| WidgetInfo::selected(Role::CheckBox, ui.is_enabled(), *on, galley.text()));
        let track = egui::Rect::from_center_size(rect.left_center() + Vec2::new(SWITCH.x / 2.0, 0.0), SWITCH);
        paint_switch(ui, track, *on, &response);
        let top = rect.center().y - galley.size().y / 2.0;
        ui.painter().galley(egui::pos2(track.right() + gap, top), galley, TEXT);
        response
    })
}

/// A switch with no label, for a settings row that has its own.
pub fn switch(ui: &mut Ui, on: &mut bool, name: &str) -> Response {
    let (rect, mut response) = ui.allocate_exact_size(SWITCH, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| WidgetInfo::selected(Role::CheckBox, ui.is_enabled(), *on, name));
    paint_switch(ui, rect, *on, &response);
    response
}

/// The number in a `number` box. Whatever changes it, by typing, dragging, the arrow keys or a screen reader, is
/// held to its range, which egui leaves out for the last two. A saved value outside it stays until it is changed.
pub struct Amount<'a> {
    drag: egui::DragValue<'a>,
    limits: std::rc::Rc<std::cell::Cell<(f64, f64)>>,
    shown: f64,
    /// How far an arrow key or a screen reader's step goes, up and down.
    steps: Option<(f64, f64)>,
    formatted: bool,
    parsed: bool,
}

fn held((low, high): (f64, f64), value: f64) -> f64 {
    value.max(low).min(high)
}

pub fn amount<Num: egui::emath::Numeric>(value: &mut Num) -> Amount<'_> {
    let limits = std::rc::Rc::new(std::cell::Cell::new((f64::NEG_INFINITY, f64::INFINITY)));
    let (own, shown) = (limits.clone(), value.to_f64());
    let drag = egui::DragValue::from_get_set(move |new| {
        if let Some(new) = new.filter(|v| v.is_finite()) {
            *value = Num::from_f64(held(own.get(), new));
        }
        value.to_f64()
    });
    let drag = if Num::INTEGRAL { drag.max_decimals(0).speed(0.25) } else { drag };
    let drag = drag.clamp_existing_to_range(false);
    let amount = Amount {
        drag,
        limits,
        shown,
        steps: Num::INTEGRAL.then_some((1.0, 1.0)),
        formatted: false,
        parsed: false,
    };
    if Num::INTEGRAL {
        amount.range(Num::MIN..=Num::MAX)
    } else {
        amount
    }
}

impl<'a> Amount<'a> {
    /// Keep a partially typed threshold from releasing work before the edit is committed.
    pub fn on_commit(mut self) -> Self {
        self.drag = self.drag.update_while_editing(false);
        self
    }

    pub fn range<Num: egui::emath::Numeric>(mut self, range: std::ops::RangeInclusive<Num>) -> Self {
        self.limits.set((range.start().to_f64(), range.end().to_f64()));
        self.drag = self.drag.range(range);
        self
    }

    pub fn speed(mut self, speed: f64) -> Self {
        self.drag = self.drag.speed(speed);
        self
    }

    pub fn suffix(mut self, suffix: &'a str) -> Self {
        self.drag = self.drag.suffix(suffix);
        self
    }

    pub fn steps(mut self, up: u32, down: u32) -> Self {
        self.steps = Some((up.into(), down.into()));
        self
    }

    pub fn custom_formatter(mut self, show: impl Fn(f64, std::ops::RangeInclusive<usize>) -> String + 'a) -> Self {
        let (limits, shown) = (self.limits.clone(), self.shown);
        self.drag = self
            .drag
            .custom_formatter(move |value, decimals| show(if value == shown { value } else { held(limits.get(), value) }, decimals));
        self.formatted = true;
        self
    }

    pub fn custom_parser(mut self, read: impl Fn(&str) -> Option<f64> + 'a) -> Self {
        self.drag = self.drag.custom_parser(read);
        self.parsed = true;
        self
    }

    fn finish(mut self) -> egui::DragValue<'a> {
        if !self.formatted {
            self = self.custom_formatter(egui::emath::format_with_decimals_in_range);
        }
        if !self.parsed {
            let shown = self.shown;
            // Going in and out of the box with nothing typed is no change, so a value outside the range stays.
            self = self.custom_parser(move |text| {
                let text: String = text
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .map(|c| if c == '\u{2212}' { '-' } else { c })
                    .collect();
                text.parse::<f64>().ok().filter(|value| value.is_finite() && *value != shown)
            });
        }
        self.drag
    }
}

/// A number box. It looks like the text boxes, because a grey one reads as a button.
/// The style is put back by hand, as a scope would break the wrapping rows these sit in.
pub fn number(ui: &mut Ui, value: Amount<'_>) -> Response {
    const NARROWEST: f32 = 56.0;
    let widgets = &mut ui.visuals_mut().widgets;
    let fills = (widgets.inactive.weak_bg_fill, widgets.hovered.weak_bg_fill);
    widgets.inactive.weak_bg_fill = INPUT;
    widgets.hovered.weak_bg_fill = INPUT_HOVER;
    let width = std::mem::replace(&mut ui.spacing_mut().interact_size.x, NARROWEST);
    // A key or a screen reader steps by the drag speed, which for a whole number rounds back to no step at all.
    let id = ui.next_auto_id();
    let focused = ui.memory(|m| m.has_focus(id));
    let asked = |key, action| ui.input(|i| (focused && i.key_pressed(key)) || i.has_accesskit_action_request(id, action));
    let (up, down) = (
        asked(egui::Key::ArrowUp, egui::accesskit::Action::Increment),
        asked(egui::Key::ArrowDown, egui::accesskit::Action::Decrement),
    );
    let value = match value.steps {
        Some((step, _)) if up => value.speed(step),
        Some((_, step)) if down => value.speed(step),
        _ => value,
    };
    let response = ui.add(value.finish());
    ui.spacing_mut().interact_size.x = width;
    let widgets = &mut ui.visuals_mut().widgets;
    (widgets.inactive.weak_bg_fill, widgets.hovered.weak_bg_fill) = fills;
    response
}

/// A row that opens more choices beside it.
pub fn menu_more(ui: &mut Ui, text: &str, add: impl FnOnce(&mut Ui)) {
    let id = ui.next_auto_id();
    let open = MenuState::from_ui(ui, |state, _| state.open_item == Some(SubMenu::id_from_widget_id(id)));
    let (response, colour) = menu_row(
        ui,
        &Row {
            text,
            mark: None,
            danger: false,
            enabled: true,
            open,
        },
    );
    let arrow = egui::Rect::from_center_size(
        egui::pos2(response.rect.right() - 16.0, response.rect.center().y),
        Vec2::splat(16.0),
    );
    ui.painter().add(SubMenuButton::arrow_shape(arrow, colour));
    SubMenu::new().show(ui, &response, add);
}

/// A thin line between groups of rows.
pub fn menu_line(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(MENU_WIDTH, 9.0), Sense::hover());
    ui.painter()
        .hline(rect.x_range().shrink(8.0), rect.center().y, Stroke::new(1.0, LINE));
}

/// The name and live state at the top of a menu.
pub fn menu_header(ui: &mut Ui, title: &str, state: &str, colour: Color32) {
    let (rect, header) = ui.allocate_exact_size(Vec2::new(MENU_WIDTH, 46.0), Sense::hover());
    header.widget_info(|| WidgetInfo::labeled(Role::Label, true, format!("{title}, {state}")));
    let mut corner = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(egui::vec2(6.0, 7.0)))
            .layout(egui::Layout::right_to_left(egui::Align::Min)),
    );
    if close_button(&mut corner).clicked() {
        ui.close();
    }
    let title = one_line(ui, title, scale::LEAD, TEXT, MENU_WIDTH - 56.0);
    ui.painter().galley(rect.left_top() + Vec2::new(10.0, 4.0), title, TEXT);
    let line = rect.bottom() - 13.0;
    ui.painter().text(
        egui::pos2(rect.left() + 10.0, line),
        egui::Align2::LEFT_CENTER,
        state,
        FontId::proportional(scale::SMALL),
        colour,
    );
}

/// The frame shared by every pop-up.
pub fn modal_frame() -> Frame {
    Frame::new()
        .fill(POPUP)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(PANEL_RADIUS)
        .inner_margin(Margin::same(24))
        .shadow(lift_shadow())
}

pub struct ModalShown<R> {
    pub response: Response,
    pub backdrop_response: Response,
    pub inner: R,
    pub is_top_modal: bool,
    pub any_popup_open: bool,
}

impl<R> ModalShown<R> {
    /// Like `egui::ModalResponse::should_close`, except clicks inside the custom title bar
    /// (`title_bar_behind_pop_up`) control the window rather than dismissing the pop-up.
    pub fn should_close(&self) -> bool {
        let ctx = &self.response.ctx;
        let top = ctx.content_rect().top() + super::title_bar::TITLE_BAR;
        let in_title_bar = self.backdrop_response.clicked()
            && ctx.input(|i| {
                i.pointer.interact_pos().is_some_and(|pos| pos.y < top) || i.pointer.press_origin().is_some_and(|pos| pos.y < top)
            });
        let outside_clicked = self.backdrop_response.clicked() && !in_title_bar;
        let ui_close_called = self.response.should_close();
        let escape_clicked = || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        outside_clicked || ui_close_called || (self.is_top_modal && !self.any_popup_open && escape_clicked())
    }
}

/// A centred pop-up in the shared frame. It stays centred as it changes size: see `keep_in_place`.
pub fn modal<R>(ctx: &egui::Context, id: &str, add: impl FnOnce(&mut Ui) -> R) -> ModalShown<R> {
    let id = screen_id(id);
    let before = area_size(ctx, id);
    let shown = egui::Modal::new(id).frame(modal_frame()).show(ctx, add);
    keep_in_place(ctx, before, &shown.response);
    ModalShown {
        response: shown.response,
        backdrop_response: shown.backdrop_response,
        inner: shown.inner,
        is_top_modal: shown.is_top_modal,
        any_popup_open: shown.any_popup_open,
    }
}

/// The size an area had when it was last drawn.
pub fn area_size(ctx: &egui::Context, id: egui::Id) -> Option<Vec2> {
    egui::AreaState::load(ctx, id).and_then(|state| state.size)
}

/// egui places a centred or corner-anchored area using the size it had on its last frame, so one that
/// opens where a different one was, or grows and shrinks, is drawn out of place until something else
/// redraws the window. Given the size from before it was shown, that frame is thrown away and drawn again.
pub fn keep_in_place(ctx: &egui::Context, before: Option<Vec2>, shown: &Response) {
    if !before.is_some_and(|size| (size - shown.rect.size()).abs().max_elem() > 0.5) {
        return;
    }
    // Never on two frames in a row, so something that changes size on every frame can't draw each one twice.
    let frame = ctx.cumulative_frame_nr();
    let key = shown.id.with("discarded-at");
    if ctx.data(|data| data.get_temp::<u64>(key)).is_some_and(|at| at + 1 >= frame) {
        return;
    }
    ctx.data_mut(|data| data.insert_temp(key, frame));
    ctx.request_discard("an anchored area changed size");
}

/// Marks what a card holds, so what's drawn inside knows not to put a box of its own in it.
const CARD_TAG: &str = "card";

pub fn card(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    // Stops a development build at once, so a card inside a card never reaches a release.
    debug_assert!(!in_card(ui), "a card was drawn inside another card");
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(PANEL_RADIUS)
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let inside = egui::UiBuilder::new().ui_stack_info(UiStackInfo::new(UiKind::Frame).with_tag(CARD_TAG));
            ui.scope_builder(inside, add);
        });
    ui.add_space(2.0);
}

/// Whether this is drawn inside a card, where another framed box would be a card in a card.
pub fn in_card(ui: &Ui) -> bool {
    ui.stack().iter().any(|frame| frame.tags().contains(CARD_TAG))
}

/// The title of a pop-up.
pub fn dialog_title(ui: &mut Ui, title: impl Into<String>) {
    let title = RichText::new(title).family(semibold()).size(scale::TITLE);
    ui.label(both_ways(ui, title));
}

/// The X closes the current surface, never the application behind it.
pub fn close_button(ui: &mut Ui) -> Response {
    let padding = std::mem::replace(&mut ui.spacing_mut().button_padding.x, 4.0);
    let button = egui::Button::new(RichText::new(icon::CLOSE).size(scale::BODY)).min_size(Vec2::splat(32.0));
    let response = ui.add(button);
    ui.spacing_mut().button_padding.x = padding;
    spoken(response, "Close").on_hover_text("Close")
}

/// Reserve a full hit target on the right even when a long server name wraps.
pub fn closable_title(ui: &mut Ui, title: impl Into<String>) -> bool {
    ui.horizontal_top(|ui| {
        let width = (ui.available_width() - 32.0 - ui.spacing().item_spacing.x).max(1.0);
        ui.allocate_ui_with_layout(Vec2::new(width, 32.0), egui::Layout::top_down(egui::Align::Min), |ui| {
            ui.set_width(width);
            ui.add_space(4.0);
            let title = RichText::new(title).family(semibold()).size(scale::TITLE);
            ui.add(egui::Label::new(both_ways(ui, title)).wrap());
        });
        close_button(ui).clicked()
    })
    .inner
}

/// "1 server", "2 servers".
pub fn plural(count: usize, word: &str) -> String {
    format!("{count} {word}{}", if count == 1 { "" } else { "s" })
}

pub fn card_title(ui: &mut Ui, title: &str) {
    let title = RichText::new(title).family(semibold()).size(scale::LEAD);
    ui.label(both_ways(ui, title));
}

/// Where a text turns from reading left to right to right to left, and back.
/// shortcut: the pieces keep the order they are written in, and a long name that wraps starts with its last words.
/// Real two-way text belongs in egui.
fn one_way_pieces(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut pieces = Vec::new();
    if text.is_ascii() {
        return pieces;
    }
    let (mut start, mut turned) = (0, None);
    for (at, c) in text.char_indices() {
        let leftward = matches!(c as u32, 0x0590..=0x065F | 0x066A..=0x06EF | 0x06FA..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFE | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF);
        if leftward {
            if turned.is_none() {
                pieces.push(start..at);
                start = at;
            }
            turned = Some(at + c.len_utf8());
        } else if c.is_alphanumeric() || matches!(c, '(' | ')' | '[' | ']' | ',') {
            // Spaces and dots inside a name stay with it.
            if let Some(end) = turned.take() {
                pieces.push(start..end);
                start = end;
            }
        }
    }
    if let Some(end) = turned {
        pieces.push(start..end);
        start = end;
    }
    pieces.push(start..text.len());
    pieces.retain(|piece| !piece.is_empty());
    pieces
}

/// `LayoutJob::append` would join the pieces again, as they look the same.
fn split_ways(mut job: LayoutJob) -> LayoutJob {
    let pieces = one_way_pieces(&job.text);
    let [section] = job.sections.as_slice() else { return job };
    if pieces.len() < 2 {
        return job;
    }
    let format = section.format.clone();
    job.sections = pieces
        .into_iter()
        .map(|piece| LayoutSection {
            leading_space: 0.0,
            byte_range: ByteIndex(piece.start)..ByteIndex(piece.end),
            format: format.clone(),
        })
        .collect();
    job
}

/// Text that can hold a player's name. egui draws a whole text in the direction of its first letter, so an Arabic or
/// Hebrew name after English words came out backwards and unjoined.
pub fn both_ways(ui: &Ui, text: RichText) -> egui::WidgetText {
    if one_way_pieces(text.text()).len() < 2 {
        return text.into();
    }
    let mut job = LayoutJob::default();
    text.append_to(&mut job, ui.style(), egui::FontSelection::Default, ui.text_valign());
    split_ways(job).into()
}

/// A titled card with a line of plain help under the title.
pub fn section(ui: &mut Ui, title: &str, help: &str, add: impl FnOnce(&mut Ui)) {
    #[cfg(test)]
    crate::hang::drawing::row();
    card(ui, |ui| {
        card_title(ui, title);
        if !help.is_empty() {
            ui.label(RichText::new(help).color(MUTED));
        }
        ui.add_space(4.0);
        add(ui);
    });
}

pub fn page_title(ui: &mut Ui, title: &str, help: &str) {
    ui.label(RichText::new(title).heading().strong());
    if !help.is_empty() {
        ui.label(RichText::new(help).color(MUTED));
    }
    ui.add_space(6.0);
}

/// Every button in the app is this tall, and so are the boxes beside them. Rows of buttons that
/// belong together go through `button_row`, and there are no smaller buttons: tests enforce both.
pub const BUTTON_HEIGHT: f32 = 32.0;

#[derive(Clone, Copy)]
pub enum Look {
    Primary,
    Plain,
    Danger,
}

pub fn styled(text: &str, look: Look) -> egui::Button<'_> {
    styled_with_image(text, look, None)
}

pub(super) fn styled_with_image<'a>(text: &'a str, look: Look, image: Option<egui::Image<'a>>) -> egui::Button<'a> {
    let (label, tint) = match look {
        Look::Primary => (RichText::new(text).color(ON_ACCENT).strong(), ON_ACCENT),
        Look::Plain => (RichText::new(text), TEXT),
        Look::Danger => (RichText::new(text).color(BAD), BAD),
    };
    let button = match image {
        Some(image) => egui::Button::image_and_text(image.tint(tint), label),
        None => egui::Button::new(label),
    };
    let button = match look {
        Look::Primary => button.fill(ACCENT).stroke(Stroke::NONE),
        Look::Plain => button,
        Look::Danger => button
            .stroke(Stroke::new(1.0, BAD.linear_multiply(0.55)))
            .fill(BAD.linear_multiply(0.1)),
    };
    button.wrap_mode(egui::TextWrapMode::Extend)
}

/// Buttons that share the full width equally, so a group lines up instead of wrapping raggedly.
pub fn button_row(ui: &mut Ui, buttons: &[(&str, Look)]) -> Vec<Response> {
    const GAP: f32 = 6.0;
    let count = buttons.len().max(1) as f32;
    let width = ((ui.available_width() - GAP * (count - 1.0)) / count).floor().max(1.0);
    // Lined up by their tops, as centring on the row can leave one half a pixel lower.
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), BUTTON_HEIGHT),
        egui::Layout::left_to_right(egui::Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            // The width is already decided, so normal padding would only push the text past it.
            ui.spacing_mut().button_padding.x = 4.0;
            buttons
                .iter()
                .map(|(text, look)| ui.add_sized([width, BUTTON_HEIGHT], styled(text, *look)))
                .collect()
        },
    )
    .inner
}

/// A button with an icon before its text.
pub fn icon_button(ui: &mut Ui, mark: &str, text: &str, look: Look) -> Response {
    icon_button_if(ui, true, mark, text, look)
}

/// The same, greyed out when `enabled` is false.
pub fn icon_button_if(ui: &mut Ui, enabled: bool, mark: &str, text: &str, look: Look) -> Response {
    let response = ui.add_enabled(enabled, styled(&format!("{mark}  {text}"), look));
    spoken(response, text)
}

/// How long a Remove button waits for its second click.
const REMOVE_WAIT: f64 = 4.0;
/// A second click sooner than this is one double click, not a decision.
const REMOVE_SLIP: f64 = 0.3;
/// The armed button names what the second click does, rather than a bare "Confirm".
const REMOVE_AGAIN: &str = "Remove it";

/// A Remove button that asks for a second click, so one slip can't lose a row. `row` says whose it is.
pub fn remove_button(ui: &mut Ui, row: impl std::hash::Hash + std::fmt::Debug) -> bool {
    second_click(ui, ("remove", row), "Remove", REMOVE_AGAIN)
}

/// A button that asks for a second click before it throws something away. The armed button names
/// what that click does, and nothing happens if it's left alone.
pub fn second_click(ui: &mut Ui, key: impl std::hash::Hash + std::fmt::Debug, text: &str, again: &str) -> bool {
    twice(ui, key, again, |ui| ui.button(text).clicked())
}

/// The same for a pop-up's main button: red from the start, and greyed with `why` until `enabled`. `key` names
/// what it acts on, so choosing something else takes back the first click.
pub fn danger_twice(ui: &mut Ui, key: impl std::hash::Hash + std::fmt::Debug, enabled: bool, text: &str, again: &str, why: &str) -> bool {
    if !enabled {
        danger_if(ui, false, text).on_disabled_hover_text(why);
        return false;
    }
    twice(ui, key, again, |ui| danger(ui, text).clicked())
}

pub fn twice(ui: &mut Ui, key: impl std::hash::Hash + std::fmt::Debug, again: &str, first: impl FnOnce(&mut Ui) -> bool) -> bool {
    // Only one question can be pending. It expires when its button leaves the
    // screen, so reopening a dialog cannot inherit the previous confirmation.
    let pending = egui::Id::unique("pending-second-click");
    let id = screen_id(ui.make_persistent_id(key));
    let frame = ui.ctx().cumulative_frame_nr();
    let now = ui.input(|i| i.time);
    let waited = ui.data_mut(|d| {
        let (button, armed, seen) = d.get_temp::<(egui::Id, f64, u64)>(pending)?;
        if button != id || seen + 1 < frame || now - armed >= REMOVE_WAIT {
            return None;
        }
        d.insert_temp(pending, (id, armed, frame));
        Some(now - armed)
    });
    let Some(waited) = waited else {
        if first(ui) {
            ui.data_mut(|d| d.insert_temp(pending, (id, now, frame)));
        }
        return false;
    };
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_secs_f64(REMOVE_WAIT - waited));
    let confirmed = danger(ui, again)
        .on_hover_text("Click again to go ahead, or wait and nothing changes")
        .clicked()
        && waited >= REMOVE_SLIP;
    if confirmed {
        ui.data_mut(|d| d.remove::<(egui::Id, f64, u64)>(pending));
    }
    confirmed
}

pub fn primary(ui: &mut Ui, text: &str) -> Response {
    ui.add(styled(text, Look::Primary))
}

pub fn danger(ui: &mut Ui, text: &str) -> Response {
    danger_if(ui, true, text)
}

/// A red outlined button that can be greyed out. Its text always stays on one line.
pub fn danger_if(ui: &mut Ui, enabled: bool, text: &str) -> Response {
    ui.add_enabled(enabled, styled(text, Look::Danger))
}

/// One of several choices, drawn as a box holding a title and a line on what it covers. The chosen
/// box is filled with the accent; a greyed one says why on hover.
pub fn choice_tile(ui: &mut Ui, selected: bool, enabled: bool, title: &str, detail: &str, width: f32) -> Response {
    let edge = if selected { ACCENT } else { LINE };
    let fill = if selected {
        ACCENT.linear_multiply(0.12)
    } else {
        Color32::TRANSPARENT
    };
    // Laid out top down whatever the row is, so the title sits above its line and every box is the same width.
    let shown = ui.allocate_ui_with_layout(Vec2::new(width, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
        Frame::new()
            .fill(fill)
            .stroke(Stroke::new(1.0, edge))
            .corner_radius(CONTROL_RADIUS)
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                // The margin and the edge sit outside the width asked for.
                ui.set_width((width - 26.0).max(1.0));
                ui.spacing_mut().item_spacing.y = 2.0;
                // Dragging over the text must not start a text selection, which would swallow the click.
                ui.style_mut().interaction.selectable_labels = false;
                ui.label(RichText::new(title).family(semibold()).color(if enabled { TEXT } else { MUTED }));
                ui.label(RichText::new(detail).size(scale::SMALL).color(MUTED));
            })
    });
    let rect = shown.inner.response.rect;
    let response = ui.interact(
        rect,
        ui.make_persistent_id(("choice", title)),
        if enabled { Sense::click() } else { Sense::hover() },
    );
    if enabled && !selected && response.hovered() {
        ui.painter()
            .rect_stroke(rect, CONTROL_RADIUS, Stroke::new(1.0, MUTED), egui::StrokeKind::Inside);
    }
    if enabled {
        response.clone().on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    response.widget_info(|| WidgetInfo::selected(Role::RadioButton, enabled, selected, title));
    response
}

/// Coloured status label. It's painted rather than laid out, so the text stays centred on whatever
/// sits beside it.
pub fn pill(ui: &mut Ui, text: &str, colour: Color32) {
    named_pill(ui, text, text, colour);
}

/// Keep decorative glyphs out of the status announced by a screen reader.
pub fn named_pill(ui: &mut Ui, text: &str, name: &str, colour: Color32) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::proportional(scale::SMALL), colour);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(galley.size().x + 16.0, 22.0), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, name));
    let painter = ui.painter();
    painter.rect(
        rect,
        CHIP_RADIUS,
        colour.linear_multiply(0.08),
        Stroke::new(1.0, colour.linear_multiply(0.45)),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        egui::pos2(rect.left() + 8.0, rect.center().y - galley.size().y / 2.0),
        galley,
        colour,
    );
}

/// A banner across the page. Returns true when its button was pressed. Inside a card it loses its
/// box and keeps a coloured rule on its left, as a box there would be a card inside a card.
pub fn banner(ui: &mut Ui, colour: Color32, text: &str, action: Option<&str>) -> bool {
    let mut pressed = false;
    let nested = in_card(ui);
    let frame = if nested {
        Frame::new().inner_margin(Margin {
            left: 12,
            right: 0,
            top: 2,
            bottom: 2,
        })
    } else {
        Frame::new()
            .fill(colour.linear_multiply(0.1))
            .stroke(Stroke::new(1.0, colour.linear_multiply(0.35)))
            .corner_radius(CONTROL_RADIUS)
            .inner_margin(Margin::symmetric(14, 10))
    };
    let shown = frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            // Room is kept for the button, so a long message wraps instead of pushing it away.
            let room = if action.is_some() { 150.0 } else { 0.0 };
            let width = (ui.available_width() - room).max(120.0);
            let mark = if colour == BAD {
                icon::ERROR
            } else if colour == WARN {
                icon::WARNING
            } else {
                icon::INFO
            };
            // Measured first, so the mark keeps a column of its own beside the first line.
            let font = FontId::proportional(scale::BODY);
            let lead = scale::BODY + ui.spacing().item_spacing.x;
            let message = wrapped(ui, text, font.clone(), colour, width - lead);
            let height = message.size().y.max(ui.spacing().interact_size.y);
            let (rect, _) = ui.allocate_exact_size(Vec2::new(lead + message.size().x, height), Sense::hover());
            let top = rect.center().y - message.size().y / 2.0;
            let line = ui.text_style_height(&TextStyle::Body);
            // Keep the message selectable without exposing a glyph in its text runs.
            ui.painter().text(
                egui::pos2(rect.left() + scale::BODY / 2.0, top + line / 2.0),
                egui::Align2::CENTER_CENTER,
                mark,
                font,
                colour,
            );
            let area = egui::Rect::from_min_size(egui::pos2(rect.left() + lead, top), message.size());
            ui.new_child(egui::UiBuilder::new().max_rect(area)).label(message);
            if let Some(label) = action {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    pressed = ui.button(label).clicked();
                });
            }
        });
    });
    if nested {
        let rect = shown.response.rect;
        ui.painter().vline(rect.left() + 1.0, rect.y_range(), Stroke::new(2.0, colour));
    }
    pressed
}

/// Decorate the whole tab strip only when all the labels still fit on one line. True when a tab was chosen, also the
/// one already shown.
pub fn marked_tabs<const N: usize>(ui: &mut Ui, current: &mut usize, names: &[&str; N], marks: &[&str; N]) -> bool {
    named_tabs(ui, current, names, marks, names)
}

/// The same, with fuller names for a screen reader.
pub fn named_tabs<const N: usize>(ui: &mut Ui, current: &mut usize, names: &[&str; N], marks: &[&str; N], spoken: &[&str; N]) -> bool {
    let mut chosen = false;
    let row = ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(2.0, 4.0);
        let font = FontId::new(scale::BODY, semibold());
        let mark_width = 22.0;
        let labels = names
            .iter()
            .map(|name| ui.painter().layout_no_wrap((*name).to_owned(), font.clone(), TEXT))
            .collect::<Vec<_>>();
        let label_width: f32 = labels.iter().map(|label| label.size().x.ceil()).sum();
        let gaps = N.saturating_sub(1) as f32 * ui.spacing().item_spacing.x;
        let room_per_tab = ((ui.available_width() - gaps - label_width) / N.max(1) as f32).floor();
        let show_marks = room_per_tab >= 16.0 + mark_width;
        // Font metrics vary by platform. Keep the full label and the 32-point target
        // height, reducing side padding to two points before wrapping whole tabs.
        let padding = room_per_tab.clamp(4.0, 16.0);
        let extra = if show_marks { mark_width } else { 0.0 };
        let selected_tab = *current;
        for (i, galley) in labels.into_iter().enumerate() {
            let selected = selected_tab == i;
            // A whole tab wraps as one target, even when the title contains spaces.
            let (rect, response) = ui.allocate_exact_size(Vec2::new(galley.size().x + padding + extra, 32.0), Sense::click());
            spoken_tab(&response, spoken[i], selected);
            let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
            let highlighted = response.hovered() || response.has_focus();
            if selected {
                ui.painter().rect_filled(rect, 5.0, ACCENT_SOFT);
                ui.painter()
                    .hline(rect.shrink(4.0).x_range(), rect.bottom() - 1.0, Stroke::new(2.0, ACCENT));
            } else if highlighted {
                ui.painter().rect_filled(rect, 5.0, HOVER);
            }
            let colour = if selected {
                ACCENT
            } else if highlighted {
                TEXT
            } else {
                MUTED
            };
            if show_marks {
                ui.painter().text(
                    rect.left_center() + egui::vec2(15.0, 0.0),
                    egui::Align2::CENTER_CENTER,
                    marks[i],
                    FontId::proportional(scale::BODY),
                    colour,
                );
            }
            ui.painter().galley_with_override_text_color(
                rect.center() + egui::vec2(extra * 0.5, 0.0) - galley.size() * 0.5,
                galley,
                colour,
            );
            if response.clicked() {
                *current = i;
                chosen = true;
            }
        }
    });
    ui.painter()
        .hline(ui.max_rect().x_range(), row.response.rect.bottom() + 6.0, Stroke::new(1.0, LINE));
    ui.add_space(8.0);
    chosen
}

/// A toggle shown as a pill you click, used for days and platforms.
pub fn chip(ui: &mut Ui, on: bool, text: &str) -> bool {
    named_chip(ui, on, text, text)
}

/// Consistent in-page section jump navigation: a muted "Jump to" label followed by bordered jump chips.
pub fn jump_bar(ui: &mut Ui, labels: &[&str]) -> Option<usize> {
    let mut picked = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("Jump to").color(MUTED));
        for (i, label) in labels.iter().enumerate() {
            if chip(ui, false, label) {
                picked = Some(i);
            }
        }
    });
    picked
}

/// A subtle bordered row for grouping a multi-field entry inside a card, so wrapped actions stay attached to it.
pub fn entry_row(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(MAIN)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CONTROL_RADIUS)
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

/// A chip whose accessible name describes its action without the painted marks.
pub fn named_chip(ui: &mut Ui, on: bool, text: &str, name: &str) -> bool {
    let (fill, colour, edge) = if on {
        (ACCENT_SOFT, TEXT, ACCENT)
    } else {
        (Color32::TRANSPARENT, MUTED, EDGE)
    };
    let width = if on { 2.0 } else { 1.0 };
    let response = ui.add(
        egui::Button::new(RichText::new(text).color(colour))
            .fill(fill)
            .stroke(Stroke::new(width, edge))
            .corner_radius(CHIP_RADIUS),
    );
    response.widget_info(|| WidgetInfo::selected(Role::Button, ui.is_enabled(), on, name));
    response.clicked()
}

/// Monday-to-Sunday chips over a day mask. Returns true when one changed.
pub fn day_picker(ui: &mut Ui, mask: &mut u8) -> bool {
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.spacing_mut().button_padding.x = 10.0;
        for (bit, day) in DAYS.iter().enumerate() {
            if chip(ui, *mask & (1 << bit) != 0, day) {
                *mask ^= 1 << bit;
                changed = true;
            }
        }
    });
    changed
}

/// Hour and minute steppers over an `HH:MM` string. Returns true when changed.
pub fn time_picker(ui: &mut Ui, text: &mut String) -> bool {
    let (hour, minute) = text.split_once(':').unwrap_or(("0", "0"));
    let (mut hour, mut minute): (u32, u32) = (hour.trim().parse().unwrap_or(0).min(23), minute.trim().parse().unwrap_or(0).min(59));
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let two = |n: f64, _: std::ops::RangeInclusive<usize>| format!("{:02}", n as u32);
        changed |= spoken(number(ui, amount(&mut hour).range(0..=23).custom_formatter(two)), "Hour")
            .on_hover_text("Hour (00–23)")
            .changed();
        ui.label(":");
        changed |= spoken(number(ui, amount(&mut minute).range(0..=59).custom_formatter(two)), "Minute")
            .on_hover_text("Minute (00–59)")
            .changed();
    });
    if changed {
        *text = format!("{:02}:{:02}", hour.min(23), minute.min(59));
    }
    changed
}

/// A moment, written the same way on every page.
pub fn when_text(at: Option<chrono::DateTime<chrono::Local>>) -> String {
    at.map_or_else(|| "Unknown time".to_string(), |at| moment_text(at.naive_local()))
}

/// The same for a moment kept without its time zone.
pub fn moment_text(at: chrono::NaiveDateTime) -> String {
    at.format("%a %-d %b %Y, %H:%M").to_string()
}

/// A day, written as `when_text` writes it.
pub fn date_text(date: chrono::NaiveDate) -> String {
    date.format("%a %-d %b %Y").to_string()
}

/// A label on the left, the control on the right, and optional help on hover.
pub fn field(ui: &mut Ui, label: &str, help: &str, add: impl FnOnce(&mut Ui)) {
    #[cfg(test)]
    crate::hang::drawing::row();
    if help.is_empty() {
        ui.label(label);
    } else {
        // The mark shows there's help to find, which hover alone doesn't.
        let shown = spoken(
            ui.add(egui::Label::new(format!("{label}  {}", icon::HELP)).selectable(false)),
            label,
        );
        shown.on_hover_text(help).on_hover_cursor(egui::CursorIcon::Help);
    }
    add(ui);
    ui.end_row();
}

/// Escape pressed for this page or window. A pop-up over it takes the key first.
pub fn escaped(ctx: &egui::Context) -> bool {
    let alone = ctx.memory(|memory| memory.top_modal_layer().is_none());
    alone && !egui::Popup::is_any_open(ctx) && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
}

/// The least room text keeps beside its controls. With less, the controls go underneath.
const ROW_TEXT: f32 = 170.0;

/// Text on the left and controls on the right, both centred on the row, or stacked when it's too narrow.
/// `controls` is how wide they are, `mark` the room before the text, and `lines` the text with the gap over each.
fn text_and_controls<R>(
    ui: &mut Ui,
    mark: f32,
    controls: f32,
    lines: impl FnOnce(&Ui, f32) -> Vec<std::sync::Arc<egui::Galley>>,
    spoken_title: bool,
    pad: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> (egui::Rect, egui::InnerResponse<R>) {
    #[cfg(test)]
    crate::hang::drawing::row();
    const GAP: f32 = 3.0;
    let whole = ui.available_width();
    let beside = whole - mark - controls - 16.0;
    let stacked = beside < ROW_TEXT;
    let room = if stacked { whole - mark } else { beside };
    let lines = lines(ui, room.max(40.0));
    let text = lines.iter().map(|line| line.size().y).sum::<f32>() + GAP * lines.len().saturating_sub(1) as f32;
    let first = text.max(mark.min(40.0)).max(BUTTON_HEIGHT);
    let height = pad * 2.0 + first + if stacked { BUTTON_HEIGHT + 8.0 } else { 0.0 };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(whole, height), Sense::hover());
    let top = rect.top() + pad;
    let area = egui::Rect::from_min_size(
        egui::pos2(rect.left() + mark, top + (first - text) / 2.0),
        Vec2::new(room.max(40.0), text),
    );
    let mut inside = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(area)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    inside.spacing_mut().item_spacing.y = GAP;
    inside.style_mut().interaction.selectable_labels = false;
    for (i, line) in lines.into_iter().enumerate() {
        if i == 0 && !spoken_title {
            // The control beside it says this name already.
            let (at, _) = inside.allocate_exact_size(line.size(), Sense::hover());
            inside.painter().galley(at.min, line, TEXT);
        } else {
            inside.label(line);
        }
    }
    let side = if stacked {
        egui::Rect::from_min_size(egui::pos2(rect.left(), top + first + 8.0), Vec2::new(whole, BUTTON_HEIGHT))
    } else {
        egui::Rect::from_min_size(egui::pos2(rect.right() - controls, top), Vec2::new(controls, first))
    };
    let layout = egui::Layout::right_to_left(egui::Align::Center);
    let mut right = ui.new_child(egui::UiBuilder::new().max_rect(side).layout(layout));
    let inner = add(&mut right);
    let text = egui::Rect::from_min_size(area.min, Vec2::new(area.width(), text));
    (
        egui::Rect::from_min_size(rect.min + egui::vec2(0.0, pad), Vec2::new(40.0, first)),
        egui::InnerResponse::new(inner, ui.interact(text, right.scope_id().with("text"), Sense::hover())),
    )
}

fn wrapped(ui: &Ui, text: &str, font: FontId, colour: Color32, room: f32) -> std::sync::Arc<egui::Galley> {
    ui.painter()
        .layout_job(split_ways(LayoutJob::simple(text.to_owned(), font, colour, room)))
}

fn row_lines(ui: &Ui, title: &str, notes: &[(Color32, &str)], room: f32) -> Vec<std::sync::Arc<egui::Galley>> {
    let small = FontId::proportional(scale::SMALL);
    std::iter::once(wrapped(ui, title, FontId::proportional(scale::BODY), TEXT, room))
        .chain(notes.iter().map(|(colour, note)| wrapped(ui, note, small.clone(), *colour, room)))
        .collect()
}

/// One row of a settings card: what it is and what that means on the left, its control on the right.
pub fn option_row<R>(ui: &mut Ui, title: &str, notes: &[(Color32, &str)], controls: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    text_and_controls(ui, 0.0, controls, |ui, room| row_lines(ui, title, notes, room), true, 6.0, add)
        .1
        .inner
}

/// The same with an on or off switch. Clicking the text works too.
pub fn option_switch(ui: &mut Ui, enabled: bool, on: &mut bool, title: &str, notes: &[(Color32, &str)]) -> Response {
    let (_, shown) = text_and_controls(
        ui,
        0.0,
        SWITCH.x,
        |ui, room| row_lines(ui, title, notes, room),
        false,
        6.0,
        |ui| ui.add_enabled_ui(enabled, |ui| switch(ui, on, title)).inner,
    );
    let mut response = shown.inner;
    // Not focusable, so the keyboard stops once at each row.
    let text = ui.interact(shown.response.rect, response.id.with("text"), Sense::CLICK);
    if enabled && text.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response
}

/// The top of a card about one thing: its badge, name, status and a line on it, with its controls on the right.
/// Returns where the text is, for a caller that opens something from it.
pub fn item_head(
    ui: &mut Ui,
    badge: impl FnOnce(&egui::Painter, egui::Rect),
    title: &str,
    status: Option<(&str, Color32)>,
    notes: &[(Color32, &str)],
    controls: f32,
    add: impl FnOnce(&mut Ui),
) -> egui::Rect {
    const BADGE: f32 = 40.0;
    let lead = FontId::new(scale::LEAD, semibold());
    let mut title_size = Vec2::ZERO;
    let (mark, shown) = text_and_controls(
        ui,
        BADGE + 12.0,
        controls,
        |ui, room| {
            let small = FontId::proportional(scale::SMALL);
            let beside = status.map_or(0.0, |(text, colour)| wrapped(ui, text, small.clone(), colour, room).size().x + 26.0);
            let mut lines = vec![wrapped(ui, title, lead, TEXT, (room - beside).max(60.0))];
            title_size = lines[0].size();
            lines.extend(notes.iter().map(|(colour, note)| wrapped(ui, note, small.clone(), *colour, room)));
            lines
        },
        true,
        0.0,
        add,
    );
    let mark = egui::Rect::from_center_size(mark.center(), Vec2::splat(BADGE));
    badge(ui.painter(), mark);
    let text = shown.response.rect;
    if let Some((status, colour)) = status {
        let at = egui::Rect::from_min_size(
            egui::pos2(text.left() + title_size.x + 10.0, text.top() + title_size.y / 2.0 - 11.0),
            Vec2::new((text.right() - text.left() - title_size.x).max(1.0), 22.0),
        );
        pill(&mut ui.new_child(egui::UiBuilder::new().max_rect(at)), status, colour);
    }
    egui::Rect::from_min_max(mark.min, text.max.max(mark.max))
}

/// An icon on a soft accent square, the size and shape of a name badge.
pub fn paint_mark(painter: &egui::Painter, rect: egui::Rect, mark: &str, bright: bool) {
    painter.rect_filled(rect, rect.width() * 0.18, if bright { ACCENT_SOFT } else { HOVER });
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        mark,
        FontId::proportional(rect.width() * 0.45),
        if bright { ACCENT } else { MUTED },
    );
}

pub fn form(ui: &mut Ui, id: &str, add: impl FnOnce(&mut Ui)) {
    egui::Grid::new(id)
        .num_columns(2)
        .spacing([24.0, 10.0])
        .min_col_width(170.0)
        .show(ui, add);
}

/// A decorative prefix inside the field keeps the row width, editable value and accessible hint unchanged.
pub fn search_field(text: &mut String) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text).prefix(RichText::new(icon::SEARCH).color(MUTED))
}

/// A text box wide enough for paths and links.
pub fn wide_text(ui: &mut Ui, text: &mut String) -> Response {
    ui.add(egui::TextEdit::singleline(text).desired_width(ui.available_width().min(420.0)))
}

/// Set when Windows draws the window in software (no graphics card, as on many servers): each
/// frame then costs the CPU a lot, so nothing animates and nothing redraws faster than SOFTWARE_STEP.
static SOFTWARE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const SOFTWARE_STEP: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(test)]
thread_local! {
    static PRETEND_SOFTWARE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// For a test on this thread: act as if drawing in software (or not), without racing other tests.
#[cfg(test)]
pub(crate) fn pretend_software(on: Option<bool>) {
    PRETEND_SOFTWARE.with(|pretend| pretend.set(on));
}

pub fn set_software(on: bool) {
    SOFTWARE.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn software() -> bool {
    #[cfg(test)]
    if let Some(on) = PRETEND_SOFTWARE.with(std::cell::Cell::get) {
        return on;
    }
    SOFTWARE.load(std::sync::atomic::Ordering::Relaxed)
}

/// `wait`, or SOFTWARE_STEP when drawing in software: the gap before a timed redraw.
pub fn no_faster(wait: std::time::Duration) -> std::time::Duration {
    if software() {
        wait.max(SOFTWARE_STEP)
    } else {
        wait
    }
}

/// How often something busy moves. egui's own spinner and animated bar repaint every frame.
const BUSY_STEP: std::time::Duration = std::time::Duration::from_millis(66);

/// A spinner that turns about fifteen times a second instead of at the screen's refresh rate.
pub fn busy(ui: &mut Ui) -> Response {
    let side = ui.spacing().interact_size.y;
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(side), Sense::hover());
    if ui.is_rect_visible(rect) {
        let time = ui.input(|i| i.time);
        let start = (time * 4.0) as f32;
        let radius = side / 2.0 - 2.0;
        let points: Vec<egui::Pos2> = (0..=16)
            .map(|step| {
                let angle = start + step as f32 / 16.0 * std::f32::consts::TAU * 0.75;
                rect.center() + radius * Vec2::new(angle.cos(), angle.sin())
            })
            .collect();
        ui.painter().add(egui::Shape::line(points, Stroke::new(2.0, LINK)));
        ui.ctx().request_repaint_after(no_faster(BUSY_STEP));
    }
    response
}

pub(super) fn busy_line(ui: &mut Ui, text: impl Into<egui::WidgetText>) {
    ui.horizontal(|ui| {
        busy(ui);
        ui.label(text);
    });
}

/// A bar with no known end, for work that can't say how far along it is.
pub fn busy_bar(ui: &mut Ui) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 8.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let rounding = CornerRadius::same(4);
        ui.painter().rect_filled(rect, rounding, INPUT);
        let time = ui.input(|i| i.time);
        let segment = rect.width() * 0.3;
        let travel = rect.width() + segment;
        let left = rect.left() - segment + ((time * 0.5).fract() as f32) * travel;
        let part = egui::Rect::from_min_max(
            egui::pos2(left.max(rect.left()), rect.top()),
            egui::pos2((left + segment).min(rect.right()), rect.bottom()),
        );
        if part.width() > 0.0 {
            ui.painter().rect_filled(part, rounding, LINK);
        }
        ui.ctx().request_repaint_after(no_faster(BUSY_STEP));
    }
    response
}

/// Adds the full text as hover text when `response` shows it cut short, so a long name is never lost.
pub fn cut_hover(ui: &Ui, response: Response, full: &str, font: FontId) -> Response {
    // Only measured while the pointer is over it, so nothing is laid out for idle labels.
    if response.hovered() && ui.painter().layout_no_wrap(full.to_string(), font, TEXT).size().x > response.rect.width() + 0.5 {
        response.on_hover_text(full)
    } else {
        response
    }
}

// Which round of Show states is current. A box's Show state is kept by where the box is, so a row that
// goes would hand its state to the next one; `hide_passwords` starts a new round and every box hides again.
// Kept for the window's thread (all drawing is on it), so one window's rows never move another's, tests included.
thread_local! {
    static SHOWN_ROUND: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Hides every password box again, as when a row of a list is removed.
pub fn hide_passwords() {
    SHOWN_ROUND.with(|round| round.set(round.get() + 1));
}

/// A hidden text box with a Show button, so a password can be read and passed on.
pub fn password(ui: &mut Ui, text: &mut String, name: &str) -> Response {
    password_box(ui, text, 0.0, "", name)
}

/// The same, with a hint shown while it is empty and a name a screen reader says. The hint is only a
/// placeholder: egui doesn't pass it on as the box's name.
pub fn password_hinted(ui: &mut Ui, text: &mut String, hint: &str, name: &str) -> Response {
    password_box(ui, text, 0.0, hint, name)
}

/// The same, with `beside` points kept free for another button after it.
pub fn password_beside(ui: &mut Ui, text: &mut String, beside: f32, name: &str) -> Response {
    password_box(ui, text, beside, "", name)
}

/// The same, for a password that can be seen but not changed right now.
pub fn password_view(ui: &mut Ui, text: &str, name: &str) {
    let mut view = text;
    password_box(ui, &mut view, 0.0, "", name);
}

fn password_box(ui: &mut Ui, text: &mut dyn egui::TextBuffer, beside: f32, hint: &str, name: &str) -> Response {
    // The Show button and the gaps come off what's free, so the row fits a narrow window.
    const SHOW: f32 = 70.0;
    ui.horizontal(|ui| {
        let round = SHOWN_ROUND.with(std::cell::Cell::get);
        let id = ui.next_auto_id().with(("show-password", round));
        // A reveal lasts only while this field stays on the focused page.
        let frame = ui.ctx().cumulative_frame_nr();
        let focused = ui.input(|i| i.focused);
        let last = ui.data(|d| d.get_temp::<u64>(id));
        let shown = focused && last.is_some_and(|at| frame.saturating_sub(at) <= 1);
        let width = (ui.available_width() - SHOW - beside).clamp(100.0, 220.0);
        let response = ui.add(
            egui::TextEdit::singleline(text)
                .password(!shown)
                .hint_text(hint)
                .desired_width(width),
        );
        if !name.is_empty() {
            ui.ctx().accesskit_node_builder(response.id, |node| node.set_label(name));
        }
        let action = if shown { "Hide" } else { "Show" };
        let mut toggle = ui.button(action);
        if !name.is_empty() {
            toggle = spoken(toggle, &format!("{action} {name}"));
        }
        if focused && (shown != toggle.clicked()) {
            ui.data_mut(|d| d.insert_temp(id, frame));
        } else if last.is_some() {
            ui.data_mut(|d| d.remove::<u64>(id));
        }
        response
    })
    .inner
}

/// A label over a value, for wrapping rows, with a line between neighbours in the gap the row
/// leaves. Measuring first matters: a plain group in a wrapping row gets squeezed instead of wrapping.
pub fn fact_tile(ui: &mut Ui, label: &str, value: &str) {
    const NARROWEST: f32 = 72.0;
    let figure = value_font(value, scale::LEAD);
    let top = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(scale::SMALL), MUTED);
    let bottom = ui.painter().layout_no_wrap(value.to_string(), figure, TEXT);
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(
            top.size().x.max(bottom.size().x).max(NARROWEST) + 2.0,
            top.size().y + bottom.size().y + 2.0,
        ),
        Sense::hover(),
    );
    if rect.left() > ui.max_rect().left() + 1.0 {
        ui.painter().vline(
            rect.left() - ui.spacing().item_spacing.x / 2.0,
            rect.y_range(),
            Stroke::new(1.0, LINE),
        );
    }
    // A child, as a scope would take its own space from the row on top of the tile's.
    let mut inside = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    inside.spacing_mut().item_spacing.y = 2.0;
    inside.label(top);
    inside.label(bottom);
}

/// Whether a value is a figure, such as "0 / 32", "97.5" or "1.2 GB", rather than words such as a map's name.
pub fn is_figure(value: &str) -> bool {
    value.chars().any(|c| c.is_ascii_digit())
        && value
            .split_whitespace()
            .all(|word| word.chars().filter(|c| c.is_alphabetic()).count() <= 3)
}

/// Figures line up in the fixed-width face; words read better in the normal one.
fn value_font(value: &str, size: f32) -> FontId {
    if is_figure(value) {
        FontId::monospace(size)
    } else {
        FontId::new(size, semibold())
    }
}

/// One panel of headline figures, each a value over its label, with lines between them.
pub fn stat_strip(ui: &mut Ui, figures: &[(String, String)]) {
    if figures.is_empty() {
        return;
    }
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(PANEL_RADIUS)
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let gap = 24.0;
            ui.spacing_mut().item_spacing.x = gap;
            ui.columns(figures.len(), |columns| {
                for (i, (ui, (value, label))) in columns.iter_mut().zip(figures).enumerate() {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let font = value_font(value, scale::TITLE);
                    let shown = ui.add(egui::Label::new(RichText::new(value).font(font.clone())).truncate());
                    cut_hover(ui, shown, value, font);
                    let shown = ui.add(egui::Label::new(RichText::new(label).size(scale::SMALL).color(MUTED)).truncate());
                    cut_hover(ui, shown, label, FontId::proportional(scale::SMALL));
                    if i > 0 {
                        let area = ui.min_rect();
                        ui.painter().vline(area.left() - gap / 2.0, area.y_range(), Stroke::new(1.0, LINE));
                    }
                }
            });
        });
    ui.add_space(2.0);
}

/// The colour a server's name gives its badge.
pub fn badge_colour(name: &str) -> Color32 {
    // FNV-1a. Its top bits are the well mixed ones.
    let hash = name
        .bytes()
        .fold(0x811c_9dc5_u32, |hash, byte| (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193));
    BADGES[(hash >> 29) as usize]
}

/// A rounded square with a server's initials.
pub fn paint_badge(painter: &egui::Painter, rect: egui::Rect, name: &str, bright: bool) {
    let colour = badge_colour(name);
    painter.rect_filled(rect, rect.width() * 0.18, colour.linear_multiply(if bright { 0.3 } else { 0.16 }));
    // Never under the scale's smallest, however small the badge.
    let size = (rect.width() * 0.36).max(scale::SMALL);
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        initials(name),
        FontId::new(size, semibold()),
        colour,
    );
}

/// A folder box. `browse` is set when Browse is pressed: the picker then opens from `pick_folder`
/// after the settings lock is released, because it blocks until the user closes it. Returns the text
/// box's response, so a caller can keep the text as it changes or only once it's done with.
pub fn folder_field(ui: &mut Ui, text: &mut String, browse: &mut bool) -> egui::Response {
    ui.horizontal(|ui| {
        let marked = ui.available_width() >= 240.0;
        let width = (ui.available_width() - if marked { 114.0 } else { 90.0 }).clamp(120.0, 420.0);
        // A long path is cut off in the box, so hovering shows all of it.
        let hover = text.clone();
        let edit = ui.add(egui::TextEdit::singleline(text).desired_width(width).hint_text("Choose a folder"));
        let edit = if hover.is_empty() { edit } else { edit.on_hover_text(hover) };
        // A host's folders are listed through the host in the app's own browser, so no file chooser is needed for
        // them. For this PC's, where there is no file chooser to open, the box is the way in and the button says why.
        let host = host_paths(ui.ctx());
        let why = if host.is_some() { None } else { chooser_missing() };
        let button = if marked {
            icon_button_if(ui, why.is_none(), icon::FOLDER, "Browse", Look::Plain)
        } else {
            ui.add_enabled(why.is_none(), egui::Button::new("Browse"))
        };
        match why {
            None => {
                let button = match &host {
                    Some(host) => button.on_hover_text(format!("Lists {host}'s folders. You can also type the folder as {host} sees it.")),
                    None => button,
                };
                *browse |= button.clicked();
            }
            Some(why) => {
                button
                    .ctx
                    .accesskit_node_builder(button.id, |node| node.set_description(why.clone()));
                drop(button.on_disabled_hover_text(why));
            }
        }
        edit
    })
    .inner
}

const HOST_PATHS: &str = "host-paths";
const HOST_BROWSE: &str = "host-folder-browse";

/// The in-app browser of a host's folders that is open, as the picker it will answer.
pub fn host_browse_open(ctx: &egui::Context) -> Option<egui::Id> {
    ctx.data(|data| data.get_temp::<egui::Id>(egui::Id::unique(HOST_BROWSE)))
}

/// Closes the host's folder browser, handing `folder` to the picker that opened it; None when nothing was chosen.
pub fn host_browse_answer(ctx: &egui::Context, picker: egui::Id, folder: Option<String>) {
    ctx.data_mut(|data| {
        data.remove::<egui::Id>(egui::Id::unique(HOST_BROWSE));
        if let Some(folder) = folder {
            data.insert_temp(picker.with("host-folder"), folder);
        }
    });
}

/// Says the screens now drawn are another Hub's, named `host`, whose folders are on that machine. None for
/// this PC's own.
pub fn set_host_paths(ctx: &egui::Context, host: Option<String>) {
    let id = egui::Id::unique(HOST_PATHS);
    ctx.data_mut(|data| match host {
        Some(host) => drop(data.insert_temp(id, host)),
        None => data.remove::<String>(id),
    });
}

// The salt of the host whose screens are being drawn, None for this PC's own. Kept for the window's thread, where
// all drawing happens.
thread_local! {
    static SCREEN_SALT: std::cell::Cell<Option<egui::Id>> = const { std::cell::Cell::new(None) };
}

/// While a host's screens are drawn, the ids of their pop-ups and kept state carry `salt`, so two hosts never share a
/// text box's cursor, a scroll position or an open question. None while this PC's own screens are drawn.
pub fn set_screen_salt(salt: Option<egui::Id>) {
    SCREEN_SALT.with(|cell| cell.set(salt));
}

/// The id for `source` on the screens being drawn: unchanged on this PC's own, salted with the host's on a host's.
pub fn screen_id(source: impl std::hash::Hash + std::fmt::Debug) -> egui::Id {
    let id = egui::Id::unique(source);
    SCREEN_SALT.with(std::cell::Cell::get).map_or(id, |salt| id.with(salt))
}

/// The host whose screens are drawn, when they aren't this PC's own.
pub fn host_paths(ctx: &egui::Context) -> Option<String> {
    ctx.data(|data| data.get_temp::<String>(egui::Id::unique(HOST_PATHS)))
}

#[cfg(test)]
thread_local! {
    static PRETEND_NO_CHOOSER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// For a test on this thread: why there is no file chooser, or None for the real answer.
#[cfg(test)]
pub(crate) fn pretend_no_chooser(why: Option<&str>) {
    PRETEND_NO_CHOOSER.with(|pretend| *pretend.borrow_mut() = why.map(str::to_string));
}

/// Why Browse can't open a file chooser: on Linux, where neither the desktop portal nor zenity
/// answers (looked for once, off this thread). None on Windows, and before the look has finished.
pub fn chooser_missing() -> Option<String> {
    #[cfg(test)]
    if let Some(why) = PRETEND_NO_CHOOSER.with(|pretend| pretend.borrow().clone()) {
        return Some(why);
    }
    crate::desktop::chooser_missing()
}

#[derive(Clone, Copy, Hash, Debug)]
pub enum Entry {
    File,
    Folder,
}

/// How long a page trusts what the disk said about a path.
const DISK_CHECK_AGE: std::time::Duration = std::time::Duration::from_secs(1);

fn is_there(path: &std::path::Path, entry: Entry) -> bool {
    match entry {
        Entry::File => path.is_file(),
        Entry::Folder => path.is_dir(),
    }
}

type Work = Box<dyn FnOnce() + Send>;
/// Threads waiting for the next question, by how to send them one.
static IDLE: std::sync::Mutex<Vec<std::sync::mpsc::Sender<Work>>> = std::sync::Mutex::new(Vec::new());
/// How many wait. More work at once gets threads of its own, so a drive that has gone away only holds up its own.
const MOST_IDLE: usize = 2;

/// Runs `work` off the interface thread, on a thread kept for the purpose rather than a new one each time.
pub fn off_window(work: impl FnOnce() + Send + 'static) {
    let mut work: Work = Box::new(work);
    while let Some(idle) = { crate::engine::lock(&IDLE).pop() } {
        match idle.send(work) {
            Ok(()) => return,
            Err(unsent) => work = unsent.0,
        }
    }
    let (sender, next) = std::sync::mpsc::channel::<Work>();
    let spawned = std::thread::Builder::new().name(crate::crash::DISK_THREAD.into()).spawn(move || {
        // A question that panics is one lost answer, which its asker notices, not a lost thread.
        let run = |work: Work| drop(std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)));
        run(work);
        loop {
            {
                let mut idle = crate::engine::lock(&IDLE);
                if idle.len() >= MOST_IDLE {
                    return;
                }
                idle.push(sender.clone());
            }
            match next.recv() {
                Ok(work) => run(work),
                Err(_) => return,
            }
        }
    });
    if let Err(error) = spawned {
        log::warn!("A check couldn't be run: {error}");
    }
}

/// The last answer to something asked off the interface thread.
struct Asked<T> {
    at: Option<std::time::Instant>,
    busy: bool,
    value: Option<T>,
}

/// Ends a question however it went, so one that panicked is asked again later rather than never or at once.
struct Asking<T>(std::sync::Arc<std::sync::Mutex<Asked<T>>>);

impl<T> Drop for Asking<T> {
    fn drop(&mut self) {
        let mut asked = crate::engine::lock(&self.0);
        (asked.at, asked.busy) = (Some(std::time::Instant::now()), false);
    }
}

/// The answer to something that needs the disk, asked again on another thread once it is `every` old, so a slow
/// drive never stalls a frame. `make` runs only when it is time to ask. None until the first answer. A frame is
/// asked for only when the answer changes, as an idle window must not draw itself again for each check.
pub fn asked_later<T: Clone + PartialEq + Send + 'static, F: FnOnce() -> T + Send + 'static>(
    ui: &Ui,
    key: impl std::hash::Hash + std::fmt::Debug,
    every: std::time::Duration,
    make: impl FnOnce() -> F,
) -> Option<T> {
    type Slot<T> = std::sync::Arc<std::sync::Mutex<Asked<T>>>;
    let id = ui.make_persistent_id(("asked-later", key));
    let slot: Slot<T> = ui.data_mut(|d| {
        d.get_temp_mut_or_insert_with(id, || {
            Slot::new(std::sync::Mutex::new(Asked {
                at: None,
                busy: false,
                value: None,
            }))
        })
        .clone()
    });
    let mut asked = crate::engine::lock(&slot);
    if !asked.busy && asked.at.is_none_or(|at| at.elapsed() > every) {
        asked.busy = true;
        let (asking, ctx, work) = (Asking(slot.clone()), ui.ctx().clone(), make());
        off_window(move || {
            let value = work();
            let changed = {
                let mut asked = crate::engine::lock(&asking.0);
                let changed = asked.value.as_ref() != Some(&value);
                asked.value = Some(value);
                changed
            };
            drop(asking);
            if changed {
                ctx.request_repaint();
            }
        });
    }
    asked.value.clone()
}

/// Whether a file or folder is there, or None until the disk has first said so. Pages are drawn many times a
/// second, so each path is asked of the disk at most once a second rather than on every frame, and off this
/// thread, as a network drive that has gone away can take a long while to answer. The path is copied, so a
/// caller holding the settings lock isn't holding it while the disk is asked.
pub fn known_on_disk(ui: &Ui, path: impl AsRef<std::path::Path>, entry: Entry) -> Option<bool> {
    let path = path.as_ref();
    asked_later(ui, (path, entry), DISK_CHECK_AGE, || {
        let path = path.to_path_buf();
        move || is_there(&path, entry)
    })
}

/// What every file and folder picker starts from, with the app's window as its owner once there is one.
static PICKER: std::sync::OnceLock<rfd::FileDialog> = std::sync::OnceLock::new();

/// Makes `window` the owner of the pickers opened from now on, so one stays in front of it, pinned or not.
pub fn pickers_belong_to(window: &eframe::CreationContext<'_>) {
    let _ = PICKER.set(rfd::FileDialog::new().set_parent(window));
}

pub fn picker() -> rfd::FileDialog {
    PICKER.get().cloned().unwrap_or_default()
}

/// Adds the kinds of file a picker offers. Linux's choosers match them letter case and all, so there
/// each is listed in both cases, and "All files" is added where it isn't already. Windows takes them
/// as given.
pub fn filtered(mut dialog: rfd::FileDialog, filters: &[(&str, &[&str])]) -> rfd::FileDialog {
    if !crate::desktop::PORTAL_PICKERS {
        return filters
            .iter()
            .fold(dialog, |dialog, (name, extensions)| dialog.add_filter(*name, extensions));
    }
    for (name, extensions) in filters {
        dialog = dialog.add_filter(*name, &both_cases(extensions));
    }
    if filters.iter().all(|(_, extensions)| !extensions.contains(&"*")) {
        dialog = dialog.add_filter("All files", &["*"]);
    }
    dialog
}

/// Each extension as given, in lower case and in upper case, once each.
pub(crate) fn both_cases(extensions: &[&str]) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for extension in extensions {
        for form in [extension.to_string(), extension.to_lowercase(), extension.to_uppercase()] {
            if !all.contains(&form) {
                all.push(form);
            }
        }
    }
    all
}

/// Where an export is written: a save dialog on Linux doesn't add the extension the filter names, so
/// it is added here when the name has another or none. Windows' own dialog adds it.
pub fn export_path(path: std::path::PathBuf, extension: &str) -> std::path::PathBuf {
    if crate::desktop::PORTAL_PICKERS {
        with_extension(path, extension)
    } else {
        path
    }
}

pub(crate) fn with_extension(path: std::path::PathBuf, extension: &str) -> std::path::PathBuf {
    let has = path
        .extension()
        .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case(extension));
    if has || path.file_name().is_none() {
        return path;
    }
    let mut name = path.clone().into_os_string();
    name.push(".");
    name.push(extension);
    std::path::PathBuf::from(name)
}

/// The folder picker on its own thread, so the window keeps drawing while it is open. Call it on every
/// frame with `start` true on the frame Browse was pressed. It gives the folder on the frame after one is
/// chosen. `key` says whose picker this is, and a second start while one is open is ignored.
pub fn pick_folder_later(ui: &Ui, key: impl std::hash::Hash + std::fmt::Debug, start: bool) -> Option<String> {
    let id = ui.make_persistent_id(("pick-folder", key));
    // A host's folders are on the host, so this PC's picker never opens for them: the app's own browser lists them
    // through the host and answers here.
    if host_paths(ui.ctx()).is_some() {
        if start && host_browse_open(ui.ctx()).is_none() {
            ui.ctx().data_mut(|data| data.insert_temp(egui::Id::unique(HOST_BROWSE), id));
        }
        return ui.ctx().data_mut(|data| data.remove_temp::<String>(id.with("host-folder")));
    }
    // The folder box beside Browse already takes a typed path.
    if start && super::dialogs::start_dialog(ui.ctx(), id, Box::new(|| picker().pick_folder())) {
        return None;
    }
    super::dialogs::finished_pick(ui.ctx(), id).map(|path| path.to_string_lossy().into_owned())
}

/// Two-letter badge for a server name.
pub fn initials(name: &str) -> String {
    // "The Island 2" becomes T2, so numbered servers can be told apart.
    let words: Vec<&str> = name.split_whitespace().collect();
    if let [first, .., last] = words[..] {
        if last.chars().all(|c| c.is_ascii_digit()) {
            return format!("{}{last}", first.chars().next().unwrap_or('?')).to_uppercase();
        }
    }
    name.split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase()
}

/// Ways to name a server. Settings save a position, so new styles go on the end.
pub const TAB_STYLES: [&str; 7] = [
    "Name in this app",
    "Name in this app and map",
    "Name in the server list",
    "Name in the server list and map",
    "Map",
    "Name in this app, name in the server list and map",
    "Map, name in the server list and name in this app",
];

/// A server's name in the style at this position of `TAB_STYLES`.
pub fn tab_label(server: &crate::config::Server, style: u8) -> String {
    let name = &server.name;
    let map = map_name(&server.map);
    let session = if server.session_name.trim().is_empty() {
        "No session name"
    } else {
        &server.session_name
    };
    match style {
        0 => name.clone(),
        1 => format!("{name} ({map})"),
        2 => session.to_string(),
        3 => format!("{session} ({map})"),
        4 => map,
        // A session named like the server is said once.
        5 if session == name => format!("{name} ({map})"),
        5 => format!("{name}, {session} ({map})"),
        _ if session == name => format!("{map}: {name}"),
        _ => format!("{map}: {session}, {name}"),
    }
}

/// Include active rate schedules in the server title.
pub fn title_label(server: &crate::config::Server, style: u8, now: chrono::DateTime<chrono::Local>) -> String {
    let label = tab_label(server, style);
    let rates = if server.dynamic_enabled {
        crate::dynamic::active_names(server, now)
    } else {
        Default::default()
    };
    match rates.first() {
        Some(profile) => format!("{label}, event rates: {profile}"),
        None => label,
    }
}

pub use crate::import::map_name;

/// Keep live readings and the redraw watcher in sync at the low end of the scale.
pub fn cpu_text(cpu: f32) -> String {
    if cpu > 0.0 && cpu < 1.0 {
        "< 1%".into()
    } else {
        format!("{cpu:.0}%")
    }
}

/// The CPU and memory of a running game. It always holds memory, so none means that nobody measured it, as on a
/// connected PC, whose host doesn't send these.
pub fn load_texts(cpu: f32, memory: u64) -> [String; 2] {
    if memory == 0 {
        ["-".into(), "-".into()]
    } else {
        [cpu_text(cpu), crate::process::format_bytes(memory)]
    }
}

/// Said below a box for a message to players once it holds letters the game's console garbles: it shows each byte of
/// them as another letter.
pub fn letters_note(ui: &mut Ui, texts: &[&str]) {
    if !texts.iter().all(|text| text.is_ascii()) {
        ui.label(RichText::new("ARK can't show letters like é or ü in messages from the console.").color(WARN));
    }
}

pub fn duration_text(seconds: u64) -> String {
    match (seconds / 3600, seconds % 3600 / 60) {
        (0, 0) => "under a minute".to_string(),
        (0, m) => format!("{m} min"),
        (h, m) => format!("{h} h {m} min"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_arabic_or_hebrew_name_is_a_piece_of_its_own() {
        let pieces = |text: &str| {
            one_way_pieces(text)
                .into_iter()
                .map(|piece| text[piece].to_owned())
                .collect::<Vec<_>>()
        };
        assert!(pieces("Check and restore Bobbie (Rex)").is_empty());
        assert_eq!(pieces("Zoë"), ["Zoë"]);
        assert_eq!(pieces("Restore נועה כהן now"), ["Restore ", "נועה כהן", " now"]);
        assert_eq!(pieces("عمر 7 (نور)"), ["عمر", " 7 (", "نور", ")"]);
        assert_eq!(pieces("نور ٤٢, نور"), ["نور", " ٤٢, ", "نور"]);
        assert_eq!(pieces("نور"), ["نور"]);
    }

    /// Segoe UI has these letters. The Linux build's own fonts don't.
    #[cfg(windows)]
    #[test]
    fn an_arabic_or_hebrew_name_looks_the_same_inside_a_sentence() {
        for name in ["نور الدين", "נועה כהן"] {
            let ctx = egui::Context::default();
            apply(&ctx);
            let drawn = |text: &str| {
                let mut glyphs = Vec::new();
                for _ in 0..2 {
                    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                        let text = both_ways(ui, RichText::new(text));
                        let galley = text.into_galley(ui, None, f32::INFINITY, TextStyle::Body);
                        assert_eq!(galley.rows.len(), 1);
                        glyphs = galley.rows[0]
                            .glyphs
                            .iter()
                            .map(|g| (g.chr, (g.advance_width * 100.0).round()))
                            .collect::<Vec<_>>();
                    });
                    output.textures_delta.clear();
                }
                glyphs
            };
            let alone = drawn(name);
            // Segoe UI draws some Arabic letters and their dots apart.
            assert!(alone.len() >= name.chars().count(), "{name}");
            let sentence = drawn(&format!("Check and restore {name} (Rex 7)"));
            let word = drawn("Check and restore ").len();
            assert_eq!(&sentence[word..word + alone.len()], alone.as_slice(), "{name}");
            assert_eq!(sentence.last().map(|(c, _)| *c), Some(')'));
        }
    }

    #[test]
    fn reg_1222_n4_a_named_area_that_takes_clicks_is_a_button() {
        let ctx = egui::Context::default();
        let drawn = crate::ui::tests::draw_headless(&ctx, Vec2::new(400.0, 300.0), Vec::new(), &mut |ui| {
            let area = |y: f32| egui::Rect::from_min_size(egui::pos2(10.0, y), Vec2::splat(20.0));
            spoken(ui.interact(area(100.0), egui::Id::unique("row"), Sense::click()), "Open ArkAPI");
            spoken(ui.interact(area(150.0), egui::Id::unique("mark"), Sense::hover()), "A mark");
            spoken(ui.checkbox(&mut true, ""), "A tick");
            spoken(ui.label("x"), "A label");
        });
        let role = |name: &str| drawn.named(name).map(|node| node.0);
        assert_eq!(role("Open ArkAPI"), Some(Role::Button));
        assert_eq!(role("A mark"), Some(Role::Unknown));
        assert_eq!(role("A tick"), Some(Role::CheckBox));
        assert!(drawn.nodes.iter().any(|node| node.0 == Role::Label));
    }

    #[test]
    fn every_ui_icon_has_a_glyph() {
        let definitions = crate::fonts::definitions(semibold());
        assert!(definitions.font_data.contains_key("Icons"), "no icon font loaded");

        let ctx = egui::Context::default();
        ctx.set_fonts(definitions);
        let mut output = ctx.run_pass(egui::RawInput::default(), |ctx| {
            ctx.fonts_mut(|fonts| {
                for family in [FontFamily::Proportional, semibold()] {
                    let characters = fonts.characters(&family);
                    let missing: Vec<_> = icon::ALL
                        .iter()
                        .filter(|(_, mark)| {
                            let glyph = mark.parse::<char>().expect("one code point per icon");
                            !characters.get(&glyph).is_some_and(|faces| faces.iter().any(|face| face == "Icons"))
                        })
                        .map(|(name, _)| *name)
                        .collect();
                    assert!(missing.is_empty(), "{family:?} icon font lacks {missing:?}");
                }
            });
        });
        output.textures_delta.clear();
    }

    #[test]
    fn friendly_names() {
        assert_eq!(map_name("TheIsland_WP"), "The Island");
        assert_eq!(initials("The Island PvE"), "TI");
        assert_eq!(initials("The Island 2"), "T2");
        assert_eq!(duration_text(3720), "1 h 2 min");
        assert_eq!(duration_text(7200), "2 h 0 min");
        assert_eq!(duration_text(20), "under a minute");
    }

    /// WCAG 2.1's contrast ratio.
    fn contrast(a: Color32, b: Color32) -> f32 {
        let light = |c: Color32| {
            let part = |v: u8| {
                let v = f32::from(v) / 255.0;
                if v <= 0.03928 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * part(c.r()) + 0.7152 * part(c.g()) + 0.0722 * part(c.b())
        };
        let (a, b) = (light(a), light(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn system_theme_and_focus_changes_keep_controls_legible_on_dark_panels() {
        let ctx = egui::Context::default();
        apply(&ctx);
        for system_theme in [Some(egui::Theme::Light), Some(egui::Theme::Dark), None] {
            for focused in [true, false] {
                let input = egui::RawInput {
                    system_theme,
                    focused,
                    ..Default::default()
                };
                ctx.run_ui(input, |ui| {
                    assert!(ui.visuals().dark_mode);
                    assert_eq!(ui.visuals().override_text_color, Some(TEXT));
                    assert_eq!(ui.visuals().text_edit_bg_color, Some(INPUT));
                    assert_eq!(ui.spacing().interact_size.y, BUTTON_HEIGHT);
                })
                .textures_delta
                .clear();
            }
        }
    }

    #[test]
    fn control_edges_and_small_text_stand_out_enough() {
        // Darkest case for disabled text, before adding the background contribution.
        let disabled = TEXT.gamma_multiply(DISABLED_ALPHA);
        for fill in [CARD, MAIN, POPUP, INPUT, SIDE, RAIL] {
            assert!(contrast(EDGE, fill) >= 3.0, "an edge on {fill:?} is {:.2}:1", contrast(EDGE, fill));
            assert!(contrast(disabled, fill) >= 4.5, "disabled labels on {fill:?}");
        }
        for fill in [POPUP, HOVER] {
            assert!(contrast(MUTED, fill) >= 4.5, "a notice's time on {fill:?}");
        }
        let bar = include_str!("title_bar.rs")
            .lines()
            .find(|line| line.contains("notices::when("))
            .expect("a notice's time");
        assert!(!bar.contains("FADED"), "{bar}");
    }

    #[test]
    fn states_differ_by_shape_and_not_only_by_colour() {
        let shapes = [State::Running, State::Starting, State::Updating, State::Stopped].map(state_shape);
        for (i, a) in shapes.iter().enumerate() {
            assert!(shapes[i + 1..].iter().all(|b| a != b), "{shapes:?}");
        }
        assert_eq!(state_shape(State::Installing), state_shape(State::Updating));
        assert_eq!(state_shape(State::Stopping), state_shape(State::Starting));
    }

    #[test]
    fn a_check_that_hangs_holds_up_no_other_and_threads_are_reused() {
        let (hang, held) = std::sync::mpsc::channel::<()>();
        off_window(move || {
            let _ = held.recv();
        });
        let (answer, answered) = std::sync::mpsc::channel();
        for _ in 0..20 {
            let answer = answer.clone();
            off_window(move || {
                let _ = answer.send(std::thread::current().id());
            });
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let threads: Vec<_> = (0..20)
            .map(|_| {
                answered
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("answered while another hangs")
            })
            .collect();
        let distinct: std::collections::HashSet<_> = threads.iter().collect();
        assert!(distinct.len() < threads.len(), "a thread is used again");
        drop(hang);
    }

    #[test]
    fn a_check_that_panics_is_asked_again_later_and_not_on_every_frame() {
        let ctx = egui::Context::default();
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let frame = |every: std::time::Duration| {
            ctx.run_ui(egui::RawInput::default(), |ui| {
                asked_later::<u8, _>(ui, "panics", every, || {
                    let asked = asked.clone();
                    move || {
                        asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        panic!("a check broke")
                    }
                });
            })
            .textures_delta
            .clear();
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        for _ in 0..5 {
            frame(std::time::Duration::from_secs(60));
        }
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1, "not on every frame");
        frame(std::time::Duration::ZERO);
        frame(std::time::Duration::ZERO);
        assert!(asked.load(std::sync::atomic::Ordering::SeqCst) >= 2, "but again once it is due");
    }
}

#[cfg(test)]
mod menu_tests {
    use super::*;
    use egui::{Event, Modifiers, PointerButton, Pos2, RawInput};

    #[derive(Default)]
    struct Menu {
        on: bool,
        done: bool,
        top: Pos2,
    }

    fn frame(ctx: &egui::Context, menu: &mut Menu, events: Vec<Event>) {
        let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::splat(800.0));
        let input = RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let target = ui.allocate_response(Vec2::splat(100.0), Sense::click());
            context_menu(&target, |ui| {
                menu.top = ui.cursor().left_top();
                menu_toggle(ui, "Switch", &mut menu.on);
                menu.done |= menu_item(ui, "Action");
            });
        });
        output.textures_delta.clear();
    }

    fn click(ctx: &egui::Context, menu: &mut Menu, pos: Pos2, button: PointerButton) {
        let press = |pressed| Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Modifiers::NONE,
        };
        for events in [
            vec![Event::PointerMoved(pos)],
            vec![press(true)],
            vec![press(false)],
            vec![],
            vec![],
        ] {
            frame(ctx, menu, events);
        }
    }

    #[test]
    fn one_of_something_has_no_s() {
        assert_eq!(plural(1, "server"), "1 server");
        assert_eq!(plural(0, "server"), "0 servers");
        assert_eq!(plural(2, "server"), "2 servers");
    }

    #[test]
    fn buttons_in_a_row_line_up_and_share_the_width() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(188.0, 400.0));
        let input = RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let mut rects = Vec::new();
        let mut plain = 0.0;
        ctx.run_ui(input, |ui| {
            rects = button_row(ui, &[("Update", Look::Plain), ("Check files", Look::Plain)])
                .iter()
                .map(|r| r.rect)
                .collect();
            plain = ui.button("Any").rect.height();
        })
        .textures_delta
        .clear();
        assert_eq!(rects[0].width(), rects[1].width());
        assert_eq!(rects[0].top(), rects[1].top());
        assert_eq!(rects[0].height(), BUTTON_HEIGHT);
        assert!(rects[1].right() <= 188.0);
        assert!(rects[0].right() < rects[1].left(), "buttons must not touch");
        assert_eq!(plain, BUTTON_HEIGHT, "plain buttons match the rows");
    }

    fn draw_switches(ctx: &egui::Context, live: &mut bool, greyed: &mut bool, events: Vec<Event>) -> (egui::Rect, egui::Rect, bool) {
        let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0));
        let input = RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        let mut out = (egui::Rect::NOTHING, egui::Rect::NOTHING, false);
        ctx.run_ui(input, |ui| {
            let first = tick(ui, live, "Live");
            let second = tick_if(ui, false, greyed, "Greyed");
            out = (first.rect, second.rect, first.changed());
        })
        .textures_delta
        .clear();
        out
    }

    fn click_remove(ctx: &egui::Context, time: f64) -> bool {
        let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0));
        let run = |events: Vec<Event>, time: f64| {
            let input = RawInput {
                screen_rect: Some(screen),
                events,
                time: Some(time),
                ..Default::default()
            };
            let mut removed = false;
            ctx.run_ui(input, |ui| removed = remove_button(ui, 1)).textures_delta.clear();
            removed
        };
        let pos = Pos2::new(20.0, 12.0);
        let press = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        run(vec![Event::PointerMoved(pos)], time);
        run(vec![press(true)], time);
        run(vec![press(false)], time)
    }

    #[test]
    fn remove_needs_a_second_click_in_time() {
        let ctx = egui::Context::default();
        assert!(!click_remove(&ctx, 1.0), "the first click only asks");
        assert!(click_remove(&ctx, 2.0), "the second click removes");
        assert!(!click_remove(&ctx, 3.0), "removing starts over");
        assert!(!click_remove(&ctx, 8.0), "too late, so this one only asks again");
        assert!(!click_remove(&ctx, 8.1), "a double click isn't a decision");
        assert!(click_remove(&ctx, 9.0), "the wait carried on after the double click");
    }

    #[test]
    fn returning_to_a_page_cannot_confirm_an_earlier_removal() {
        let ctx = egui::Context::default();
        assert!(!click_remove(&ctx, 1.0));
        ctx.run_ui(RawInput::default(), |_| {}).textures_delta.clear();
        assert!(!click_remove(&ctx, 2.0));
        assert!(click_remove(&ctx, 3.0));
    }

    #[test]
    fn switches_flip_on_a_click_unless_greyed_out() {
        let ctx = egui::Context::default();
        let (mut live, mut greyed) = (false, false);
        let (first, second, _) = draw_switches(&ctx, &mut live, &mut greyed, Vec::new());
        for pos in [first.center(), second.center()] {
            let press = |pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            draw_switches(&ctx, &mut live, &mut greyed, vec![Event::PointerMoved(pos)]);
            draw_switches(&ctx, &mut live, &mut greyed, vec![press(true)]);
            let (.., changed) = draw_switches(&ctx, &mut live, &mut greyed, vec![press(false)]);
            assert_eq!(changed, pos == first.center(), "only the live switch reports a change");
        }
        assert!(live, "a click turns it on");
        assert!(!greyed, "a greyed switch stays as it is");
    }

    #[test]
    fn fact_tiles_share_a_row_and_never_overlap() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 300.0));
        let input = RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let mut tops = Vec::new();
        ctx.run_ui(input, |ui| {
            ui.horizontal_wrapped(|ui| {
                for value in ["0 / 32", "The Island", "26334129"] {
                    fact_tile(ui, "Label", value);
                    tops.push(ui.cursor().left());
                }
                tops.push(ui.cursor().top());
            });
        })
        .textures_delta
        .clear();
        assert!(tops[0] < tops[1] && tops[1] < tops[2], "each tile moves the row on: {tops:?}");
        assert!(tops[3] < 40.0, "they stay on one row: {tops:?}");
    }

    #[test]
    fn figures_use_the_fixed_width_face_and_words_do_not() {
        for figure in ["0 / 32", "97.5", "26477280", "1.2 GB", "1 h 2 min", "42%"] {
            assert!(is_figure(figure), "{figure} is a figure");
        }
        for words in ["The Island", "Scorched Earth", "Connected", "Saturday 7 November 2026", ""] {
            assert!(!is_figure(words), "{words} is words");
        }
    }

    #[test]
    fn what_sits_in_a_card_knows_it_so_it_draws_no_second_box() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0));
        let input = RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let (mut outside, mut inside, mut deeper) = (true, false, false);
        ctx.run_ui(input, |ui| {
            outside = in_card(ui);
            card(ui, |ui| {
                inside = in_card(ui);
                ui.horizontal(|ui| deeper = in_card(ui));
            });
        })
        .textures_delta
        .clear();
        assert!(!outside && inside && deeper, "outside {outside}, inside {inside}, deeper {deeper}");
    }

    #[test]
    #[should_panic(expected = "inside another card")]
    #[cfg(debug_assertions)]
    fn a_card_inside_a_card_is_caught() {
        let ctx = egui::Context::default();
        let input = RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, Vec2::splat(300.0))),
            ..Default::default()
        };
        let _ = ctx.run_ui(input, |ui| card(ui, |ui| card(ui, |_| {})));
    }

    #[test]
    fn the_armed_remove_button_says_what_it_does() {
        assert_ne!(REMOVE_AGAIN, "Confirm");
        assert!(REMOVE_AGAIN.starts_with("Remove"));
    }

    #[test]
    fn server_names_in_tabs_join_without_dashes() {
        let server = crate::config::Server {
            name: "Rex".into(),
            map: "TheIsland_WP".into(),
            session_name: "Rex PvE".into(),
            ..Default::default()
        };
        let labels: Vec<String> = (0..TAB_STYLES.len() as u8).map(|style| tab_label(&server, style)).collect();
        assert!(labels.iter().all(|label| !label.contains(" - ")), "{labels:?}");
        assert_eq!(labels[1], "Rex (The Island)");
    }

    #[test]
    fn button_text_stays_on_one_line_in_a_narrow_space() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(30.0, 400.0));
        let input = RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let mut heights = Vec::new();
        ctx.run_ui(input, |ui| {
            heights.push(danger(ui, "Remove from app").rect.height());
            heights.push(primary(ui, "Remove from app").rect.height());
        })
        .textures_delta
        .clear();
        assert!(heights.iter().all(|h| *h < 40.0), "{heights:?}");
    }

    #[test]
    fn the_keyboard_gets_a_ring_on_a_button_but_not_a_second_one_on_a_text_box() {
        let ctx = egui::Context::default();
        let mut text = String::new();
        let mut run = |events: Vec<Event>| {
            let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0));
            let input = RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                let _ = primary(ui, "Start");
                ui.text_edit_singleline(&mut text);
            })
            .textures_delta
            .clear();
            focused_rect(&ctx)
        };
        let tab = || Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        run(Vec::new());
        assert!(run(Vec::new()).is_none());
        run(vec![tab()]);
        assert!(run(Vec::new()).is_some(), "the button shows it has the keyboard");
        run(vec![tab()]);
        assert!(run(Vec::new()).is_none(), "the text box has its own edge");
    }

    #[test]
    fn the_keyboards_ring_goes_when_its_button_is_scrolled_away() {
        let ctx = egui::Context::default();
        let run = |offset: f32| {
            let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0));
            let input = RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                egui::ScrollArea::vertical().vertical_scroll_offset(offset).show(ui, |ui| {
                    let button = primary(ui, "Start");
                    ui.memory_mut(|m| m.request_focus(button.id));
                    ui.add_space(900.0);
                });
            })
            .textures_delta
            .clear();
            focused_rect(&ctx)
        };
        run(0.0);
        assert!(run(0.0).is_some());
        run(300.0);
        assert!(run(300.0).is_none());
    }

    /// Draws one number box with the keyboard in it and then sends it each of `events`. The values it held after each.
    fn number_after(start: u32, range: std::ops::RangeInclusive<u32>, events: Vec<Box<dyn Fn(egui::Id) -> Event>>) -> Vec<u32> {
        let ctx = egui::Context::default();
        let (mut value, mut id) = (start, egui::Id::NULL);
        let mut frame = |ctx: &egui::Context, events: Vec<Event>| {
            ctx.run_ui(
                RawInput {
                    events,
                    ..Default::default()
                },
                |ui| id = number(ui, amount(&mut value).range(range.clone())).id,
            )
            .textures_delta
            .clear();
            (id, value)
        };
        let (id, _) = frame(&ctx, Vec::new());
        ctx.memory_mut(|m| m.request_focus(id));
        frame(&ctx, Vec::new());
        events.iter().map(|event| frame(&ctx, vec![event(id)]).1).collect()
    }

    #[test]
    fn the_arrow_keys_and_a_screen_reader_are_held_to_the_range() {
        use egui::accesskit::{Action, ActionData, ActionRequest, TreeId};
        let key = |key| {
            Box::new(move |_: egui::Id| Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }) as Box<dyn Fn(egui::Id) -> Event>
        };
        let ask = |action, number: Option<f64>| {
            Box::new(move |id: egui::Id| {
                Event::AccessKitActionRequest(ActionRequest {
                    action,
                    target_tree: TreeId::ROOT,
                    target_node: id.accesskit_id(),
                    data: number.map(ActionData::NumericValue),
                })
            }) as Box<dyn Fn(egui::Id) -> Event>
        };
        assert_eq!(
            number_after(
                22,
                0..=23,
                vec![key(egui::Key::ArrowUp), key(egui::Key::ArrowUp), key(egui::Key::ArrowUp)]
            ),
            [23, 23, 23]
        );
        assert_eq!(
            number_after(1025, 1024..=65535, vec![key(egui::Key::ArrowDown), key(egui::Key::ArrowDown)]),
            [1024, 1024]
        );
        assert_eq!(
            number_after(
                5,
                1..=120,
                vec![
                    ask(Action::SetValue, Some(0.0)),
                    ask(Action::SetValue, Some(500.0)),
                    ask(Action::Increment, None)
                ]
            ),
            [1, 120, 120]
        );
        assert_eq!(number_after(1, 1..=255, vec![ask(Action::Decrement, None)]), [1]);
        // A saved value outside it is shown until it is changed, and then held.
        assert_eq!(number_after(80, 1024..=65535, vec![key(egui::Key::ArrowUp)]), [1024]);
        // The clock's hours, which is the text the scheduler reads.
        let ctx = egui::Context::default();
        let mut text = "23:59".to_string();
        let mut frame = |ctx: &egui::Context, events: Vec<Event>| {
            ctx.run_ui(
                RawInput {
                    events,
                    ..Default::default()
                },
                |ui| _ = time_picker(ui, &mut text),
            )
            .textures_delta
            .clear();
            text.clone()
        };
        let tab = || Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let up = || Event::Key {
            key: egui::Key::ArrowUp,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        for _ in 0..2 {
            frame(&ctx, Vec::new());
            frame(&ctx, vec![tab()]);
            frame(&ctx, Vec::new());
            assert_eq!(frame(&ctx, vec![up()]), "23:59");
            assert_eq!(frame(&ctx, Vec::new()), "23:59");
        }
    }

    #[test]
    fn going_in_and_out_of_a_box_leaves_a_value_outside_its_range() {
        let ctx = egui::Context::default();
        let mut port = 80u16;
        let mut frame = |ctx: &egui::Context| {
            let mut id = egui::Id::NULL;
            ctx.run_ui(RawInput::default(), |ui| id = number(ui, amount(&mut port).range(1024..=65535)).id)
                .textures_delta
                .clear();
            (id, port)
        };
        let (id, _) = frame(&ctx);
        ctx.memory_mut(|m| m.request_focus(id));
        frame(&ctx);
        frame(&ctx);
        ctx.memory_mut(|m| m.surrender_focus(id));
        frame(&ctx);
        assert_eq!(frame(&ctx).1, 80);
    }

    #[test]
    fn looking_at_a_number_outside_its_range_changes_nothing() {
        let ctx = egui::Context::default();
        let mut port = 80u16;
        for _ in 0..3 {
            let mut changed = false;
            ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.add_enabled_ui(false, |ui| changed |= number(ui, amount(&mut port).range(1024..=65535)).changed());
                changed |= number(ui, amount(&mut port).range(1024..=65535)).changed();
            })
            .textures_delta
            .clear();
            assert_eq!((port, changed), (80, false));
        }
    }

    #[test]
    fn switches_keep_the_menu_open_and_actions_close_it() {
        let ctx = egui::Context::default();
        let mut menu = Menu::default();
        frame(&ctx, &mut menu, Vec::new());
        click(&ctx, &mut menu, Pos2::new(30.0, 30.0), PointerButton::Secondary);
        assert!(Popup::is_any_open(&ctx));
        let switch = menu.top + Vec2::new(30.0, MENU_ROW / 2.0);
        click(&ctx, &mut menu, switch, PointerButton::Primary);
        assert!(menu.on);
        assert!(Popup::is_any_open(&ctx), "a switch should leave the menu open");
        click(&ctx, &mut menu, switch + Vec2::new(0.0, MENU_ROW + 1.0), PointerButton::Primary);
        assert!(menu.done);
        assert!(!Popup::is_any_open(&ctx), "an action should close the menu");
    }
}

#[cfg(test)]
mod picker_tests {
    use super::*;

    #[test]
    fn filters_list_both_letter_cases_and_exports_get_their_extension() {
        assert_eq!(both_cases(&["ini"]), ["ini", "INI"]);
        assert_eq!(both_cases(&["csv", "TXT"]), ["csv", "CSV", "TXT", "txt"]);
        assert_eq!(both_cases(&["*"]), ["*"]);
        let path = |text: &str| std::path::PathBuf::from(text);
        assert_eq!(with_extension(path("/home/a/Mods List"), "mods"), path("/home/a/Mods List.mods"));
        assert_eq!(with_extension(path("/home/a/list.MODS"), "mods"), path("/home/a/list.MODS"));
        assert_eq!(with_extension(path("/home/a/list v1.2"), "md"), path("/home/a/list v1.2.md"));
        assert_eq!(with_extension(path("/"), "md"), path("/"));
        let exported = if crate::desktop::PORTAL_PICKERS {
            "/home/a/list.md"
        } else {
            "/home/a/list"
        };
        assert_eq!(export_path(path("/home/a/list"), "md"), path(exported));
    }

    #[test]
    fn browse_is_off_with_its_reason_where_there_is_no_file_chooser() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let size = egui::vec2(800.0, 200.0);
        let mut text = String::from("/srv/ark");
        let mut browse = false;
        let draw = |text: &mut String, browse: &mut bool| {
            crate::ui::tests::draw_headless(&ctx, size, Vec::new(), &mut |ui| drop(folder_field(ui, text, browse)))
        };
        let browse_off = |drawn: &crate::ui::tests::Drawn| {
            drawn
                .nodes
                .iter()
                .find(|(_, name, _, _)| name == "Browse")
                .map(|(_, _, disabled, _)| *disabled)
        };
        assert_eq!(browse_off(&draw(&mut text, &mut browse)), Some(false));
        pretend_no_chooser(Some("No file chooser here. Type the path instead."));
        let drawn = draw(&mut text, &mut browse);
        pretend_no_chooser(None);
        assert_eq!(browse_off(&drawn), Some(true));
        assert!(!browse);
    }

    #[test]
    fn on_a_hosts_screens_browse_opens_the_hosts_folder_list_and_takes_its_answer() {
        let ctx = egui::Context::default();
        apply(&ctx);
        set_host_paths(&ctx, Some("Rack".into()));
        // No chooser is needed for a host's folders.
        pretend_no_chooser(Some("No file chooser here. Type the path instead."));
        let size = egui::vec2(800.0, 200.0);
        let mut text = String::from("/srv/ark");
        let mut browse = false;
        let drawn = crate::ui::tests::draw_headless(&ctx, size, Vec::new(), &mut |ui| drop(folder_field(ui, &mut text, &mut browse)));
        pretend_no_chooser(None);
        let off = drawn
            .nodes
            .iter()
            .find(|(_, name, _, _)| name == "Browse")
            .map(|(_, _, disabled, _)| *disabled);
        assert_eq!(off, Some(false));
        let mut picked = None;
        crate::ui::tests::draw_headless(&ctx, size, Vec::new(), &mut |ui| picked = pick_folder_later(ui, "spot", true));
        assert_eq!(picked, None);
        let open = host_browse_open(&ctx).expect("the host's browser is open");
        host_browse_answer(&ctx, open, Some("/srv/ark/two".into()));
        assert_eq!(host_browse_open(&ctx), None);
        crate::ui::tests::draw_headless(&ctx, size, Vec::new(), &mut |ui| picked = pick_folder_later(ui, "spot", false));
        assert_eq!(picked.as_deref(), Some("/srv/ark/two"));
    }

    #[test]
    fn stat_strip_empty_and_time_picker_trim_and_clamp_and_amount_rejects_non_finite() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let size = egui::vec2(600.0, 200.0);
        // Empty stat_strip must not divide by zero or panic.
        crate::ui::tests::draw_headless(&ctx, size, Vec::new(), &mut |ui| {
            stat_strip(ui, &[]);
        });
        // Whitespace and out-of-range time_picker input clamps cleanly when rendered.
        let mut text = String::from(" 99 : 88 ");
        let drawn = crate::ui::tests::draw_headless(&ctx, size, Vec::new(), &mut |ui| {
            time_picker(ui, &mut text);
        });
        assert!(drawn.text.contains("23") && drawn.text.contains("59"), "{}", drawn.text);
        assert!(drawn.named("Hour").is_some() && drawn.named("Minute").is_some());
        // amount() must ignore non-finite f64 edits (NaN / Inf).
        let mut val: f64 = 2.5;
        crate::ui::tests::draw_headless(&ctx, size, Vec::new(), &mut |ui| {
            let _ = number(ui, amount(&mut val));
        });
        assert!(val.is_finite() && (val - 2.5).abs() < f64::EPSILON);
        // Verify custom_parser rejects NaN/Inf via typing into the number field.
        let mut val2: f64 = 3.0;
        let drawn = crate::ui::tests::draw_headless(&ctx, size, Vec::new(), &mut |ui| {
            let _ = number(ui, amount(&mut val2));
        });
        let box_rect = drawn.nodes.iter().find_map(|(_, _, _, r)| *r).expect("number widget");
        let click_at = box_rect.center();
        let events = vec![
            egui::Event::PointerMoved(click_at),
            egui::Event::PointerButton {
                pos: click_at,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: click_at,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Text("NaN".into()),
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        crate::ui::tests::draw_headless(&ctx, size, events, &mut |ui| {
            let _ = number(ui, amount(&mut val2));
        });
        assert!(val2.is_finite() && (val2 - 3.0).abs() < f64::EPSILON, "got {val2}");
    }
}
