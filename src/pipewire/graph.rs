// SPDX-License-Identifier: AGPL-3.0-or-later

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

use ::pipewire::{
    context::ContextRc,
    loop_::Signal,
    main_loop::MainLoopRc,
    node::{Node, NodeListener},
    registry::{Listener as RegistryListener, RegistryRc},
    types::ObjectType,
};

use super::volume::NodeVolume;
use crate::normalization::SignalDomain;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredStream {
    pub node_id: u32,
    pub domain: SignalDomain,
    pub application_id: Option<String>,
    pub application_name: Option<String>,
    pub process_binary: Option<String>,
    pub media_name: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct NodeMetadata {
    pub name: Option<String>,
    pub media_class: Option<String>,
    pub client_id: Option<String>,
    pub link_group: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RegistryEvent {
    Added(DiscoveredStream),
    Removed(DiscoveredStream),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PortDirection {
    Input,
    Output,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredPort {
    pub port_id: u32,
    pub node_id: u32,
    pub direction: PortDirection,
    pub name: Option<String>,
    pub channel: Option<String>,
    pub format_dsp: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredLink {
    pub link_id: u32,
    pub output_node_id: u32,
    pub output_port_id: u32,
    pub input_node_id: u32,
    pub input_port_id: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GraphObject {
    Stream(DiscoveredStream),
    Port(DiscoveredPort),
    Link(DiscoveredLink),
}

impl GraphObject {
    pub fn id(&self) -> u32 {
        match self {
            Self::Stream(stream) => stream.node_id,
            Self::Port(port) => port.port_id,
            Self::Link(link) => link.link_id,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GraphEvent {
    Added(GraphObject),
    Removed(GraphObject),
}

#[derive(Clone, Debug, Default)]
pub struct GraphState {
    pub node_volumes: HashMap<u32, (i32, NodeVolume)>,
    pub volume_requests: HashMap<u32, i32>,
    pub volume_replies: HashMap<u32, NodeVolume>,
    pub node_serials: HashMap<u32, u64>,
    node_metadata: HashMap<u32, NodeMetadata>,
    streams: HashMap<u32, DiscoveredStream>,
    streams_with_node_info: HashSet<u32>,
    ports: HashMap<u32, DiscoveredPort>,
    monitor_ports: HashSet<u32>,
    links: HashMap<u32, DiscoveredLink>,
}

impl GraphState {
    pub fn apply(&mut self, event: GraphEvent) {
        match event {
            GraphEvent::Added(object) => self.insert(object),
            GraphEvent::Removed(object) => self.remove(&object),
        }
    }

    pub fn insert(&mut self, object: GraphObject) {
        match object {
            GraphObject::Stream(stream) => {
                self.streams.insert(stream.node_id, stream);
            }
            GraphObject::Port(port) => {
                self.ports.insert(port.port_id, port);
            }
            GraphObject::Link(link) => {
                self.links.insert(link.link_id, link);
            }
        }
    }

    pub fn remove(&mut self, object: &GraphObject) {
        match object {
            GraphObject::Stream(stream) => self.remove_node(stream.node_id),
            GraphObject::Port(port) => self.remove_port(port.port_id),
            GraphObject::Link(link) => {
                self.links.remove(&link.link_id);
            }
        }
    }

    pub fn remove_id(&mut self, id: u32) {
        self.node_volumes.remove(&id);
        self.volume_requests.remove(&id);
        self.volume_replies.remove(&id);
        self.node_serials.remove(&id);
        if self.node_metadata.contains_key(&id) || self.streams.contains_key(&id) {
            self.remove_node(id);
            return;
        }
        if self.ports.contains_key(&id) {
            self.remove_port(id);
            return;
        }
        self.links.remove(&id);
    }

    fn remove_node(&mut self, id: u32) {
        self.node_metadata.remove(&id);
        self.streams.remove(&id);
        self.streams_with_node_info.remove(&id);
        self.ports.retain(|_, port| port.node_id != id);
        self.monitor_ports
            .retain(|port_id| self.ports.contains_key(port_id));
        self.links
            .retain(|_, link| link.output_node_id != id && link.input_node_id != id);
    }

    fn remove_port(&mut self, id: u32) {
        self.ports.remove(&id);
        self.monitor_ports.remove(&id);
        self.links
            .retain(|_, link| link.output_port_id != id && link.input_port_id != id);
    }

    pub(crate) fn node_metadata(&self, node_id: u32) -> Option<&NodeMetadata> {
        self.node_metadata.get(&node_id)
    }

    pub(crate) fn nodes(&self) -> impl Iterator<Item = (u32, &NodeMetadata)> {
        self.node_metadata
            .iter()
            .map(|(&id, metadata)| (id, metadata))
    }

    pub fn stream(&self, node_id: u32) -> Option<&DiscoveredStream> {
        self.streams.get(&node_id)
    }

    pub fn streams(&self) -> impl ExactSizeIterator<Item = &DiscoveredStream> {
        self.streams.values()
    }

    pub fn has_node_info(&self, node_id: u32) -> bool {
        self.streams_with_node_info.contains(&node_id)
    }

    pub fn ports(&self) -> impl ExactSizeIterator<Item = &DiscoveredPort> {
        self.ports.values()
    }

    pub(crate) fn port(&self, port_id: u32) -> Option<&DiscoveredPort> {
        self.ports.get(&port_id)
    }

    pub(crate) fn is_monitor_port(&self, port_id: u32) -> bool {
        self.monitor_ports.contains(&port_id)
    }

    pub(crate) fn set_monitor_port(&mut self, port_id: u32, monitor: bool) {
        if monitor {
            self.monitor_ports.insert(port_id);
        } else {
            self.monitor_ports.remove(&port_id);
        }
    }

    pub fn links(&self) -> impl ExactSizeIterator<Item = &DiscoveredLink> {
        self.links.values()
    }

    pub fn contains_link(&self, output_port_id: u32, input_port_id: u32) -> bool {
        self.links.values().any(|link| {
            link.output_port_id == output_port_id && link.input_port_id == input_port_id
        })
    }

    pub fn contains_link_id(&self, link_id: u32) -> bool {
        self.links.contains_key(&link_id)
    }

    pub fn contains_link_identity(
        &self,
        link_id: u32,
        output_port_id: u32,
        input_port_id: u32,
    ) -> bool {
        self.links.get(&link_id).is_some_and(|link| {
            link.output_port_id == output_port_id && link.input_port_id == input_port_id
        })
    }

    pub fn contains_port(&self, node_id: u32, port_id: u32, direction: PortDirection) -> bool {
        self.ports
            .get(&port_id)
            .is_some_and(|port| port.node_id == node_id && port.direction == direction)
    }

    pub(crate) fn update_node_properties<'a>(
        &mut self,
        node_id: u32,
        property: impl Fn(&str) -> Option<&'a str>,
    ) {
        let metadata = self.node_metadata.entry(node_id).or_default();
        update_if_present(&mut metadata.name, property("node.name"));
        update_if_present(&mut metadata.media_class, property("media.class"));
        update_if_present(&mut metadata.client_id, property("client.id"));
        update_if_present(&mut metadata.link_group, property("node.link-group"));
    }

    fn update_stream_properties<'a>(
        &mut self,
        node_id: u32,
        property: impl Fn(&str) -> Option<&'a str>,
    ) {
        let Some(stream) = self.streams.get_mut(&node_id) else {
            return;
        };
        self.streams_with_node_info.insert(node_id);
        update_if_present(&mut stream.application_id, property("application.id"));
        update_if_present(&mut stream.application_name, property("application.name"));
        update_if_present(
            &mut stream.process_binary,
            property("application.process.binary"),
        );
        update_if_present(&mut stream.media_name, property("media.name"));
        self.update_node_properties(node_id, property);
    }
}

fn update_if_present(target: &mut Option<String>, value: Option<&str>) {
    if let Some(value) = value {
        *target = Some(value.to_owned());
    }
}

struct TrackedNode {
    _node: Node,
    _listener: NodeListener,
}

pub struct GraphTracker {
    _registry_listener: RegistryListener,
    _nodes: Rc<RefCell<HashMap<u32, TrackedNode>>>,
}

impl GraphTracker {
    pub fn read_volume(
        &self,
        core: &::pipewire::core::CoreRc,
        node_id: u32,
        sequence: i32,
    ) -> Result<i32, String> {
        use ::pipewire::proxy::ProxyT;
        let nodes = self._nodes.borrow();
        let tracked = nodes.get(&node_id).ok_or("stream node disappeared")?;
        // SAFETY: this proxy ID belongs to a node bound on this core. The
        // returned pointer is borrowed only while the tracked Node is alive.
        let proxy = unsafe {
            ::pipewire::sys::pw_core_find_proxy(core.as_raw_ptr(), tracked._node.upcast_ref().id())
        };
        if proxy.is_null() {
            return Err("stream proxy disappeared".to_owned());
        }
        // The native protocol rewrites enum sequence IDs to its async result.
        // The high-level wrapper drops that result, so retain it explicitly.
        // SAFETY: the tracked proxy lives through this main-thread call.
        let result = unsafe {
            ::pipewire::spa::spa_interface_call_method!(
                proxy,
                ::pipewire::sys::pw_node_methods,
                enum_params,
                sequence,
                ::pipewire::spa::param::ParamType::Props.as_raw(),
                0,
                1,
                std::ptr::null()
            )
        };
        if result < 0 {
            Err(format!("enum Props failed: {result}"))
        } else {
            Ok(result)
        }
    }

    pub fn write_volume(
        &self,
        core: &::pipewire::core::CoreRc,
        node_id: u32,
        volume: &NodeVolume,
    ) -> Result<(), String> {
        use ::pipewire::proxy::ProxyT;
        let bytes = volume.serialize()?;
        let pod =
            ::pipewire::spa::pod::Pod::from_bytes(&bytes).ok_or("invalid serialized Props")?;
        let nodes = self._nodes.borrow();
        let tracked = nodes.get(&node_id).ok_or("stream node disappeared")?;
        // SAFETY: this ID belongs to the live tracked node on this core.
        let proxy = unsafe {
            ::pipewire::sys::pw_core_find_proxy(core.as_raw_ptr(), tracked._node.upcast_ref().id())
        };
        if proxy.is_null() {
            return Err("stream proxy disappeared".to_owned());
        }
        // SAFETY: the proxy and serialized Pod live through the synchronous
        // marshaling call. PipeWire copies the Pod into the protocol message.
        let result = unsafe {
            ::pipewire::spa::spa_interface_call_method!(
                proxy,
                ::pipewire::sys::pw_node_methods,
                set_param,
                ::pipewire::spa::param::ParamType::Props.as_raw(),
                0,
                pod.as_raw_ptr()
            )
        };
        if result < 0 {
            Err(format!("set Props failed: {result}"))
        } else {
            Ok(())
        }
    }
}

pub fn track_graph(registry: &RegistryRc) -> (Rc<RefCell<GraphState>>, GraphTracker) {
    let state = Rc::new(RefCell::new(GraphState::default()));
    let added_state = Rc::clone(&state);
    let removed_state = Rc::clone(&state);
    let nodes = Rc::new(RefCell::new(HashMap::new()));
    let added_nodes = Rc::clone(&nodes);
    let removed_nodes = Rc::clone(&nodes);
    let registry_weak = registry.downgrade();
    let registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            let Some(properties) = global.props.as_ref() else {
                return;
            };
            let property = |key: &str| properties.get(key);
            if global.type_ == ObjectType::Node {
                added_state
                    .borrow_mut()
                    .update_node_properties(global.id, property);
            }
            if let Some(object) = discover_graph_object(&global.type_, global.id, property) {
                let is_stream = matches!(object, GraphObject::Stream(_));
                {
                    let mut state = added_state.borrow_mut();
                    if matches!(object, GraphObject::Port(_)) {
                        state.set_monitor_port(
                            global.id,
                            matches!(property("port.monitor"), Some("true" | "1")),
                        );
                    }
                    state.insert(object);
                }
                if !is_stream {
                    return;
                }
                if let Some(serial) = properties
                    .get("object.serial")
                    .and_then(|value| value.parse().ok())
                {
                    added_state
                        .borrow_mut()
                        .node_serials
                        .insert(global.id, serial);
                }
                let Some(registry) = registry_weak.upgrade() else {
                    return;
                };
                let node: Node = match registry.bind(global) {
                    Ok(node) => node,
                    Err(error) => {
                        eprintln!("loudnessd: cannot bind stream node {}: {error}", global.id);
                        return;
                    }
                };
                let info_state = Rc::clone(&added_state);
                let param_state = Rc::clone(&added_state);
                let node_id = global.id;
                let listener = node
                    .add_listener_local()
                    .info(move |info| {
                        let Some(properties) = info.props() else {
                            return;
                        };
                        info_state
                            .borrow_mut()
                            .update_stream_properties(node_id, |key| properties.get(key));
                    })
                    .param(move |sequence, id, _, _, pod| {
                        if id == ::pipewire::spa::param::ParamType::Props
                            && let Some(volume) = pod.and_then(NodeVolume::from_pod)
                        {
                            let mut state = param_state.borrow_mut();
                            if state.volume_requests.get(&node_id) == Some(&sequence) {
                                state.volume_replies.insert(node_id, volume.clone());
                            }
                            state.node_volumes.insert(node_id, (sequence, volume));
                        }
                    })
                    .register();
                node.subscribe_params(&[::pipewire::spa::param::ParamType::Props]);
                added_nodes.borrow_mut().insert(
                    node_id,
                    TrackedNode {
                        _node: node,
                        _listener: listener,
                    },
                );
            }
        })
        .global_remove(move |id| {
            removed_state.borrow_mut().remove_id(id);
            removed_nodes.borrow_mut().remove(&id);
        })
        .register();
    (
        state,
        GraphTracker {
            _registry_listener: registry_listener,
            _nodes: nodes,
        },
    )
}

pub fn domain_for_media_class(media_class: &str) -> Option<SignalDomain> {
    match media_class {
        "Stream/Output/Audio" => Some(SignalDomain::Playback),
        "Stream/Input/Audio" => Some(SignalDomain::Capture),
        _ => None,
    }
}

fn parse_id(property: Option<&str>) -> Option<u32> {
    property?.parse().ok()
}

fn discover_graph_object<'a, F>(type_: &ObjectType, id: u32, property: F) -> Option<GraphObject>
where
    F: Fn(&str) -> Option<&'a str>,
{
    let owned = |key: &str| property(key).map(str::to_owned);
    match type_ {
        ObjectType::Node => Some(GraphObject::Stream(DiscoveredStream {
            node_id: id,
            domain: property("media.class").and_then(domain_for_media_class)?,
            application_id: owned("application.id"),
            application_name: owned("application.name"),
            process_binary: owned("application.process.binary"),
            media_name: owned("media.name"),
        })),
        ObjectType::Port => Some(GraphObject::Port(DiscoveredPort {
            port_id: id,
            node_id: parse_id(property("node.id"))?,
            direction: match property("port.direction")? {
                "in" => PortDirection::Input,
                "out" => PortDirection::Output,
                _ => return None,
            },
            name: owned("port.name"),
            channel: owned("audio.channel"),
            format_dsp: owned("format.dsp"),
        })),
        ObjectType::Link => Some(GraphObject::Link(DiscoveredLink {
            link_id: id,
            output_node_id: parse_id(property("link.output.node"))?,
            output_port_id: parse_id(property("link.output.port"))?,
            input_node_id: parse_id(property("link.input.node"))?,
            input_port_id: parse_id(property("link.input.port"))?,
        })),
        _ => None,
    }
}

pub fn snapshot_streams() -> Result<Vec<DiscoveredStream>, ::pipewire::Error> {
    let main_loop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let (graph, _tracker) = track_graph(&registry);

    let callback_loop = main_loop.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |_, _| callback_loop.quit())
        .register();
    sync_graph_metadata(&core, &main_loop)?;

    let snapshot = graph.borrow().streams().cloned().collect();
    Ok(snapshot)
}

pub fn snapshot_graph() -> Result<Vec<GraphObject>, ::pipewire::Error> {
    let main_loop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let (graph, _tracker) = track_graph(&registry);

    let callback_loop = main_loop.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |_, _| callback_loop.quit())
        .register();
    sync_graph_metadata(&core, &main_loop)?;

    let graph = graph.borrow();
    let snapshot = graph
        .streams()
        .cloned()
        .map(GraphObject::Stream)
        .chain(graph.ports().cloned().map(GraphObject::Port))
        .chain(graph.links().cloned().map(GraphObject::Link))
        .collect();
    Ok(snapshot)
}

fn sync_graph_metadata(
    core: &::pipewire::core::CoreRc,
    main_loop: &MainLoopRc,
) -> Result<(), ::pipewire::Error> {
    for _ in 0..2 {
        core.sync(0)?;
        main_loop.run();
    }
    Ok(())
}

pub fn monitor_streams<F>(callback: F) -> Result<(), ::pipewire::Error>
where
    F: FnMut(RegistryEvent) + 'static,
{
    let main_loop = MainLoopRc::new(None)?;
    let main_loop_weak = main_loop.downgrade();
    let _sig_int = main_loop.loop_().add_signal_local(Signal::INT, move || {
        if let Some(main_loop) = main_loop_weak.upgrade() {
            main_loop.quit();
        }
    });
    let main_loop_weak = main_loop.downgrade();
    let _sig_term = main_loop.loop_().add_signal_local(Signal::TERM, move || {
        if let Some(main_loop) = main_loop_weak.upgrade() {
            main_loop.quit();
        }
    });

    let context = ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let streams = Rc::new(RefCell::new(HashMap::<u32, DiscoveredStream>::new()));
    let callback = Rc::new(RefCell::new(callback));

    let added_streams = Rc::clone(&streams);
    let added_callback = Rc::clone(&callback);
    let removed_streams = Rc::clone(&streams);
    let removed_callback = Rc::clone(&callback);
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != ObjectType::Node {
                return;
            }
            let Some(properties) = global.props.as_ref() else {
                return;
            };
            let Some(domain) = properties
                .get("media.class")
                .and_then(domain_for_media_class)
            else {
                return;
            };
            let property = |key: &str| properties.get(key).map(str::to_owned);
            let stream = DiscoveredStream {
                node_id: global.id,
                domain,
                application_id: property("application.id"),
                application_name: property("application.name"),
                process_binary: property("application.process.binary"),
                media_name: property("media.name"),
            };
            added_streams
                .borrow_mut()
                .insert(stream.node_id, stream.clone());
            added_callback.borrow_mut()(RegistryEvent::Added(stream));
        })
        .global_remove(move |node_id| {
            if let Some(stream) = removed_streams.borrow_mut().remove(&node_id) {
                removed_callback.borrow_mut()(RegistryEvent::Removed(stream));
            }
        })
        .register();

    main_loop.run();
    Ok(())
}

pub fn monitor_graph<F>(callback: F) -> Result<(), ::pipewire::Error>
where
    F: FnMut(GraphEvent) + 'static,
{
    let main_loop = MainLoopRc::new(None)?;
    let main_loop_weak = main_loop.downgrade();
    let _sig_int = main_loop.loop_().add_signal_local(Signal::INT, move || {
        if let Some(main_loop) = main_loop_weak.upgrade() {
            main_loop.quit();
        }
    });
    let main_loop_weak = main_loop.downgrade();
    let _sig_term = main_loop.loop_().add_signal_local(Signal::TERM, move || {
        if let Some(main_loop) = main_loop_weak.upgrade() {
            main_loop.quit();
        }
    });

    let context = ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let objects = Rc::new(RefCell::new(HashMap::<u32, GraphObject>::new()));
    let callback = Rc::new(RefCell::new(callback));

    let added_objects = Rc::clone(&objects);
    let added_callback = Rc::clone(&callback);
    let removed_objects = Rc::clone(&objects);
    let removed_callback = Rc::clone(&callback);
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            let Some(properties) = global.props.as_ref() else {
                return;
            };
            let Some(object) =
                discover_graph_object(&global.type_, global.id, |key| properties.get(key))
            else {
                return;
            };
            added_objects
                .borrow_mut()
                .insert(object.id(), object.clone());
            added_callback.borrow_mut()(GraphEvent::Added(object));
        })
        .global_remove(move |id| {
            if let Some(object) = removed_objects.borrow_mut().remove(&id) {
                removed_callback.borrow_mut()(GraphEvent::Removed(object));
            }
        })
        .register();

    main_loop.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn classifies_only_application_audio_streams() {
        assert_eq!(
            domain_for_media_class("Stream/Output/Audio"),
            Some(SignalDomain::Playback)
        );
        assert_eq!(
            domain_for_media_class("Stream/Input/Audio"),
            Some(SignalDomain::Capture)
        );
        assert_eq!(domain_for_media_class("Stream/Input/Audio/Internal"), None);
        assert_eq!(domain_for_media_class("Audio/Source"), None);
        assert_eq!(domain_for_media_class("Audio/Sink"), None);
    }

    #[test]
    fn discovers_audio_ports_from_registry_properties() {
        let properties = HashMap::from([
            ("node.id", "41"),
            ("port.direction", "out"),
            ("port.name", "output_FL"),
            ("audio.channel", "FL"),
            ("format.dsp", "32 bit float mono audio"),
        ]);

        assert_eq!(
            discover_graph_object(&ObjectType::Port, 52, |key| properties.get(key).copied()),
            Some(GraphObject::Port(DiscoveredPort {
                port_id: 52,
                node_id: 41,
                direction: PortDirection::Output,
                name: Some("output_FL".to_owned()),
                channel: Some("FL".to_owned()),
                format_dsp: Some("32 bit float mono audio".to_owned()),
            }))
        );
    }

    #[test]
    fn discovers_links_from_registry_properties() {
        let properties = HashMap::from([
            ("link.output.node", "10"),
            ("link.output.port", "11"),
            ("link.input.node", "20"),
            ("link.input.port", "21"),
        ]);

        assert_eq!(
            discover_graph_object(&ObjectType::Link, 30, |key| properties.get(key).copied()),
            Some(GraphObject::Link(DiscoveredLink {
                link_id: 30,
                output_node_id: 10,
                output_port_id: 11,
                input_node_id: 20,
                input_port_id: 21,
            }))
        );
    }

    #[test]
    fn rejects_incomplete_graph_objects() {
        let properties = HashMap::from([("node.id", "invalid")]);
        assert_eq!(
            discover_graph_object(&ObjectType::Port, 1, |key| properties.get(key).copied()),
            None
        );
    }

    #[test]
    fn graph_state_removes_dependent_objects_with_a_node() {
        let stream = DiscoveredStream {
            node_id: 10,
            domain: SignalDomain::Playback,
            application_id: None,
            application_name: None,
            process_binary: None,
            media_name: None,
        };
        let port = DiscoveredPort {
            port_id: 11,
            node_id: 10,
            direction: PortDirection::Output,
            name: None,
            channel: Some("FL".to_owned()),
            format_dsp: None,
        };
        let link = DiscoveredLink {
            link_id: 12,
            output_node_id: 10,
            output_port_id: 11,
            input_node_id: 20,
            input_port_id: 21,
        };
        let mut state = GraphState::default();
        state.insert(GraphObject::Stream(stream.clone()));
        state.insert(GraphObject::Port(port));
        state.insert(GraphObject::Link(link));

        state.apply(GraphEvent::Removed(GraphObject::Stream(stream)));

        assert_eq!(state.streams().len(), 0);
        assert_eq!(state.ports().len(), 0);
        assert_eq!(state.links().len(), 0);
    }

    #[test]
    fn graph_state_matches_links_by_port_endpoints() {
        let mut state = GraphState::default();
        state.insert(GraphObject::Link(DiscoveredLink {
            link_id: 12,
            output_node_id: 10,
            output_port_id: 11,
            input_node_id: 20,
            input_port_id: 21,
        }));

        assert!(state.contains_link(11, 21));
        assert!(!state.contains_link(21, 11));
    }

    #[test]
    fn graph_state_distinguishes_reused_link_ids_by_endpoints() {
        let mut state = GraphState::default();
        state.insert(GraphObject::Link(DiscoveredLink {
            link_id: 12,
            output_node_id: 10,
            output_port_id: 11,
            input_node_id: 20,
            input_port_id: 21,
        }));

        assert!(state.contains_link_identity(12, 11, 21));
        assert!(!state.contains_link_identity(12, 31, 41));

        state.insert(GraphObject::Link(DiscoveredLink {
            link_id: 12,
            output_node_id: 30,
            output_port_id: 31,
            input_node_id: 40,
            input_port_id: 41,
        }));

        assert!(!state.contains_link_identity(12, 11, 21));
        assert!(state.contains_link_identity(12, 31, 41));
    }

    #[test]
    fn graph_state_merges_late_node_metadata_without_clearing_fields() {
        let mut state = GraphState::default();
        state.insert(GraphObject::Stream(DiscoveredStream {
            node_id: 10,
            domain: SignalDomain::Playback,
            application_id: None,
            application_name: Some("Example Player".to_owned()),
            process_binary: Some("example-player".to_owned()),
            media_name: None,
        }));
        let properties = HashMap::from([
            ("application.id", "org.example.Player"),
            ("media.name", "Example Track"),
            ("node.link-group", "player-group"),
        ]);

        state.update_node_properties(10, |key| match key {
            "node.name" => Some("player-output"),
            "media.class" => Some("Stream/Output/Audio"),
            "client.id" => Some("5"),
            _ => None,
        });
        state.update_stream_properties(10, |key| properties.get(key).copied());
        state.update_stream_properties(10, |_| None);

        assert_eq!(
            state.stream(10),
            Some(&DiscoveredStream {
                node_id: 10,
                domain: SignalDomain::Playback,
                application_id: Some("org.example.Player".to_owned()),
                application_name: Some("Example Player".to_owned()),
                process_binary: Some("example-player".to_owned()),
                media_name: Some("Example Track".to_owned()),
            })
        );
        assert!(state.has_node_info(10));

        let metadata = state.node_metadata(10).unwrap();
        assert_eq!(metadata.name.as_deref(), Some("player-output"));
        assert_eq!(metadata.media_class.as_deref(), Some("Stream/Output/Audio"));
        assert_eq!(metadata.client_id.as_deref(), Some("5"));
        assert_eq!(metadata.link_group.as_deref(), Some("player-group"));
    }

    #[test]
    fn removing_a_passive_node_clears_its_monitor_ports_and_links() {
        let mut state = GraphState::default();
        state.update_node_properties(10, |key| match key {
            "node.name" => Some("vencord-sink"),
            "media.class" => Some("Audio/Sink/Virtual"),
            _ => None,
        });
        state.insert(GraphObject::Port(DiscoveredPort {
            port_id: 11,
            node_id: 10,
            direction: PortDirection::Output,
            name: Some("monitor_FL".to_owned()),
            channel: Some("FL".to_owned()),
            format_dsp: None,
        }));
        state.set_monitor_port(11, true);
        state.insert(GraphObject::Link(DiscoveredLink {
            link_id: 12,
            output_node_id: 10,
            output_port_id: 11,
            input_node_id: 20,
            input_port_id: 21,
        }));

        state.remove_id(10);

        assert!(state.node_metadata(10).is_none());
        assert!(state.port(11).is_none());
        assert!(!state.is_monitor_port(11));
        assert!(!state.contains_link_id(12));
    }

    #[test]
    fn removing_a_port_id_removes_its_links() {
        let mut state = GraphState::default();
        state.insert(GraphObject::Port(DiscoveredPort {
            port_id: 11,
            node_id: 10,
            direction: PortDirection::Output,
            name: None,
            channel: Some("FL".to_owned()),
            format_dsp: None,
        }));
        state.insert(GraphObject::Link(DiscoveredLink {
            link_id: 12,
            output_node_id: 10,
            output_port_id: 11,
            input_node_id: 20,
            input_port_id: 21,
        }));

        state.remove_id(11);

        assert_eq!(state.ports().len(), 0);
        assert_eq!(state.links().len(), 0);
    }

    #[test]
    #[ignore = "requires a live PipeWire user session"]
    fn live_graph_snapshot_has_resolvable_links() {
        let graph = snapshot_graph().unwrap();
        let ports: HashMap<_, _> = graph
            .iter()
            .filter_map(|object| match object {
                GraphObject::Port(port) => Some((port.port_id, port)),
                _ => None,
            })
            .collect();
        let links: Vec<_> = graph
            .iter()
            .filter_map(|object| match object {
                GraphObject::Link(link) => Some(link),
                _ => None,
            })
            .collect();

        assert!(!ports.is_empty());
        assert!(!links.is_empty());
        for link in links {
            assert_eq!(ports[&link.output_port_id].node_id, link.output_node_id);
            assert_eq!(ports[&link.input_port_id].node_id, link.input_node_id);
        }
    }
}
