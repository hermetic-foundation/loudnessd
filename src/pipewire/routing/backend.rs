// SPDX-License-Identifier: AGPL-3.0-or-later

use std::{
    cell::RefCell,
    fmt,
    rc::Rc,
    time::{Duration, Instant},
};

use ::pipewire::{core::CoreRc, loop_::Timeout, main_loop::MainLoopRc, registry::RegistryRc};

use crate::pipewire::{
    filter::ConnectedFilter,
    graph::GraphState,
    routing::{LinkSpec, OriginalLink, links::OwnedLinks, transaction::RouteBackend},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PipewireRouteError {
    Create(String),
    Remove(String),
    ConfirmCreate,
    ConfirmRemove,
    RouteChanged,
    WrongFilter {
        expected: Option<u32>,
        requested: u32,
    },
    Activate(String),
    Restore(String),
}

impl fmt::Display for PipewireRouteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Create(error) => write!(formatter, "could not create PipeWire links: {error}"),
            Self::Remove(error) => write!(formatter, "could not remove a PipeWire link: {error}"),
            Self::ConfirmCreate => formatter.write_str("timed out confirming PipeWire links"),
            Self::ConfirmRemove => formatter.write_str("timed out confirming link removal"),
            Self::RouteChanged => {
                formatter.write_str("original PipeWire links changed before cutover")
            }
            Self::WrongFilter {
                expected,
                requested,
            } => write!(
                formatter,
                "route requested filter {requested}, but backend owns {expected:?}"
            ),
            Self::Activate(error) => write!(formatter, "could not change filter state: {error}"),
            Self::Restore(error) => write!(formatter, "could not restore direct links: {error}"),
        }
    }
}

impl std::error::Error for PipewireRouteError {}

pub struct PipewireRouteBackend<'a> {
    main_loop: &'a MainLoopRc,
    core: &'a CoreRc,
    registry: &'a RegistryRc,
    graph: Rc<RefCell<GraphState>>,
    filter: &'a mut ConnectedFilter,
    retained_direct_links: &'a mut Vec<OwnedLinks>,
    timeout: Duration,
}

impl<'a> PipewireRouteBackend<'a> {
    pub fn new(
        main_loop: &'a MainLoopRc,
        core: &'a CoreRc,
        registry: &'a RegistryRc,
        graph: Rc<RefCell<GraphState>>,
        filter: &'a mut ConnectedFilter,
        retained_direct_links: &'a mut Vec<OwnedLinks>,
    ) -> Self {
        Self {
            main_loop,
            core,
            registry,
            graph,
            filter,
            retained_direct_links,
            timeout: Duration::from_secs(2),
        }
    }

    fn wait_for(&self, predicate: impl Fn(&GraphState) -> bool) -> bool {
        let deadline = Instant::now() + self.timeout;
        loop {
            if predicate(&self.graph.borrow()) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            self.main_loop
                .loop_()
                .iterate(Timeout::Finite(Duration::from_millis(20)));
        }
    }

    fn links_present(&self, links: &OwnedLinks, specs: &[LinkSpec]) -> bool {
        self.wait_for(|graph| {
            links.ids().count() == specs.len()
                && links.ids().zip(specs).all(|(id, spec)| {
                    graph.contains_link_identity(id, spec.output.port_id, spec.input.port_id)
                })
        })
    }

    fn links_absent(&self, links: &[OriginalLink]) -> bool {
        self.wait_for(|graph| {
            links.iter().all(|link| {
                !graph.contains_link_identity(
                    link.link_id,
                    link.spec.output.port_id,
                    link.spec.input.port_id,
                )
            })
        })
    }

    fn create_confirmed(&self, specs: &[LinkSpec]) -> Result<OwnedLinks, PipewireRouteError> {
        self.create_confirmed_with(specs, false)
    }

    fn create_confirmed_with(
        &self,
        specs: &[LinkSpec],
        linger: bool,
    ) -> Result<OwnedLinks, PipewireRouteError> {
        let links = if linger {
            OwnedLinks::create_lingering(self.core, self.registry, specs)
        } else {
            OwnedLinks::create(self.core, specs)
        }
        .map_err(|error| PipewireRouteError::Create(error.to_string()))?;
        if self.links_present(&links, specs) {
            Ok(links)
        } else {
            if linger {
                links.destroy_globals(self.registry);
            } else {
                links.destroy();
            }
            Err(PipewireRouteError::ConfirmCreate)
        }
    }

