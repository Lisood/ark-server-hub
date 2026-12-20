//! Shared history charts for Overview and Server stats.
use super::theme::*;
use super::App;
use crate::history::{broken, Chart, Point, CHART_POINTS, RANGES, SAMPLE_EVERY};
use eframe::egui::{self, pos2, vec2, Color32, FontId, Rect, RichText, Sense, Shape, Stroke, Ui};
use std::sync::{mpsc, Arc};
use std::time::Instant;

const CHART_HEIGHT: f32 = 96.0;
/// Each chart's name, what its numbers are, and its colour.
const METRICS: [(&str, &str, Color32); 3] = [
    ("Players", "online at once", ACCENT),
    ("CPU", "percent of all cores", LINK),
    ("Memory", "in RAM", GOOD),
];

type Found = Result<Chart, String>;
type Kept = Result<Arc<Chart>, String>;

#[derive(Default)]
pub(super) struct HistoryState {
    range: usize,
    hide_markers: bool,
    /// The charts on hand: whose, for which range, when they were read, and what was found.
    shown: Option<(String, usize, Instant, Kept)>,
    /// A read under way, for whom and which range.
    loading: Option<(String, usize, mpsc::Receiver<Found>)>,
    /// Reads go here, never on the interface thread.
    reader: crate::background::Background,
}

impl HistoryState {
    /// The charts for `endpoint` in the chosen range, read again once a new sample may be in. `None` until
    /// the first read is back.
    fn charts(&mut self, ctx: &egui::Context, engine: &Arc<crate::engine::Engine>, endpoint: &str) -> Option<Kept> {
        if let Some((id, range, answer)) = &self.loading {
            let found = match answer.try_recv() {
                Ok(found) => Some(found.map(Arc::new)),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("the read stopped before it finished".into())),
            };
            if let Some(found) = found {
                self.shown = Some((id.clone(), *range, Instant::now(), found));
                self.loading = None;
            }
        }
        let current = self.shown.as_ref().filter(|(id, range, ..)| id == endpoint && *range == self.range);
        let stale = current.is_none_or(|(_, _, at, _)| at.elapsed() >= SAMPLE_EVERY);
        let found = current.map(|(.., found)| found.clone());
        if stale && self.loading.is_none() {
            // Reuse one worker even on rapid range changes. Completion wakes the window to read
            // the latest selection, and the endpoint/range check above hides superseded results.
            let (sender, answer) = mpsc::channel();
            let (engine, id, seconds, ctx) = (Arc::downgrade(engine), endpoint.to_owned(), RANGES[self.range].1, ctx.clone());
            self.reader.run(move |free| {
                let Some(engine) = engine.upgrade() else { return };
                let found = engine.history.read(&id, seconds, CHART_POINTS, chrono::Utc::now().timestamp());
                drop(free);
                let _ = sender.send(found);
                ctx.request_repaint();
            });
            self.loading = Some((endpoint.to_owned(), self.range, answer));
        }
        // A new sample comes in once a minute, whether or not anything else on the page changes.
        ctx.request_repaint_after(SAMPLE_EVERY);
        found
    }
}

