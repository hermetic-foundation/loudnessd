// SPDX-License-Identifier: AGPL-3.0-or-later

mod meters;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use loudnessd::status::{DaemonStatus, StreamStatus};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    symbols::Marker,
    text::{Line, Span},
    widgets::{Axis, Block, Chart, Dataset, GraphType, List, ListItem, ListState, Paragraph, Wrap},
};

use self::meters::Meters;
use super::{
    graph::{Direction, End, Graph, Id, Node, NodeKey, Route, Volume},
    history::{Freshness, History, Stage, StreamKey, WINDOW, has_user_control},
    poll::{GraphUpdate, StatusPoll},
};

#[derive(Clone, Default)]
struct View {
    graph: GraphUpdate,
    status: Option<Arc<StatusView>>,
}

struct StatusView {
    result: Result<DaemonStatus, String>,
    graph: Option<Arc<Graph>>,
    observed: HashMap<Id, (StreamKey, Freshness)>,
}

struct Meter<'a> {
    key: StreamKey,
    freshness: Freshness,
    status: &'a StreamStatus,
}

impl Meter<'_> {
    fn on_route(&self, route: &Route) -> bool {
        self.status
            .filter_node_id
            .is_some_and(|filter| route.nodes.contains(&filter))
    }
}

impl View {
    fn meter(&self, id: Id) -> Option<Meter<'_>> {
        if self.graph.error.is_some() {
            return None;
        }
        let graph = self.graph.graph.as_deref()?;
        let status = self.status.as_deref()?;
        let daemon = status.result.as_ref().ok()?;
        let (key, freshness) = *status.observed.get(&id)?;
        let stream = daemon.streams.iter().find(|stream| stream.node_id == id)?;
        (StreamKey::resolve(graph, daemon, stream) == Some(key)).then_some(Meter {
            key,
            freshness,
            status: stream,
        })
    }

    fn route_status(&self, node: NodeKey, meter: Option<&Meter<'_>>) -> String {
        if let Some(meter) = meter {
            let reading = match meter.freshness {
                Freshness::Fresh => "fresh meter",
                Freshness::Silent => "processed silence",
                Freshness::Repeated => "stale meter",
                Freshness::Unavailable => "meter unavailable",
            };
            let error = meter
                .status
                .filter_error
                .as_deref()
                .map_or_else(String::new, |error| format!(" · {error}"));
            return format!(
                "{:?} · {} · {reading}{error}",
                meter.status.route,
                meter
                    .status
                    .filter_state
                    .as_deref()
                    .unwrap_or("filter state unavailable"),
            );
        }
        let Some(view) = self.status.as_deref() else {
            return "daemon status pending".to_owned();
        };
        let Ok(daemon) = &view.result else {
            return "daemon status unavailable".to_owned();
        };
        let current = self.graph.graph.as_deref();
        let comparable = self.graph.error.is_none()
            && view.graph.as_deref().is_some_and(|previous| {
                current.is_some_and(|graph| {
                    graph.cookie == previous.cookie
                        && node.serial.is_some()
                        && previous
                            .nodes
                            .get(&node.id)
                            .is_some_and(|previous| previous.key == node)
                })
            });
        if !comparable {
            return "daemon route unconfirmed".to_owned();
        }
        if daemon
            .streams
            .iter()
            .any(|stream| stream.node_id == node.id)
        {
            return "daemon filter unconfirmed".to_owned();
        }
        if let Some(skipped) = daemon
            .skipped_streams
            .iter()
            .find(|stream| stream.node_id == node.id)
        {
            return format!("unmanaged · {}", skipped.reason);
        }
        "unmanaged".to_owned()
    }
}

#[derive(Clone)]
struct Pin {
    key: StreamKey,
    stage: Stage,
    app: String,
    id: Id,
}

impl Pin {
    fn new(meter: &Meter<'_>, node: &Node, stage: Stage) -> Self {
        Self {
            key: meter.key,
            stage,
            app: node.app_label.clone(),
            id: node.key.id,
        }
    }

