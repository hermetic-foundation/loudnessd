// SPDX-License-Identifier: AGPL-3.0-or-later

use std::{sync::Arc, time::Duration};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use loudnessd::status::DaemonStatus;
use ratatui::{Terminal, backend::TestBackend};
use serde_json::{Value, json};

use super::{
    graph::{Direction, End, Graph},
    history::{Freshness, History, Stage, StreamKey},
    poll::{GraphUpdate, StatusPoll},
    ui::Ui,
};

fn node(id: u32, serial: u64, class: &str, name: &str) -> Value {
    json!({"id": id, "type": "PipeWire:Interface:Node", "info": {"props": {
        "object.serial": serial, "media.class": class, "node.description": name
    }}})
}

fn app(id: u32, serial: u64, class: &str, name: &str) -> Value {
    let mut value = node(id, serial, class, name);
    value["info"]["props"]["application.name"] = json!(name);
    value["info"]["props"]["application.process.binary"] = json!("same-host-binary");
    value
}

fn link(out: u32, input: u32) -> Value {
    json!({"id": 1000 + out * 100 + input, "type": "PipeWire:Interface:Link", "info": {
        "output-node-id": out, "input-node-id": input, "format": {"mediaType": "audio"}
    }})
}

fn graph(mut objects: Vec<Value>) -> Graph {
    objects.push(json!({"id": 0, "type": "PipeWire:Interface:Core", "info": {"cookie": 31}}));
    Graph::parse(&serde_json::to_vec(&objects).unwrap()).unwrap()
}

fn screen(terminal: &Terminal<TestBackend>) -> String {
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

fn shared_sink() -> Graph {
    let mut sink = node(9, 90, "Audio/Sink", "Speakers");
    sink["info"]["params"]["Props"] = json!([{
        "volume": 1.0, "mute": true, "channelVolumes": [0.125, 0.125]
    }]);
    graph(vec![
        app(1, 10, "Stream/Output/Audio", "Game"),
        app(2, 20, "Stream/Output/Audio", "Player"),
        app(3, 30, "Stream/Output/Audio", "Game"),
        sink,
        link(1, 9),
        link(2, 9),
        link(3, 9),
    ])
}

#[test]
fn shared_endpoint_groups_streams_and_exposes_master_props_once() {
    let graph = shared_sink();
    let sink_routes = &graph.groups[&(Direction::Playback, Some(9))];
    assert_eq!(
        sink_routes
            .iter()
            .map(|route| route.stream)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(graph.nodes[&9].volume.gain, vec![0.125; 2]);
    assert_eq!(graph.nodes[&9].volume.mute, Some(true));

    let mut ui = Ui::default();
    ui.graph(GraphUpdate {
        graph: Some(Arc::new(graph)),
        ..GraphUpdate::default()
    });
    ui.status(StatusPoll {
        time: Duration::ZERO,
        graph: None,
        result: Err("missing socket".to_owned()),
    });
    let mut terminal = Terminal::new(TestBackend::new(110, 24)).unwrap();
    assert!(!ui.key(
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
        Duration::ZERO
    ));
    terminal
        .draw(|frame| ui.draw(frame, Duration::ZERO))
        .unwrap();
    let initial = screen(&terminal);
    assert_eq!(initial.matches("master 50% · muted").count(), 1);
    assert!(initial.contains("Game (2)"));
    assert!(initial.contains("Player (1)  Player → device"));
    assert!(initial.contains("daemon unavailable · missing socket"));
    for key in [KeyCode::Down, KeyCode::Enter, KeyCode::Down] {
        assert!(!ui.key(KeyEvent::new(key, KeyModifiers::NONE), Duration::ZERO));
    }
    terminal
        .draw(|frame| ui.draw(frame, Duration::ZERO))
        .unwrap();
    let expanded = screen(&terminal);
    assert!(expanded.contains("#1 Game"));
    assert!(expanded.contains("#3 Game"));
    assert!(expanded.contains("Application"));
    assert!(expanded.contains("Unmetered"));
    assert!(expanded.contains("Speakers"));
}

#[test]
fn capture_walks_actual_links_then_returns_signal_order() {
    let mut edge = link(5, 7);
    edge["info"]["output-port-id"] = json!(55);
    edge["info"]["input-port-id"] = json!(77);
    let port = |id, name| {
        json!({"id": id, "type": "PipeWire:Interface:Port", "info": {
            "props": {"port.name": name, "format.dsp": "32 bit float mono audio"}
        }})
    };
    let graph = graph(vec![
        app(7, 70, "Stream/Input/Audio", "Recorder"),
        node(4, 40, "Audio/Source", "Mic"),
        node(5, 50, "Audio/Source/Virtual", "Noise filter"),
        link(4, 5),
        edge,
        port(55, "clean"),
        port(77, "record"),
    ]);
    let routes = &graph.groups[&(Direction::Capture, Some(4))];
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].nodes, vec![4, 5, 7]);
    assert_eq!(routes[0].end, End::Endpoint(4));
    assert_eq!(
        graph.edges[&(5, 7)].ports,
        vec![("clean".to_owned(), "record".to_owned())]
    );
}

