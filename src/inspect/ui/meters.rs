// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{BTreeMap, BTreeSet};

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{HighlightSpacing, List, ListItem, ListState, Paragraph},
};

use super::{
    Direction, End, Freshness, Graph, Id, KeyCode, Meter, Node, NodeKey, Pin, Route, Stage, View,
    clean, has_user_control, stream_label, truncate, value, volume_level,
};

const LUFS_FLOOR: f32 = -60.0;
const LUFS_CEILING: f32 = 0.0;
const ARROW: &str = " → ";
const CURSOR: &str = "› ";

#[derive(Clone, Copy)]
struct MeterStyle {
    bars: usize,
    verbose: bool,
}

impl MeterStyle {
    fn for_width(width: usize) -> Self {
        Self {
            bars: match width {
                120.. => 8,
                76.. => 2,
                _ => 0,
            },
            verbose: width >= 120,
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum RowKey {
    Device(Direction, NodeKey),
    Stream(NodeKey),
}

struct DeviceRow<'a> {
    direction: Direction,
    node: &'a Node,
    monitored: bool,
}

struct StreamRow<'a> {
    direction: Direction,
    app: &'a Node,
    endpoint: Option<&'a Node>,
    other_endpoints: usize,
    reading: StreamReading<'a>,
}

enum StreamReading<'a> {
    Meter(Meter<'a>),
    MissingStatus,
    Unmetered,
}

struct MeterRows<'a> {
    devices: Vec<DeviceRow<'a>>,
    streams: Vec<StreamRow<'a>>,
}

impl MeterRows<'_> {
    fn keys(&self) -> impl Iterator<Item = RowKey> + '_ {
        self.devices
            .iter()
            .map(|row| RowKey::Device(row.direction, row.node.key))
            .chain(self.streams.iter().map(|row| RowKey::Stream(row.app.key)))
    }

    fn len(&self) -> usize {
        self.devices.len() + self.streams.len()
    }
}

#[derive(Default)]
pub(super) struct Meters {
    selected: Option<(Option<u64>, RowKey)>,
    index: usize,
    devices: ListState,
    streams: ListState,
    device_height: usize,
    stream_height: usize,
}

impl Meters {
    fn index(&self, graph: &Graph, rows: &MeterRows<'_>) -> usize {
        match self.selected {
            Some((core, key)) if core == graph.cookie => rows
                .keys()
                .position(|row| row == key)
                .unwrap_or(self.index)
                .min(rows.len().saturating_sub(1)),
            _ if !rows.streams.is_empty() => rows.devices.len(),
            _ => 0,
        }
    }

    pub(super) fn key(
        &mut self,
        code: KeyCode,
        view: &View,
        stage: Stage,
        pins: &mut [Option<Pin>; 2],
    ) {
        if !matches!(
            code,
            KeyCode::Down
                | KeyCode::Up
                | KeyCode::PageDown
                | KeyCode::PageUp
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::Char('j' | 'k' | '1' | '2')
        ) {
            return;
        }
        let Some(graph) = view.graph.graph.as_deref() else {
            return;
        };
        let rows = meter_rows(view, graph);
        if rows.len() == 0 {
            return;
        }
        let index = self.index(graph, &rows);
        let stream = index.checked_sub(rows.devices.len());
        let height = if stream.is_some() {
            self.stream_height
        } else {
            self.device_height
        }
        .max(1);
        let next = match code {
            KeyCode::Down | KeyCode::Char('j') => index + 1,
            KeyCode::Up | KeyCode::Char('k') => index.saturating_sub(1),
            KeyCode::PageDown => index + height,
            KeyCode::PageUp => index.saturating_sub(height),
            KeyCode::Home => 0,
            KeyCode::End => rows.len() - 1,
            KeyCode::Char(slot @ ('1' | '2')) => {
                if let Some(row) = stream.map(|index| &rows.streams[index])
                    && let StreamReading::Meter(meter) = &row.reading
                {
                    pins[usize::from(slot == '2')] = Some(Pin::new(meter, row.app, stage));
                }
                index
            }
            _ => index,
        }
        .min(rows.len() - 1);
        self.select(graph, &rows, next);
    }

