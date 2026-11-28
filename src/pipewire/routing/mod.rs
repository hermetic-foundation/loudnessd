// SPDX-License-Identifier: AGPL-3.0-or-later

pub mod backend;
pub mod journal;
pub mod links;
pub mod transaction;

use std::{
    collections::{HashMap, HashSet},
    fmt,
};

use serde::{Deserialize, Serialize};

use super::graph::{DiscoveredLink, DiscoveredPort, GraphState, PortDirection};
use crate::normalization::SignalDomain;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct LinkEndpoint {
    pub node_id: u32,
    pub port_id: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct LinkSpec {
    pub output: LinkEndpoint,
    pub input: LinkEndpoint,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChannelRoute {
    pub channel: String,
    pub shared: LinkSpec,
    pub branches: Vec<RouteBranch>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteBranch {
    pub original: OriginalLink,
    pub replacement: LinkSpec,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RoutePlan {
    pub stream_node_id: u32,
    pub filter_node_id: u32,
    pub channels: Vec<ChannelRoute>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteTransition {
    pub stage: Vec<LinkSpec>,
    pub cutover: Vec<OriginalLink>,
    pub activate_filter: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OriginalLink {
    pub link_id: u32,
    pub spec: LinkSpec,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteTeardown {
    pub restore: Vec<LinkSpec>,
    pub deactivate_filter: bool,
    pub remove_owned_links: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteHealth {
    Healthy,
    Superseded,
    EndpointsGone,
    Broken,
}

impl RoutePlan {
    pub fn originals(&self) -> impl Iterator<Item = OriginalLink> + '_ {
        self.channels
            .iter()
            .flat_map(|route| route.branches.iter().map(|branch| branch.original))
    }

    pub fn insertion(&self) -> RouteTransition {
        RouteTransition {
            stage: self
                .channels
                .iter()
                .flat_map(|route| {
                    let shared_is_ingress = route.shared.input.node_id == self.filter_node_id;
                    shared_is_ingress
                        .then_some(route.shared)
                        .into_iter()
                        .chain(route.branches.iter().map(|branch| branch.replacement))
                        .chain((!shared_is_ingress).then_some(route.shared))
                })
                .collect(),
            cutover: self.originals().collect(),
            activate_filter: true,
        }
    }

    pub fn teardown(&self) -> RouteTeardown {
        RouteTeardown {
            restore: self.originals().map(|original| original.spec).collect(),
            deactivate_filter: true,
            remove_owned_links: true,
        }
    }

    pub fn live_direct_routes(&self, graph: &GraphState) -> Vec<LinkSpec> {
        self.channels
            .iter()
            .flat_map(|channel| {
                let live_branch = channel
                    .branches
                    .iter()
                    .any(|branch| link_present(graph, branch.replacement));
                let shared = link_present(graph, channel.shared);
                let direct = self.has_direct_link(graph, channel);
                channel.branches.iter().filter_map(move |branch| {
                    let original = branch.original.spec;
                    let keep = link_present(graph, original)
                        || link_present(graph, branch.replacement)
                        || (!direct && (!shared || !live_branch));
                    (keep && endpoints_present(graph, original)).then_some(original)
                })
            })
            .collect()
    }

    fn has_direct_link(&self, graph: &GraphState, channel: &ChannelRoute) -> bool {
        let playback = channel.shared.input.node_id == self.filter_node_id;
        graph.links().any(|link| {
            if playback {
                link.output_port_id == channel.shared.output.port_id
                    && link.input_node_id != self.filter_node_id
            } else {
                link.input_port_id == channel.shared.input.port_id
                    && link.output_node_id != self.filter_node_id
            }
        })
    }
}

fn link_present(graph: &GraphState, spec: LinkSpec) -> bool {
    graph.contains_link(spec.output.port_id, spec.input.port_id)
}

fn endpoints_present(graph: &GraphState, spec: LinkSpec) -> bool {
    graph.contains_port(
        spec.output.node_id,
        spec.output.port_id,
        PortDirection::Output,
    ) && graph.contains_port(spec.input.node_id, spec.input.port_id, PortDirection::Input)
}

pub fn route_health(plan: &RoutePlan, graph: &GraphState) -> RouteHealth {
    if plan
        .channels
        .iter()
        .any(|channel| plan.has_direct_link(graph, channel))
    {
        return RouteHealth::Superseded;
    }

    if plan.channels.iter().all(|channel| {
        link_present(graph, channel.shared)
            && channel
                .branches
                .iter()
                .all(|branch| link_present(graph, branch.replacement))
    }) {
        RouteHealth::Healthy
    } else if plan
        .originals()
        .all(|original| endpoints_present(graph, original.spec))
    {
        RouteHealth::Broken
    } else {
        RouteHealth::EndpointsGone
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RoutePlanError {
    NoStreamPorts,
    UnsupportedChannelCount {
        count: usize,
    },
    MissingChannel {
        port_id: u32,
    },
    DuplicateStreamChannel {
        channel: String,
    },
    MissingRoute {
        port_id: u32,
    },
    AmbiguousRoute {
        port_id: u32,
    },
    DuplicateRoute {
        port_id: u32,
    },
    DuplicateLinkId {
        link_id: u32,
    },
    StreamIsFilter {
        node_id: u32,
    },
    RouteTouchesFilter {
        link_id: u32,
    },
    MissingFilterPort {
        channel: String,
        direction: PortDirection,
    },
    DuplicateFilterPort {
        channel: String,
        direction: PortDirection,
    },
}

impl fmt::Display for RoutePlanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoStreamPorts => formatter.write_str("stream has no audio ports"),
            Self::UnsupportedChannelCount { count } => write!(
                formatter,
                "unsupported channel count {count}; only mono and stereo are supported"
            ),
            Self::MissingChannel { port_id } => {
                write!(formatter, "port {port_id} has no audio channel label")
            }
            Self::DuplicateStreamChannel { channel } => {
                write!(formatter, "stream has duplicate audio channel {channel}")
            }
            Self::MissingRoute { port_id } => {
                write!(formatter, "port {port_id} has no direct route")
            }
            Self::AmbiguousRoute { port_id } => {
                write!(formatter, "port {port_id} has more than one direct route")
            }
            Self::DuplicateRoute { port_id } => {
                write!(formatter, "port {port_id} has duplicate direct routes")
            }
            Self::DuplicateLinkId { link_id } => {
                write!(formatter, "stream routes reuse link ID {link_id}")
            }
            Self::StreamIsFilter { node_id } => {
                write!(formatter, "stream and filter share node {node_id}")
            }
            Self::RouteTouchesFilter { link_id } => {
                write!(
                    formatter,
                    "direct route {link_id} already connects to the filter"
                )
            }
            Self::MissingFilterPort { channel, direction } => write!(
                formatter,
                "filter has no {} port for channel {channel}",
                direction_name(*direction)
            ),
            Self::DuplicateFilterPort { channel, direction } => write!(
                formatter,
                "filter has duplicate {} ports for channel {channel}",
                direction_name(*direction)
            ),
        }
    }
}

impl std::error::Error for RoutePlanError {}

fn direction_name(direction: PortDirection) -> &'static str {
    match direction {
        PortDirection::Input => "input",
        PortDirection::Output => "output",
    }
}

pub fn plan_route(
    domain: SignalDomain,
    stream_node_id: u32,
    filter_node_id: u32,
    ports: &[DiscoveredPort],
    links: &[DiscoveredLink],
) -> Result<RoutePlan, RoutePlanError> {
    if stream_node_id == filter_node_id {
        return Err(RoutePlanError::StreamIsFilter {
            node_id: stream_node_id,
        });
    }
    let groups = group_stream_routes(domain, stream_node_id, ports, links)?;
    let filter_ports = index_filter_ports(filter_node_id, ports)?;
    let mut routes = Vec::with_capacity(groups.len());
    for group in groups {
        let channel = group.channel;
        let stream_port = LinkEndpoint {
            node_id: stream_node_id,
            port_id: group.port_id,
        };
        let filter_input = LinkEndpoint {
            node_id: filter_node_id,
            port_id: filter_port(&filter_ports, channel, PortDirection::Input)?.port_id,
        };
        let filter_output = LinkEndpoint {
            node_id: filter_node_id,
            port_id: filter_port(&filter_ports, channel, PortDirection::Output)?.port_id,
        };
        let shared = match domain {
            SignalDomain::Playback => LinkSpec {
                output: stream_port,
                input: filter_input,
            },
            SignalDomain::Capture => LinkSpec {
                output: filter_output,
                input: stream_port,
            },
        };
        let mut branches = Vec::with_capacity(group.originals.len());
        for original in group.originals {
            if original.spec.output.node_id == filter_node_id
                || original.spec.input.node_id == filter_node_id
            {
                return Err(RoutePlanError::RouteTouchesFilter {
                    link_id: original.link_id,
                });
            }
            let replacement = match domain {
                SignalDomain::Playback => LinkSpec {
                    output: filter_output,
                    input: original.spec.input,
                },
                SignalDomain::Capture => LinkSpec {
                    output: original.spec.output,
                    input: filter_input,
                },
            };
            branches.push(RouteBranch {
                original,
                replacement,
            });
        }
        routes.push(ChannelRoute {
            channel: channel.to_owned(),
            shared,
            branches,
        });
    }

    Ok(RoutePlan {
        stream_node_id,
        filter_node_id,
        channels: routes,
    })
}

pub(crate) struct StreamChannelRoutes<'a> {
    pub(crate) channel: &'a str,
    pub(crate) port_id: u32,
    pub(crate) originals: Vec<OriginalLink>,
}

pub(crate) fn group_stream_routes<'a>(
    domain: SignalDomain,
    stream_node_id: u32,
    ports: impl IntoIterator<Item = &'a DiscoveredPort>,
    links: impl IntoIterator<Item = &'a DiscoveredLink>,
) -> Result<Vec<StreamChannelRoutes<'a>>, RoutePlanError> {
    let stream_direction = match domain {
        SignalDomain::Playback => PortDirection::Output,
        SignalDomain::Capture => PortDirection::Input,
    };
    let mut stream_ports: Vec<_> = ports
        .into_iter()
        .filter(|port| port.node_id == stream_node_id && port.direction == stream_direction)
        .collect();
    match stream_ports.len() {
        0 => return Err(RoutePlanError::NoStreamPorts),
        1 | 2 => {}
        count => return Err(RoutePlanError::UnsupportedChannelCount { count }),
    }
    stream_ports.sort_by_key(|port| port.port_id);

    let mut by_port: HashMap<u32, Vec<OriginalLink>> = stream_ports
        .iter()
        .map(|port| (port.port_id, Vec::new()))
        .collect();
    let mut link_ids = HashSet::new();
    for link in links {
        let (node_id, port_id) = match domain {
            SignalDomain::Playback => (link.output_node_id, link.output_port_id),
            SignalDomain::Capture => (link.input_node_id, link.input_port_id),
        };
        if node_id != stream_node_id {
            continue;
        }
        if let Some(originals) = by_port.get_mut(&port_id) {
            if !link_ids.insert(link.link_id) {
                return Err(RoutePlanError::DuplicateLinkId {
                    link_id: link.link_id,
                });
            }
            originals.push(OriginalLink {
                link_id: link.link_id,
                spec: LinkSpec {
                    output: LinkEndpoint {
                        node_id: link.output_node_id,
                        port_id: link.output_port_id,
                    },
                    input: LinkEndpoint {
                        node_id: link.input_node_id,
                        port_id: link.input_port_id,
                    },
                },
            });
        }
    }

    let mut channels = HashSet::new();
    let mut groups = Vec::with_capacity(stream_ports.len());
    for port in stream_ports {
        let port_id = port.port_id;
        let channel = port
            .channel
            .as_deref()
            .ok_or(RoutePlanError::MissingChannel { port_id })?;
        if !channels.insert(channel) {
            return Err(RoutePlanError::DuplicateStreamChannel {
                channel: channel.to_owned(),
            });
        }
        let mut originals = by_port.remove(&port_id).unwrap_or_default();
        match originals.len() {
            0 => return Err(RoutePlanError::MissingRoute { port_id }),
            2.. if domain == SignalDomain::Capture => {
                return Err(RoutePlanError::AmbiguousRoute { port_id });
            }
            _ => {}
        }
        originals.sort_by_key(|original| original.spec);
        if originals
            .windows(2)
            .any(|pair| pair[0].spec == pair[1].spec)
        {
            return Err(RoutePlanError::DuplicateRoute { port_id });
        }
        groups.push(StreamChannelRoutes {
            port_id,
            channel,
            originals,
        });
    }
    Ok(groups)
}

type FilterPortIndex<'a> = HashMap<(&'a str, PortDirection), &'a DiscoveredPort>;

fn index_filter_ports(
    filter_node_id: u32,
    ports: &[DiscoveredPort],
) -> Result<FilterPortIndex<'_>, RoutePlanError> {
    let mut indexed = HashMap::new();
    for port in ports.iter().filter(|port| port.node_id == filter_node_id) {
        let Some(channel) = port.channel.as_deref() else {
            return Err(RoutePlanError::MissingChannel {
                port_id: port.port_id,
            });
        };
        if indexed.insert((channel, port.direction), port).is_some() {
            return Err(RoutePlanError::DuplicateFilterPort {
                channel: channel.to_owned(),
                direction: port.direction,
            });
        }
    }
    Ok(indexed)
}