#[test]
fn sink_monitor_is_a_capture_endpoint_and_keeps_the_playback_mix_terminal() {
    let mut monitor = link(9, 8);
    monitor["info"]["output-port-id"] = json!(55);
    let mut sink = node(9, 90, "Audio/Sink", "Speakers");
    sink["info"]["params"]["Props"] = json!([{"volume": 0.125, "mute": true}]);
    let graph = graph(vec![
        app(1, 10, "Stream/Output/Audio", "Player"),
        app(8, 80, "Stream/Input/Audio", "Recorder"),
        sink,
        json!({"id": 55, "type": "PipeWire:Interface:Port", "info": {
            "props": {"port.monitor": true, "port.name": "monitor_FL"}
        }}),
        link(1, 9),
        monitor,
    ]);
    assert_eq!(
        graph.groups[&(Direction::Playback, Some(9))][0].nodes,
        [1, 9]
    );
    assert_eq!(
        graph.groups[&(Direction::Capture, Some(9))][0].nodes,
        [9, 8]
    );
    let mut ui = Ui::default();
    let now = Duration::from_secs(1);
    ui.graph(GraphUpdate {
        graph: Some(Arc::new(graph)),
        time: now,
        ..Default::default()
    });
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let rows = draw_rows(&mut ui, &mut terminal, now);
    let sink = find_row(&rows, "playback · Speakers");
    assert_signal_order(
        sink,
        &["master 50% · muted", "mix unmetered", "monitor in use"],
    );
    assert_eq!(rows.iter().filter(|row| row.contains("master")).count(), 1);
    assert_signal_order(
        find_row(&rows, "Recorder #8"),
        &["C Speakers", "unmetered", "Recorder #8"],
    );
}

#[test]
fn endpoint_can_read_the_matching_active_device_route() {
    let mut sink = node(9, 90, "Audio/Sink", "Speakers");
    sink["info"]["props"]["device.id"] = json!(3);
    sink["info"]["props"]["card.profile.device"] = json!(2);
    let graph = graph(vec![
        sink,
        json!({"id": 3, "type": "PipeWire:Interface:Device", "info": {
            "params": {"Route": [
                {"device": 2, "direction": "Input", "props": {"volume": 1.0, "mute": false}},
                {"device": 2, "direction": "Output", "props": {"channelVolumes": [0.125, 1.0], "mute": true}}
            ]}
        }}),
    ]);
    assert_eq!(graph.nodes[&9].volume.gain, [0.125, 1.0]);
    assert_eq!(graph.nodes[&9].volume.mute, Some(true));
}

#[test]
fn playback_preserves_branches_cycles_and_unlinked_apps() {
    let mut midi = link(1, 3);
    midi["info"]["format"]["mediaType"] = json!("application");
    let graph = graph(vec![
        app(1, 10, "Stream/Output/Audio", "Player"),
        app(2, 20, "Stream/Output/Audio", "Idle"),
        node(3, 30, "Midi/Bridge", "MIDI"),
        node(4, 40, "Audio/Filter", "External"),
        node(5, 50, "Audio/Sink", "Speakers"),
        node(6, 60, "Audio/Sink", "Headphones"),
        node(7, 70, "Audio/Filter", "Second filter"),
        link(1, 4),
        link(4, 5),
        link(4, 6),
        link(4, 7),
        link(7, 4),
        link(1, 99),
        midi,
    ]);
    assert_eq!(
        graph.groups[&(Direction::Playback, Some(5))][0].nodes,
        vec![1, 4, 5]
    );
    assert_eq!(
        graph.groups[&(Direction::Playback, Some(6))][0].nodes,
        vec![1, 4, 6]
    );
    let routes = &graph.groups[&(Direction::Playback, None)];
    assert!(
        routes
            .iter()
            .any(|route| route.nodes == [1, 4, 7, 4] && route.end == End::Cycle)
    );
    assert!(
        routes
            .iter()
            .any(|route| route.nodes == [2] && route.end == End::Unlinked)
    );
    assert!(!graph.edges.contains_key(&(1, 99)));
    assert!(!graph.edges.contains_key(&(1, 3)));
    for route in graph.groups.values().flatten() {
        for pair in route.nodes.windows(2) {
            assert!(graph.edges.contains_key(&(pair[0], pair[1])));
        }
    }
}

#[test]
fn first_draw_shows_one_row_for_a_stream_with_two_sinks() {
    let sink = |id, serial, name, volume| {
        let mut sink = node(id, serial, "Audio/Sink", name);
        sink["info"]["params"]["Props"] = json!([{"volume": volume, "mute": false}]);
        sink
    };
    let mut filter = node(2, 20, "Audio/Filter", "Normalizer");
    filter["info"]["props"]["media.name"] = json!("loudnessd-playback-1");
    let graph = graph(vec![
        app(1, 10, "Stream/Output/Audio", "Player"),
        filter,
        sink(5, 50, "Speakers", 0.125),
        sink(6, 60, "Headphones", 0.512),
        link(1, 2),
        link(2, 5),
        link(2, 6),
    ]);
    let mut ui = Ui::default();
    let now = Duration::from_secs(1);
    update_meters(&mut ui, Arc::new(graph), daemon(3, 400), now);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let rows = draw_rows(&mut ui, &mut terminal, now);
    assert_eq!(
        rows.iter().filter(|row| row.contains("Player #1")).count(),
        1
    );
    let player = find_row(&rows, "Player #1");
    assert_signal_order(
        player,
        &["P Player #1", "In -19.0", "Out -16.0", "Speakers +1"],
    );
    assert!(find_row(&rows, "playback · Speakers").contains("master 50%"));
    assert!(find_row(&rows, "playback · Headphones").contains("master 80%"));
}

fn managed_graph(app_serial: u64, filter_serial: u64, linked: bool) -> Graph {
    let mut filter = node(2, filter_serial, "", "Normalizer");
    filter["info"]["props"]["node.name"] = json!("loudnessd");
    filter["info"]["props"]["media.name"] = json!("loudnessd-playback-1");
    filter["info"]["props"]["media.type"] = json!("Audio");
    let mut player = app(1, app_serial, "Stream/Output/Audio", "Player");
    player["info"]["params"]["Props"] = json!([{"channelVolumes": [0.125, 0.125]}]);
    let mut objects = vec![player, filter];
    if linked {
        objects.push(link(1, 2));
    }
    graph(objects)
}