    fn select(&mut self, graph: &Graph, rows: &MeterRows<'_>, index: usize) {
        self.index = index;
        self.selected = rows.keys().nth(index).map(|key| (graph.cookie, key));
    }

    pub(super) fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, view: &View, graph: &Graph) {
        let rows = meter_rows(view, graph);
        let index = self.index(graph, &rows);
        self.select(graph, &rows, index);
        let legend_lines = if area.width >= 76 {
            vec![
                Line::raw("In / Out LUFS (−60…0) · Out before downstream volume"),
                Line::raw(
                    "G applied gain · L limiter reduction · N native volume · U downstream volume",
                ),
            ]
        } else if area.width >= 46 {
            vec![
                Line::raw("In/Out LUFS −60…0 · Out pre-user"),
                Line::raw("G gain · L limiter · N native · U downstream"),
            ]
        } else {
            vec![Line::raw("In/Out LUFS −60…0 · Out pre-user")]
        };
        let legend_height = area.height.saturating_sub(4).min(legend_lines.len() as u16);
        let headings = if area.height >= 3 {
            2
        } else {
            area.height.min(1)
        };
        let body_height = area.height - legend_height - headings;
        let device_limit = if body_height >= 2 {
            if rows.streams.is_empty() {
                body_height - 1
            } else {
                (body_height / 3).max(1)
            }
        } else if rows.streams.is_empty() || index < rows.devices.len() {
            body_height
        } else {
            0
        };
        let device_height = usize::from(device_limit).min(rows.devices.len().max(1)) as u16;
        let stream_height = body_height - device_height;
        let [legend, devices_title, devices, streams_title, streams] = Layout::vertical([
            Constraint::Length(legend_height),
            Constraint::Length(u16::from(
                headings == 2 || (headings == 1 && device_height > 0),
            )),
            Constraint::Length(device_height),
            Constraint::Length(u16::from(
                headings == 2 || (headings == 1 && device_height == 0),
            )),
            Constraint::Length(stream_height),
        ])
        .areas(area);
        frame.render_widget(
            Paragraph::new(legend_lines).style(Style::new().fg(Color::Gray)),
            legend,
        );
        let title_style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
        frame.render_widget(Paragraph::new("Devices").style(title_style), devices_title);
        frame.render_widget(
            Paragraph::new("Applications · P playback · C capture").style(title_style),
            streams_title,
        );

        self.device_height = usize::from(devices.height);
        self.stream_height = usize::from(streams.height);
        let width = usize::from(area.width).saturating_sub(Span::raw(CURSOR).width());
        let meter_style = MeterStyle::for_width(width);
        draw_list(
            frame,
            devices,
            rows.devices.iter().map(|row| row.line(width)),
            (index < rows.devices.len()).then_some(index),
            &mut self.devices,
            "No devices",
        );
        draw_list(
            frame,
            streams,
            rows.streams
                .iter()
                .map(|row| row.line(view, width, meter_style)),
            index
                .checked_sub(rows.devices.len())
                .filter(|_| !rows.streams.is_empty()),
            &mut self.streams,
            "No applications",
        );
    }
}

fn draw_list(
    frame: &mut Frame<'_>,
    area: Rect,
    rows: impl ExactSizeIterator<Item = Line<'static>>,
    selected: Option<usize>,
    state: &mut ListState,
    empty: &'static str,
) {
    if rows.len() == 0 {
        *state = ListState::default();
        frame.render_widget(Paragraph::new(empty), area);
        return;
    }
    if area.is_empty() {
        return;
    }
    // Ratatui resets the offset on deselection. Keep each section where the user left it.
    let offset = state
        .offset()
        .min(rows.len().saturating_sub(usize::from(area.height)));
    state.select(selected);
    *state.offset_mut() = offset;
    frame.render_stateful_widget(
        List::new(rows.map(ListItem::new))
            .highlight_spacing(HighlightSpacing::Always)
            .highlight_symbol(CURSOR)
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
        area,
        state,
    );
}

