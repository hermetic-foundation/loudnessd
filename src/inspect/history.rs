// SPDX-License-Identifier: AGPL-3.0-or-later

use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

use loudnessd::status::{AudioState, DaemonStatus, RouteStatus, StreamLifecycle, StreamStatus};

use super::graph::{Direction, Graph, Id};

pub(super) const WINDOW: Duration = Duration::from_secs(120);
const MAX_TRACKS: usize = 256;
const MAX_POINTS: usize = 601;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct StreamKey {
    core: Option<u64>,
    node_serial: u64,
    filter_serial: u64,
    stamped: bool,
    daemon_pid: u32,
    daemon_start: u64,
}

impl StreamKey {
    pub(super) fn resolve(
        graph: &Graph,
        daemon: &DaemonStatus,
        stream: &StreamStatus,
    ) -> Option<Self> {
        let node = graph.nodes.get(&stream.node_id)?;
        let direction = node.direction()?;
        if direction.name() != stream.domain {
            return None;
        }
        let filter = graph.nodes.get(&stream.filter_node_id?)?;
        let process = daemon.process.as_ref()?;
        let edge = match direction {
            Direction::Playback => (node.key.id, filter.key.id),
            Direction::Capture => (filter.key.id, node.key.id),
        };
        if !filter.is_normalizer_for(direction, stream.node_id)
            || filter.pid.is_some_and(|pid| pid != process.pid)
            || !graph.edges.contains_key(&edge)
        {
            return None;
        }
        let node_serial = node.key.serial?;
        let filter_serial = filter.key.serial?;
        let stamped = match (stream.node_serial, stream.filter_node_serial) {
            (Some(app), Some(dsp)) if (app, dsp) == (node_serial, filter_serial) => true,
            // Older status can populate live meters. Its identity is only a
            // graph guess, so it cannot feed either stamped or legacy history.
            (None, None) if stream.audio_observation.is_none() => false,
            _ => return None,
        };
        Some(Self {
            core: graph.cookie,
            node_serial,
            filter_serial,
            stamped,
            daemon_pid: process.pid,
            daemon_start: process.start_time_ticks,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum Stage {
    #[default]
    Source,
    Controller,
    Limiter,
    Output,
}

impl Stage {
    pub(super) fn next(self) -> Self {
        match self {
            Self::Source => Self::Controller,
            Self::Controller => Self::Limiter,
            Self::Limiter => Self::Output,
            Self::Output => Self::Source,
        }
    }

    pub(super) fn axis(self) -> &'static str {
        match self {
            Self::Source => "Source LUFS",
            Self::Controller => "Controller gain dB",
            Self::Limiter => "Limiter reduction dB",
            Self::Output => "Pre-user output LUFS",
        }
    }
}

#[derive(Clone, Copy)]
struct Point {
    time: Duration,
    metrics: Option<Metrics>,
}

#[derive(Clone, Copy)]
struct Metrics {
    source: Option<f32>,
    gain: f32,
    limiter: f32,
    output: Option<f32>,
}

#[derive(Clone, Default)]
pub(super) struct History {
    sequences: HashMap<StreamKey, Sequence>,
    tracks: HashMap<StreamKey, VecDeque<Point>>,
}

#[derive(Clone, Copy)]
struct Sequence {
    meter: Option<u64>,
    callback: Option<u64>,
    downstream_control: bool,
}

pub(super) fn has_user_control(stream: &StreamStatus) -> bool {
    stream.user_volume.is_some() || stream.user_muted.is_some()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Freshness {
    Fresh,
    Silent,
    Repeated,
    Unavailable,
}

impl History {
    pub(super) fn observe(
        &mut self,
        time: Duration,
        graph: &Graph,
        daemon: &DaemonStatus,
        pinned: &[StreamKey],
    ) -> HashMap<Id, (StreamKey, Freshness)> {
        self.prune(time);
        let mut next_sequences = HashMap::new();
        let mut observations = HashMap::new();
        for stream in &daemon.streams {
            let Some(key) = StreamKey::resolve(graph, daemon, stream) else {
                continue;
            };
            let downstream_control = has_user_control(stream);
            let previous = self.sequences.get(&key);
            let previous_meter = previous.and_then(|previous| {
                // Moving native gain downstream resets the meter without replacing the filter.
                if previous.downstream_control || !downstream_control {
                    previous.meter
                } else {
                    None
                }
            });
            let previous_callback = previous.and_then(|previous| previous.callback);
            let callback = stream.audio_observation.map(|audio| audio.sequence);
            // Keep the high-water mark even when this poll provides no usable reading.
            next_sequences.insert(
                key,
                Sequence {
                    meter: previous_meter.max(stream.meter_sequence),
                    callback: previous_callback.max(callback),
                    downstream_control,
                },
            );
            let freshness = freshness(daemon.enabled, stream, previous_meter, previous_callback);
            if key.stamped {
                if freshness == Freshness::Fresh {
                    if pinned.contains(&key) {
                        self.reserve(key, pinned);
                    }
                    self.record(
                        key,
                        Point {
                            time,
                            metrics: Some(Metrics {
                                source: stream.source_lufs,
                                gain: stream.gain_db,
                                limiter: stream.limiter_db,
                                output: stream.output_lufs,
                            }),
                        },
                    );
                } else if self
                    .tracks
                    .get(&key)
                    .and_then(|track| track.back())
                    .is_some_and(|point| point.metrics.is_some())
                {
                    self.record(
                        key,
                        Point {
                            time,
                            metrics: None,
                        },
                    );
                }
            }
            observations.insert(stream.node_id, (key, freshness));
        }
        // A stream can temporarily disappear from status while the same filter is still in the graph.
        let serials: std::collections::HashSet<_> = graph
            .nodes
            .values()
            .filter_map(|node| node.key.serial)
            .collect();
        for (&key, &sequence) in &self.sequences {
            if key.core == graph.cookie
                && serials.contains(&key.node_serial)
                && serials.contains(&key.filter_serial)
                && daemon.process.as_ref().is_none_or(|process| {
                    process.pid == key.daemon_pid && process.start_time_ticks == key.daemon_start
                })
            {
                next_sequences.entry(key).or_insert(sequence);
            }
        }
        self.sequences = next_sequences;
        observations
    }

    fn record(&mut self, key: StreamKey, point: Point) {
        if self.tracks.len() >= MAX_TRACKS && !self.tracks.contains_key(&key) {
            return;
        }
        let track = self.tracks.entry(key).or_default();
        if track.len() == MAX_POINTS {
            track.pop_front();
        }
        track.push_back(point);
    }

    fn reserve(&mut self, key: StreamKey, pinned: &[StreamKey]) {
        if self.tracks.contains_key(&key) {
            return;
        }
        if self.tracks.len() >= MAX_TRACKS
            && let Some(oldest) = self
                .tracks
                .iter()
                .filter(|(key, _)| !pinned.contains(key))
                .min_by_key(|(_, track)| track.back().map(|point| point.time))
                .map(|(&key, _)| key)
        {
            self.tracks.remove(&oldest);
        }
        self.tracks.entry(key).or_default();
    }

    pub(super) fn prune(&mut self, now: Duration) {
        let start = now.saturating_sub(WINDOW);
        self.tracks.retain(|_, track| {
            while track.front().is_some_and(|point| point.time < start) {
                track.pop_front();
            }
            !track.is_empty()
        });
    }

    pub(super) fn points(&self, key: StreamKey, stage: Stage, now: Duration) -> Vec<(f64, f64)> {
        self.tracks
            .get(&key)
            .into_iter()
            .flatten()
            .filter_map(|point| {
                let age = now.checked_sub(point.time)?;
                if age > WINDOW {
                    return None;
                }
                let metrics = point.metrics?;
                let metric = match stage {
                    Stage::Source => metrics.source,
                    Stage::Controller => Some(metrics.gain),
                    Stage::Limiter => Some(metrics.limiter),
                    Stage::Output => metrics.output,
                }?;
                metric
                    .is_finite()
                    .then_some((-age.as_secs_f64(), f64::from(metric)))
            })
            .collect()
    }
}

fn freshness(
    enabled: bool,
    stream: &StreamStatus,
    previous_meter: Option<u64>,
    previous_callback: Option<u64>,
) -> Freshness {
    if !enabled
        || stream.lifecycle != StreamLifecycle::Active
        || stream.route != RouteStatus::Healthy
    {
        return Freshness::Unavailable;
    }
    match stream.filter_state.as_deref() {
        Some("paused") if previous_callback.is_some() => return Freshness::Repeated,
        None | Some("streaming") => {}
        _ => return Freshness::Unavailable,
    }
    if let Some(audio) = stream.audio_observation {
        if previous_callback.is_some_and(|previous| previous >= audio.sequence) {
            return Freshness::Repeated;
        }
        match audio.state {
            AudioState::Silent => return Freshness::Silent,
            AudioState::Unavailable => return Freshness::Unavailable,
            AudioState::Signal => {}
        }
    }
    match stream.meter_sequence {
        Some(sequence) if previous_meter.is_none_or(|previous| previous < sequence) => {
            Freshness::Fresh
        }
        Some(_) => Freshness::Repeated,
        None => Freshness::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loudnessd::status::AudioObservation;
    use serde_json::json;

    fn graph(node_serial: u64, filter_serial: u64) -> Graph {
        Graph::parse(
            json!([
                {"id": 0, "type": "PipeWire:Interface:Core", "info": {"cookie": 30}},
                {"id": 1, "type": "PipeWire:Interface:Node", "info": {"props": {
                    "media.class": "Stream/Output/Audio", "object.serial": node_serial
                }}},
                {"id": 2, "type": "PipeWire:Interface:Node", "info": {"props": {
                    "media.name": "loudnessd-playback-1", "object.serial": filter_serial
                }}},
                {"id": 3, "type": "PipeWire:Interface:Link", "info": {
                    "output-node-id": 1, "input-node-id": 2
                }},
            ])
            .to_string()
            .as_bytes(),
        )
        .unwrap()
    }

    fn status() -> DaemonStatus {
        serde_json::from_value(json!({
            "enabled": true, "managed": 1, "active": 1,
            "process": {"pid": 5, "start_time_ticks": 40, "rss_bytes": 0,
                "user_cpu_ticks": 0, "system_cpu_ticks": 0, "clock_ticks_per_second": 100},
            "streams": [{"node_id": 1, "node_serial": 10,
                "filter_node_id": 2, "filter_node_serial": 20, "filter_state": "streaming",
                "domain": "playback", "application": "test", "meter_sequence": 10,
                "lifecycle": "active", "route": "healthy", "control": "settled", "target_lufs": -16.0,
                "source_lufs": -19.0, "output_lufs": -16.0, "gain_db": 3.0,
                "gain_clamped": false, "limiter_db": 0.0, "limiter_max_db": 0.0,
                "audio_observation": {"sequence": 100, "state": "signal"}}]
        }))
        .unwrap()
    }

    #[test]
    fn silent_audio_leaves_a_gap_and_goes_stale_when_callbacks_stop() {
        let graph = graph(10, 20);
        let mut daemon = status();
        let mut history = History::default();
        let poll = |history: &mut History, time, daemon: &DaemonStatus| {
            history.observe(Duration::from_secs(time), &graph, daemon, &[])[&1]
        };
        let (key, first) = poll(&mut history, 1, &daemon);
        assert_eq!(first, Freshness::Fresh);
        daemon.streams[0].meter_sequence = Some(11);
        daemon.streams[0].audio_observation = Some(AudioObservation {
            sequence: 101,
            state: AudioState::Silent,
        });
        assert_eq!(poll(&mut history, 2, &daemon).1, Freshness::Silent);
        daemon.streams[0]
            .audio_observation
            .as_mut()
            .unwrap()
            .sequence = 102;
        assert_eq!(poll(&mut history, 3, &daemon).1, Freshness::Silent);
        assert_eq!(poll(&mut history, 4, &daemon).1, Freshness::Repeated);
        daemon.streams[0].filter_state = Some("paused".to_owned());
        assert_eq!(poll(&mut history, 5, &daemon).1, Freshness::Repeated);
        assert_eq!(
            history.points(key, Stage::Source, Duration::from_secs(5)),
            vec![(-4.0, -19.0)],
        );
        assert!(history.tracks[&key].back().unwrap().metrics.is_none());

        daemon.streams[0].filter_state = Some("streaming".to_owned());
        daemon.streams[0].audio_observation = Some(AudioObservation {
            sequence: 103,
            state: AudioState::Unavailable,
        });
        assert_eq!(poll(&mut history, 6, &daemon).1, Freshness::Unavailable);

        daemon.streams[0].user_volume = Some(1.0);
        daemon.streams[0].meter_sequence = Some(1);
        daemon.streams[0].audio_observation = Some(AudioObservation {
            sequence: 104,
            state: AudioState::Signal,
        });
        assert_eq!(poll(&mut history, 7, &daemon).1, Freshness::Fresh);
        assert_eq!(
            history.points(key, Stage::Source, Duration::from_secs(7)),
            vec![(-6.0, -19.0), (0.0, -19.0)],
        );
    }

    #[test]
    fn replacement_app_or_filter_cannot_join_stale_status_or_graph() {
        let mut daemon = status();
        let mut history = History::default();
        let original = graph(10, 20);
        assert_eq!(
            history.observe(Duration::ZERO, &original, &daemon, &[])[&1].1,
            Freshness::Fresh,
        );
        for (app, filter) in [(11, 20), (10, 21)] {
            let replacement = graph(app, filter);
            assert!(
                history
                    .observe(Duration::ZERO, &replacement, &daemon, &[])
                    .is_empty()
            );
            let mut new_daemon = daemon.clone();
            new_daemon.streams[0].node_serial = Some(app);
            new_daemon.streams[0].filter_node_serial = Some(filter);
            assert!(
                history
                    .observe(Duration::ZERO, &original, &new_daemon, &[])
                    .is_empty()
            );
        }
        daemon.streams[0].node_serial = None;
        assert!(
            history
                .observe(Duration::ZERO, &original, &daemon, &[])
                .is_empty()
        );
    }

    #[test]
    fn legacy_live_meter_never_adds_to_stamped_history() {
        let graph = graph(10, 20);
        let mut daemon = status();
        let mut history = History::default();
        let (stamped, _) = history.observe(Duration::ZERO, &graph, &daemon, &[])[&1];
        daemon.streams[0].node_serial = None;
        daemon.streams[0].filter_node_serial = None;
        daemon.streams[0].audio_observation = None;
        daemon.streams[0].meter_sequence = Some(11);
        let now = Duration::from_secs(1);
        let (legacy, freshness) = history.observe(now, &graph, &daemon, &[])[&1];
        assert_eq!(freshness, Freshness::Fresh);
        assert_ne!(legacy, stamped);
        assert!(history.points(legacy, Stage::Source, now).is_empty());
        assert_eq!(
            history.points(stamped, Stage::Source, now),
            vec![(-1.0, -19.0)]
        );
    }
}