impl App {
    /// In-memory figures only for the desktop screenshot harness. No changes to saved history.
    pub(super) fn preview_stats(&mut self) {
        self.view = super::View::Server(0);
        self.page = super::Page::Stats;
        let Some(endpoint) = self.engine.config().servers.first().map(|s| s.endpoint.clone()) else {
            return;
        };
        let to = chrono::Utc::now().timestamp() / 60 * 60;
        let mut chart = Chart {
            from: to - 3600,
            to,
            step: 60,
            ..Default::default()
        };
        for minute in (0..60).filter(|m| !(22..26).contains(m)) {
            let x = minute as f64;
            let values = [
                (10.0 + x / 4.0 + 4.0 * (x / 4.0).sin()).round(),
                24.0 + 8.0 * x.sin() + 6.0 * (x / 3.0).cos() + if minute == 37 { 56.0 } else { 0.0 },
                (7.0 + x / 20.0 + (x / 5.0).cos()) * 1073741824.0,
            ];
            for (i, value) in values.iter().enumerate() {
                chart.peak[i] = chart.peak[i].max(*value);
                chart.average[i] += value;
            }
            chart.points.push(Point {
                at: chart.from + minute * 60,
                values,
            });
            chart.samples += 1;
            chart.latest = Some(values);
        }
        chart.average = chart.average.map(|sum| sum / chart.samples as f64);
        // Preview only. Use the same marker types and timestamps as a real chart.
        use crate::history::{Kind, Marker};
        chart.markers.push(Marker::new(chart.from + 12 * 60, Kind::Save));
        chart.markers.push(Marker::new(chart.from + 37 * 60, Kind::Backup));
        if let Some(peak) = chart.points.iter().find(|p| p.values[0] == chart.peak[0]) {
            chart.markers.push(Marker::new(peak.at, Kind::PlayerPeak));
        }
        chart.markers.sort_by_key(|event| std::cmp::Reverse(event.at));
        let [players, cpu, memory] = chart.latest.unwrap();
        self.history.shown = Some((endpoint, 0, Instant::now(), Ok(Arc::new(chart))));
        let mut live = self.engine.live();
        live[0].state = crate::engine::State::Running;
        live[0].started = Instant::now().checked_sub(std::time::Duration::from_secs(9120));
        live[0].cpu = cpu as f32;
        live[0].memory = memory as u64;
        live[0].players = (0..players as u32)
            .map(|id| crate::logwatch::Player {
                id: id.to_string(),
                name: format!("Player {id}"),
                profile: String::new(),
            })
            .collect();
    }

    pub(super) fn history_card(&mut self, ui: &mut Ui, endpoint: &str) {
        let dashboard = self.page == super::Page::Stats;
        let mut open_stats = false;
        card(ui, |ui| {
            if dashboard {
                ui.spacing_mut().item_spacing.y = 5.0;
            } else {
                ui.horizontal_wrapped(|ui| {
                    card_title(ui, "History");
                    open_stats = ui.link("View server stats").clicked();
                });
                ui.label(
                    RichText::new("Players, CPU and memory, noted once a minute while the server runs and kept for 30 days.").color(MUTED),
                );
                ui.add_space(4.0);
            }
            let inline = dashboard && ui.available_width() >= 475.0;
            if dashboard && !inline {
                card_title(ui, "Performance history");
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if inline {
                    card_title(ui, "Performance history");
                    ui.add_space(10.0);
                }
                for (position, (name, _)) in RANGES.iter().enumerate() {
                    if chip(ui, self.history.range == position, name) {
                        self.history.range = position;
                    }
                }
            });
            let range = RANGES[self.history.range];
            let charts = if self.on_client() {
                self.remote_chart(endpoint, self.history.range)
            } else {
                self.history.charts(ui.ctx(), &self.engine, endpoint)
            };
            let markers = if dashboard && self.client.as_ref().is_none_or(|link| link.refusal("statsEvents").is_none()) {
                let mut show = !self.history.hide_markers;
                ui.horizontal_wrapped(|ui| {
                    crate::ui::theme::tick(ui, &mut show, "Show events and sampled player peak");
                    if let Some(Ok(chart)) = charts.as_ref().filter(|_| show) {
                        if chart.markers.is_empty() {
                            ui.colored_label(MUTED, "No events recorded in this range.");
                        } else {
                            pill(ui, &plural(chart.markers.len(), "marker"), LINK);
                        }
                    }
                });
                self.history.hide_markers = !show;
                if show {
                    charts
                        .as_ref()
                        .and_then(|c| c.as_ref().ok())
                        .map_or(&[][..], |c| c.markers.as_slice())
                } else {
                    &[][..]
                }
            } else {
                &[][..]
            };
            match &charts {
                None => busy_line(ui, RichText::new("Reading the history…").color(MUTED)),
                Some(Err(error)) if self.on_client() => drop(ui.label(RichText::new(error).color(WARN))),
                Some(Err(error)) => drop(
                    ui.label(RichText::new(format!("The history couldn't be read ({error}). It is tried again in a minute.")).color(BAD)),
                ),
                Some(Ok(chart)) if chart.points.is_empty() => {
                    if self.history.range + 1 < RANGES.len() {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("No readings in this range.").color(MUTED));
                            if ui.link("Show the last 30 days").clicked() {
                                self.history.range = RANGES.len() - 1;
                            }
                        });
                    } else {
                        ui.label(RichText::new("No readings in the last 30 days. Recording starts when the server runs.").color(MUTED));
                    }
                }
                Some(Ok(chart)) => {
                    if dashboard {
                        let samples = plural(chart.samples as usize, "sample");
                        let note = if chart.step > 60 {
                            format!("{samples}. Each point shows the peak in its interval. Gaps mean no readings.")
                        } else {
                            format!("{samples}. Recorded once a minute while running. Gaps mean no readings.")
                        };
                        ui.label(RichText::new(note).small().color(MUTED));
                    }
                    let times = axis_times(chart, range.1);
                    for metric in 0..METRICS.len() {
                        ui.add_space(5.0);
                        draw_chart(ui, chart, metric, range.0, &times, dashboard, markers);
                    }
                }
            }
            if !markers.is_empty() {
                ui.collapsing(format!("Event list ({})", markers.len()), |ui| {
                    ui.label(
                        RichText::new("Latest 500 events in range and the highest sampled player count. Times are local.")
                            .small()
                            .color(MUTED),
                    );
                    let row = ui.text_style_height(&egui::TextStyle::Body);
                    egui::ScrollArea::vertical().id_salt("server-events").max_height(150.0).show_rows(
                        ui,
                        row,
                        markers.len(),
                        |ui, rows| {
                            for event in &markers[rows] {
                                ui.add(egui::Label::new(event_label(event)).truncate().selectable(true));
                            }
                        },
                    );
                });
            }
        });
        if open_stats {
            self.open_page(super::Page::Stats);
        }
    }
}