fn meter_rows<'a>(view: &'a View, graph: &'a Graph) -> MeterRows<'a> {
    let devices = [Direction::Playback, Direction::Capture]
        .into_iter()
        .flat_map(|direction| {
            graph
                .nodes
                .values()
                .filter(move |node| node.endpoint(direction))
                .map(move |node| DeviceRow {
                    direction,
                    node,
                    monitored: direction == Direction::Playback
                        && graph
                            .groups
                            .contains_key(&(Direction::Capture, Some(node.key.id))),
                })
        })
        .collect();

    let mut paths_by_stream = BTreeMap::<_, Vec<_>>::new();
    for (&(direction, _), routes) in &graph.groups {
        for route in routes {
            if graph.nodes[&route.stream].direction() == Some(direction) {
                paths_by_stream.entry(route.stream).or_default().push(route);
            }
        }
    }
    let mut streams: Vec<_> = graph
        .nodes
        .values()
        .filter_map(|app| {
            let direction = app.direction()?;
            let paths = paths_by_stream
                .get(&app.key.id)
                .map_or(&[][..], Vec::as_slice);
            let endpoints: BTreeSet<_> = paths
                .iter()
                .filter_map(|route| endpoint_id(route))
                .collect();
            let matched = view.meter(app.key.id).and_then(|meter| {
                let route = paths
                    .iter()
                    .copied()
                    .filter(|route| meter.on_route(route))
                    .min_by_key(|route| endpoint_id(route).is_none())?;
                Some((route, meter))
            });
            let endpoint = matched
                .as_ref()
                .and_then(|(route, _)| endpoint_id(route))
                .or_else(|| endpoints.first().copied());
            let reading = if let Some((_, meter)) = matched {
                StreamReading::Meter(meter)
            } else if paths.iter().any(|route| {
                let neighbor = match direction {
                    Direction::Playback => route.nodes.get(1),
                    Direction::Capture => route.nodes.iter().rev().nth(1),
                };
                neighbor.is_some_and(|id| graph.nodes[id].is_normalizer_for(direction, app.key.id))
            }) {
                StreamReading::MissingStatus
            } else {
                StreamReading::Unmetered
            };
            Some(StreamRow {
                direction,
                app,
                endpoint: endpoint.map(|id| &graph.nodes[&id]),
                other_endpoints: endpoints.len().saturating_sub(1),
                reading,
            })
        })
        .collect();
    streams.sort_by_key(|row| (row.app.app.as_str(), row.direction, row.app.key));
    MeterRows { devices, streams }
}

fn endpoint_id(route: &Route) -> Option<Id> {
    match route.end {
        End::Endpoint(id) => Some(id),
        _ => None,
    }
}

impl DeviceRow<'_> {
    fn line(&self, width: usize) -> Line<'static> {
        let meter = match self.direction {
            Direction::Playback => "mix unmetered",
            Direction::Capture => "source unmetered",
        };
        let prefix = format!("{} · ", self.direction.name());
        let label = clean(&self.node.label);
        let level = volume_level(&self.node.volume);
        let mute = match self.node.volume.mute {
            Some(true) => "muted",
            Some(false) => "unmuted",
            None => "mute —",
        };
        let master = level.as_deref().unwrap_or("level —");
        let tail = format!(" · master {master} · {mute} · {meter}");
        let full_width = Span::raw(prefix.as_str()).width() + Span::raw(tail.as_str()).width();
        if width.saturating_sub(full_width) >= 4 {
            let monitor = " · monitor in use";
            let monitor = if self.monitored
                && full_width + Span::raw(label.as_str()).width() + Span::raw(monitor).width()
                    <= width
            {
                monitor
            } else {
                ""
            };
            let label = truncate(&label, width - full_width);
            return Line::raw(format!("{prefix}{label}{tail}{monitor}"));
        }

        let direction = match self.direction {
            Direction::Playback => "Out",
            Direction::Capture => "In",
        };
        let level = level.as_deref().unwrap_or("—");
        let mute = if self.node.volume.mute.is_some() {
            format!(" {mute}")
        } else {
            String::new()
        };
        let tail = format!(" {level}{mute} · {meter}");
        let prefix = format!("{direction} ");
        let width = width.saturating_sub(Span::raw(tail.as_str()).width() + prefix.len());
        Line::raw(format!("{prefix}{}{tail}", truncate(&label, width)))
    }
}

