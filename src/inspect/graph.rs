// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

pub(super) type Id = u32;
const MAX_WALK_STEPS: usize = 256;
const MAX_SNAPSHOT_WALK_STEPS: usize = 32_768;
const MAX_PATH_NODES: usize = 32;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) enum Direction {
    Playback,
    Capture,
}

impl Direction {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Playback => "playback",
            Self::Capture => "capture",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) struct NodeKey {
    pub id: Id,
    pub serial: Option<u64>,
}

#[derive(Debug, Default)]
pub(super) struct Volume {
    pub gain: Vec<f64>,
    pub mute: Option<bool>,
}

#[derive(Debug)]
pub(super) struct Node {
    pub key: NodeKey,
    name: String,
    media_name: String,
    pub label: String,
    pub app: String,
    pub app_label: String,
    pub volume: Volume,
    pub pid: Option<u32>,
    class: String,
    audio: bool,
}

impl Node {
    pub(super) fn is_normalizer_for(&self, direction: Direction, stream: Id) -> bool {
        let name = format!("loudnessd-{}-{stream}", direction.name());
        self.media_name == name || self.name == name
    }

    pub(super) fn direction(&self) -> Option<Direction> {
        match self.class.as_str() {
            "Stream/Output/Audio" => Some(Direction::Playback),
            "Stream/Input/Audio" => Some(Direction::Capture),
            _ => None,
        }
    }