    fn restore_missing(&mut self, links: &[OriginalLink]) -> Result<(), PipewireRouteError> {
        let missing: Vec<_> = {
            let graph = self.graph.borrow();
            links
                .iter()
                .map(|link| link.spec)
                .filter(|spec| !graph.contains_link(spec.output.port_id, spec.input.port_id))
                .collect()
        };
        if missing.is_empty() {
            return Ok(());
        }
        let restored = self
            .create_confirmed_with(&missing, true)
            .map_err(|error| PipewireRouteError::Restore(error.to_string()))?;
        self.retained_direct_links.push(restored);
        Ok(())
    }
}

impl RouteBackend for PipewireRouteBackend<'_> {
    type LinkSet = OwnedLinks;
    type Error = PipewireRouteError;

    fn create_links(&mut self, specs: &[LinkSpec]) -> Result<Self::LinkSet, Self::Error> {
        self.create_confirmed(specs)
    }

    fn create_direct_links(&mut self, specs: &[LinkSpec]) -> Result<Self::LinkSet, Self::Error> {
        let missing: Vec<_> = {
            let graph = self.graph.borrow();
            specs
                .iter()
                .copied()
                .filter(|spec| !graph.contains_link(spec.output.port_id, spec.input.port_id))
                .collect()
        };
        self.create_confirmed_with(&missing, true)
    }

    fn remove_originals(&mut self, links: &[OriginalLink]) -> Result<(), Self::Error> {
        if !links.iter().all(|link| {
            self.graph.borrow().contains_link_identity(
                link.link_id,
                link.spec.output.port_id,
                link.spec.input.port_id,
            )
        }) {
            return Err(PipewireRouteError::RouteChanged);
        }
        for link in links {
            if let Err(error) = self.registry.destroy_global(link.link_id).into_result() {
                let removal = PipewireRouteError::Remove(error.to_string());
                self.restore_missing(links)?;
                return Err(removal);
            }
        }
        if self.links_absent(links) {
            Ok(())
        } else {
            self.restore_missing(links)?;
            Err(PipewireRouteError::ConfirmRemove)
        }
    }

    fn restore_originals(&mut self, specs: &[LinkSpec]) -> Result<(), Self::Error> {
        let restored = self
            .create_direct_links(specs)
            .map_err(|error| PipewireRouteError::Restore(error.to_string()))?;
        self.retained_direct_links.push(restored);
        Ok(())
    }

    fn set_filter_active(&mut self, filter_node_id: u32, active: bool) -> Result<(), Self::Error> {
        if self.filter.node_id() != Some(filter_node_id) {
            return Err(PipewireRouteError::WrongFilter {
                expected: self.filter.node_id(),
                requested: filter_node_id,
            });
        }
        self.filter
            .set_active(active)
            .map_err(|error| PipewireRouteError::Activate(error.to_string()))
    }

    fn destroy_links(&mut self, links: Self::LinkSet) {
        if links.is_lingering() {
            links.destroy_globals(self.registry);
        } else {
            links.destroy();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        normalization::SignalDomain,
        pipewire::{
            filter::{PortDirection, UnconnectedFilter},
            graph::{PortDirection as GraphPortDirection, track_graph},
            routing::{
                LinkEndpoint, plan_route,
                transaction::{bypass, install, release},
            },
        },
    };

    fn pump_until(main_loop: &MainLoopRc, predicate: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !predicate() && Instant::now() < deadline {
            main_loop
                .loop_()
                .iterate(Timeout::Finite(Duration::from_millis(20)));
        }
        assert!(predicate());
    }

    struct HookedRouteBackend<'a> {
        inner: PipewireRouteBackend<'a>,
        after_stage: Option<Box<dyn FnOnce()>>,
    }

    impl RouteBackend for HookedRouteBackend<'_> {
        type LinkSet = OwnedLinks;
        type Error = PipewireRouteError;

        fn create_links(&mut self, specs: &[LinkSpec]) -> Result<Self::LinkSet, Self::Error> {
            let links = self.inner.create_links(specs)?;
            if let Some(hook) = self.after_stage.take() {
                hook();
            }
            Ok(links)
        }

        fn create_direct_links(
            &mut self,
            specs: &[LinkSpec],
        ) -> Result<Self::LinkSet, Self::Error> {
            self.inner.create_direct_links(specs)
        }

        fn remove_originals(&mut self, links: &[OriginalLink]) -> Result<(), Self::Error> {
            self.inner.remove_originals(links)
        }

        fn restore_originals(&mut self, specs: &[LinkSpec]) -> Result<(), Self::Error> {
            self.inner.restore_originals(specs)
        }

        fn set_filter_active(
            &mut self,
            filter_node_id: u32,
            active: bool,
        ) -> Result<(), Self::Error> {
            self.inner.set_filter_active(filter_node_id, active)
        }

        fn destroy_links(&mut self, links: Self::LinkSet) {
            self.inner.destroy_links(links);
        }
    }

    #[test]
    #[ignore = "requires a live PipeWire user session"]
    fn live_route_install_and_bypass_touch_only_disposable_nodes() {
        let main_loop = MainLoopRc::new(None).unwrap();
        let context = ::pipewire::context::ContextRc::new(&main_loop, None).unwrap();
        let core = context.connect_rc(None).unwrap();
        let registry = core.get_registry_rc().unwrap();
        let (graph, _listener) = track_graph(&registry);

        let mut source =
            UnconnectedFilter::new_on_core(&core, "loudnessd-route-test-source").unwrap();
        source
            .add_mono_port(PortDirection::Output, "output_FL", "FL")
            .unwrap();
        let source = source.connect_inactive().unwrap();
        let mut destination =
            UnconnectedFilter::new_on_core(&core, "loudnessd-route-test-destination").unwrap();
        destination
            .add_mono_port(PortDirection::Input, "input_FL", "FL")
            .unwrap();
        let destination = destination.connect_inactive().unwrap();
        let mut normalizer =
            UnconnectedFilter::new_on_core(&core, "loudnessd-route-test-normalizer").unwrap();
        normalizer
            .add_mono_port(PortDirection::Input, "input_FL", "FL")
            .unwrap();
        normalizer
            .add_mono_port(PortDirection::Output, "output_FL", "FL")
            .unwrap();
        let mut normalizer = normalizer.connect_inactive().unwrap();

        pump_until(&main_loop, || {
            source.node_id().is_some()
                && destination.node_id().is_some()
                && normalizer.node_id().is_some()
        });
        let source_id = source.node_id().unwrap();
        let destination_id = destination.node_id().unwrap();
        let normalizer_id = normalizer.node_id().unwrap();
        pump_until(&main_loop, || {
            graph
                .borrow()
                .ports()
                .filter(|port| [source_id, destination_id, normalizer_id].contains(&port.node_id))
                .count()
                == 4
        });

        let port_id = |node_id, direction| {
            graph
                .borrow()
                .ports()
                .find(|port| port.node_id == node_id && port.direction == direction)
                .unwrap()
                .port_id
        };
        let original_spec = LinkSpec {
            output: LinkEndpoint {
                node_id: source_id,
                port_id: port_id(source_id, GraphPortDirection::Output),
            },
            input: LinkEndpoint {
                node_id: destination_id,
                port_id: port_id(destination_id, GraphPortDirection::Input),
            },
        };
        let mut retained = Vec::new();
        let mut backend = PipewireRouteBackend::new(
            &main_loop,
            &core,
            &registry,
            Rc::clone(&graph),
            &mut normalizer,
            &mut retained,
        );
        let original_owner = backend.create_links(&[original_spec]).unwrap();
        let (ports, links) = {
            let graph = graph.borrow();
            (
                graph.ports().cloned().collect::<Vec<_>>(),
                graph.links().cloned().collect::<Vec<_>>(),
            )
        };
        let plan = plan_route(
            SignalDomain::Playback,
            source_id,
            normalizer_id,
            &ports,
            &links,
        )
        .unwrap();
        let replacement_specs = plan.insertion().stage;

        let active = install(&mut backend, plan).unwrap();
        assert!(
            !graph
                .borrow()
                .contains_link(original_spec.output.port_id, original_spec.input.port_id)
        );
        assert!(replacement_specs.iter().all(|spec| {
            graph
                .borrow()
                .contains_link(spec.output.port_id, spec.input.port_id)
        }));

        let bypassed = bypass(&mut backend, active).ok().unwrap();
        pump_until(&main_loop, || {
            graph
                .borrow()
                .contains_link(original_spec.output.port_id, original_spec.input.port_id)
                && replacement_specs.iter().all(|spec| {
                    !graph
                        .borrow()
                        .contains_link(spec.output.port_id, spec.input.port_id)
                })
        });

        drop(bypassed);
        drop(original_owner);
    }

    #[test]
    #[ignore = "requires a live PipeWire user session"]
    fn live_install_cleans_up_when_source_exits_after_staging() {
        let main_loop = MainLoopRc::new(None).unwrap();
        let context = ::pipewire::context::ContextRc::new(&main_loop, None).unwrap();
        let core = context.connect_rc(None).unwrap();
        let registry = core.get_registry_rc().unwrap();
        let (graph, _listener) = track_graph(&registry);

        let mut source =
            UnconnectedFilter::new_on_core(&core, "loudnessd-route-exit-source").unwrap();
        source
            .add_mono_port(PortDirection::Output, "output_FL", "FL")
            .unwrap();
        let source = source.connect_inactive().unwrap();
        let mut destination =
            UnconnectedFilter::new_on_core(&core, "loudnessd-route-exit-destination").unwrap();
        destination
            .add_mono_port(PortDirection::Input, "input_FL", "FL")
            .unwrap();
        let destination = destination.connect_inactive().unwrap();
        let mut normalizer =
            UnconnectedFilter::new_on_core(&core, "loudnessd-route-exit-normalizer").unwrap();
        normalizer
            .add_mono_port(PortDirection::Input, "input_FL", "FL")
            .unwrap();
        normalizer
            .add_mono_port(PortDirection::Output, "output_FL", "FL")
            .unwrap();
        let mut normalizer = normalizer.connect_inactive().unwrap();

        pump_until(&main_loop, || {
            source.node_id().is_some()
                && destination.node_id().is_some()
                && normalizer.node_id().is_some()
        });
        let source_id = source.node_id().unwrap();
        let destination_id = destination.node_id().unwrap();
        let normalizer_id = normalizer.node_id().unwrap();
        pump_until(&main_loop, || {
            graph
                .borrow()
                .ports()
                .filter(|port| [source_id, destination_id, normalizer_id].contains(&port.node_id))
                .count()
                == 4
        });

        let port_id = |node_id, direction| {
            graph
                .borrow()
                .ports()
                .find(|port| port.node_id == node_id && port.direction == direction)
                .unwrap()
                .port_id
        };
        let original_spec = LinkSpec {
            output: LinkEndpoint {
                node_id: source_id,
                port_id: port_id(source_id, GraphPortDirection::Output),
            },
            input: LinkEndpoint {
                node_id: destination_id,
                port_id: port_id(destination_id, GraphPortDirection::Input),
            },
        };
        let mut retained = Vec::new();
        let mut setup_backend = PipewireRouteBackend::new(
            &main_loop,
            &core,
            &registry,
            Rc::clone(&graph),
            &mut normalizer,
            &mut retained,
        );
        let original_owner = setup_backend.create_links(&[original_spec]).unwrap();
        let (ports, links) = {
            let graph = graph.borrow();
            (
                graph.ports().cloned().collect::<Vec<_>>(),
                graph.links().cloned().collect::<Vec<_>>(),
            )
        };
        let plan = plan_route(
            SignalDomain::Playback,
            source_id,
            normalizer_id,
            &ports,
            &links,
        )
        .unwrap();
        let staged_specs = plan.insertion().stage;
        drop(setup_backend);

        let source_owner = Rc::new(RefCell::new(Some(source)));
        let hook_owner = Rc::clone(&source_owner);
        let hook_loop = main_loop.clone();
        let hook_graph = Rc::clone(&graph);
        let inner = PipewireRouteBackend::new(
            &main_loop,
            &core,
            &registry,
            Rc::clone(&graph),
            &mut normalizer,
            &mut retained,
        );
        let mut backend = HookedRouteBackend {
            inner,
            after_stage: Some(Box::new(move || {
                hook_owner.borrow_mut().take();
                pump_until(&hook_loop, || !hook_graph.borrow().has_node_info(source_id));
            })),
        };

        match install(&mut backend, plan) {
            Ok(active) => release(&mut backend, active).unwrap(),
            Err(error) => assert!(matches!(
                error.operation,
                crate::pipewire::routing::transaction::TransitionOperation::RemoveOriginal
                    | crate::pipewire::routing::transaction::TransitionOperation::ActivateFilter
            )),
        }
        pump_until(&main_loop, || {
            staged_specs.iter().all(|spec| {
                !graph
                    .borrow()
                    .contains_link(spec.output.port_id, spec.input.port_id)
            })
        });

        assert!(source_owner.borrow().is_none());
        assert!(!graph.borrow().has_node_info(source_id));
        drop(original_owner);
    }
}
