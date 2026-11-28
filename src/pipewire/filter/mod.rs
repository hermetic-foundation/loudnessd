// SPDX-License-Identifier: AGPL-3.0-or-later

use std::{
    ffi::{CStr, CString},
    fmt,
    marker::PhantomData,
    os::raw::c_void,
    ptr::NonNull,
    rc::Rc,
};

use ::pipewire::{core::CoreRc, loop_::Loop, properties::properties, sys};

mod process;

use crate::normalization::{ControllerConfig, SignalDomain};
use crate::status::AudioObservation;
use process::FilterCallbackData;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilterState {
    Error,
    Unconnected,
    Connecting,
    Paused,
    Streaming,
    Unknown(i32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilterCreateError {
    NameContainsNul,
    CreationFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortDirection {
    Input,
    Output,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortDescriptor {
    pub direction: PortDirection,
    pub name: String,
    pub channel: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MeterSnapshot {
    pub sequence: u64,
    pub source_loudness_lufs: f32,
    /// Whether source loudness covers a full short-term window.
    pub source_uses_short_term: bool,
    pub source_momentary_lufs: Option<f32>,
    pub source_true_peak_dbtp: Option<f32>,
    /// Normalized output after limiting, before the independent user volume.
    pub output_loudness_lufs: Option<f32>,
    pub output_true_peak_dbtp: Option<f32>,
    pub limiter_reduction_db: f32,
    pub maximum_limiter_reduction_db: f32,
    pub applied_gain_db: f32,
    pub fast_cut_hold_seconds: f32,
    pub fast_cut_sequence: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PortCreateError {
    FilterNotUnconnected,
    CreationFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FilterConnectError(i32);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FilterActivationError(i32);

impl fmt::Display for FilterCreateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NameContainsNul => formatter.write_str("filter name contains a NUL byte"),
            Self::CreationFailed => formatter.write_str("PipeWire failed to create the filter"),
        }
    }
}

impl std::error::Error for FilterCreateError {}

impl fmt::Display for PortCreateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FilterNotUnconnected => {
                formatter.write_str("ports can only be added before the filter is connected")
            }
            Self::CreationFailed => formatter.write_str("PipeWire failed to create the port"),
        }
    }
}

impl std::error::Error for PortCreateError {}

impl FilterConnectError {
    pub fn raw_code(self) -> i32 {
        self.0
    }
}

impl fmt::Display for FilterConnectError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "PipeWire failed to connect the filter (error {})",
            self.0
        )
    }
}

impl std::error::Error for FilterConnectError {}

impl FilterActivationError {
    pub fn raw_code(self) -> i32 {
        self.0
    }
}

impl fmt::Display for FilterActivationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "PipeWire failed to change filter activation (error {})",
            self.0
        )
    }
}

impl std::error::Error for FilterActivationError {}

static FILTER_EVENTS: sys::pw_filter_events = sys::pw_filter_events {
    version: sys::PW_VERSION_FILTER_EVENTS,
    destroy: Some(process::destroy_callback),
    state_changed: None,
    io_changed: None,
    param_changed: None,
    add_buffer: None,
    remove_buffer: None,
    process: Some(process::callback),
    drained: None,
    command: None,
};

fn filter_name(name: &str) -> Result<CString, FilterCreateError> {
    CString::new(name).map_err(|_| FilterCreateError::NameContainsNul)
}

fn raw_direction(direction: PortDirection) -> ::pipewire::spa::sys::spa_direction {
    match direction {
        PortDirection::Input => ::pipewire::spa::sys::SPA_DIRECTION_INPUT,
        PortDirection::Output => ::pipewire::spa::sys::SPA_DIRECTION_OUTPUT,
    }
}

pub struct UnconnectedFilter {
    raw: NonNull<sys::pw_filter>,
    _core: Option<CoreRc>,
    ports: Vec<OwnedPort>,
    callback_data: Box<FilterCallbackData>,
    listener: Option<Box<::pipewire::spa::sys::spa_hook>>,
    _main_thread_only: PhantomData<Rc<()>>,
}

pub struct ConnectedFilter {
    filter: UnconnectedFilter,
}

struct OwnedPort {
    _raw: NonNull<c_void>,
    descriptor: PortDescriptor,
}

#[repr(C)]
struct PortData {
    _reserved: u8,
}

impl UnconnectedFilter {
    pub fn new(loop_: &Loop, name: &str) -> Result<Self, FilterCreateError> {
        let name = filter_name(name)?;
        let mut callback_data = Box::<FilterCallbackData>::default();
        let properties = properties! {
            "media.type" => "Audio",
            "media.category" => "Filter",
            "media.role" => "DSP",
            "node.autoconnect" => "false",
            "object.linger" => "false",
        };

        // SAFETY: The loop and static event table outlive the returned filter.
        // pw_filter_new_simple takes ownership of properties. The callback data
        // has a stable heap address and outlives raw.
        // The handle remains confined to the main-loop thread.
        let raw = unsafe {
            sys::pw_filter_new_simple(
                loop_.as_raw_ptr(),
                name.as_ptr(),
                properties.into_raw(),
                &FILTER_EVENTS,
                (&mut *callback_data as *mut FilterCallbackData).cast(),
            )
        };
        let raw = NonNull::new(raw).ok_or(FilterCreateError::CreationFailed)?;
        Ok(Self {
            raw,
            _core: None,
            ports: Vec::new(),
            callback_data,
            listener: None,
            _main_thread_only: PhantomData,
        })
    }