    fn title(&self, number: usize, width: u16, bounds: &str) -> String {
        let start = format!("{number} · ");
        let end = format!(" · {}{bounds}", self.stage.axis());
        let name_width = usize::from(width).saturating_sub(
            2 + Span::raw(start.as_str()).width() + Span::raw(end.as_str()).width(),
        );
        let label = stream_label(&self.app, self.id, name_width);
        format!("{start}{label}{end}")
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct GroupKey(Direction, Option<NodeKey>);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum RowKey {
    Endpoint(GroupKey),
    App(GroupKey, String),
    Stream(GroupKey, NodeKey),
    Path(GroupKey, NodeKey, Vec<NodeKey>),
}

struct Row<'a> {
    key: RowKey,
    label: String,
    paths: Vec<&'a Route>,
}

#[derive(Default)]
pub(super) struct Ui {
    live: View,
    frozen: Option<(View, History, Duration)>,
    history: History,
    history_page: bool,
    routes_page: bool,
    meters: Meters,
    pins: [Option<Pin>; 2],
    stage: Stage,
    toggles: HashSet<RowKey>,
    selected: Option<RowKey>,
    row: usize,
    list: ListState,
    list_height: usize,
    column: usize,
    columns: usize,
    ports: bool,
    dsp_expanded: bool,
}

impl Ui {
    pub(super) fn graph(&mut self, update: GraphUpdate) {
        self.live.graph = update;
    }

    pub(super) fn status(&mut self, poll: StatusPoll) {
        let pinned: Vec<_> = self.pins.iter().flatten().map(|pin| pin.key).collect();
        let observed = if let (Some(graph), Ok(daemon)) = (&poll.graph, &poll.result) {
            self.history.observe(poll.time, graph, daemon, &pinned)
        } else {
            self.history.prune(poll.time);
            HashMap::new()
        };
        self.live.status = Some(Arc::new(StatusView {
            result: poll.result,
            graph: poll.graph,
            observed,
        }));
    }

    fn view(&self) -> View {
        self.frozen
            .as_ref()
            .map_or(&self.live, |(view, _, _)| view)
            .clone()
    }

    fn selected_row(&self, rows: &[Row<'_>]) -> usize {
        self.selected
            .as_ref()
            .and_then(|key| rows.iter().position(|row| row.key == *key))
            .unwrap_or_else(|| self.row.min(rows.len().saturating_sub(1)))
    }

    pub(super) fn key(&mut self, key: KeyEvent, now: Duration) -> bool {
        if key.code == KeyCode::Char('q')
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            return true;
        }
        match key.code {
            KeyCode::Tab => self.history_page = !self.history_page,
            KeyCode::Char('r') if !self.history_page => self.routes_page = !self.routes_page,
            KeyCode::Char(' ') => {
                self.frozen = if self.frozen.is_some() {
                    None
                } else {
                    Some((self.live.clone(), self.history.clone(), now))
                };
            }
            KeyCode::Char('s') => self.stage = self.stage.next(),
            KeyCode::Char('p') => self.ports = !self.ports,
            KeyCode::Char('d') => {
                self.dsp_expanded = !self.dsp_expanded;
                self.column = 0;
            }
            KeyCode::Char('!') => self.pins[0] = None,
            KeyCode::Char('@') => self.pins[1] = None,
            _ if self.history_page => {}
            _ if self.routes_page => self.route_key(key.code),
            _ => {
                let view = self.view();
                self.meters.key(key.code, &view, self.stage, &mut self.pins);
            }
        }
        false
    }

    fn route_key(&mut self, code: KeyCode) {
        let view = self.view();
        let Some(graph) = view.graph.graph.as_deref() else {
            return;
        };
        let rows = rows(graph, &self.toggles);
        let index = self.selected_row(&rows);
        let Some(selected) = rows.get(index) else {
            return;
        };
        let next = match code {
            KeyCode::Down | KeyCode::Char('j') => index + 1,
            KeyCode::Up | KeyCode::Char('k') => index.saturating_sub(1),
            KeyCode::PageDown => index + self.list_height,
            KeyCode::PageUp => index.saturating_sub(self.list_height),
            KeyCode::Home => 0,
            KeyCode::End => rows.len() - 1,
            KeyCode::Left => {
                self.column = self.column.saturating_sub(1);
                index
            }
            KeyCode::Right => {
                self.column = (self.column + 1).min(self.columns.saturating_sub(1));
                index
            }
            KeyCode::Enter if !matches!(selected.key, RowKey::Path(..)) => {
                if !self.toggles.remove(&selected.key) {
                    if self.toggles.len() >= 2048 {
                        self.toggles.clear();
                    }
                    self.toggles.insert(selected.key.clone());
                }
                index
            }
            KeyCode::Char(slot @ ('1' | '2')) => {
                let slot = usize::from(slot == '2');
                if let Some(route) = selected.paths.first()
                    && let Some(meter) = view.meter(route.stream)
                    && meter.on_route(route)
                {
                    let node = &graph.nodes[&route.stream];
                    self.pins[slot] = Some(Pin::new(&meter, node, self.stage));
                }
                index
            }
            _ => index,
        }
        .min(rows.len() - 1);
        if self.selected.as_ref() != Some(&rows[next].key)
            && !matches!(code, KeyCode::Left | KeyCode::Right)
        {
            self.column = 0;
        }
        self.row = next;
        self.selected = Some(rows[next].key.clone());
    }