    pub(super) fn endpoint(&self, direction: Direction) -> bool {
        match direction {
            Direction::Playback => self.class == "Audio/Sink",
            Direction::Capture => {
                matches!(self.class.as_str(), "Audio/Source" | "Audio/Source/Virtual")
            }
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Edge {
    pub ports: Vec<(String, String)>,
    pub inactive_states: BTreeSet<String>,
    monitor_only: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum End {
    Endpoint(Id),
    Unlinked,
    OtherNode,
    Cycle,
    Limit,
}

#[derive(Debug)]
pub(super) struct Route {
    pub stream: Id,
    pub nodes: Vec<Id>,
    pub end: End,
}

#[derive(Debug, Default)]
pub(super) struct Graph {
    pub nodes: BTreeMap<Id, Node>,
    pub edges: BTreeMap<(Id, Id), Edge>,
    pub groups: BTreeMap<(Direction, Option<Id>), Vec<Route>>,
    pub cookie: Option<u64>,
}

#[derive(Deserialize)]
struct Object {
    id: Id,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    info: Value,
}

#[derive(Default, PartialEq)]
enum PortKind {
    Audio,
    Other,
    #[default]
    Unknown,
}

#[derive(Default)]
struct Port {
    name: String,
    monitor: bool,
    kind: PortKind,
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn id(value: &Value) -> Option<Id> {
    number(value)?.try_into().ok()
}

fn text<'a>(props: &'a Value, key: &str) -> Option<&'a str> {
    props[key].as_str().filter(|text| !text.is_empty())
}

fn flag(value: &Value) -> Option<bool> {
    match value.as_str() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => value.as_bool(),
    }
}

fn volume_from_props<'a>(entries: impl IntoIterator<Item = &'a Value>) -> Volume {
    let mut volume = Volume::default();
    let mut scalar = None;
    let mut channels = None;
    for props in entries {
        if let Some(values) = props["channelVolumes"].as_array() {
            channels = Some(
                values
                    .iter()
                    .map(Value::as_f64)
                    .collect::<Option<Vec<_>>>()
                    .unwrap_or_default(),
            );
        }
        scalar = props["volume"].as_f64().or(scalar);
        volume.mute = flag(&props["mute"]).or(volume.mute);
    }
    let gain = channels.unwrap_or_else(|| scalar.into_iter().collect());
    if gain.iter().all(|gain| gain.is_finite() && *gain >= 0.0) {
        volume.gain = gain;
    }
    volume
}

fn volume(info: &Value, class: &str, devices: &BTreeMap<Id, &Value>) -> Volume {
    let mut volume = volume_from_props(info["params"]["Props"].as_array().into_iter().flatten());
    if volume.gain.is_empty() || volume.mute.is_none() {
        let props = &info["props"];
        let route = || {
            let direction = match class {
                "Audio/Sink" => "Output",
                "Audio/Source" => "Input",
                _ => return None,
            };
            let device = devices.get(&id(&props["device.id"])?)?;
            let profile_device = id(&props["card.profile.device"])?;
            let mut routes = device["params"]["Route"]
                .as_array()?
                .iter()
                .filter(|route| {
                    id(&route["device"]) == Some(profile_device)
                        && text(route, "direction")
                            .is_some_and(|actual| actual.eq_ignore_ascii_case(direction))
                });
            let route = routes.next()?;
            (routes.next().is_none()).then_some(&route["props"])
        };
        if let Some(route) = route() {
            let fallback = volume_from_props([route]);
            if volume.gain.is_empty() {
                volume.gain = fallback.gain;
            }
            volume.mute = volume.mute.or(fallback.mute);
        }
    }
    volume
}

impl Graph {
    pub(super) fn parse(bytes: &[u8]) -> serde_json::Result<Self> {
        let objects: Vec<Object> = serde_json::from_slice(bytes)?;
        let mut graph = Self::default();
        let mut ports = BTreeMap::new();
        let devices: BTreeMap<_, _> = objects
            .iter()
            .filter(|obj| obj.kind == "PipeWire:Interface:Device")
            .map(|obj| (obj.id, &obj.info))
            .collect();
        let clients: BTreeMap<_, _> = objects
            .iter()
            .filter(|obj| obj.kind == "PipeWire:Interface:Client")
            .filter_map(|obj| {
                let props = &obj.info["props"];
                let pid = id(&props["pipewire.sec.pid"])
                    .or_else(|| id(&props["application.process.id"]))?;
                Some((obj.id, pid))
            })
            .collect();

        for Object {
            id: object,
            kind,
            info,
        } in &objects
        {
            let props = &info["props"];
            match kind.as_str() {
                "PipeWire:Interface:Core" => graph.cookie = number(&info["cookie"]),
                "PipeWire:Interface:Node" => {
                    let get = |key| text(props, key);
                    let class = get("media.class").unwrap_or_default();
                    let name = get("node.name").unwrap_or_default();
                    let label = get("node.description")
                        .or_else(|| get("node.nick"))
                        .or_else(|| get("media.name"))
                        .or_else(|| get("node.name"))
                        .map_or_else(|| format!("Node #{object}"), str::to_owned);
                    let app = get("application.id")
                        .or_else(|| get("application.name"))
                        .or_else(|| get("application.process.binary"));
                    graph.nodes.insert(
                        *object,
                        Node {
                            key: NodeKey {
                                id: *object,
                                serial: number(&props["object.serial"]),
                            },
                            name: name.to_owned(),
                            media_name: get("media.name").unwrap_or_default().to_owned(),
                            app_label: get("application.name").or(app).unwrap_or(&label).to_owned(),
                            app: app.map_or_else(|| format!("node:{object}"), str::to_owned),
                            label,
                            volume: volume(info, class, &devices),
                            pid: id(&props["client.id"])
                                .and_then(|client| clients.get(&client).copied()),
                            class: class.to_owned(),
                            audio: class.split('/').any(|part| part == "Audio")
                                || get("media.type") == Some("Audio"),
                        },
                    );
                }
                "PipeWire:Interface:Port" => {
                    let format = text(props, "format.dsp").unwrap_or_default();
                    let kind = if format.contains("audio") || text(props, "audio.channel").is_some()
                    {
                        PortKind::Audio
                    } else if format.contains("midi")
                        || format.contains("video")
                        || format.contains("control")
                    {
                        PortKind::Other
                    } else {
                        PortKind::Unknown
                    };
                    ports.insert(
                        *object,
                        Port {
                            name: text(props, "port.name").unwrap_or_default().to_owned(),
                            monitor: flag(&props["port.monitor"]) == Some(true),
                            kind,
                        },
                    );
                }
                _ => {}
            }
        }

        let mut audio_edges = BTreeSet::new();
        for Object { kind, info, .. } in &objects {
            if kind != "PipeWire:Interface:Link" {
                continue;
            }
            let props = &info["props"];
            let field = |info_key, prop| id(&info[info_key]).or_else(|| id(&props[prop]));
            let (Some(out), Some(input)) = (
                field("output-node-id", "link.output.node"),
                field("input-node-id", "link.input.node"),
            ) else {
                continue;
            };
            let (Some(source), Some(destination)) =
                (graph.nodes.get(&out), graph.nodes.get(&input))
            else {
                continue;
            };
            let format = &info["format"]["mediaType"];
            let out_port = field("output-port-id", "link.output.port");
            let in_port = field("input-port-id", "link.input.port");
            let port = |id: Option<Id>| id.and_then(|id| ports.get(&id));
            let (out_metadata, in_metadata) = (port(out_port), port(in_port));
            let port_is = |kind| {
                [out_metadata, in_metadata]
                    .into_iter()
                    .flatten()
                    .any(|port| port.kind == kind)
            };
            let audio = match format.as_str() {
                Some("audio") => true,
                Some(format) if format != "unknown" => continue,
                _ if port_is(PortKind::Other) => continue,
                _ => port_is(PortKind::Audio),
            };
            let pair = (out, input);
            if audio || (source.audio && destination.audio) {
                audio_edges.insert(pair);
            }
            let monitor = out_metadata.is_some_and(|port| port.monitor);
            let edge = graph
                .edges
                .entry(pair)
                .and_modify(|edge| edge.monitor_only &= monitor)
                .or_insert_with(|| Edge {
                    monitor_only: monitor,
                    ..Edge::default()
                });
            if let Some(state) = text(info, "state").filter(|state| *state != "active") {
                edge.inactive_states.insert(state.to_owned());
            }
            if let (Some(out_port), Some(in_port)) = (out_port, in_port) {
                let name = |port: Option<&Port>, id| {
                    port.filter(|port| !port.name.is_empty())
                        .map_or_else(|| format!("#{id}"), |port| port.name.clone())
                };
                edge.ports
                    .push((name(out_metadata, out_port), name(in_metadata, in_port)));
            }
        }
        graph.build_groups(audio_edges);
        graph.edges.values_mut().for_each(|edge| {
            edge.ports.sort_unstable();
            edge.ports.dedup();
        });
        Ok(graph)
    }

