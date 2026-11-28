// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::{HashMap, HashSet};

use super::{Daemon, ManagedStream, application_id};
use crate::normalization::SignalDomain;
use crate::pipewire::{
    graph::{DiscoveredPort, DiscoveredStream, GraphState, NodeMetadata, PortDirection},
    routing::{RouteHealth, RoutePlan, route_health},
};

const TRANSPORT: &str = "Venmic transport; normalization belongs upstream";
const COVERED_SHARE: &str = "Venmic share already normalized upstream";

impl Daemon {
    fn normalized_playback_outputs(&self, graph: &GraphState) -> HashSet<u32> {
        self.managed
            .values()
            .filter_map(|managed| {
                let ManagedStream::Active { stream, route, .. } = managed else {
                    return None;
                };
                (stream.domain == SignalDomain::Playback
                    && route_health(route.plan(), graph) == RouteHealth::Healthy)
                    .then_some(route.plan())
            })
            .flat_map(|plan| {
                plan.channels.iter().flat_map(|channel| {
                    channel
                        .branches
                        .iter()
                        .map(|branch| branch.replacement.output.port_id)
                })
            })
            .collect()
    }

    fn share_policy_reason(
        &self,
        graph: &GraphState,
        stream: &DiscoveredStream,
        ingress: u32,
        outputs: &HashSet<u32>,
    ) -> Option<&'static str> {
        if is_venmic_transport(graph, stream.node_id) {
            return Some(TRANSPORT);
        }
        if stream.domain == SignalDomain::Capture
            && !outputs.is_empty()
            && self
                .runtime_config
                .explicit_enabled(&application_id(stream), stream.domain)
                != Some(true)
            && capture_is_already_normalized(graph, ingress, outputs)
        {
            return Some(COVERED_SHARE);
        }
        None
    }

    fn capture_ingress(&self, node_id: u32) -> u32 {
        match self.managed.get(&node_id) {
            Some(ManagedStream::Active { route, .. }) => route.plan().filter_node_id,
            _ => node_id,
        }
    }

    pub(super) fn reconcile_share_policy(&mut self) {
        let candidates: Vec<_> = {
            let graph = self.graph.borrow();
            let outputs = self.normalized_playback_outputs(&graph);
            graph
                .streams()
                .filter_map(|stream| {
                    self.share_policy_reason(
                        &graph,
                        stream,
                        self.capture_ingress(stream.node_id),
                        &outputs,
                    )
                    .map(|reason| (stream.clone(), reason))
                })
                .collect()
        };
        let retained: HashSet<_> = candidates
            .iter()
            .map(|(stream, _)| stream.node_id)
            .collect();
        for node_id in self.share_skipped.difference(&retained) {
            self.skipped.remove(node_id);
            self.channel_settler.retain(|id| id != *node_id);
        }
        self.share_skipped.retain(|id| retained.contains(id));
        let selected: HashSet<_> = retained
            .iter()
            .copied()
            .filter(|id| self.managed.contains_key(id))
            .collect();
        if !selected.is_empty() {
            self.bypass_selected(Some(&selected));
        }
        for (stream, reason) in candidates {
            if !self.managed.contains_key(&stream.node_id) {
                self.share_skipped.insert(stream.node_id);
                self.skip_stream(&stream, reason);
            }
        }
    }

    pub(super) fn prepare_share_cutover(&mut self, plan: &RoutePlan) -> bool {
        let dependent: HashSet<_> = {
            let graph = self.graph.borrow();
            let mut outputs = self.normalized_playback_outputs(&graph);
            // The planned cutover covers all current direct branches of these ports.
            outputs.extend(
                plan.channels
                    .iter()
                    .map(|channel| channel.shared.output.port_id),
            );
            graph
                .streams()
                .filter(|stream| {
                    stream.domain == SignalDomain::Capture
                        && self.managed.contains_key(&stream.node_id)
                        && self.share_policy_reason(
                            &graph,
                            stream,
                            self.capture_ingress(stream.node_id),
                            &outputs,
                        ) == Some(COVERED_SHARE)
                })
                .map(|stream| stream.node_id)
                .collect()
        };
        dependent.is_empty() || self.bypass_selected(Some(&dependent))
    }
}

pub(crate) fn is_venmic_transport(graph: &GraphState, node_id: u32) -> bool {
    graph.node_metadata(node_id).is_some_and(|node| {
        transport_suffix(node, SignalDomain::Playback).is_some()
            || transport_suffix(node, SignalDomain::Capture).is_some()
    })
}