    pub(super) fn draw(&mut self, frame: &mut Frame<'_>, now: Duration) {
        let view = self.view();
        let [header, body, footer] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(0),
            Constraint::Length(2),
        ])
        .areas(frame.area());
        let graph_status = match (&view.graph.graph, &view.graph.error) {
            (Some(_), Some(error)) => format!("PipeWire stale · {error}"),
            (None, Some(error)) => format!("PipeWire unavailable · {error}"),
            (Some(_), None) => "PipeWire live".to_owned(),
            (None, None) => "PipeWire pending".to_owned(),
        };
        let daemon_status = match view.status.as_deref().map(|status| &status.result) {
            Some(Ok(daemon)) if daemon.enabled => format!(
                "daemon {} active / {} managed · {} skipped",
                daemon.active, daemon.managed, daemon.skipped
            ),
            Some(Ok(_)) => "daemon disabled".to_owned(),
            Some(Err(error)) => format!("daemon unavailable · {error}"),
            None => "daemon pending".to_owned(),
        };
        let mode = if self.history_page {
            "History"
        } else if self.routes_page {
            "Routes"
        } else {
            "Meters"
        };
        let frozen = if self.frozen.is_some() {
            " · FROZEN"
        } else {
            ""
        };
        frame.render_widget(
            Paragraph::new(vec![
                Line::styled(
                    clean(&format!(
                        "loudnessd inspect  ·  {mode}{frozen}  ·  {graph_status}"
                    )),
                    Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                ),
                Line::raw(clean(&daemon_status)),
            ]),
            header,
        );

