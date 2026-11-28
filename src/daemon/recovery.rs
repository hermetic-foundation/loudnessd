// SPDX-License-Identifier: AGPL-3.0-or-later

use std::time::{Duration, Instant};

use ::pipewire::loop_::Timeout;

use super::{Daemon, ManagedStream};
use crate::pipewire::{
    graph::{GraphState, PortDirection},
    routing::{LinkSpec, RoutePlan, links::OwnedLinks},
};

impl Daemon {
    pub(super) fn prune_retained_direct_links(&mut self) {
        let graph = self.graph.borrow();
        self.retained_direct_links
            .retain(|links| links.ids().any(|id| graph.contains_link_id(id)));
        self.pending_route_recovery = missing_live_routes(&graph, &self.pending_route_recovery);
    }

    fn direct_specs(&self, extra: Option<&RoutePlan>) -> Vec<LinkSpec> {
        let mut specs: Vec<_> = self
            .managed
            .values()
            .filter_map(|managed| match managed {
                ManagedStream::Active { route, .. } => Some(route.plan()),
                ManagedStream::Connecting { .. } => None,
            })
            .chain(extra)
            .flat_map(|plan| plan.live_direct_routes(&self.graph.borrow()))
            .collect();
        specs.extend(missing_live_routes(
            &self.graph.borrow(),
            &self.pending_route_recovery,
        ));
        specs.sort_by_key(|spec| (spec.output.port_id, spec.input.port_id));
        specs.dedup();
        specs
    }

    pub(super) fn sync_recovery_journal(&self, extra: Option<&RoutePlan>) -> bool {
        match self.recovery_journal.replace(&self.direct_specs(extra)) {
            Ok(()) => true,
            Err(error) => {
                eprintln!("loudnessd: cannot update route recovery journal: {error}");
                false
            }
        }
    }

    pub(super) fn recover_prior_routes(&mut self) {
        let specs = match self.recovery_journal.load() {
            Ok(specs) => specs,
            Err(error) => {
                eprintln!("loudnessd: cannot read route recovery journal: {error}");
                return;
            }
        };
        if specs.is_empty() {
            return;
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while !specs
            .iter()
            .all(|spec| recovery_endpoints_present(&self.graph.borrow(), spec))
            && Instant::now() < deadline
        {
            self.main_loop
                .loop_()
                .iterate(Timeout::Finite(Duration::from_millis(20)));
        }
        let missing = missing_live_routes(&self.graph.borrow(), &specs);
        if !missing.is_empty() {
            self.restore_prior_links(&missing);
        }
        self.pending_route_recovery = missing_live_routes(&self.graph.borrow(), &specs);
        self.sync_recovery_journal(None);
    }

    fn restore_prior_links(&self, missing: &[LinkSpec]) {
        match OwnedLinks::create_lingering(&self.core, &self.registry, missing) {
            Ok(links) => {
                let deadline = Instant::now() + Duration::from_secs(2);
                while !missing_live_routes(&self.graph.borrow(), missing).is_empty()
                    && Instant::now() < deadline
                {
                    self.main_loop
                        .loop_()
                        .iterate(Timeout::Finite(Duration::from_millis(20)));
                }
                if missing_live_routes(&self.graph.borrow(), missing).is_empty() {
                    eprintln!("loudnessd: repaired direct routes after an unclean exit");
                } else {
                    eprintln!("loudnessd: timed out restoring direct links after an unclean exit");
                }
                // A timed-out branch must not destroy another branch that was restored.
                drop(links);
            }
            Err(error) => {
                eprintln!("loudnessd: cannot restore routes after an unclean exit: {error}")
            }
        }
    }
}

fn recovery_endpoints_present(graph: &GraphState, spec: &LinkSpec) -> bool {
    graph.contains_port(
        spec.output.node_id,
        spec.output.port_id,
        PortDirection::Output,
    ) && graph.contains_port(spec.input.node_id, spec.input.port_id, PortDirection::Input)
}

fn missing_live_routes(graph: &GraphState, specs: &[LinkSpec]) -> Vec<LinkSpec> {
    specs
        .iter()
        .copied()
        .filter(|spec| {
            recovery_endpoints_present(graph, spec)
                && !graph.contains_link(spec.output.port_id, spec.input.port_id)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipewire::{
        graph::{DiscoveredLink, DiscoveredPort, GraphObject},
        routing::LinkEndpoint,
    };

    #[test]
    fn recovery_keeps_missing_local_branch_when_share_endpoint_disappears() {
        let output = LinkEndpoint {
            node_id: 2,
            port_id: 3,
        };
        let destination = |node_id, port_id| LinkSpec {
            output,
            input: LinkEndpoint { node_id, port_id },
        };
        let local = destination(4, 5);
        let surviving_share = destination(6, 7);
        let vanished_share = destination(8, 9);
        let mut graph = GraphState::default();
        for (endpoint, direction) in [
            (output, PortDirection::Output),
            (local.input, PortDirection::Input),
            (surviving_share.input, PortDirection::Input),
        ] {
            graph.insert(GraphObject::Port(DiscoveredPort {
                port_id: endpoint.port_id,
                node_id: endpoint.node_id,
                direction,
                name: None,
                channel: Some("FL".into()),
                format_dsp: None,
            }));
        }
        graph.insert(GraphObject::Link(DiscoveredLink {
            link_id: 10,
            output_node_id: output.node_id,
            output_port_id: output.port_id,
            input_node_id: surviving_share.input.node_id,
            input_port_id: surviving_share.input.port_id,
        }));
        assert_eq!(
            missing_live_routes(&graph, &[vanished_share, local, surviving_share]),
            vec![local]
        );
    }
}
