//! Platform message channels and their standard attributes.

use alloc::boxed::Box;
use sbi_spec::binary::Error;
use spin::Mutex;

use super::{MpxyResult, WORD_BYTES};

pub(super) const STANDARD_ATTRIBUTES: u32 = 12;
pub(super) const WRITABLE_ATTRIBUTE_START: u32 = 7;
pub(super) const PROTOCOL_ATTRIBUTE_START: u32 = 0x8000_0000;

const CONFIG_WORDS: usize = (STANDARD_ATTRIBUTES - WRITABLE_ATTRIBUTE_START) as usize;
const MSI_CONTROL: usize = 0;
const MSI_ADDR_LOW: usize = 1;
const MSI_ADDR_HIGH: usize = 2;
const MSI_DATA: usize = 3;
const EVENTS_STATE_CONTROL: usize = 4;

bitflags::bitflags! {
    #[derive(Clone, Copy)]
    pub(crate) struct Capabilities: u32 {
        const MSI = 1 << 0;
        const SSE = 1 << 1;
        const EVENTS_STATE = 1 << 2;
        const SEND = 1 << 3;
        const SEND_POSTED = 1 << 4;
        const NOTIFICATIONS = 1 << 5;
    }
}

pub(crate) struct ChannelInfo {
    pub id: u32,
    pub protocol: u32,
    pub version: u32,
    pub max_message_len: u32,
    pub send_timeout_us: u32,
    pub completion_timeout_us: u32,
    pub capabilities: Capabilities,
    pub sse_event_id: u32,
}

#[derive(Default)]
pub(crate) struct NotificationEvents {
    pub len: usize,
    /// Remaining, returned and lost events, in that order.
    pub state: [u32; 3],
}

/// Implements the protocol and transport of a channel registered at boot.
pub(crate) trait MessageChannel: Send + Sync {
    fn info(&self) -> ChannelInfo;

    /// Writes the requested contiguous protocol attributes as little-endian words.
    fn read_attributes(&self, _base: u32, _output: &mut [u8]) -> MpxyResult<()> {
        Err(Error::BadRange)
    }

    /// Validates and applies a contiguous range of little-endian protocol attributes.
    fn write_attributes(&self, _base: u32, _input: &[u8]) -> MpxyResult<()> {
        Err(Error::BadRange)
    }

    /// Exchanges the first `request_len` bytes for a response in the same buffer.
    fn send(&self, _id: u32, _request_len: usize, _buffer: &mut [u8]) -> MpxyResult<usize> {
        Err(Error::NotSupported)
    }

    /// Sends a posted message.
    fn send_posted(&self, _id: u32, _request: &[u8]) -> MpxyResult<()> {
        Err(Error::NotSupported)
    }

    /// Writes protocol-specific event data and returns its length and optional counts.
    fn notifications(&self, _output: &mut [u8]) -> MpxyResult<NotificationEvents> {
        Err(Error::NotSupported)
    }

    /// Applies the complete notification configuration. The MSI tuple holds the
    /// physical address and data word. A channel must validate the MSI target before
    /// accepting it and prefer an enabled MSI over SSE.
    fn configure_notifications(
        &self,
        _msi: Option<(u64, u32)>,
        _events_state: bool,
    ) -> MpxyResult<()> {
        Err(Error::Failed)
    }
}

pub(super) struct Channel {
    pub info: ChannelInfo,
    pub backend: Box<dyn MessageChannel>,
    config: Mutex<[u32; CONFIG_WORDS]>,
}

impl Channel {
    pub(super) fn new(backend: Box<dyn MessageChannel>) -> Self {
        let mut info = backend.info();
        info.capabilities &= Capabilities::all();
        if !info.capabilities.contains(Capabilities::NOTIFICATIONS) {
            info.capabilities
                .remove(Capabilities::MSI | Capabilities::SSE | Capabilities::EVENTS_STATE);
        }
        Self {
            info,
            backend,
            config: Mutex::new([0; CONFIG_WORDS]),
        }
    }

    pub(super) fn supports_send(&self, response: bool) -> bool {
        let flag = if response {
            Capabilities::SEND
        } else {
            Capabilities::SEND_POSTED
        };
        self.info.capabilities.contains(flag)
    }

    pub(super) fn supports_notifications(&self) -> bool {
        self.info.capabilities.contains(Capabilities::NOTIFICATIONS)
    }

    pub(super) fn standard_attributes(&self) -> [u32; STANDARD_ATTRIBUTES as usize] {
        let config = self.config.lock();
        [
            self.info.protocol,
            self.info.version,
            self.info.max_message_len,
            self.info.send_timeout_us,
            self.info.completion_timeout_us,
            self.info.capabilities.bits(),
            self.info.sse_event_id,
            config[MSI_CONTROL],
            config[MSI_ADDR_LOW],
            config[MSI_ADDR_HIGH],
            config[MSI_DATA],
            config[EVENTS_STATE_CONTROL],
        ]
    }

    pub(super) fn write_standard_attributes(&self, base: u32, data: &[u8]) -> MpxyResult<()> {
        let mut config = self.config.lock();
        let mut next = *config;
        let first = (base - WRITABLE_ATTRIBUTE_START) as usize;
        for (index, bytes) in (first..).zip(data.chunks_exact(WORD_BYTES)) {
            let flag = if index == EVENTS_STATE_CONTROL {
                Capabilities::EVENTS_STATE
            } else {
                Capabilities::MSI
            };
            if self.info.capabilities.contains(flag) {
                let value = u32::from_le_bytes(bytes.try_into().unwrap());
                if (index == MSI_CONTROL || index == EVENTS_STATE_CONTROL) && value > 1 {
                    return Err(Error::InvalidParam);
                }
                next[index] = value;
            }
        }

        let msi = |words: [u32; CONFIG_WORDS]| {
            (words[MSI_CONTROL] != 0).then(|| {
                (
                    u64::from(words[MSI_ADDR_LOW]) | (u64::from(words[MSI_ADDR_HIGH]) << 32),
                    words[MSI_DATA],
                )
            })
        };
        let target = msi(next);
        let events_state = next[EVENTS_STATE_CONTROL];
        if target != msi(*config) || events_state != config[EVENTS_STATE_CONTROL] {
            self.backend
                .configure_notifications(target, events_state != 0)?;
        }
        *config = next;
        Ok(())
    }

    pub(super) fn notifications(&self, output: &mut [u8]) -> MpxyResult<NotificationEvents> {
        let config = self.config.lock();
        let mut events = self.backend.notifications(output)?;
        if config[EVENTS_STATE_CONTROL] == 0 {
            events.state = [0; 3];
        }
        Ok(events)
    }
}