        if self.history_page {
            self.draw_history(frame, body, now);
        } else if let Some(graph) = view.graph.graph.as_deref() {
            if self.routes_page {
                self.draw_routes(frame, body, &view, graph);
            } else {
                self.meters.draw(frame, body, &view, graph);
            }
        }
        let controls = match (self.history_page, self.routes_page, footer.width < 64) {
            (true, _, _) => [
                Line::raw("Tab back   !/@ clear pins"),
                Line::raw("Space freeze   q/Ctrl-C quit"),
            ],
            (false, true, true) => [
                Line::raw("r meters  ↑↓ select  Enter expand"),
                Line::raw("←→ stages  d DSP  p ports  Tab history"),
            ],
            (false, true, false) => [
                Line::raw("r meters   ↑↓ select   Enter expand   ←→ stages   d DSP   p ports"),
                Line::raw(format!(
                    "1/2 pin · s {}   Tab history   Space freeze   q quit",
                    self.stage.axis()
                )),
            ],
            (false, false, true) => [
                Line::raw("↑↓ select r routes Tab history q quit"),
                Line::raw("PgUp/PgDn scroll  1/2 pin  s stage"),
            ],
            (false, false, false) => [
                Line::raw("↑↓ select   r routes   Tab history   Space freeze   q/Ctrl-C quit"),
                Line::raw(format!(
                    "PgUp/PgDn scroll   1/2 pin   s stage · {}",
                    self.stage.axis()
                )),
            ],
        };
        frame.render_widget(
            Paragraph::new(controls.to_vec()).style(Style::new().fg(Color::Gray)),
            footer,
        );
    }

    fn draw_routes(&mut self, frame: &mut Frame<'_>, area: Rect, view: &View, graph: &Graph) {
        let rows = rows(graph, &self.toggles);
        let index = self.selected_row(&rows);
        let Some(selected) = rows.get(index) else {
            frame.render_widget(Paragraph::new("No audio endpoints or streams"), area);
            return;
        };
        if self.selected.as_ref() != Some(&selected.key) {
            self.column = 0;
        }
        self.selected = Some(selected.key.clone());
        self.row = index;
        let detail_height = if selected.paths.is_empty() {
            0
        } else if self.ports {
            11
        } else {
            9
        };
        let [browser, detail] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(detail_height)]).areas(area);
        self.list_height = browser.height.saturating_sub(2).max(1).into();
        self.list.select(Some(index));
        let items = rows.iter().map(|row| {
            let style = if matches!(row.key, RowKey::Endpoint(_)) {
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            ListItem::new(row.label.as_str()).style(style)
        });
        frame.render_stateful_widget(
            List::new(items)
                .block(Block::bordered().title("Endpoints and streams"))
                .highlight_symbol("› ")
                .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
            browser,
            &mut self.list,
        );
        if let Some(route) = selected.paths.first() {
            self.draw_path(frame, detail, view, graph, route, selected.paths.len());
        } else {
            self.columns = 0;
        }
    }

    fn draw_path(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        view: &View,
        graph: &Graph,
        route: &Route,
        branches: usize,
    ) {
        let route_meter = view.meter(route.stream);
        let meter = route_meter.as_ref().filter(|meter| meter.on_route(route));
        let cards = path_cards(graph, route, meter, self.ports, self.dsp_expanded);
        let stream = &graph.nodes[&route.stream];
        let status = if stream.direction().is_none() {
            "graph route · no application stream".to_owned()
        } else if meter.is_none() && route_meter.is_some() {
            "unmetered branch".to_owned()
        } else {
            view.route_status(stream.key, meter)
        };
        let [heading, strip] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
        let shown = usize::from((strip.width / 22).max(1));
        self.columns = cards.len().saturating_sub(shown) + 1;
        self.column = self.column.min(self.columns - 1);
        let branch = if branches > 1 {
            format!(" · branch 1/{branches} · Enter for paths")
        } else {
            String::new()
        };
        let end = (self.column + shown).min(cards.len());
        let scroll = format!(" · {}–{end}/{}", self.column + 1, cards.len());
        frame.render_widget(
            Paragraph::new(clean(&format!("Signal flow → {status}{branch}{scroll}"))),
            heading,
        );
        let visible = &cards[self.column..end];
        let constraints = visible
            .iter()
            .map(|_| Constraint::Ratio(1, visible.len() as u32));
        for (card, rect) in visible
            .iter()
            .zip(Layout::horizontal(constraints).split(strip).iter())
        {
            let block = Block::bordered()
                .title(card.title.as_str())
                .border_style(Style::new().fg(card.color));
            let text = card
                .lines
                .iter()
                .map(|line| Line::raw(clean(line)))
                .collect::<Vec<_>>();
            frame.render_widget(
                Paragraph::new(text).block(block).wrap(Wrap { trim: true }),
                *rect,
            );
        }
    }

    fn draw_history(&self, frame: &mut Frame<'_>, area: Rect, now: Duration) {
        let (history, now) = self
            .frozen
            .as_ref()
            .map_or((&self.history, now), |(_, history, now)| (history, *now));
        let [first, second, axis] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(area);
        for (index, (pin, rect)) in self.pins.iter().zip([first, second]).enumerate() {
            let number = index + 1;
            let Some(pin) = pin else {
                frame.render_widget(
                    Paragraph::new(
                        "Select a loudnessd stream on Meters, then choose a stage and pin it.",
                    )
                    .block(Block::bordered().title(format!("Pin {number}"))),
                    rect,
                );
                continue;
            };
            let points = history.points(pin.key, pin.stage, now);
            if points.is_empty() {
                frame.render_widget(
                    Paragraph::new("No fresh samples in this window")
                        .block(Block::bordered().title(pin.title(number, rect.width, ""))),
                    rect,
                );
                continue;
            }
            let (low, high) = points.iter().fold(
                (f64::INFINITY, f64::NEG_INFINITY),
                |(low, high), &(_, y)| (low.min(y), high.max(y)),
            );
            let low = low.floor().min(high.ceil() - 1.0);
            let high = high.ceil().max(low + 1.0);
            let color = if index == 0 {
                Color::Cyan
            } else {
                Color::Yellow
            };
            let samples = Dataset::default()
                .data(&points)
                .marker(Marker::Braille)
                .graph_type(GraphType::Scatter)
                .style(Style::new().fg(color));
            let chart = Chart::new(vec![samples])
                .block(Block::bordered().title(pin.title(
                    number,
                    rect.width,
                    &format!("  [{low:.0}, {high:.0}]"),
                )))
                .x_axis(Axis::default().bounds([-WINDOW.as_secs_f64(), 0.0]))
                .y_axis(Axis::default().bounds([low, high]));
            frame.render_widget(chart, rect);
        }
        let [left, center, right] = Layout::horizontal([
            Constraint::Length(8),
            Constraint::Min(0),
            Constraint::Length(7),
        ])
        .areas(axis);
        frame.render_widget(Paragraph::new(" -120 s"), left);
        frame.render_widget(
            Paragraph::new("Monotonic poll time · LUFS gaps include silence or missing readings")
                .centered(),
            center,
        );
        frame.render_widget(Paragraph::new("now ").right_aligned(), right);
    }
}