fn daemon(sequence: u64, process_start: u64) -> DaemonStatus {
    serde_json::from_value(json!({
        "enabled": true, "managed": 1, "active": 1,
        "process": {"pid": 120, "start_time_ticks": process_start, "rss_bytes": 0,
            "user_cpu_ticks": 0, "system_cpu_ticks": 0, "clock_ticks_per_second": 100},
        "streams": [{"node_id": 1, "node_serial": 10, "filter_node_id": 2,
            "filter_node_serial": 20, "filter_state": "streaming",
            "post_volume_supported": true,
            "domain": "playback", "application": "player", "meter_sequence": sequence,
            "lifecycle": "active", "route": "healthy", "control": "settled", "target_lufs": -16.0,
            "source_lufs": -19.0, "source_peak_dbtp": -4.0, "output_lufs": -16.0,
            "output_peak_dbtp": -1.0, "gain_db": 3.0, "gain_clamped": false,
            "limiter_db": 0.0, "limiter_max_db": 0.0}]
    }))
    .unwrap()
}

#[test]
fn dsp_expands_and_two_stage_pins_share_a_time_axis() {
    let graph = Arc::new(managed_graph(10, 20, true));
    let now = Duration::from_secs(3);
    let mut ui = Ui::default();
    ui.graph(GraphUpdate {
        graph: Some(Arc::clone(&graph)),
        ..GraphUpdate::default()
    });
    ui.status(StatusPoll {
        time: now,
        graph: Some(Arc::clone(&graph)),
        result: Ok(daemon(10, 400)),
    });
    let keys = |ui: &mut Ui, keys: &[KeyCode]| {
        for &code in keys {
            assert!(!ui.key(KeyEvent::new(code, KeyModifiers::NONE), now));
        }
    };
    let mut terminal = Terminal::new(TestBackend::new(170, 32)).unwrap();
    keys(
        &mut ui,
        &[
            KeyCode::Char('r'),
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Down,
        ],
    );
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();
    let collapsed = screen(&terminal);
    assert!(collapsed.contains("-16.0 LUFS pre-user"));
    assert!(collapsed.contains("Node control 50%"));
    assert!(!collapsed.contains("Filter input"));
    keys(&mut ui, &[KeyCode::Char('d')]);
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();
    let expanded = screen(&terminal);
    for label in [
        "Filter input",
        "Control / fast-cut",
        "Limiter",
        "Pre-user output",
    ] {
        assert!(expanded.contains(label), "missing {label}");
    }
    let mut migrated = daemon(1, 400);
    migrated.streams[0].user_volume = Some(0.75);
    migrated.streams[0].user_muted = Some(false);
    ui.status(StatusPoll {
        time: now,
        graph: Some(graph),
        result: Ok(migrated),
    });
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();
    let after = screen(&terminal);
    assert!(after.contains("75% level"));
    assert!(after.contains("fresh meter"));
    assert!(!after.contains("Node control 50%"));
    keys(
        &mut ui,
        &[
            KeyCode::Char('1'),
            KeyCode::Char('s'),
            KeyCode::Char('2'),
            KeyCode::Tab,
        ],
    );
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();
    let history = screen(&terminal);
    assert!(history.contains("1 · Player #1 · Source LUFS"));
    assert!(history.contains("2 · Player #1 · Controller gain dB"));
    assert_eq!(history.matches("-120 s").count(), 1);
    assert!(!history.contains("No fresh samples"));
}

#[test]
fn history_rejects_repeated_or_older_sequences_and_retains_gaps() {
    let graph = managed_graph(10, 20, true);
    let mut history = History::default();
    let initial = history.observe(Duration::from_secs(1), &graph, &daemon(10, 400), &[]);
    let (key, freshness) = initial[&1];
    assert!(freshness == Freshness::Fresh);
    for (time, sequence) in [(2, 10), (3, 9)] {
        let poll = history.observe(
            Duration::from_secs(time),
            &graph,
            &daemon(sequence, 400),
            &[key],
        );
        assert!(poll[&1].1 == Freshness::Repeated);
    }
    history.observe(Duration::from_secs(4), &graph, &daemon(11, 400), &[]);
    assert_eq!(
        history.points(key, Stage::Source, Duration::from_secs(4)),
        vec![(-3.0, -19.0), (0.0, -19.0)]
    );
    assert_eq!(
        history.points(key, Stage::Controller, Duration::from_secs(4)),
        vec![(-3.0, 3.0), (0.0, 3.0)]
    );
    history.prune(Duration::from_secs(125));
    assert!(
        history
            .points(key, Stage::Source, Duration::from_secs(125))
            .is_empty()
    );
    let poll = history.observe(Duration::from_secs(126), &graph, &daemon(11, 400), &[key]);
    assert!(poll[&1].1 == Freshness::Repeated);
}

#[test]
fn stream_filter_and_daemon_identity_each_separate_history() {
    let graph = managed_graph(10, 20, true);
    let daemon_status = daemon(10, 400);
    let old = StreamKey::resolve(&graph, &daemon_status, &daemon_status.streams[0]).unwrap();
    for (app, filter, daemon_start) in [(11, 20, 400), (10, 21, 400), (10, 20, 401)] {
        let new_graph = managed_graph(app, filter, true);
        let new_daemon = daemon(10, daemon_start);
        assert_ne!(
            StreamKey::resolve(&new_graph, &new_daemon, &new_daemon.streams[0]),
            Some(old)
        );
    }
    let graph = managed_graph(10, 20, false);
    assert!(StreamKey::resolve(&graph, &daemon_status, &daemon_status.streams[0]).is_none());
}