    fn build_groups(&mut self, audio_edges: BTreeSet<(Id, Id)>) {
        let mut forward = BTreeMap::<Id, Vec<Id>>::new();
        let mut reverse = BTreeMap::<Id, Vec<Id>>::new();
        for &(out, input) in self.edges.keys() {
            forward.entry(out).or_default().push(input);
            reverse.entry(input).or_default().push(out);
        }

        let mut covered = BTreeSet::new();
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        let mut remaining = MAX_SNAPSHOT_WALK_STEPS;
        let mut add = |covered: &mut BTreeSet<_>, direction, route: Route| {
            covered.extend(route.nodes.windows(2).map(|pair| (pair[0], pair[1])));
            let endpoint = match route.end {
                End::Endpoint(id) => Some(id),
                _ => None,
            };
            groups.entry((direction, endpoint)).or_default().push(route);
        };
        for node in self.nodes.values() {
            let Some(direction) = node.direction() else {
                continue;
            };
            let adjacency = match direction {
                Direction::Playback => &forward,
                Direction::Capture => &reverse,
            };
            for route in self.walk(
                node.key.id,
                direction,
                adjacency,
                vec![node.key.id],
                &mut remaining,
            ) {
                add(&mut covered, direction, route);
            }
        }

        // Surface explicit audio links that are outside application walks, e.g. a hardware loopback.
        for (out, input) in audio_edges {
            if covered.contains(&(out, input)) {
                continue;
            }
            for route in self.walk(
                out,
                Direction::Playback,
                &forward,
                vec![out, input],
                &mut remaining,
            ) {
                add(&mut covered, Direction::Playback, route);
            }
        }
        for node in self.nodes.values() {
            for direction in [Direction::Playback, Direction::Capture] {
                let id = node.key.id;
                let terminal = match direction {
                    Direction::Playback => forward
                        .get(&id)
                        .into_iter()
                        .flatten()
                        .all(|&other| self.edges[&(id, other)].monitor_only),
                    Direction::Capture => !reverse.contains_key(&id),
                };
                if terminal && node.endpoint(direction) {
                    groups.entry((direction, Some(node.key.id))).or_default();
                }
            }
        }
        self.groups = groups;
    }

    fn walk(
        &self,
        stream: Id,
        direction: Direction,
        adjacent: &BTreeMap<Id, Vec<Id>>,
        mut first: Vec<Id>,
        remaining: &mut usize,
    ) -> Vec<Route> {
        let max_steps = (*remaining).min(MAX_WALK_STEPS);
        if max_steps == 0 {
            if direction == Direction::Capture {
                first.reverse();
            }
            return vec![Route {
                stream,
                nodes: first,
                end: End::Limit,
            }];
        }
        let mut pending = std::collections::VecDeque::from([first]);
        let mut routes = Vec::new();
        let mut steps = 0;
        while let Some(mut nodes) = pending.pop_front() {
            steps += 1;
            let here = *nodes.last().expect("walks start at a node");
            let previous = nodes.iter().rev().nth(1).copied();
            let node = &self.nodes[&here];
            let mut next = adjacent
                .get(&here)
                .into_iter()
                .flatten()
                .copied()
                .filter(|&other| {
                    direction == Direction::Capture || !self.edges[&(here, other)].monitor_only
                });
            let end = if nodes[..nodes.len() - 1].contains(&here) {
                End::Cycle
            } else if direction == Direction::Capture
                && node.class == "Audio/Sink"
                && previous.is_some_and(|previous| self.edges[&(here, previous)].monitor_only)
            {
                End::Endpoint(here)
            } else if here != stream && node.direction().is_some() {
                End::OtherNode
            } else if let Some(first) = next.next() {
                if nodes.len() >= MAX_PATH_NODES || steps + pending.len() >= max_steps {
                    End::Limit
                } else {
                    let budget = max_steps - steps - pending.len();
                    for other in std::iter::once(first).chain(next.by_ref()).take(budget) {
                        let mut branch = nodes.clone();
                        branch.push(other);
                        pending.push_back(branch);
                    }
                    if next.next().is_some() {
                        if direction == Direction::Capture {
                            nodes.reverse();
                        }
                        routes.push(Route {
                            stream,
                            nodes,
                            end: End::Limit,
                        });
                    }
                    continue;
                }
            } else if node.endpoint(direction) {
                End::Endpoint(here)
            } else if nodes.len() == 1 {
                End::Unlinked
            } else {
                End::OtherNode
            };

            if direction == Direction::Capture {
                nodes.reverse();
            }
            routes.push(Route { stream, nodes, end });
        }
        *remaining -= steps;
        routes
    }
}