pub(crate) fn capture_is_already_normalized(
    graph: &GraphState,
    capture_ingress_id: u32,
    confirmed_normalized_outputs: &HashSet<u32>,
) -> bool {
    let proof = ShareProof {
        graph,
        capture_ingress_id,
        confirmed_normalized_outputs,
    };
    proof
        .channel_ports(capture_ingress_id, PortDirection::Input)
        .is_some_and(|inputs| {
            inputs
                .values()
                .all(|input| proof.all_incoming(input, |output| proof.share_output(output)))
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TransportSuffix<'a> {
    suffix: &'a str,
    sink_id: u32,
}

fn transport_suffix(node: &NodeMetadata, domain: SignalDomain) -> Option<TransportSuffix<'_>> {
    let prefix = match (domain, node.media_class.as_deref()?) {
        (SignalDomain::Playback, "Stream/Output/Audio") => "venmic-loopback-playback-",
        (SignalDomain::Capture, "Stream/Input/Audio") => "venmic-loopback-capture-",
        _ => return None,
    };
    let suffix = node.name.as_deref()?.strip_prefix(prefix)?;
    let (source, sink) = suffix.split_once('-')?;
    numeric_id(source)?;
    Some(TransportSuffix {
        suffix,
        sink_id: numeric_id(sink)?,
    })
}

fn numeric_id(value: &str) -> Option<u32> {
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        value.parse().ok()
    } else {
        None
    }
}

fn same_if_present(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left == right,
        _ => true,
    }
}

type ChannelPorts<'a> = HashMap<&'a str, &'a DiscoveredPort>;

struct ShareProof<'a> {
    graph: &'a GraphState,
    capture_ingress_id: u32,
    confirmed_normalized_outputs: &'a HashSet<u32>,
}

impl<'a> ShareProof<'a> {
    fn is_node(&self, id: u32, name: &str, media_class: &str) -> bool {
        self.graph.node_metadata(id).is_some_and(|node| {
            node.name.as_deref() == Some(name) && node.media_class.as_deref() == Some(media_class)
        })
    }

    // Each step advances through a distinct Venmic role, so a cyclic route
    // cannot lead back into an earlier step.
    fn share_output(&self, output: &DiscoveredPort) -> bool {
        self.is_node(
            output.node_id,
            "vencord-screen-share",
            "Audio/Source/Virtual",
        ) && self.transfer_inputs(output.node_id, output.node_id, |input| {
            self.all_incoming(input, |monitor| self.sink_monitor(monitor))
        })
    }

    fn sink_monitor(&self, output: &DiscoveredPort) -> bool {
        let sink_id = output.node_id;
        self.is_node(sink_id, "vencord-sink", "Audio/Sink/Virtual")
            && self.graph.is_monitor_port(output.port_id)
            && self.transfer_inputs(sink_id, sink_id, |input| {
                self.all_incoming(input, |playback| self.loopback_output(playback, sink_id))
            })
    }

    fn loopback_output(&self, output: &DiscoveredPort, sink_id: u32) -> bool {
        self.paired_capture(output.node_id, sink_id)
            .is_some_and(|capture_id| {
                self.transfer_inputs(output.node_id, capture_id, |input| {
                    self.all_incoming(input, |source| self.confirmed_output(source))
                })
            })
    }

    fn confirmed_output(&self, output: &DiscoveredPort) -> bool {
        let id = output.node_id;
        self.confirmed_normalized_outputs.contains(&output.port_id)
            && id != self.capture_ingress_id
            && !self.is_node(id, "vencord-screen-share", "Audio/Source/Virtual")
            && !self.is_node(id, "vencord-sink", "Audio/Sink/Virtual")
            && !is_venmic_transport(self.graph, id)
    }

    fn paired_capture(&self, playback_id: u32, sink_id: u32) -> Option<u32> {
        let playback = self.graph.node_metadata(playback_id)?;
        let suffix = transport_suffix(playback, SignalDomain::Playback)?;
        if suffix.sink_id != sink_id {
            return None;
        }

        let mut playback_halves = self
            .graph
            .nodes()
            .filter(|(_, node)| transport_suffix(node, SignalDomain::Playback) == Some(suffix));
        if playback_halves.nth(1).is_some() {
            return None;
        }

        let mut capture_halves = self
            .graph
            .nodes()
            .filter(|(_, node)| transport_suffix(node, SignalDomain::Capture) == Some(suffix));
        let (capture_id, capture) = capture_halves.next()?;
        if capture_halves.next().is_some()
            || !same_if_present(playback.client_id.as_deref(), capture.client_id.as_deref())
            || !same_if_present(
                playback.link_group.as_deref(),
                capture.link_group.as_deref(),
            )
        {
            return None;
        }
        Some(capture_id)
    }