impl StreamRow<'_> {
    fn line(&self, view: &View, width: usize, meter_style: MeterStyle) -> Line<'static> {
        let direction = match self.direction {
            Direction::Playback => "P ",
            Direction::Capture => "C ",
        };
        let width = width.saturating_sub(direction.len());
        let arrow_width = Span::raw(ARROW).width();
        let id = self.app.key.id;
        let app_minimum = id.to_string().len() + 5;
        let signal_width = width.saturating_sub(app_minimum + arrow_width);
        let endpoint = self.endpoint.map(|node| clean(&node.label));
        let extra = if self.other_endpoints == 0 {
            String::new()
        } else {
            format!(" +{}", self.other_endpoints)
        };
        let endpoint_reserve = endpoint.as_deref().map_or(0, |label| {
            Span::raw(label).width().clamp(4, 12) + arrow_width + extra.len()
        });
        let migrated =
            matches!(&self.reading, StreamReading::Meter(meter) if has_user_control(meter.status));
        let native = (!migrated)
            .then(|| {
                control_level(
                    channel_level_range(&self.app.volume.gain),
                    self.app.volume.mute,
                )
            })
            .flatten();
        let (signal, native) = if let StreamReading::Meter(meter) = &self.reading {
            dsp_line(meter, native.as_deref(), signal_width, meter_style)
        } else {
            let label = if matches!(self.reading, StreamReading::MissingStatus) {
                "meter status missing"
            } else {
                "unmetered"
            };
            let signal = Line::styled(label, Style::new().fg(Color::Gray));
            let native = native
                .map(|level| format!(" N {level}"))
                .filter(|level| Span::raw(level.as_str()).width() + signal.width() <= signal_width);
            (signal, native)
        };

        let native = native.unwrap_or_default();
        let app_width =
            width.saturating_sub(signal.width() + arrow_width + Span::raw(native.as_str()).width());
        let label_width = if app_width >= app_minimum + endpoint_reserve {
            app_width - endpoint_reserve
        } else {
            app_width
        };
        let label = stream_label(&self.app.app_label, id, label_width);
        let endpoint_width =
            app_width.saturating_sub(Span::raw(label.as_str()).width() + arrow_width);
        let endpoint = endpoint.and_then(|label| {
            let label_width = endpoint_width.saturating_sub(extra.len());
            (label_width >= 4).then(|| format!("{}{extra}", truncate(&label, label_width)))
        });
        let app = Span::styled(
            format!("{label}{native}"),
            Style::new().add_modifier(Modifier::BOLD),
        );
        let mut spans = vec![Span::raw(direction)];
        match self.direction {
            Direction::Playback => {
                spans.extend([app, Span::raw(ARROW)]);
                spans.extend(signal.spans);
                if let Some(endpoint) = endpoint {
                    spans.extend([Span::raw(ARROW), Span::raw(endpoint)]);
                }
            }
            Direction::Capture => {
                if let Some(endpoint) = endpoint {
                    spans.extend([Span::raw(endpoint), Span::raw(ARROW)]);
                }
                spans.extend(signal.spans);
                spans.extend([Span::raw(ARROW), app]);
            }
        }
        let mut line = Line::from(spans);
        if matches!(self.reading, StreamReading::Unmetered) {
            let status = view.route_status(self.app.key, None);
            let reason = format!(" · {}", clean(&status));
            if status != "unmanaged"
                && line.width() + Span::raw(reason.as_str()).width() <= width + direction.len()
            {
                line.spans
                    .push(Span::styled(reason, Style::new().fg(Color::Gray)));
            }
        }
        line
    }
}

fn channel_level_range(channels: &[f64]) -> Option<String> {
    let first = *channels.first()?;
    let (low, high) = channels
        .iter()
        .copied()
        .fold((first, first), |(low, high), level| {
            (low.min(level), high.max(level))
        });
    let percent = |level: f64| {
        let percent = (level.cbrt() * 100.0).round();
        if percent > 999.0 {
            "999+".to_owned()
        } else {
            format!("{percent:.0}")
        }
    };
    let (low, high) = (percent(low), percent(high));
    Some(if low == high {
        format!("{low}%")
    } else {
        format!("{low}-{high}%")
    })
}

fn control_level(level: Option<String>, muted: Option<bool>) -> Option<String> {
    match (level, muted) {
        (Some(level), Some(true)) => Some(format!("{level} muted")),
        (Some(level), _) => Some(level),
        (None, Some(true)) => Some("muted".to_owned()),
        (None, Some(false)) => Some("unmuted".to_owned()),
        (None, None) => None,
    }
}