    pub fn new_on_core(
        core: &::pipewire::core::CoreRc,
        name: &str,
    ) -> Result<Self, FilterCreateError> {
        let name = filter_name(name)?;
        let mut callback_data = Box::<FilterCallbackData>::default();
        let properties = properties! {
            "media.type" => "Audio",
            "media.category" => "Filter",
            "media.role" => "DSP",
            "node.autoconnect" => "false",
            "object.linger" => "false",
        };

        // SAFETY: core remains alive independently through its Rc owner, and
        // pw_filter_new takes ownership of the properties.
        let raw =
            unsafe { sys::pw_filter_new(core.as_raw_ptr(), name.as_ptr(), properties.into_raw()) };
        let raw = NonNull::new(raw).ok_or(FilterCreateError::CreationFailed)?;
        // The heap allocation keeps the hook address stable until Drop removes
        // it before destroying the filter.
        let mut listener: Box<::pipewire::spa::sys::spa_hook> =
            Box::new(unsafe { std::mem::zeroed() });
        // SAFETY: raw is valid, listener has a stable heap address, the static
        // event table outlives the filter, and callback_data stays boxed.
        unsafe {
            sys::pw_filter_add_listener(
                raw.as_ptr(),
                (&mut *listener as *mut ::pipewire::spa::sys::spa_hook).cast(),
                &FILTER_EVENTS,
                (&mut *callback_data as *mut FilterCallbackData).cast(),
            );
        }
        Ok(Self {
            raw,
            _core: Some(core.clone()),
            ports: Vec::new(),
            callback_data,
            listener: Some(listener),
            _main_thread_only: PhantomData,
        })
    }

    pub fn add_mono_port(
        &mut self,
        direction: PortDirection,
        name: impl Into<String>,
        channel: impl Into<String>,
    ) -> Result<&PortDescriptor, PortCreateError> {
        if self.state().0 != FilterState::Unconnected {
            return Err(PortCreateError::FilterNotUnconnected);
        }
        let descriptor = PortDescriptor {
            direction,
            name: name.into(),
            channel: channel.into(),
        };
        let properties = properties! {
            "format.dsp" => "32 bit float mono audio",
            "port.name" => descriptor.name.as_str(),
            "audio.channel" => descriptor.channel.as_str(),
        };
        let direction = raw_direction(direction);

        // SAFETY: raw is an unconnected filter owned by self. PipeWire takes
        // ownership of properties and keeps the returned port data alive until
        // the owning filter is destroyed.
        let raw = unsafe {
            sys::pw_filter_add_port(
                self.raw.as_ptr(),
                direction,
                sys::pw_filter_port_flags_PW_FILTER_PORT_FLAG_MAP_BUFFERS,
                std::mem::size_of::<PortData>(),
                properties.into_raw(),
                std::ptr::null_mut(),
                0,
            )
        };
        let raw = NonNull::new(raw).ok_or(PortCreateError::CreationFailed)?;
        self.callback_data
            .add_port(raw, descriptor.direction, descriptor.channel.clone());
        self.ports.push(OwnedPort {
            _raw: raw,
            descriptor,
        });
        Ok(&self
            .ports
            .last()
            .expect("the new port was just stored")
            .descriptor)
    }

    pub fn ports(&self) -> impl ExactSizeIterator<Item = &PortDescriptor> {
        self.ports.iter().map(|port| &port.descriptor)
    }

    pub fn enable_meter(&mut self, sample_rate: u32) -> Result<(), ebur128_stream::Error> {
        self.callback_data.enable_meter(sample_rate)
    }