fn filter_port<'a>(
    ports: &FilterPortIndex<'a>,
    channel: &str,
    direction: PortDirection,
) -> Result<&'a DiscoveredPort, RoutePlanError> {
    ports
        .get(&(channel, direction))
        .copied()
        .ok_or_else(|| RoutePlanError::MissingFilterPort {
            channel: channel.to_owned(),
            direction,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(id: u32, node: u32, direction: PortDirection, channel: &str) -> DiscoveredPort {
        DiscoveredPort {
            port_id: id,
            node_id: node,
            direction,
            name: None,
            channel: Some(channel.to_owned()),
            format_dsp: None,
        }
    }

    fn link(
        id: u32,
        output_node: u32,
        output_port: u32,
        input_node: u32,
        input_port: u32,
    ) -> DiscoveredLink {
        DiscoveredLink {
            link_id: id,
            output_node_id: output_node,
            output_port_id: output_port,
            input_node_id: input_node,
            input_port_id: input_port,
        }
    }

    fn spec(output_node: u32, output_port: u32, input_node: u32, input_port: u32) -> LinkSpec {
        LinkSpec {
            output: LinkEndpoint {
                node_id: output_node,
                port_id: output_port,
            },
            input: LinkEndpoint {
                node_id: input_node,
                port_id: input_port,
            },
        }
    }

    fn graph_with(objects: impl IntoIterator<Item = DiscoveredLink>) -> GraphState {
        let mut graph = GraphState::default();
        for link in objects {
            graph.insert(crate::pipewire::graph::GraphObject::Link(link));
        }
        graph
    }

    #[test]
    fn plans_playback_between_application_and_sink() {
        let ports = [
            port(11, 10, PortDirection::Output, "FL"),
            port(21, 20, PortDirection::Input, "FL"),
            port(31, 30, PortDirection::Input, "FL"),
            port(32, 30, PortDirection::Output, "FL"),
        ];
        let plan = plan_route(
            SignalDomain::Playback,
            10,
            30,
            &ports,
            &[link(40, 10, 11, 20, 21)],
        )
        .unwrap();

        assert_eq!(plan.originals().next().unwrap().link_id, 40);
        assert_eq!(
            plan.insertion().stage,
            [spec(10, 11, 30, 31), spec(30, 32, 20, 21)]
        );
    }

    #[test]
    fn reports_route_health_from_live_link_topology() {
        let plan = plan_route(
            SignalDomain::Playback,
            10,
            30,
            &[
                port(11, 10, PortDirection::Output, "FL"),
                port(31, 30, PortDirection::Input, "FL"),
                port(32, 30, PortDirection::Output, "FL"),
            ],
            &[link(40, 10, 11, 20, 21)],
        )
        .unwrap();
        let mut healthy = GraphState::default();
        for discovered_port in [
            port(11, 10, PortDirection::Output, "FL"),
            port(21, 20, PortDirection::Input, "FL"),
            port(31, 30, PortDirection::Input, "FL"),
            port(32, 30, PortDirection::Output, "FL"),
        ] {
            healthy.insert(crate::pipewire::graph::GraphObject::Port(discovered_port));
        }
        for discovered_link in [link(41, 10, 11, 30, 31), link(42, 30, 32, 20, 21)] {
            healthy.insert(crate::pipewire::graph::GraphObject::Link(discovered_link));
        }
        assert_eq!(route_health(&plan, &healthy), RouteHealth::Healthy);

        healthy.remove_id(21);
        assert_eq!(route_health(&plan, &healthy), RouteHealth::EndpointsGone);
        healthy.insert(crate::pipewire::graph::GraphObject::Port(port(
            21,
            99,
            PortDirection::Input,
            "FL",
        )));
        assert_eq!(route_health(&plan, &healthy), RouteHealth::EndpointsGone);

        let superseded = graph_with([link(43, 10, 11, 50, 51)]);
        assert_eq!(route_health(&plan, &superseded), RouteHealth::Superseded);

        let mut broken = GraphState::default();
        broken.insert(crate::pipewire::graph::GraphObject::Port(port(
            11,
            10,
            PortDirection::Output,
            "FL",
        )));
        broken.insert(crate::pipewire::graph::GraphObject::Port(port(
            21,
            20,
            PortDirection::Input,
            "FL",
        )));
        assert_eq!(route_health(&plan, &broken), RouteHealth::Broken);

        assert_eq!(
            route_health(&plan, &GraphState::default()),
            RouteHealth::EndpointsGone
        );
    }

    #[test]
    fn plans_capture_between_source_and_application() {
        let ports = [
            port(11, 10, PortDirection::Output, "FR"),
            port(21, 20, PortDirection::Input, "FR"),
            port(31, 30, PortDirection::Input, "FR"),
            port(32, 30, PortDirection::Output, "FR"),
        ];
        let plan = plan_route(
            SignalDomain::Capture,
            20,
            30,
            &ports,
            &[link(40, 10, 11, 20, 21)],
        )
        .unwrap();

        assert_eq!(
            plan.insertion().stage,
            [spec(10, 11, 30, 31), spec(30, 32, 20, 21)]
        );
        assert_eq!(plan.channels[0].shared, spec(30, 32, 20, 21));
    }

    #[test]
    fn rejects_capture_fan_in_on_the_stream_input() {
        let error = plan_route(
            SignalDomain::Capture,
            20,
            30,
            &[
                port(21, 20, PortDirection::Input, "FL"),
                port(31, 30, PortDirection::Input, "FL"),
                port(32, 30, PortDirection::Output, "FL"),
            ],
            &[link(40, 10, 11, 20, 21), link(41, 22, 23, 20, 21)],
        )
        .unwrap_err();

        assert_eq!(error, RoutePlanError::AmbiguousRoute { port_id: 21 });
    }

    #[test]
    fn rejects_duplicate_playback_endpoints_and_routes_to_the_filter() {
        let ports = [
            port(11, 10, PortDirection::Output, "FL"),
            port(31, 30, PortDirection::Input, "FL"),
            port(32, 30, PortDirection::Output, "FL"),
        ];
        assert_eq!(
            plan_route(
                SignalDomain::Playback,
                10,
                30,
                &ports,
                &[link(40, 10, 11, 20, 21), link(41, 10, 11, 20, 21)],
            ),
            Err(RoutePlanError::DuplicateRoute { port_id: 11 })
        );
        assert_eq!(
            plan_route(
                SignalDomain::Playback,
                10,
                30,
                &ports,
                &[link(40, 10, 11, 20, 21), link(41, 10, 11, 30, 31)],
            ),
            Err(RoutePlanError::RouteTouchesFilter { link_id: 41 })
        );
    }

    #[test]
    fn rejects_incomplete_filter_channel_pairs() {
        let ports = [
            port(11, 10, PortDirection::Output, "FL"),
            port(31, 30, PortDirection::Input, "FL"),
        ];
        let error = plan_route(
            SignalDomain::Playback,
            10,
            30,
            &ports,
            &[link(40, 10, 11, 20, 21)],
        )
        .unwrap_err();

        assert_eq!(
            error,
            RoutePlanError::MissingFilterPort {
                channel: "FL".to_owned(),
                direction: PortDirection::Output,
            }
        );
    }

    #[test]
    fn route_errors_have_stable_human_readable_messages() {
        assert_eq!(
            RoutePlanError::AmbiguousRoute { port_id: 11 }.to_string(),
            "port 11 has more than one direct route"
        );
        assert_eq!(
            RoutePlanError::MissingFilterPort {
                channel: "FL".to_owned(),
                direction: PortDirection::Input,
            }
            .to_string(),
            "filter has no input port for channel FL"
        );
    }

    #[test]
    fn stages_shared_ingress_and_disjoint_branches_for_stereo_fan_out() {
        let ports = [
            port(11, 10, PortDirection::Output, "FL"),
            port(12, 10, PortDirection::Output, "FR"),
            port(31, 30, PortDirection::Input, "FL"),
            port(32, 30, PortDirection::Output, "FL"),
            port(33, 30, PortDirection::Input, "FR"),
            port(34, 30, PortDirection::Output, "FR"),
        ];
        let links = [
            link(43, 10, 12, 50, 52),
            link(40, 10, 11, 20, 21),
            link(42, 10, 11, 50, 51),
            link(41, 10, 12, 20, 22),
            link(44, 60, 11, 70, 71),
            link(45, 80, 81, 10, 11),
        ];
        let plan = plan_route(SignalDomain::Playback, 10, 30, &ports, &links).unwrap();

        let transition = plan.insertion();
        assert_eq!(
            transition.stage,
            [
                spec(10, 11, 30, 31),
                spec(30, 32, 20, 21),
                spec(30, 32, 50, 51),
                spec(10, 12, 30, 33),
                spec(30, 34, 20, 22),
                spec(30, 34, 50, 52),
            ]
        );
        assert_eq!(
            transition
                .cutover
                .iter()
                .map(|original| original.link_id)
                .collect::<Vec<_>>(),
            [40, 42, 41, 43]
        );
        assert!(transition.activate_filter);

        let teardown = plan.teardown();
        assert_eq!(
            teardown.restore,
            [
                spec(10, 11, 20, 21),
                spec(10, 11, 50, 51),
                spec(10, 12, 20, 22),
                spec(10, 12, 50, 52),
            ]
        );
        assert!(teardown.deactivate_filter);
        assert!(teardown.remove_owned_links);

        let asymmetric = plan_route(SignalDomain::Playback, 10, 30, &ports, &links[1..]).unwrap();
        assert_eq!(asymmetric.insertion().stage.len(), 5);
        assert_eq!(asymmetric.originals().count(), 3);
    }
}