fn meter_graph(extra_app: bool) -> Graph {
    let filter = |id, serial, direction, stream| {
        let mut filter = node(id, serial, "Audio/Filter", "Normalizer");
        filter["info"]["props"]["media.name"] = json!(format!("loudnessd-{direction}-{stream}"));
        filter
    };
    let mut sink = node(9, 90, "Audio/Sink", "Speakers");
    sink["info"]["params"]["Props"] = json!([{"volume": 0.125, "mute": false}]);
    let mut recorder = app(7, 70, "Stream/Input/Audio", "Recorder");
    recorder["info"]["params"]["Props"] = json!([{"volume": 0.125, "mute": false}]);
    let mut objects = vec![
        app(1, 10, "Stream/Output/Audio", "Game"),
        app(3, 30, "Stream/Output/Audio", "Game"),
        app(4, 40, "Stream/Output/Audio", "Player with a very long name"),
        app(5, 50, "Stream/Output/Audio", "Browser"),
        recorder,
        filter(2, 20, "playback", 1),
        filter(6, 60, "playback", 4),
        filter(8, 80, "capture", 7),
        sink,
        node(10, 100, "Audio/Source", "Studio Mic"),
        node(11, 110, "Audio/Filter", "External EQ"),
        link(1, 2),
        link(2, 9),
        link(3, 9),
        link(4, 6),
        link(6, 9),
        link(5, 11),
        link(11, 9),
        link(10, 8),
        link(8, 7),
    ];
    if extra_app {
        objects.extend([app(12, 120, "Stream/Output/Audio", "Alarm"), link(12, 9)]);
    }
    graph(objects)
}

fn meter_daemon(sequence: u64) -> DaemonStatus {
    let mut status = daemon(sequence, 400);
    status.managed = 3;
    status.active = 3;
    status.streams[0].user_volume = Some(0.75);
    status.streams[0].limiter_db = 1.5;
    let mut player = status.streams[0].clone();
    player.node_id = 4;
    player.node_serial = Some(40);
    player.filter_node_id = Some(6);
    player.filter_node_serial = Some(60);
    player.source_lufs = Some(-31.5);
    player.output_lufs = Some(-18.5);
    player.gain_db = 13.0;
    player.limiter_db = 0.0;
    player.user_volume = Some(0.35);
    let mut recorder = status.streams[0].clone();
    recorder.node_id = 7;
    recorder.node_serial = Some(70);
    recorder.filter_node_id = Some(8);
    recorder.filter_node_serial = Some(80);
    recorder.domain = "capture".to_owned();
    recorder.source_lufs = Some(-41.0);
    recorder.output_lufs = Some(-21.0);
    recorder.gain_db = 20.0;
    recorder.limiter_db = 0.0;
    recorder.post_volume_supported = false;
    recorder.user_volume = None;
    status.streams.extend([player, recorder]);
    status
}

fn update_meters(ui: &mut Ui, graph: Arc<Graph>, status: DaemonStatus, time: Duration) {
    ui.graph(GraphUpdate {
        graph: Some(Arc::clone(&graph)),
        ..GraphUpdate::default()
    });
    ui.status(StatusPoll {
        time,
        graph: Some(graph),
        result: Ok(status),
    });
}

fn screen_rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
    let buffer = terminal.backend().buffer();
    buffer
        .content()
        .chunks(usize::from(buffer.area.width))
        .map(|row| row.iter().map(|cell| cell.symbol()).collect())
        .collect()
}

fn find_row<'a>(rows: &'a [String], text: &str) -> &'a str {
    rows.iter().find(|row| row.contains(text)).unwrap().as_str()
}

fn assert_signal_order(row: &str, stages: &[&str]) {
    let mut rest = row;
    for &stage in stages {
        rest = rest
            .split_once(stage)
            .unwrap_or_else(|| panic!("Missing {stage:?} in {row:?}"))
            .1;
    }
}

#[test]
fn meters_show_each_live_stream_in_signal_order_on_first_draw() {
    let graph = Arc::new(meter_graph(false));
    let now = Duration::from_secs(2);
    let mut ui = Ui::default();
    update_meters(&mut ui, Arc::clone(&graph), meter_daemon(3), now);

    let mut terminal = Terminal::new(TestBackend::new(160, 18)).unwrap();
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();
    let rows = screen_rows(&terminal);
    assert_eq!(screen(&terminal).matches("master 50% · unmuted").count(), 1);
    assert!(find_row(&rows, "playback · Speakers").contains("mix unmetered"));
    assert!(find_row(&rows, "capture · Studio Mic").contains("source unmetered"));
    let game = find_row(&rows, "Game #1");
    assert_signal_order(
        game,
        &[
            "Game #1",
            "In -19.0 LUFS",
            "█████░░░",
            "Gain +3.0 dB",
            "Lim 1.5 dB",
            "Out -16.0 LUFS",
            "User 75%",
            "Speakers",
        ],
    );
    assert_signal_order(
        find_row(&rows, "#4"),
        &[
            "#4",
            "In -31.5 LUFS",
            "████░░░░",
            "Gain +13.0 dB",
            "Out -18.5 LUFS",
            "User 35%",
        ],
    );
    assert_signal_order(
        find_row(&rows, "Recorder #7"),
        &[
            "Studio Mic",
            "In -41.0 LUFS",
            "███░░░░░",
            "Out -21.0 LUFS",
            "Recorder #7",
            "Native 50%",
        ],
    );
    let browser = find_row(&rows, "Browser #5");
    assert_signal_order(browser, &["P Browser #5", "unmetered", "Speakers"]);
    assert!(!browser.contains('█'));
    assert!(!browser.contains("External EQ"));
    let second_game = find_row(&rows, "Game #3");
    assert!(second_game.contains("unmetered"));
    let game_index = rows.iter().position(|row| row == game).unwrap();
    assert_eq!(rows[game_index + 1], second_game);
    assert!(!screen(&terminal).contains("Endpoints and streams"));

    let mut refreshed = meter_daemon(4);
    refreshed.streams[0].source_lufs = Some(-22.0);
    refreshed.streams[1].output_lufs = None;
    refreshed.streams[2].source_lufs = Some(-38.0);
    update_meters(&mut ui, graph, refreshed, now);
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();
    let rows = screen_rows(&terminal);
    assert!(find_row(&rows, "Game #1").contains("In -22.0"));
    assert!(find_row(&rows, "#4").contains("Out —"));
    assert!(find_row(&rows, "Recorder #7").contains("In -38.0"));
}