    pub fn configure_dynamics(&mut self, config: ControllerConfig) -> Result<(), &'static str> {
        self.callback_data.configure_dynamics(config, None)
    }

    pub(crate) fn configure_stream_dynamics(
        &mut self,
        config: ControllerConfig,
        domain: SignalDomain,
    ) -> Result<(), &'static str> {
        self.callback_data.configure_dynamics(config, Some(domain))
    }

    pub fn restore_dynamics(
        &mut self,
        gain_db: f32,
        remaining_hold_seconds: f32,
        sequence: u64,
    ) -> Result<(), &'static str> {
        self.callback_data
            .restore_dynamics(gain_db, remaining_hold_seconds, sequence)
    }

    pub fn node_id(&self) -> Option<u32> {
        // SAFETY: raw is owned by self and stays valid until Drop.
        let node_id = unsafe { sys::pw_filter_get_node_id(self.raw.as_ptr()) };
        (node_id != sys::PW_ID_ANY).then_some(node_id)
    }

    pub fn state(&self) -> (FilterState, Option<String>) {
        let mut error = std::ptr::null();
        // SAFETY: raw is owned by self and stays valid until Drop.
        let state = unsafe { sys::pw_filter_get_state(self.raw.as_ptr(), &mut error) };
        let error = if error.is_null() {
            None
        } else {
            // PipeWire owns this error string for the lifetime of the state.
            unsafe { CStr::from_ptr(error) }
                .to_str()
                .ok()
                .map(str::to_owned)
        };
        (FilterState::from_raw(state), error)
    }

    pub fn connect_inactive(self) -> Result<ConnectedFilter, FilterConnectError> {
        // SAFETY: raw is an unconnected filter owned by self. No parameters
        // are supplied, and INACTIVE prevents processing until explicitly
        // enabled by a later processing implementation.
        let result = unsafe {
            sys::pw_filter_connect(
                self.raw.as_ptr(),
                sys::pw_filter_flags_PW_FILTER_FLAG_INACTIVE
                    | sys::pw_filter_flags_PW_FILTER_FLAG_RT_PROCESS,
                std::ptr::null_mut(),
                0,
            )
        };
        if result < 0 {
            return Err(FilterConnectError(result));
        }
        Ok(ConnectedFilter { filter: self })
    }
}

impl ConnectedFilter {
    pub(crate) fn node_serial(&self) -> Option<u64> {
        self.node_id()?;
        // PipeWire copies the server's bound properties into this filter's own
        // properties when it assigns the node ID. Both are read on the main loop.
        let properties = unsafe {
            sys::pw_filter_get_properties(self.filter.raw.as_ptr(), std::ptr::null_mut())
        };
        if properties.is_null() {
            return None;
        }
        let serial = unsafe { sys::pw_properties_get(properties, c"object.serial".as_ptr()) };
        if serial.is_null() {
            return None;
        }
        unsafe { CStr::from_ptr(serial) }
            .to_str()
            .ok()?
            .parse()
            .ok()
    }

    pub(crate) fn audio_observation(&self) -> Option<AudioObservation> {
        self.filter.callback_data.audio_observation()
    }

    pub(crate) fn handoff(&self, mode: u32) {
        self.filter.callback_data.handoff(mode);
    }

    pub(crate) fn handoff_ack(&self) -> u32 {
        self.filter.callback_data.handoff_ack()
    }

    pub(crate) fn held_audio_ns(&self) -> u64 {
        self.filter.callback_data.held_audio_ns()
    }

    pub fn set_user_gain(&self, gain: f32) -> Result<(), &'static str> {
        if !gain.is_finite() || !(0.0..=8.0).contains(&gain) {
            return Err("user gain must be finite and in 0..8");
        }
        self.filter.callback_data.set_user_gain(gain);
        Ok(())
    }

    pub fn set_target_gain_db(&self, target_gain_db: f32) -> Result<(), &'static str> {
        self.filter.callback_data.set_target_gain_db(target_gain_db)
    }

    pub fn target_gain_db(&self) -> f32 {
        self.filter.callback_data.target_gain_db()
    }

    pub fn latest_meter_snapshot(&self) -> Option<MeterSnapshot> {
        self.filter.callback_data.latest_meter_snapshot()
    }

    pub fn set_active(&mut self, active: bool) -> Result<(), FilterActivationError> {
        // SAFETY: the connected filter is uniquely owned by self. PipeWire
        // synchronizes the requested state change with its processing loop.
        let result = unsafe { sys::pw_filter_set_active(self.filter.raw.as_ptr(), active) };
        if result < 0 {
            return Err(FilterActivationError(result));
        }
        Ok(())
    }

    pub fn node_id(&self) -> Option<u32> {
        self.filter.node_id()
    }

    pub fn state(&self) -> (FilterState, Option<String>) {
        self.filter.state()
    }

    pub fn ports(&self) -> impl ExactSizeIterator<Item = &PortDescriptor> {
        self.filter.ports()
    }
}

impl FilterState {
    fn from_raw(state: sys::pw_filter_state) -> Self {
        match state {
            sys::pw_filter_state_PW_FILTER_STATE_ERROR => Self::Error,
            sys::pw_filter_state_PW_FILTER_STATE_UNCONNECTED => Self::Unconnected,
            sys::pw_filter_state_PW_FILTER_STATE_CONNECTING => Self::Connecting,
            sys::pw_filter_state_PW_FILTER_STATE_PAUSED => Self::Paused,
            sys::pw_filter_state_PW_FILTER_STATE_STREAMING => Self::Streaming,
            state => Self::Unknown(state),
        }
    }
}

impl Drop for UnconnectedFilter {
    fn drop(&mut self) {
        if self.callback_data.is_destroyed() {
            return;
        }
        if let Some(listener) = self.listener.take() {
            ::pipewire::spa::utils::hook::remove(*listener);
        }
        // SAFETY: self uniquely owns raw. PipeWire stops callbacks before
        // returning, and callback_data remains alive until after this method.
        // Core-created filters retain their CoreRc until all fields are dropped
        // after this destructor returns.
        unsafe { sys::pw_filter_destroy(self.raw.as_ptr()) };
    }
}

#[cfg(test)]
mod tests;