fn rows<'a>(graph: &'a Graph, toggles: &HashSet<RowKey>) -> Vec<Row<'a>> {
    let mut rows = Vec::new();
    for (&(direction, endpoint), routes) in &graph.groups {
        let endpoint = endpoint.map(|id| &graph.nodes[&id]);
        let group = GroupKey(direction, endpoint.map(|node| node.key));
        let key = RowKey::Endpoint(group.clone());
        let expanded = !toggles.contains(&key);
        let label = endpoint.map_or_else(
            || "No endpoint".to_owned(),
            |node| {
                let signal = if direction == Direction::Playback {
                    "mix unmetered"
                } else {
                    "source unmetered"
                };
                format!(
                    "{} #{} · {signal} · master {}",
                    node.label,
                    node.key.id,
                    volume_label(&node.volume)
                )
            },
        );
        rows.push(Row {
            key,
            label: clean(&format!(
                "{} {} · {label}",
                expander(expanded),
                direction.name()
            )),
            paths: Vec::new(),
        });
        if !expanded {
            continue;
        }
        for (app, streams) in app_routes(graph, routes) {
            let node = &graph.nodes[streams.first_key_value().expect("app has a stream").0];
            let key = RowKey::App(group.clone(), app.to_owned());
            let expanded = toggles.contains(&key);
            let first_paths = streams.first_key_value().expect("app has a stream").1;
            let flow = if streams.len() == 1 && first_paths.len() == 1 && !expanded {
                let path = first_paths[0];
                format!("  {}", route_summary(graph, path))
            } else {
                String::new()
            };
            rows.push(Row {
                key,
                label: clean(&format!(
                    "  {} {} ({}){flow}",
                    expander(expanded),
                    node.app_label,
                    streams.len()
                )),
                paths: Vec::new(),
            });
            if !expanded {
                continue;
            }
            for (id, paths) in streams {
                let node = &graph.nodes[&id];
                let key = RowKey::Stream(group.clone(), node.key);
                let expanded = toggles.contains(&key);
                let branch_count = if paths.len() > 1 {
                    format!(" · {} paths", paths.len())
                } else {
                    format!("  {}", route_summary(graph, paths[0]))
                };
                rows.push(Row {
                    key,
                    label: clean(&format!(
                        "    {} #{} {}{branch_count}",
                        expander(expanded),
                        id,
                        node.label
                    )),
                    paths: paths.clone(),
                });
                if !expanded {
                    continue;
                }
                for (index, path) in paths.into_iter().enumerate() {
                    let keys = path.nodes.iter().map(|id| graph.nodes[id].key).collect();
                    let names = path
                        .nodes
                        .iter()
                        .map(|id| graph.nodes[id].label.as_str())
                        .collect::<Vec<_>>()
                        .join(" → ");
                    rows.push(Row {
                        key: RowKey::Path(group.clone(), node.key, keys),
                        label: clean(&format!(
                            "       {}. {names}{}",
                            index + 1,
                            end_label(path.end)
                        )),
                        paths: vec![path],
                    });
                }
            }
        }
    }
    rows
}