/// A value as the chart says it.
fn shown(metric: usize, value: f64) -> String {
    match metric {
        0 if value.fract() == 0.0 => format!("{value:.0}"),
        0 => format!("{value:.1}"),
        1 => format!("{value:.1}%"),
        _ => crate::process::format_bytes(value as u64),
    }
}

fn when(at: i64, format: &str) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(at, 0)
        .single()
        .map_or_else(String::new, |time| time.format(format).to_string())
}

/// Share one local-time conversion per tick across the three charts.
fn axis_times(chart: &Chart, range: i64) -> [String; 3] {
    let format = match range {
        86400 => "%a %H:%M",
        0..86400 => "%H:%M",
        _ => "%-d %b",
    };
    [chart.from, chart.from + (chart.to - chart.from) / 2, chart.to].map(|at| when(at, format))
}

/// Lay out the three values as a single label. Its actual width varies with the numbers and units.
fn chart_summary(latest: &str, peak: &str, average: &str) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    for (label, value) in [("Latest ", latest), ("    Sampled peak ", peak), ("    Average ", average)] {
        job.append(label, 0.0, egui::TextFormat::simple(FontId::proportional(scale::SMALL), MUTED));
        job.append(value, 0.0, egui::TextFormat::simple(FontId::new(scale::SMALL, semibold()), TEXT));
    }
    job
}

/// One metric with a time axis, an inspection tooltip and a screen reader summary.
fn event_label(event: &crate::history::Marker) -> String {
    format!("{}, {}", when(event.at, "%-d %b %H:%M:%S"), event.description())
}

