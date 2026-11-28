// SPDX-License-Identifier: AGPL-3.0-or-later

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use crate::pipewire::{
    graph::{DiscoveredStream, GraphState},
    routing::{LinkSpec, RoutePlanError, group_stream_routes},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ChannelReadiness {
    Pending,
    Ready {
        channels: Vec<String>,
        // The sorted endpoint pairs for each channel, independent of link IDs.
        topology: Vec<Vec<LinkSpec>>,
    },
    Skipped(String),
}

#[derive(Clone, Debug)]
struct Candidate {
    readiness: ChannelReadiness,
    stable_since: Instant,
}

#[derive(Debug, Default)]
pub(super) struct ChannelSettler {
    candidates: HashMap<u32, Candidate>,
}

impl ChannelSettler {
    pub(super) fn observe(
        &mut self,
        node_id: u32,
        readiness: ChannelReadiness,
        now: Instant,
        settle_for: Duration,
    ) -> ChannelReadiness {
        if readiness == ChannelReadiness::Pending {
            self.candidates.remove(&node_id);
            return ChannelReadiness::Pending;
        }

        match self.candidates.get(&node_id) {
            Some(candidate)
                if candidate.readiness == readiness
                    && now.saturating_duration_since(candidate.stable_since) >= settle_for =>
            {
                self.candidates.remove(&node_id);
                readiness
            }
            Some(candidate) if candidate.readiness == readiness => ChannelReadiness::Pending,
            _ => {
                self.candidates.insert(
                    node_id,
                    Candidate {
                        readiness,
                        stable_since: now,
                    },
                );
                ChannelReadiness::Pending
            }
        }
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(u32) -> bool) {
        self.candidates.retain(|node_id, _| keep(*node_id));
    }

    pub(super) fn clear(&mut self) {
        self.candidates.clear();
    }
}

pub(super) fn channel_readiness(stream: &DiscoveredStream, graph: &GraphState) -> ChannelReadiness {
    let mut groups =
        match group_stream_routes(stream.domain, stream.node_id, graph.ports(), graph.links()) {
            Ok(groups) => groups,
            Err(RoutePlanError::NoStreamPorts | RoutePlanError::MissingRoute { .. }) => {
                return ChannelReadiness::Pending;
            }
            Err(RoutePlanError::MissingChannel { port_id }) => {
                return ChannelReadiness::Skipped(format!(
                    "stream port {port_id} has no audio channel label"
                ));
            }
            Err(error) => return ChannelReadiness::Skipped(error.to_string()),
        };
    groups.sort_by_key(|group| group.channel);
    let (channels, topology) = groups
        .into_iter()
        .map(|group| {
            (
                group.channel.to_owned(),
                group
                    .originals
                    .into_iter()
                    .map(|original| original.spec)
                    .collect(),
            )
        })
        .unzip();
    ChannelReadiness::Ready { channels, topology }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        normalization::SignalDomain,
        pipewire::graph::{DiscoveredLink, DiscoveredPort, GraphObject, PortDirection},
    };

    fn stream(domain: SignalDomain) -> DiscoveredStream {
        DiscoveredStream {
            node_id: 10,
            domain,
            application_id: Some("org.example.Player".to_owned()),
            application_name: None,
            process_binary: None,
            media_name: None,
        }
    }

    fn port(id: u32, direction: PortDirection, channel: Option<&str>) -> GraphObject {
        GraphObject::Port(DiscoveredPort {
            port_id: id,
            node_id: 10,
            direction,
            name: None,
            channel: channel.map(str::to_owned),
            format_dsp: None,
        })
    }

    fn playback_link(id: u32, output_port_id: u32) -> DiscoveredLink {
        DiscoveredLink {
            link_id: id,
            output_node_id: 10,
            output_port_id,
            input_node_id: 20,
            input_port_id: 100 + id,
        }
    }

    #[test]
    fn waits_for_ports_and_links_to_appear() {
        let mut graph = GraphState::default();
        assert_eq!(
            channel_readiness(&stream(SignalDomain::Playback), &graph),
            ChannelReadiness::Pending
        );

        graph.insert(port(11, PortDirection::Output, Some("FL")));
        assert_eq!(
            channel_readiness(&stream(SignalDomain::Playback), &graph),
            ChannelReadiness::Pending
        );
    }

    fn mono_playback() -> GraphState {
        let mut graph = GraphState::default();
        graph.insert(port(11, PortDirection::Output, Some("FL")));
        graph.insert(GraphObject::Link(playback_link(1, 11)));
        graph
    }

    fn assert_ready_channels(readiness: ChannelReadiness, expected: &[&str]) {
        let ChannelReadiness::Ready { channels, .. } = readiness else {
            panic!("expected ready channels, got {readiness:?}");
        };
        assert_eq!(
            channels.iter().map(String::as_str).collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn accepts_mono_and_stereo_with_asymmetric_playback_fan_out() {
        let mut graph = mono_playback();
        let playback = stream(SignalDomain::Playback);
        assert_ready_channels(channel_readiness(&playback, &graph), &["FL"]);

        graph.insert(port(12, PortDirection::Output, Some("FR")));
        graph.insert(GraphObject::Link(playback_link(2, 12)));
        graph.insert(GraphObject::Link(playback_link(3, 11)));
        assert_ready_channels(channel_readiness(&playback, &graph), &["FL", "FR"]);
    }

    #[test]
    fn capture_requires_exactly_one_incoming_route() {
        let capture = stream(SignalDomain::Capture);
        let mut graph = GraphState::default();
        graph.insert(port(21, PortDirection::Input, Some("MONO")));
        graph.insert(GraphObject::Link(playback_link(1, 21)));
        assert_eq!(
            channel_readiness(&capture, &graph),
            ChannelReadiness::Pending
        );

        let input = DiscoveredLink {
            link_id: 3,
            output_node_id: 20,
            output_port_id: 120,
            input_node_id: 10,
            input_port_id: 21,
        };
        graph.insert(GraphObject::Link(input.clone()));
        assert_ready_channels(channel_readiness(&capture, &graph), &["MONO"]);

        graph.insert(GraphObject::Link(DiscoveredLink {
            link_id: 4,
            output_port_id: 121,
            ..input
        }));
        assert_eq!(
            channel_readiness(&capture, &graph),
            ChannelReadiness::Skipped("port 21 has more than one direct route".to_owned())
        );
    }

    #[test]
    fn explains_permanently_unsupported_topology() {
        let mut missing_label = GraphState::default();
        missing_label.insert(port(11, PortDirection::Output, None));
        assert_eq!(
            channel_readiness(&stream(SignalDomain::Playback), &missing_label),
            ChannelReadiness::Skipped("stream port 11 has no audio channel label".to_owned())
        );

        let mut duplicate = mono_playback();
        duplicate.insert(GraphObject::Link(DiscoveredLink {
            link_id: 2,
            ..playback_link(1, 11)
        }));
        assert_eq!(
            channel_readiness(&stream(SignalDomain::Playback), &duplicate),
            ChannelReadiness::Skipped("port 11 has duplicate direct routes".to_owned())
        );

        let mut multichannel = GraphState::default();
        for (id, channel) in [(11, "FL"), (12, "FR"), (13, "FC")] {
            multichannel.insert(port(id, PortDirection::Output, Some(channel)));
        }
        assert_eq!(
            channel_readiness(&stream(SignalDomain::Playback), &multichannel),
            ChannelReadiness::Skipped(
                "unsupported channel count 3; only mono and stereo are supported".to_owned()
            )
        );
    }

    #[test]
    fn endpoint_changes_restart_the_settle_window() {
        let playback = stream(SignalDomain::Playback);
        let mut graph = mono_playback();
        graph.insert(GraphObject::Link(playback_link(2, 11)));
        let original = channel_readiness(&playback, &graph);

        let mut reordered = GraphState::default();
        reordered.insert(GraphObject::Link(playback_link(2, 11)));
        reordered.insert(port(11, PortDirection::Output, Some("FL")));
        reordered.insert(GraphObject::Link(DiscoveredLink {
            link_id: 3,
            ..playback_link(1, 11)
        }));
        assert_eq!(channel_readiness(&playback, &reordered), original);

        graph.insert(GraphObject::Link(DiscoveredLink {
            input_port_id: 150,
            ..playback_link(2, 11)
        }));
        let changed = channel_readiness(&playback, &graph);
        assert_ready_channels(changed.clone(), &["FL"]);
        assert_ne!(changed, original);

        let started = Instant::now();
        let settle_for = Duration::from_millis(500);
        let mut settler = ChannelSettler::default();
        for (elapsed, readiness) in [
            (0, original),
            (499, channel_readiness(&playback, &reordered)),
            (500, changed.clone()),
            (999, changed.clone()),
        ] {
            assert_eq!(
                settler.observe(
                    10,
                    readiness,
                    started + Duration::from_millis(elapsed),
                    settle_for
                ),
                ChannelReadiness::Pending
            );
        }
        assert_eq!(
            settler.observe(
                10,
                changed.clone(),
                started + Duration::from_millis(1_000),
                settle_for,
            ),
            changed
        );
    }

    #[test]
    fn incomplete_topology_resets_the_settle_window() {
        let started = Instant::now();
        let settle_for = Duration::from_millis(500);
        let mut settler = ChannelSettler::default();
        let ready = channel_readiness(&stream(SignalDomain::Playback), &mono_playback());
        assert_eq!(
            settler.observe(10, ready.clone(), started, settle_for),
            ChannelReadiness::Pending
        );
        assert_eq!(
            settler.observe(
                10,
                ChannelReadiness::Pending,
                started + Duration::from_millis(300),
                settle_for,
            ),
            ChannelReadiness::Pending
        );
        assert_eq!(
            settler.observe(
                10,
                ready.clone(),
                started + Duration::from_millis(500),
                settle_for,
            ),
            ChannelReadiness::Pending
        );
        assert_eq!(
            settler.observe(
                10,
                ready.clone(),
                started + Duration::from_millis(1_000),
                settle_for,
            ),
            ready
        );
    }

    #[test]
    fn requires_a_stable_failure_before_skipping() {
        let started = Instant::now();
        let settle_for = Duration::from_millis(500);
        let reason = "port 11 has duplicate direct routes".to_owned();
        let mut settler = ChannelSettler::default();
        let ready = channel_readiness(&stream(SignalDomain::Playback), &mono_playback());

        assert_eq!(
            settler.observe(
                10,
                ChannelReadiness::Skipped(reason.clone()),
                started,
                settle_for,
            ),
            ChannelReadiness::Pending
        );
        assert_eq!(
            settler.observe(10, ready, started + Duration::from_millis(250), settle_for,),
            ChannelReadiness::Pending
        );
        assert_eq!(
            settler.observe(
                10,
                ChannelReadiness::Skipped(reason.clone()),
                started + Duration::from_millis(500),
                settle_for,
            ),
            ChannelReadiness::Pending
        );
        assert_eq!(
            settler.observe(
                10,
                ChannelReadiness::Skipped(reason.clone()),
                started + Duration::from_millis(1_000),
                settle_for,
            ),
            ChannelReadiness::Skipped(reason)
        );
    }
}