fn app_routes<'a>(
    graph: &'a Graph,
    routes: &'a [Route],
) -> BTreeMap<&'a str, BTreeMap<Id, Vec<&'a Route>>> {
    let mut apps = BTreeMap::<_, BTreeMap<_, Vec<_>>>::new();
    for route in routes {
        let node = &graph.nodes[&route.stream];
        apps.entry(node.app.as_str())
            .or_default()
            .entry(route.stream)
            .or_default()
            .push(route);
    }
    apps
}

fn route_summary(graph: &Graph, route: &Route) -> String {
    let names = route
        .nodes
        .iter()
        .map(|&id| {
            if id == route.stream {
                graph.nodes[&id].app_label.as_str()
            } else if route.end == End::Endpoint(id) {
                "device"
            } else {
                graph.nodes[&id].label.as_str()
            }
        })
        .collect::<Vec<_>>()
        .join(" → ");
    format!("{names}{}", end_label(route.end))
}

fn expander(expanded: bool) -> &'static str {
    if expanded { "▾" } else { "▸" }
}

fn end_label(end: End) -> &'static str {
    match end {
        End::Endpoint(_) => "",
        End::Unlinked => " · unlinked",
        End::OtherNode => " · no known endpoint",
        End::Cycle => " · cycle",
        End::Limit => " · path limit",
    }
}

struct Card {
    title: String,
    color: Color,
    lines: Vec<String>,
}

impl Card {
    fn new(title: &str, color: Color, lines: Vec<String>) -> Self {
        Self {
            title: title.to_owned(),
            color,
            lines,
        }
    }
}

fn path_cards(
    graph: &Graph,
    route: &Route,
    meter: Option<&Meter<'_>>,
    ports: bool,
    dsp_expanded: bool,
) -> Vec<Card> {
    let mut cards = Vec::new();
    for (index, &id) in route.nodes.iter().enumerate() {
        let node = &graph.nodes[&id];
        let first_card = cards.len();
        if let Some(meter) = meter.filter(|meter| meter.status.filter_node_id == Some(id)) {
            if dsp_expanded {
                cards.extend(dsp_cards(meter));
            } else {
                let output = (meter.freshness == Freshness::Fresh)
                    .then_some(meter.status.output_lufs)
                    .flatten();
                cards.push(Card::new(
                    "loudnessd",
                    Color::Green,
                    vec![if meter.freshness == Freshness::Silent {
                        "Silent input".to_owned()
                    } else {
                        format!("{} LUFS pre-user", value(output))
                    }],
                ));
            }
        } else if matches!(route.end, End::Endpoint(endpoint) if endpoint == id) {
            cards.push(Card::new(
                "Endpoint",
                Color::Cyan,
                vec![node.label.clone(), "See endpoint row".to_owned()],
            ));
        } else if id == route.stream && node.direction().is_some() {
            let mut lines = vec![node.label.clone(), "Unmetered".to_owned()];
            if !meter.is_some_and(|meter| has_user_control(meter.status)) {
                lines.push(format!("Node control {}", volume_label(&node.volume)));
            }
            cards.push(Card::new("Application", Color::DarkGray, lines));
        } else {
            cards.push(Card::new(
                "Graph node",
                Color::DarkGray,
                vec![format!("{} #{}", node.label, id), "Unmetered".to_owned()],
            ));
        }
        if index > 0 {
            let edge = &graph.edges[&(route.nodes[index - 1], id)];
            if !edge.inactive_states.is_empty() {
                let states = edge
                    .inactive_states
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                cards[first_card].lines.push(format!("Link: {states}"));
            }
            if ports {
                cards[first_card].lines.extend(
                    edge.ports
                        .iter()
                        .map(|(out, input)| format!("{out} → {input}")),
                );
            }
        }
    }
    cards
}