fn draw_chart(
    ui: &mut Ui,
    chart: &Chart,
    metric: usize,
    range_name: &str,
    times: &[String; 3],
    dashboard: bool,
    markers: &[crate::history::Marker],
) {
    let (name, unit, colour) = METRICS[metric];
    let latest = chart.latest.map_or_else(|| "none".into(), |latest| shown(metric, latest[metric]));
    let peak = shown(metric, chart.peak[metric]);
    let average = shown(metric, chart.average[metric]);
    let summary = format!("Latest {latest}, sampled peak {peak}, average {average}");
    if dashboard {
        ui.horizontal(|ui| {
            ui.label(RichText::new(name).family(semibold()).color(colour));
            if ui.available_width() >= 580.0 {
                ui.label(RichText::new(unit).small().color(MUTED));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(egui::Label::new(chart_summary(&latest, &peak, &average)).wrap());
            });
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(name).family(semibold()));
            ui.label(RichText::new(unit).color(MUTED));
        });
    }
    let height = if dashboard {
        // Keep the three aligned charts visible together on shorter laptop screens.
        ((ui.ctx().content_rect().height() - 600.0) / 3.0).clamp(64.0, 86.0)
    } else {
        CHART_HEIGHT
    };
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let visible = ui.is_rect_visible(rect);
    let hovered = response.hovered();
    let mut pointed = None;
    let mut nearby = &markers[..0];
    if visible || hovered {
        let painter = ui.painter_at(rect);
        let font = FontId::proportional(scale::SMALL);
        // Room above the peak, and whole players.
        let top = match metric {
            0 => (chart.peak[0] * 1.2).ceil().max(1.0),
            1 => ((chart.peak[1] * 1.2 / 10.0).ceil() * 10.0).clamp(10.0, 100.0),
            _ => (chart.peak[metric] * 1.2).max(1.0),
        };
        let top_text = shown(metric, top);
        let gutter = painter.layout_no_wrap(top_text.clone(), font.clone(), MUTED).size().x + 8.0;
        let gutter = if dashboard { gutter.max(64.0) } else { gutter };
        let plot = Rect::from_min_max(rect.min + vec2(gutter, 8.0), rect.max - vec2(4.0, 21.0));
        let span = (chart.to - chart.from).max(1) as f32;
        // Each point sits in the middle of its stretch.
        let x = |point: &Point| plot.left() + ((point.at + chart.step / 2).min(chart.to) - chart.from) as f32 / span * plot.width();
        let y = |point: &Point| plot.bottom() - (point.values[metric] / top) as f32 * plot.height();
        let plot_ready = plot.width() > 0.0 && plot.height() > 0.0;
        if visible && plot_ready {
            for (y_pos, text) in [(plot.top(), top_text), (plot.bottom(), shown(metric, 0.0))] {
                painter.hline(plot.x_range(), y_pos, Stroke::new(1.0, LINE));
                painter.text(
                    pos2(plot.left() - 6.0, y_pos),
                    egui::Align2::RIGHT_CENTER,
                    text,
                    font.clone(),
                    MUTED,
                );
            }
            if dashboard {
                painter.hline(plot.x_range(), plot.center().y, Stroke::new(1.0, LINE.linear_multiply(0.5)));
            }
            let ticks = [
                (plot.left(), egui::Align2::LEFT_TOP),
                (plot.center().x, egui::Align2::CENTER_TOP),
                (plot.right(), egui::Align2::RIGHT_TOP),
            ];
            for ((x, align), time) in ticks.into_iter().zip(times) {
                painter.text(pos2(x, plot.bottom() + 4.0), align, time, font.clone(), MUTED);
            }

            let mut line: Vec<egui::Pos2> = Vec::new();
            let draw = |line: &mut Vec<egui::Pos2>| match line.len() {
                0 => {}
                1 => drop(painter.circle_filled(line[0], 2.0, colour)),
                _ => {
                    if dashboard {
                        fill_line(&painter, line, plot.bottom(), colour);
                    }
                    painter.add(Shape::line(std::mem::take(line), Stroke::new(1.5, colour)));
                }
            };
            let mut previous = None;
            for point in &chart.points {
                if previous.is_some_and(|at| {
                    if dashboard {
                        point.at - at > chart.step
                    } else {
                        broken(at, point.at, chart.step)
                    }
                }) {
                    draw(&mut line);
                    line.clear();
                }
                line.push(pos2(x(point), y(point)));
                previous = Some(point.at);
            }
            draw(&mut line);
            // Newest first. Group nearby times in screen space without changing the sample buckets.
            let event_x = |at: i64| plot.left() + (at - chart.from) as f32 / span * plot.width();
            let mut rest = markers;
            while let Some(first) = rest.first() {
                let x = event_x(first.at);
                let count = rest.partition_point(|e| x - event_x(e.at) < 15.0).max(1);
                painter.vline(x, plot.y_range(), Stroke::new(1.0, WARN.linear_multiply(0.7)));
                if count == 1 {
                    painter.circle_filled(pos2(x, plot.top() + 4.0), 3.0, WARN);
                } else {
                    painter.text(pos2(x, plot.top()), egui::Align2::CENTER_TOP, count.to_string(), font.clone(), WARN);
                }
                if response.hover_pos().is_some_and(|p| plot.contains(p) && (p.x - x).abs() <= 7.5) {
                    nearby = &rest[..count];
                }
                rest = &rest[count..];
            }
        }

        pointed = if !plot_ready {
            None
        } else {
            response.hover_pos().and_then(|pointer| {
                if dashboard {
                    if !plot.contains(pointer) {
                        return None;
                    }
                    // A missing interval has no tooltip, even on a densely packed month view.
                    let elapsed = ((pointer.x - plot.left()) / plot.width() * span) as i64;
                    let at = chart.from + elapsed / chart.step * chart.step;
                    return chart.points.binary_search_by_key(&at, |p| p.at).ok().map(|i| &chart.points[i]);
                }
                chart
                    .points
                    .iter()
                    .min_by(|a, b| (x(a) - pointer.x).abs().total_cmp(&(x(b) - pointer.x).abs()))
            })
        };
        if visible && plot_ready {
            if let Some(point) = pointed {
                painter.vline(x(point), plot.y_range(), Stroke::new(1.0, MUTED));
                painter.circle_filled(pos2(x(point), y(point)), 3.0, colour);
            }
        }
    }
    // A picture to a screen reader, with its place on screen, named by what it shows. Built lazily so
    // non-screen-reader frames avoid allocating the description string.
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::accesskit::Role::Image,
            true,
            format!("{name} over the last {range_name}: {summary}"),
        )
    });
    response.ctx.accesskit_node_builder(response.id, |node| {
        node.set_label(format!("{name} over the last {range_name}: {summary}"));
    });
    if !nearby.is_empty() {
        response.on_hover_ui_at_pointer(|ui| {
            for event in nearby.iter().take(6) {
                ui.label(event_label(event));
            }
            if nearby.len() > 6 {
                ui.label(format!("{} more in the event list", nearby.len() - 6));
            }
        });
    } else if let Some(point) = pointed {
        response.on_hover_ui_at_pointer(|ui| {
            let time = when(point.at, "%-d %b %H:%M");
            let value = shown(metric, point.values[metric]);
            let label = if chart.step > 60 {
                let end = when(point.at.saturating_add(chart.step).min(chart.to), "%-d %b %H:%M");
                format!("{time} to {end}\n{name} sampled peak: {value}")
            } else {
                format!("{time}\n{name}: {value}")
            };
            ui.label(label);
        });
    }
    if !dashboard {
        ui.label(RichText::new(summary).color(MUTED).size(scale::SMALL));
    }
}

/// A single triangle strip per uninterrupted run. No gradient texture or animation.
fn fill_line(painter: &egui::Painter, line: &[egui::Pos2], bottom: f32, colour: Color32) {
    let mut mesh = egui::Mesh::default();
    mesh.vertices.reserve(2 * line.len());
    mesh.indices.reserve(6 * (line.len() - 1));
    for (i, &top) in line.iter().enumerate() {
        mesh.colored_vertex(top, colour.linear_multiply(0.18));
        mesh.colored_vertex(pos2(top.x, bottom), colour.linear_multiply(0.01));
        if i > 0 {
            let n = (i * 2) as u32;
            mesh.add_triangle(n - 2, n - 1, n);
            mesh.add_triangle(n, n - 1, n + 1);
        }
    }
    painter.add(mesh);
}