#[test]
fn meter_navigation_scrolls_and_pins_without_opening_routes() {
    let now = Duration::from_secs(2);
    let mut ui = Ui::default();
    update_meters(&mut ui, Arc::new(meter_graph(false)), meter_daemon(3), now);
    let mut terminal = Terminal::new(TestBackend::new(38, 8)).unwrap();
    let keys = |ui: &mut Ui, keys: &[KeyCode]| {
        for &code in keys {
            assert!(!ui.key(KeyEvent::new(code, KeyModifiers::NONE), now));
        }
    };
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();

    assert!(find_row(&screen_rows(&terminal), "› ").contains("Browser #5"));
    keys(&mut ui, &[KeyCode::Down]);
    update_meters(&mut ui, Arc::new(meter_graph(true)), meter_daemon(4), now);
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();
    let selected = find_row(&screen_rows(&terminal), "› P Game #1").to_owned();
    assert_signal_order(&selected, &["-19.0", "-16.0"]);
    keys(&mut ui, &[KeyCode::Char('1'), KeyCode::End]);
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();
    let rows = screen_rows(&terminal);
    assert_signal_order(find_row(&rows, "› "), &["-41.0", "-21.0", "Recorder"]);
    assert!(!screen(&terminal).contains("Browser"));
    keys(
        &mut ui,
        &[KeyCode::Char('s'), KeyCode::Char('2'), KeyCode::Tab],
    );

    terminal.backend_mut().resize(120, 24);
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();
    let history = screen(&terminal);
    assert!(history.contains("1 · Game #1 · Source LUFS"));
    assert!(history.contains("2 · Recorder #7 · Controller gain dB"));
    assert!(!history.contains("No fresh samples"));
    keys(&mut ui, &[KeyCode::Tab, KeyCode::Char('r')]);
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();
    assert!(screen(&terminal).contains("Endpoints and streams"));
    keys(&mut ui, &[KeyCode::Char('r')]);
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();
    assert_signal_order(
        find_row(&screen_rows(&terminal), "› "),
        &["Studio Mic", "-41.0", "-21.0", "Recorder"],
    );
}

const LONG_APP: &str = "Conference Studio with a shared and deliberately very long name";

fn fleet(count: u32, native: f32, replacement: bool, extra_devices: u32) -> Arc<Graph> {
    let mut objects = vec![node(99, 990, "Audio/Sink", "Speakers")];
    for id in 1..=extra_devices {
        objects.push(node(
            id,
            u64::from(id),
            "Audio/Source",
            &format!("Mic {id:02}"),
        ));
    }
    for index in 0..count {
        let id = 100 + index;
        let serial_offset = if replacement && index == 7 { 10_000 } else { 0 };
        let mut player = app(
            id,
            u64::from(id) + serial_offset,
            "Stream/Output/Audio",
            LONG_APP,
        );
        player["info"]["params"]["Props"] = json!([{
            "channelVolumes": [native.powi(3), native.powi(3)], "mute": false
        }]);
        let filter_id = id + 100;
        let mut filter = node(
            filter_id,
            u64::from(filter_id) + serial_offset,
            "Audio/Filter",
            "Normalizer",
        );
        filter["info"]["props"]["media.name"] = json!(format!("loudnessd-playback-{id}"));
        objects.extend([player, filter, link(id, filter_id), link(filter_id, 99)]);
    }
    Arc::new(graph(objects))
}

fn fleet_status(count: u32, sequence: u64) -> DaemonStatus {
    let mut status = daemon(sequence, 400);
    let template = status.streams.pop().unwrap();
    status.managed = count as usize;
    status.active = count as usize;
    for index in 0..count {
        let mut stream = template.clone();
        stream.node_id = 100 + index;
        stream.node_serial = Some(u64::from(stream.node_id));
        stream.filter_node_id = Some(200 + index);
        stream.filter_node_serial = Some(u64::from(200 + index));
        status.streams.push(stream);
    }
    status
}

fn keys(ui: &mut Ui, now: Duration, codes: &[KeyCode]) {
    for &code in codes {
        assert!(!ui.key(KeyEvent::new(code, KeyModifiers::NONE), now));
    }
}

fn draw_rows(ui: &mut Ui, terminal: &mut Terminal<TestBackend>, now: Duration) -> Vec<String> {
    terminal.draw(|frame| ui.draw(frame, now)).unwrap();
    screen_rows(terminal)
}