    fn transfer_inputs(
        &self,
        output_node_id: u32,
        input_node_id: u32,
        mut check_input: impl FnMut(&DiscoveredPort) -> bool,
    ) -> bool {
        let Some(outputs) = self.channel_ports(output_node_id, PortDirection::Output) else {
            return false;
        };
        let Some(inputs) = self.channel_ports(input_node_id, PortDirection::Input) else {
            return false;
        };
        outputs.len() == inputs.len()
            && outputs
                .keys()
                .all(|channel| inputs.get(channel).is_some_and(|input| check_input(input)))
    }

    fn channel_ports(&self, node_id: u32, direction: PortDirection) -> Option<ChannelPorts<'a>> {
        let mut channels = HashMap::new();
        for port in self
            .graph
            .ports()
            .filter(|port| port.node_id == node_id && port.direction == direction)
        {
            if channels.insert(port.channel.as_deref()?, port).is_some() {
                return None;
            }
        }
        if direction == PortDirection::Input
            && self.graph.links().any(|link| {
                link.input_node_id == node_id
                    && !self
                        .graph
                        .contains_port(node_id, link.input_port_id, direction)
            })
        {
            return None;
        }

        match channels.len() {
            1 if channels.contains_key("MONO") => Some(channels),
            2 if channels.contains_key("FL") && channels.contains_key("FR") => Some(channels),
            _ => None,
        }
    }

    fn all_incoming(
        &self,
        input: &DiscoveredPort,
        mut check_output: impl FnMut(&DiscoveredPort) -> bool,
    ) -> bool {
        let mut incoming = self
            .graph
            .links()
            .filter(|link| link.input_port_id == input.port_id)
            .peekable();
        incoming.peek().is_some()
            && incoming.all(|link| {
                link.input_node_id == input.node_id
                    && self.graph.port(link.output_port_id).is_some_and(|port| {
                        port.node_id == link.output_node_id
                            && port.direction == PortDirection::Output
                            && matches!(port.channel.as_deref(), Some("MONO" | "FL" | "FR"))
                            && check_output(port)
                    })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipewire::graph::{DiscoveredLink, GraphObject};
    use PortDirection::{Input, Output};

    const NORMALIZED: u32 = 10;
    const LOOPBACK_CAPTURE: u32 = 20;
    const LOOPBACK_PLAYBACK: u32 = 30;
    const SINK: u32 = 40;
    const SHARE: u32 = 50;
    const INGRESS: u32 = 60;
    const MIC: u32 = 70;

    fn node(graph: &mut GraphState, id: u32, name: &str, class: &str) {
        graph.update_node_properties(id, |key| match key {
            "node.name" => Some(name),
            "media.class" => Some(class),
            _ => None,
        });
    }

    fn port(
        graph: &mut GraphState,
        id: u32,
        node_id: u32,
        direction: PortDirection,
        channel: &str,
    ) {
        graph.insert(GraphObject::Port(DiscoveredPort {
            port_id: id,
            node_id,
            direction,
            name: None,
            channel: Some(channel.to_owned()),
            format_dsp: None,
        }));
    }

    fn link(graph: &mut GraphState, id: u32, output: u32, input: u32) {
        graph.insert(GraphObject::Link(DiscoveredLink {
            link_id: id,
            output_node_id: graph.port(output).unwrap().node_id,
            output_port_id: output,
            input_node_id: graph.port(input).unwrap().node_id,
            input_port_id: input,
        }));
    }

    fn share_route(channels: &[&str]) -> (GraphState, HashSet<u32>) {
        let mut graph = GraphState::default();
        node(
            &mut graph,
            LOOPBACK_CAPTURE,
            "venmic-loopback-capture-93-40",
            "Stream/Input/Audio",
        );
        node(
            &mut graph,
            LOOPBACK_PLAYBACK,
            "venmic-loopback-playback-93-40",
            "Stream/Output/Audio",
        );
        node(&mut graph, SINK, "vencord-sink", "Audio/Sink/Virtual");
        node(
            &mut graph,
            SHARE,
            "vencord-screen-share",
            "Audio/Source/Virtual",
        );

        let mut confirmed = HashSet::new();
        for (offset, &channel) in channels.iter().enumerate() {
            let offset = offset as u32;
            for (id, node_id, direction) in [
                (100, NORMALIZED, Output),
                (200, LOOPBACK_CAPTURE, Input),
                (300, LOOPBACK_PLAYBACK, Output),
                (400, SINK, Input),
                (410, SINK, Output),
                (500, SHARE, Input),
                (510, SHARE, Output),
                (600, INGRESS, Input),
            ] {
                port(&mut graph, id + offset, node_id, direction, channel);
            }
            graph.set_monitor_port(410 + offset, true);
            for (id, output, input) in [
                (1000, 100, 200),
                (2000, 300, 400),
                (3000, 410, 500),
                (4000, 510, 600),
            ] {
                link(&mut graph, id + offset, output + offset, input + offset);
            }
            confirmed.insert(100 + offset);
        }
        (graph, confirmed)
    }

    #[test]
    fn proves_stereo_and_mono_coverage() {
        for channels in [&["FL", "FR"][..], &["MONO"][..]] {
            let (graph, confirmed) = share_route(channels);
            assert!(capture_is_already_normalized(&graph, INGRESS, &confirmed));
        }
    }

    #[test]
    fn raw_link_mixed_into_share_bus_blocks_coverage() {
        let (mut graph, confirmed) = share_route(&["FL", "FR"]);
        port(&mut graph, 700, MIC, Output, "FL");
        link(&mut graph, 5000, 700, 400);

        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));
    }

    #[test]
    fn requires_every_stereo_channel_to_be_connected_and_confirmed() {
        let (mut graph, mut confirmed) = share_route(&["FL", "FR"]);
        confirmed.remove(&101);
        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));
        confirmed.insert(101);
        graph.remove_id(1001);
        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));

        link(&mut graph, 1001, 101, 201);
        port(&mut graph, 201, LOOPBACK_CAPTURE, Input, "UNKNOWN");
        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));
    }

    #[test]
    fn rejects_a_missing_half_even_though_its_partner_is_a_transport() {
        let (mut graph, confirmed) = share_route(&["FL", "FR"]);
        graph.remove_id(LOOPBACK_CAPTURE);

        assert!(is_venmic_transport(&graph, LOOPBACK_PLAYBACK));
        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));
    }

    #[test]
    fn rejects_ambiguous_or_conflicting_loopback_pairs() {
        let (mut graph, confirmed) = share_route(&["FL", "FR"]);
        node(
            &mut graph,
            21,
            "venmic-loopback-capture-93-40",
            "Stream/Input/Audio",
        );
        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));

        graph.remove_id(21);
        graph.update_node_properties(LOOPBACK_CAPTURE, |key| match key {
            "client.id" => Some("25"),
            "node.link-group" => Some("group-a"),
            _ => None,
        });
        assert!(capture_is_already_normalized(&graph, INGRESS, &confirmed));

        graph.update_node_properties(LOOPBACK_PLAYBACK, |key| match key {
            "client.id" => Some("26"),
            "node.link-group" => Some("group-a"),
            _ => None,
        });
        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));
        graph.update_node_properties(LOOPBACK_PLAYBACK, |key| match key {
            "client.id" => Some("25"),
            "node.link-group" => Some("group-b"),
            _ => None,
        });
        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));
    }

    #[test]
    fn requires_a_verified_sink_monitor_and_matching_sink_id() {
        let (mut graph, confirmed) = share_route(&["MONO"]);
        graph.set_monitor_port(410, false);
        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));

        graph.set_monitor_port(410, true);
        node(
            &mut graph,
            LOOPBACK_CAPTURE,
            "venmic-loopback-capture-93-41",
            "Stream/Input/Audio",
        );
        node(
            &mut graph,
            LOOPBACK_PLAYBACK,
            "venmic-loopback-playback-93-41",
            "Stream/Output/Audio",
        );
        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));
    }

    #[test]
    fn ordinary_mic_and_capture_filter_feedback_do_not_prove_coverage() {
        let (mut graph, mut confirmed) = share_route(&["MONO"]);
        port(&mut graph, 700, MIC, Output, "MONO");
        link(&mut graph, 5000, 700, 600);
        assert!(!is_venmic_transport(&graph, MIC));
        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));

        graph.remove_id(4000);
        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));

        graph.remove_id(5000);
        link(&mut graph, 4000, 510, 600);
        port(&mut graph, 610, INGRESS, Output, "MONO");
        link(&mut graph, 1000, 610, 200);
        confirmed.insert(610);
        assert!(!capture_is_already_normalized(&graph, INGRESS, &confirmed));
    }

    #[test]
    fn transport_detection_requires_the_exact_name_shape_and_class() {
        let (mut graph, _) = share_route(&["MONO"]);
        assert!(is_venmic_transport(&graph, LOOPBACK_CAPTURE));
        assert!(is_venmic_transport(&graph, LOOPBACK_PLAYBACK));

        for (name, class) in [
            (
                "venmic-loopback-playback-93-40-extra",
                "Stream/Output/Audio",
            ),
            ("venmic-loopback-playback-+93-40", "Stream/Output/Audio"),
            ("venmic-loopback-playback-93-40", "Stream/Input/Audio"),
            ("some-venmic-loopback-playback-93-40", "Stream/Output/Audio"),
        ] {
            node(&mut graph, MIC, name, class);
            assert!(!is_venmic_transport(&graph, MIC), "{name} {class}");
        }
    }
}