fn dsp_cards(meter: &Meter<'_>) -> Vec<Card> {
    let stream = meter.status;
    let reading = |metric| {
        matches!(meter.freshness, Freshness::Fresh | Freshness::Silent)
            .then_some(metric)
            .flatten()
    };
    let silent = meter.freshness == Freshness::Silent;
    let source = if silent {
        vec!["Silence".to_owned()]
    } else {
        vec![
            format!("{} LUFS", value(reading(stream.source_lufs))),
            format!(
                "{} LUFS momentary",
                value(reading(stream.source_momentary_lufs))
            ),
            format!("{} dBTP", value(reading(stream.source_peak_dbtp))),
        ]
    };
    let mut controller = vec![
        format!("{} dB gain", value(reading(Some(stream.gain_db)))),
        format!(
            "{} dB requested",
            value(reading(Some(stream.requested_gain_db)))
        ),
        format!(
            "{} s fast-cut hold",
            value(reading(Some(stream.fast_cut_hold_seconds)))
        ),
        format!(
            "{} LUFS ref / {:.1} target",
            value(reading(stream.reference_lufs)),
            stream.target_lufs
        ),
        format!(
            "{:?}{}",
            stream.control,
            if stream.gain_clamped && meter.freshness == Freshness::Fresh {
                " · clamped"
            } else {
                ""
            }
        ),
    ];
    if meter.freshness == Freshness::Unavailable {
        controller[4] = "Control telemetry unavailable".to_owned();
    }
    let limiter = vec![
        format!("{} dB reduction", value(reading(Some(stream.limiter_db)))),
        format!("{} dB max", value(reading(Some(stream.limiter_max_db)))),
        "Input level unmetered".to_owned(),
    ];
    let output = if silent {
        vec!["No fresh output reading".to_owned()]
    } else {
        vec![
            format!("{} LUFS", value(reading(stream.output_lufs))),
            format!("{} dBTP", value(reading(stream.output_peak_dbtp))),
        ]
    };
    let mut cards = vec![
        Card::new("Filter input", Color::Green, source),
        Card::new("Control / fast-cut", Color::Yellow, controller),
        Card::new("Limiter", Color::Yellow, limiter),
        Card::new("Pre-user output", Color::Green, output),
    ];
    if has_user_control(stream) {
        let level = stream.user_volume.map_or_else(
            || "level unavailable".to_owned(),
            |level| format!("{:.0}% level", 100.0 * level),
        );
        cards.push(Card::new(
            "Per-app volume",
            Color::DarkGray,
            vec![
                level,
                mute_label(stream.user_muted).to_owned(),
                "Post-user unmetered".to_owned(),
            ],
        ));
    }
    cards
}

fn value(metric: Option<f32>) -> String {
    metric
        .filter(|metric| metric.is_finite())
        .map_or_else(|| "—".to_owned(), |metric| format!("{metric:.1}"))
}

fn mute_label(mute: Option<bool>) -> &'static str {
    match mute {
        Some(true) => "muted",
        Some(false) => "unmuted",
        None => "mute unavailable",
    }
}

fn volume_label(volume: &Volume) -> String {
    let level = volume_level(volume).unwrap_or_else(|| "level unavailable".to_owned());
    format!("{level} · {}", mute_label(volume.mute))
}

fn volume_level(volume: &Volume) -> Option<String> {
    let level = match volume.gain.as_slice() {
        [] => return None,
        [first, remaining @ ..]
            if remaining
                .iter()
                .all(|level| (*level - first).abs() < 0.000001) =>
        {
            format!("{:.0}%", 100.0 * first.cbrt())
        }
        channels => channels
            .iter()
            .map(|level| format!("{:.0}%", 100.0 * level.cbrt()))
            .collect::<Vec<_>>()
            .join("/"),
    };
    Some(level)
}

fn stream_label(app: &str, id: Id, width: usize) -> String {
    let id = format!("#{id}");
    let app = truncate(&clean(app), width.saturating_sub(id.len() + 1));
    if app.is_empty() {
        id
    } else {
        format!("{app} {id}")
    }
}

fn truncate(text: &str, width: usize) -> String {
    let span = Span::raw(text);
    if span.width() <= width {
        return text.to_owned();
    }
    let mut remaining = width.saturating_sub(1);
    let mut clipped = String::new();
    for grapheme in span.styled_graphemes(Style::default()) {
        let width = Span::raw(grapheme.symbol).width();
        if width > remaining {
            break;
        }
        clipped.push_str(grapheme.symbol);
        remaining -= width;
    }
    if width > 0 {
        clipped.push('…');
    }
    clipped
}

fn clean(text: &str) -> String {
    text.chars()
        .map(|char| if char.is_control() { ' ' } else { char })
        .collect()
}