#[test]
fn default_screen_groups_duplex_apps_across_endpoints() {
    let mut mic = node(11, 110, "Audio/Source", "Mic");
    mic["info"]["params"]["Props"] = json!([{"volume": 0.512, "mute": true}]);
    let graph = graph(vec![
        app(1, 10, "Stream/Output/Audio", "Chat"),
        app(2, 20, "Stream/Input/Audio", "Chat"),
        app(3, 30, "Stream/Output/Audio", "Player"),
        app(4, 40, "Stream/Input/Audio", "Unlinked"),
        node(9, 90, "Audio/Sink", "Speakers"),
        mic,
        link(1, 9),
        link(11, 2),
        link(3, 9),
    ]);
    let mut ui = Ui::default();
    let now = Duration::from_secs(1);
    ui.graph(GraphUpdate {
        graph: Some(Arc::new(graph)),
        time: now,
        ..Default::default()
    });
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let rows = draw_rows(&mut ui, &mut terminal, now);
    let index = |text| {
        rows.iter()
            .position(|row| row.contains(text))
            .unwrap_or_else(|| panic!("Missing {text:?} in {}", rows.join("\n")))
    };
    let devices = index("Devices");
    let apps = index("Applications");
    for device in ["playback · Speakers", "capture · Mic"] {
        assert!((devices + 1..apps).contains(&index(device)));
    }
    assert!(find_row(&rows, "capture · Mic").contains("master 80% · muted"));
    let chat_play = index("P Chat #1");
    let chat_rec = index("Chat #2");
    assert!(apps < chat_play);
    assert_eq!(chat_rec, chat_play + 1);
    assert!(chat_rec < index("P Player #3"));
    assert_signal_order(&rows[chat_play], &["P Chat #1", "unmetered", "Speakers"]);
    assert_signal_order(&rows[chat_rec], &["C Mic", "unmetered", "Chat #2"]);
    assert!(index("Unlinked #4") > apps);
    assert!(find_row(&rows, "Unlinked #4").contains("unmetered"));
    assert_eq!(rows.iter().filter(|row| row.contains("master")).count(), 2);
    assert!(!rows.iter().any(|row| row.contains("No endpoint")));
}

#[test]
fn default_screen_keeps_both_sections_visible_with_device_and_stream_overflow() {
    let mut ui = Ui::default();
    let now = Duration::from_secs(1);
    update_meters(&mut ui, fleet(20, 0.5, false, 20), fleet_status(20, 1), now);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let rows = draw_rows(&mut ui, &mut terminal, now);
    let visible = rows.join("\n");
    assert_signal_order(
        &visible,
        &["Devices", "playback · Speakers", "Applications", "#100"],
    );
    assert_signal_order(
        find_row(&rows, "› "),
        &["#100", "In -19.0", "Out -16.0", "Speakers"],
    );
    assert!(!visible.contains("Mic 20"));
    assert!(!visible.contains("#119"));

    keys(&mut ui, now, &[KeyCode::Up]);
    let rows = draw_rows(&mut ui, &mut terminal, now);
    let visible = rows.join("\n");
    assert_signal_order(&visible, &["Devices", "Mic 20", "Applications", "#100"]);
    assert!(find_row(&rows, "› ").contains("Mic 20"));
    assert_eq!(visible.matches("› ").count(), 1);

    keys(&mut ui, now, &[KeyCode::End]);
    let rows = draw_rows(&mut ui, &mut terminal, now);
    let visible = rows.join("\n");
    assert_signal_order(&visible, &["Devices", "Mic 20", "Applications", "#119"]);
    assert!(find_row(&rows, "› ").contains("#119"));
    assert_eq!(visible.matches("› ").count(), 1);
}

#[test]
fn default_screen_distinguishes_empty_sections() {
    let mut ui = Ui::default();
    let now = Duration::from_secs(1);
    ui.graph(GraphUpdate {
        graph: Some(Arc::new(graph(Vec::new()))),
        time: now,
        ..Default::default()
    });
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let visible = draw_rows(&mut ui, &mut terminal, now).join("\n");
    assert_signal_order(
        &visible,
        &["Devices", "No devices", "Applications", "No applications"],
    );
}

#[test]
fn first_draw_at_80_columns_shows_independent_signal_stages_and_correct_volume_positions() {
    let now = Duration::from_secs(2);
    let mut ui = Ui::default();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut status = fleet_status(2, 1);
    status.streams[1].source_lufs = Some(-32.0);
    status.streams[1].output_lufs = Some(-23.0);
    status.streams[1].gain_db = 10.5;
    status.streams[1].limiter_db = 1.5;
    status.streams[1].user_volume = Some(0.75);
    let graph = fleet(2, 0.5, false, 0);
    update_meters(&mut ui, Arc::clone(&graph), status.clone(), now);

    let rows = draw_rows(&mut ui, &mut terminal, now);
    assert!(rows[0].contains("Meters"));
    assert!(
        rows.iter()
            .any(|row| row.contains("Out before downstream volume"))
    );
    assert!(rows.iter().any(|row| row.contains("G applied gain")));
    let native = find_row(&rows, "#100 ");
    assert!(native.contains("… #100"));
    assert_signal_order(
        native,
        &[
            "#100",
            "N 50%",
            "In -19.0",
            "G +3.0dB",
            "L 0.0dB",
            "Out -16.0",
            "Speakers",
        ],
    );
    assert!(!native.contains("U "));
    let downstream = find_row(&rows, "#101 ");
    assert!(downstream.contains("… #101"));
    assert_signal_order(
        downstream,
        &[
            "#101",
            "In -32.0",
            "G +10.5dB",
            "L 1.5dB",
            "Out -23.0",
            "U 75%",
            "Speakers",
        ],
    );
    assert!(!downstream.contains("N "));
    status.streams[0].source_lufs = Some(-34.0);
    status.streams[0].meter_sequence = Some(2);
    update_meters(&mut ui, Arc::clone(&graph), status.clone(), now);
    let refreshed = draw_rows(&mut ui, &mut terminal, now);
    assert_signal_order(
        find_row(&refreshed, "#100 "),
        &["N 50%", "In -34.0", "G +3.0dB", "L 0.0dB", "Out -16.0"],
    );

    status.streams[0].gain_db = -4.5;
    status.streams[0].meter_sequence = Some(3);
    update_meters(&mut ui, Arc::clone(&graph), status.clone(), now);
    let refreshed = draw_rows(&mut ui, &mut terminal, now);
    assert_signal_order(
        find_row(&refreshed, "#100 "),
        &["N 50%", "In -34.0", "G -4.5dB", "L 0.0dB", "Out -16.0"],
    );

    status.streams[0].limiter_db = 2.5;
    status.streams[0].meter_sequence = Some(4);
    update_meters(&mut ui, Arc::clone(&graph), status.clone(), now);
    let refreshed = draw_rows(&mut ui, &mut terminal, now);
    assert_signal_order(
        find_row(&refreshed, "#100 "),
        &["N 50%", "In -34.0", "G -4.5dB", "L 2.5dB", "Out -16.0"],
    );

    status.streams[0].meter_sequence = Some(5);
    status.streams[1].meter_sequence = Some(2);
    update_meters(&mut ui, fleet(2, 0.25, false, 0), status.clone(), now);
    let refreshed = draw_rows(&mut ui, &mut terminal, now);
    assert_signal_order(
        find_row(&refreshed, "#100 "),
        &["N 25%", "In -34.0", "G -4.5dB", "L 2.5dB", "Out -16.0"],
    );
    assert_eq!(find_row(&refreshed, "#101 "), downstream);

    status.streams[0].meter_sequence = Some(6);
    status.streams[1].meter_sequence = Some(3);
    status.streams[1].user_volume = Some(0.25);
    update_meters(&mut ui, fleet(2, 0.25, false, 0), status, now);
    let refreshed = draw_rows(&mut ui, &mut terminal, now);
    assert_signal_order(
        find_row(&refreshed, "#101 "),
        &["In -32.0", "G +10.5dB", "L 1.5dB", "Out -23.0", "U 25%"],
    );
}