fn dsp_line(
    meter: &Meter<'_>,
    native: Option<&str>,
    width: usize,
    style: MeterStyle,
) -> (Line<'static>, Option<String>) {
    let stream = meter.status;
    let user = control_level(
        stream
            .user_volume
            .filter(|value| value.is_finite())
            .map(|value| format!("{:.0}%", value * 100.0)),
        stream.user_muted,
    );
    let compact_user = user.as_ref().map(|level| format!("{ARROW}U {level}"));
    let compact_native = native.map(|level| format!(" N {level}"));
    match meter.freshness {
        Freshness::Repeated | Freshness::Unavailable => {
            let status = if meter.freshness == Freshness::Repeated {
                "stale meter"
            } else {
                "meter unavailable"
            };
            let user = compact_user.as_deref().unwrap_or_default();
            let native_width = compact_native
                .as_deref()
                .map_or(0, |text| Span::raw(text).width());
            let label = format!("{status}{user}");
            let style = Style::new().fg(Color::Gray);
            if Span::raw(label.as_str()).width() + native_width <= width {
                return (Line::styled(label, style), compact_native);
            }
            return (Line::styled(truncate(status, width), style), None);
        }
        Freshness::Fresh | Freshness::Silent => {}
    }

    let gain = stream.gain_db;
    let gain = if gain.is_finite() {
        format!("{gain:+.1}")
    } else {
        value(None)
    };
    let limiter = value(Some(stream.limiter_db));
    let verbose = format!("{ARROW}Gain {gain} dB{ARROW}Lim {limiter} dB{ARROW}");
    let compact = format!("{ARROW}G {gain}dB L {limiter}dB{ARROW}");
    let verbose_user = user.as_ref().map(|level| format!("{ARROW}User {level}"));
    let verbose_native = native.map(|level| format!(" Native {level}"));
    let silent = meter.freshness == Freshness::Silent;
    let observed_output = if silent { None } else { stream.output_lufs };
    let reading = |bars, units, controls: &str, user: Option<&str>| {
        Line::from(vec![
            lufs("In", stream.source_lufs, silent, bars, units),
            Span::raw(controls.to_owned()),
            lufs("Out", observed_output, false, bars, units),
            Span::raw(user.unwrap_or_default().to_owned()),
        ])
    };
    if style.verbose {
        let line = reading(style.bars, true, &verbose, verbose_user.as_deref());
        let native_width = verbose_native
            .as_deref()
            .map_or(0, |text| Span::raw(text).width());
        if line.width() + native_width <= width {
            return (line, verbose_native);
        }
    }
    let native_width = compact_native
        .as_deref()
        .map_or(0, |text| Span::raw(text).width());
    let line = reading(style.bars, false, &compact, compact_user.as_deref());
    if line.width() + native_width <= width {
        return (line, compact_native);
    }
    let labeled = reading(style.bars, false, ARROW, None);
    if labeled.width() <= width {
        return (labeled, None);
    }
    let source = if silent {
        "silence".to_owned()
    } else {
        value(stream.source_lufs)
    };
    let output = value(observed_output);
    (Line::raw(format!("{source}→{output}")), None)
}

fn lufs(
    label: &str,
    measured: Option<f32>,
    silent: bool,
    bar_width: usize,
    units: bool,
) -> Span<'static> {
    if silent {
        return Span::styled(format!("{label} silence"), Style::new().fg(Color::Green));
    }
    let unit = if units { " LUFS" } else { "" };
    let mut text = format!("{label} {}{unit}", value(measured));
    if let Some(lufs) = measured.filter(|value| value.is_finite())
        && bar_width > 0
    {
        let fraction = ((lufs - LUFS_FLOOR) / (LUFS_CEILING - LUFS_FLOOR)).clamp(0.0, 1.0);
        let filled = (fraction * bar_width as f32).round() as usize;
        text.push(' ');
        text.push_str(&"█".repeat(filled));
        text.push_str(&"░".repeat(bar_width - filled));
    }
    Span::styled(text, Style::new().fg(Color::Green))
}
