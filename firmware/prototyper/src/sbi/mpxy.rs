//! Message Proxy channels and per-hart shared memory.
//!
//! # References
//!
//! - Specification: [RISC-V SBI MPXY extension](https://docs.riscv.org/reference/sbi/v3.0/ext-mpxy.html) —
//!   shared-memory layout, alignment, and transfer semantics.

#![forbid(unsafe_code)]

pub(crate) mod channel;

use alloc::{boxed::Box, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

use runtime::{
    Error, Result,
    hart::{HartId, PerHart},
    memory::{PhysAddr, PhysAddrRange, SupervisorMemory},
    rustsbi::{Mpxy, SbiRet},
};
use sbi_spec::binary::{Error as SbiError, SharedPtr};

pub(crate) use channel::MessageChannel;
use channel::{Channel, PROTOCOL_ATTRIBUTE_START, STANDARD_ATTRIBUTES, WRITABLE_ATTRIBUTE_START};

const PAGE_SIZE: usize = 4096;
const SHMEM_DISABLED: usize = usize::MAX;
const FLAG_OVERWRITE_RETURN: usize = 1;
const CHANNEL_IDS_HEADER_BYTES: usize = 8;
const NOTIFICATION_HEADER_BYTES: usize = 16;
const WORD_BYTES: usize = size_of::<u32>();

type MpxyResult<T> = core::result::Result<T, SbiError>;

/// Message Proxy extension with a platform-wide channel list.
pub(crate) struct SbiMpxy {
    channels: Vec<Channel>,
    shmem_size: usize,
    shmem: PerHart<AtomicUsize>,
    supervisor_memory: &'static SupervisorMemory,
}

impl SbiMpxy {
    pub(crate) fn new(
        supervisor_memory: &'static SupervisorMemory,
        backends: Vec<Box<dyn MessageChannel>>,
    ) -> Result<Self> {
        let mut channels = Vec::new();
        channels
            .try_reserve_exact(backends.len())
            .map_err(|_| Error::NotEnoughResources)?;
        let mut shmem_size = PAGE_SIZE;
        for backend in backends {
            let channel = Channel::new(backend);
            let size = channel
                .info
                .max_message_len
                .checked_next_multiple_of(PAGE_SIZE as u32)
                .ok_or(Error::InvalidArgs)?;
            shmem_size = shmem_size.max(size as usize);
            channels.push(channel);
        }
        channels.sort_unstable_by_key(|channel| channel.info.id);
        if channels
            .windows(2)
            .any(|pair| pair[0].info.id == pair[1].info.id)
            || u32::try_from(channels.len()).is_err()
        {
            return Err(Error::InvalidArgs);
        }
        Ok(Self {
            channels,
            shmem_size,
            shmem: PerHart::new(|_| AtomicUsize::new(SHMEM_DISABLED))?,
            supervisor_memory,
        })
    }

    fn shared_memory(&self) -> MpxyResult<PhysAddr> {
        let hart = HartId::current().map_err(|_| SbiError::Failed)?;
        let address = self.shmem.get(hart).load(Ordering::Acquire);
        if address == SHMEM_DISABLED {
            return Err(SbiError::NoShmem);
        }
        Ok(PhysAddr::new(address))
    }

    fn channel(&self, id: u32) -> MpxyResult<&Channel> {
        let index = self
            .channels
            .binary_search_by_key(&id, |channel| channel.info.id)
            .map_err(|_| SbiError::NotSupported)?;
        Ok(&self.channels[index])
    }

    fn attribute_bytes(&self, base: u32, count: u32) -> MpxyResult<usize> {
        if count == 0
            || count as usize > self.shmem_size / WORD_BYTES
            || (STANDARD_ATTRIBUTES..PROTOCOL_ATTRIBUTE_START).contains(&base)
        {
            return Err(SbiError::InvalidParam);
        }
        let end = base.checked_add(count - 1).ok_or(SbiError::BadRange)?;
        if base < STANDARD_ATTRIBUTES && end >= STANDARD_ATTRIBUTES {
            return Err(SbiError::BadRange);
        }
        Ok(count as usize * WORD_BYTES)
    }

    fn write(&self, address: PhysAddr, data: &[u8]) -> MpxyResult<()> {
        self.supervisor_memory
            .write(address, data)
            .map_err(|_| SbiError::Failed)
    }

    fn read(&self, address: PhysAddr, data: &mut [u8]) -> MpxyResult<()> {
        self.supervisor_memory
            .read(address, data)
            .map_err(|_| SbiError::Failed)
    }

    fn with_channel(
        &self,
        id: u32,
        operation: impl FnOnce(PhysAddr, &Channel) -> MpxyResult<usize>,
    ) -> SbiRet {
        let result = self
            .shared_memory()
            .and_then(|shmem| operation(shmem, self.channel(id)?));
        result.map_or_else(SbiRet::from, SbiRet::success)
    }

    fn send_message(
        &self,
        shmem: PhysAddr,
        channel: &Channel,
        message_id: u32,
        len: usize,
        response: bool,
    ) -> MpxyResult<usize> {
        if !channel.supports_send(response) {
            return Err(SbiError::NotSupported);
        }
        let limit = channel.info.max_message_len as usize;
        if len > limit {
            return Err(SbiError::InvalidParam);
        }
        let mut data = buffer(if response { limit } else { len })?;
        self.read(shmem, &mut data[..len])?;
        if !response {
            channel.backend.send_posted(message_id, &data)?;
            return Ok(0);
        }
        let received = channel.backend.send(message_id, len, &mut data)?;
        self.write(shmem, data.get(..received).ok_or(SbiError::Failed)?)?;
        Ok(received)
    }

    fn list_channels(&self, start_index: u32) -> MpxyResult<usize> {
        let shmem = self.shared_memory()?;
        let channels = self
            .channels
            .get(start_index as usize..)
            .ok_or(SbiError::InvalidParam)?;
        let returned = channels
            .len()
            .min((self.shmem_size - CHANNEL_IDS_HEADER_BYTES) / WORD_BYTES);
        let remaining = channels.len() - returned;
        let mut header = [0; CHANNEL_IDS_HEADER_BYTES];
        header[..WORD_BYTES].copy_from_slice(&(remaining as u32).to_le_bytes());
        header[WORD_BYTES..].copy_from_slice(&(returned as u32).to_le_bytes());
        self.write(shmem, &header)?;
        for (index, channel) in channels[..returned].iter().enumerate() {
            let address =
                PhysAddr::new(shmem.as_usize() + CHANNEL_IDS_HEADER_BYTES + index * WORD_BYTES);
            self.write(address, &channel.info.id.to_le_bytes())?;
        }
        Ok(0)
    }

    fn read_attrs(
        &self,
        shmem: PhysAddr,
        channel: &Channel,
        base_attribute_id: u32,
        attribute_count: u32,
    ) -> MpxyResult<usize> {
        let len = self.attribute_bytes(base_attribute_id, attribute_count)?;
        if base_attribute_id < PROTOCOL_ATTRIBUTE_START {
            let words = channel.standard_attributes();
            let start = base_attribute_id as usize;
            let mut data = [0; STANDARD_ATTRIBUTES as usize * WORD_BYTES];
            for (bytes, word) in data.chunks_exact_mut(WORD_BYTES).zip(&words[start..]) {
                bytes.copy_from_slice(&word.to_le_bytes());
            }
            self.write(shmem, &data[..len])?;
        } else {
            let mut data = buffer(len)?;
            channel
                .backend
                .read_attributes(base_attribute_id, &mut data)?;
            self.write(shmem, &data)?;
        }
        Ok(0)
    }

    fn write_attrs(
        &self,
        shmem: PhysAddr,
        channel: &Channel,
        base_attribute_id: u32,
        attribute_count: u32,
    ) -> MpxyResult<usize> {
        let len = self.attribute_bytes(base_attribute_id, attribute_count)?;
        if base_attribute_id < WRITABLE_ATTRIBUTE_START {
            return Err(SbiError::BadRange);
        }
        if base_attribute_id < PROTOCOL_ATTRIBUTE_START {
            let mut data =
                [0; (STANDARD_ATTRIBUTES - WRITABLE_ATTRIBUTE_START) as usize * WORD_BYTES];
            self.read(shmem, &mut data[..len])?;
            channel.write_standard_attributes(base_attribute_id, &data[..len])?;
        } else {
            let mut data = buffer(len)?;
            self.read(shmem, &mut data)?;
            channel.backend.write_attributes(base_attribute_id, &data)?;
        }
        Ok(0)
    }

    fn notifications(&self, shmem: PhysAddr, channel: &Channel) -> MpxyResult<usize> {
        if !channel.supports_notifications() {
            return Err(SbiError::NotSupported);
        }
        let mut data = buffer(self.shmem_size - NOTIFICATION_HEADER_BYTES)?;
        let events = channel.notifications(&mut data)?;
        let payload = data.get(..events.len).ok_or(SbiError::Failed)?;
        let mut header = [0; NOTIFICATION_HEADER_BYTES];
        for (bytes, word) in header.chunks_exact_mut(WORD_BYTES).zip(events.state) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        self.write(shmem, &header)?;
        self.write(
            PhysAddr::new(shmem.as_usize() + NOTIFICATION_HEADER_BYTES),
            payload,
        )?;
        Ok(events.len)
    }
}

fn buffer(len: usize) -> MpxyResult<Vec<u8>> {
    let mut data = Vec::new();
    data.try_reserve_exact(len).map_err(|_| SbiError::Failed)?;
    data.resize(len, 0);
    Ok(data)
}

impl Mpxy for SbiMpxy {
    fn get_shmem_size(&self) -> usize {
        self.shmem_size
    }

    fn set_shmem(&self, shared_memory: SharedPtr<u8>, flags: usize) -> SbiRet {
        let Ok(hart) = HartId::current() else {
            return SbiRet::failed();
        };
        if flags > FLAG_OVERWRITE_RETURN {
            return SbiRet::invalid_param();
        }

        let start = PhysAddr::new(shared_memory.phys_addr_lo());
        let address_high = shared_memory.phys_addr_hi();
        let shmem = self.shmem.get(hart);
        if start.as_usize() == usize::MAX && address_high == usize::MAX {
            shmem.store(SHMEM_DISABLED, Ordering::Release);
            return SbiRet::success(0);
        }

        // The alignment is determined by the lower XLEN bits of the address.
        if !start.is_aligned_to(PAGE_SIZE) {
            return SbiRet::invalid_param();
        }
        if address_high != 0 {
            return SbiRet::invalid_address();
        }
        let Ok(range) = PhysAddrRange::from_start_len(start, self.shmem_size) else {
            return SbiRet::invalid_address();
        };
        if self.supervisor_memory.check_range(range).is_err() {
            return SbiRet::invalid_address();
        }

        if flags == FLAG_OVERWRITE_RETURN {
            let prev = shmem.load(Ordering::Acquire);
            let Some(xlen) = super::features::supervisor_xlen(hart) else {
                return SbiRet::failed();
            };
            // The previous address consists of two little-endian supervisor words.
            let previous = if prev == SHMEM_DISABLED {
                u128::MAX
            } else {
                prev as u128
            };
            if self
                .supervisor_memory
                .write(start, &previous.to_le_bytes()[..2 * xlen.bytes()])
                .is_err()
            {
                return SbiRet::invalid_address();
            }
        }

        shmem.store(start.as_usize(), Ordering::Release);
        SbiRet::success(0)
    }

    fn get_channel_ids(&self, start_index: u32) -> SbiRet {
        self.list_channels(start_index)
            .map_or_else(SbiRet::from, SbiRet::success)
    }

    fn read_attributes(
        &self,
        channel_id: u32,
        base_attribute_id: u32,
        attribute_count: u32,
        _output: SharedPtr<u8>,
    ) -> SbiRet {
        self.with_channel(channel_id, |shmem, channel| {
            self.read_attrs(shmem, channel, base_attribute_id, attribute_count)
        })
    }

    fn write_attributes(
        &self,
        channel_id: u32,
        base_attribute_id: u32,
        attribute_count: u32,
        _input: SharedPtr<u8>,
    ) -> SbiRet {
        self.with_channel(channel_id, |shmem, channel| {
            self.write_attrs(shmem, channel, base_attribute_id, attribute_count)
        })
    }

    fn send_message_with_response(
        &self,
        channel_id: u32,
        message_id: u32,
        message_data_len: usize,
    ) -> SbiRet {
        self.with_channel(channel_id, |shmem, channel| {
            self.send_message(shmem, channel, message_id, message_data_len, true)
        })
    }

    fn send_message_without_response(
        &self,
        channel_id: u32,
        message_id: u32,
        message_data_len: usize,
    ) -> SbiRet {
        self.with_channel(channel_id, |shmem, channel| {
            self.send_message(shmem, channel, message_id, message_data_len, false)
        })
    }

    fn get_notification_events(&self, channel_id: u32) -> SbiRet {
        self.with_channel(channel_id, |shmem, channel| {
            self.notifications(shmem, channel)
        })
    }
}