#[test]
fn twenty_streams_scroll_resize_and_keep_both_pins_across_reused_ids() {
    let mut ui = Ui::default();
    let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
    let selected_id = |rows: &[String]| -> u32 {
        find_row(rows, "› ")
            .split_once('#')
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    let start = Duration::from_secs(1);
    let original_graph = fleet(20, 0.5, false, 0);
    let mut status = fleet_status(20, 1);
    status.streams[18].gain_db = 7.0;
    update_meters(&mut ui, Arc::clone(&original_graph), status.clone(), start);

    let rows = draw_rows(&mut ui, &mut terminal, start);
    assert!(find_row(&rows, "› ").contains("#100 "));
    keys(&mut ui, start, &[KeyCode::Down; 7]);
    assert!(find_row(&draw_rows(&mut ui, &mut terminal, start), "› ").contains("#107 "));
    keys(&mut ui, start, &[KeyCode::Char('1'), KeyCode::PageDown]);
    let rows = draw_rows(&mut ui, &mut terminal, start);
    assert!(selected_id(&rows) > 107);
    assert!(!rows.iter().any(|row| row.contains("#107 ")));
    keys(&mut ui, start, &[KeyCode::End, KeyCode::Up]);
    let rows = draw_rows(&mut ui, &mut terminal, start);
    assert!(find_row(&rows, "› ").contains("#118 "));
    assert!(!rows.iter().any(|row| row.contains("#100 ")));
    keys(&mut ui, start, &[KeyCode::Char('s'), KeyCode::Char('2')]);

    terminal.backend_mut().resize(38, 12);
    let rows = draw_rows(&mut ui, &mut terminal, start);
    assert_signal_order(find_row(&rows, "› "), &["#118", "In -19.0", "Out -16.0"]);
    keys(&mut ui, start, &[KeyCode::PageUp]);
    let rows = draw_rows(&mut ui, &mut terminal, start);
    assert!(selected_id(&rows) < 118);
    assert!(!rows.iter().any(|row| row.contains("#118 ")));
    keys(&mut ui, start, &[KeyCode::Home]);
    let rows = draw_rows(&mut ui, &mut terminal, start);
    assert!(find_row(&rows, "› ").contains("Speakers"));

    let now = Duration::from_secs(2);
    let mut status_json = serde_json::to_value(status).unwrap();
    let replacement = &mut status_json["streams"][7];
    replacement["node_serial"] = json!(10_107);
    replacement["filter_node_serial"] = json!(10_207);
    replacement["meter_sequence"] = json!(2);
    replacement["source_lufs"] = json!(-53.0);
    replacement["output_lufs"] = json!(-46.0);
    let status = serde_json::from_value::<DaemonStatus>(status_json).unwrap();

    // The status socket has seen the replacements, but pw-dump still has the old objects.
    update_meters(&mut ui, original_graph, status.clone(), now);
    keys(&mut ui, now, &[KeyCode::Down; 8]);
    let rows = draw_rows(&mut ui, &mut terminal, now);
    let selected = find_row(&rows, "› ");
    assert!(selected.contains("#107 "));
    assert!(selected.contains("meter status missing"));
    assert!(!rows.iter().any(|row| row.contains("-53.0")));

    update_meters(&mut ui, fleet(20, 0.5, true, 0), status, now);
    let rows = draw_rows(&mut ui, &mut terminal, now);
    assert_signal_order(find_row(&rows, "› "), &["#107", "In -53.0", "Out -46.0"]);

    keys(&mut ui, now, &[KeyCode::Tab]);
    terminal.backend_mut().resize(80, 24);
    let rows = draw_rows(&mut ui, &mut terminal, now);
    assert!(find_row(&rows, "1 · ").contains("#107 · Source LUFS  [-20, -19]"));
    assert!(find_row(&rows, "2 · ").contains("#118 · Controller gain dB  [6, 7]"));
    assert!(!rows.iter().any(|row| row.contains("No fresh samples")));

    keys(
        &mut ui,
        now,
        &[
            KeyCode::Tab,
            KeyCode::Char('s'),
            KeyCode::Char('s'),
            KeyCode::Char('s'),
            KeyCode::Char('1'),
            KeyCode::Tab,
        ],
    );
    let rows = draw_rows(&mut ui, &mut terminal, now);
    assert!(find_row(&rows, "1 · ").contains("#107 · Source LUFS  [-54, -53]"));
    assert!(find_row(&rows, "2 · ").contains("#118 · Controller gain dB  [6, 7]"));
}

#[test]
fn compact_native_channel_range_preserves_dsp_stages_when_volume_changes() {
    let mut ui = Ui::default();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut status = fleet_status(1, 1);
    for (sequence, low, high) in [(1, 75, 100), (2, 65, 90)] {
        let mut graph = fleet(1, 0.5, false, 0);
        Arc::get_mut(&mut graph)
            .unwrap()
            .nodes
            .get_mut(&100)
            .unwrap()
            .volume
            .gain = (low..=high)
            .step_by(5)
            .map(|value| (f64::from(value) / 100.0).powi(3))
            .collect();
        status.streams[0].meter_sequence = Some(sequence);
        let now = Duration::from_secs(sequence);
        update_meters(&mut ui, graph, status.clone(), now);
        let rows = draw_rows(&mut ui, &mut terminal, now);
        assert_signal_order(
            find_row(&rows, "#100 "),
            &[
                &format!("N {low}-{high}%"),
                "In -19.0",
                "G +3.0dB",
                "L 0.0dB",
                "Out -16.0",
            ],
        );
    }
}

#[test]
fn compact_equal_readings_have_the_same_bars_on_different_endpoints() {
    let mut objects = vec![
        node(5, 50, "Audio/Sink", "USB"),
        node(6, 60, "Audio/Sink", "Speakers"),
    ];
    for (id, sink) in [(100, 5), (101, 6)] {
        let mut player = app(id, u64::from(id), "Stream/Output/Audio", LONG_APP);
        player["info"]["params"]["Props"] = json!([{"volume": 0.125, "mute": false}]);
        let mut filter = node(id + 100, u64::from(id + 100), "Audio/Filter", "Normalizer");
        filter["info"]["props"]["media.name"] = json!(format!("loudnessd-playback-{id}"));
        objects.extend([player, filter, link(id, id + 100), link(id + 100, sink)]);
    }
    let now = Duration::from_secs(1);
    let mut ui = Ui::default();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    update_meters(&mut ui, Arc::new(graph(objects)), fleet_status(2, 1), now);
    let rows = draw_rows(&mut ui, &mut terminal, now);
    let bars = |id| {
        let row = find_row(&rows, id);
        assert_signal_order(row, &[id, "In -19.0", "Out -16.0"]);
        row.chars()
            .filter(|&c| c == '█' || c == '░')
            .collect::<String>()
    };
    let first = bars("#100 ");
    let second = bars("#101 ");
    assert!(!first.is_empty());
    assert_eq!(first, second);
}

#[test]
fn compact_missing_managed_status_is_not_an_unmanaged_stream() {
    let mut filter = node(2, 20, "Audio/Filter", "Normalizer");
    filter["info"]["props"]["media.name"] = json!("loudnessd-playback-1");
    let graph = graph(vec![
        app(1, 10, "Stream/Output/Audio", "Managed"),
        app(3, 30, "Stream/Output/Audio", "Other"),
        filter,
        node(9, 90, "Audio/Sink", "Speakers"),
        link(1, 2),
        link(2, 9),
        link(3, 9),
    ]);
    let mut status = daemon(1, 400);
    status.streams.clear();
    status.managed = 0;
    status.active = 0;
    let now = Duration::from_secs(1);
    let mut ui = Ui::default();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    update_meters(&mut ui, Arc::new(graph), status, now);
    let rows = draw_rows(&mut ui, &mut terminal, now);
    let managed = find_row(&rows, "Managed #1");
    let other = find_row(&rows, "Other #3");
    assert!(managed.contains("meter status missing"), "{managed}");
    assert!(!managed.contains("unmetered"), "{managed}");
    assert!(other.contains("unmetered"), "{other}");
    assert!(!other.contains("meter status missing"), "{other}");
    for row in [managed, other] {
        assert!(!row.contains("In ") && !row.contains("Out "), "{row}");
    }
}

#[test]
fn meters_distinguish_processed_silence_from_stale_unmetered_and_unavailable() {
    let mut ui = Ui::default();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let graph = fleet(3, 0.5, false, 0);
    let status = fleet_status(2, 1);
    update_meters(
        &mut ui,
        Arc::clone(&graph),
        status.clone(),
        Duration::from_secs(1),
    );

    let now = Duration::from_secs(2);
    let mut status = serde_json::to_value(status).unwrap();
    let stream = &mut status["streams"][0];
    stream["meter_sequence"] = json!(2);
    stream["control"] = json!("silence");
    stream["audio_observation"] = json!({"sequence": 2, "state": "silent"});
    update_meters(
        &mut ui,
        Arc::clone(&graph),
        serde_json::from_value(status.clone()).unwrap(),
        now,
    );

    let rows = draw_rows(&mut ui, &mut terminal, now);
    let silent = find_row(&rows, "#100 ");
    assert_signal_order(silent, &["In silence", "G +3.0dB", "Out —"]);
    assert!(!silent.contains("-19.0"));
    assert!(!silent.contains("-16.0"));
    assert!(find_row(&rows, "#101 ").contains("stale meter"));
    assert!(find_row(&rows, "#102 ").contains("meter status missing"));

    let stream = &mut status["streams"][0];
    stream["meter_sequence"] = Value::Null;
    stream["control"] = json!("waiting");
    stream.as_object_mut().unwrap().remove("audio_observation");
    update_meters(&mut ui, graph, serde_json::from_value(status).unwrap(), now);
    let rows = draw_rows(&mut ui, &mut terminal, now);
    let unavailable = find_row(&rows, "#100 ");
    assert!(unavailable.contains("meter unavailable"));
    assert!(!unavailable.contains("silence"));
}
