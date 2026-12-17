//! Platform-side CPPC backend discovery and the interface used by SBI policy.

use alloc::boxed::Box;
use runtime::{
    Result,
    boot::{ColdbootHandoff, DeviceTreeView},
    hart::HartId,
};

use super::rpmi::init_for_service;

mod rpmi;

/// Operations the SBI CPPC service needs from a platform backend.
pub(crate) trait CppcBackend: Send + Sync {
    /// Returns the implemented register width, or `None` when the register is absent.
    fn probe(&self, hart: HartId, reg_id: u32) -> Result<Option<u32>>;

    /// Reads the complete CPPC register value, zero-extended if it is 32 bits.
    fn read(&self, hart: HartId, reg_id: u32) -> Result<u64>;

    /// Writes a complete CPPC register value.
    fn write(&self, hart: HartId, reg_id: u32, value: u64) -> Result<()>;
}

/// Selects an initialized CPPC backend during coldboot.
pub(crate) fn init(
    fdt: &DeviceTreeView<'_>,
    handoff: &mut ColdbootHandoff,
) -> Result<Option<Box<dyn CppcBackend>>> {
    let Some(bus) = init_for_service(
        fdt,
        handoff,
        "riscv,rpmi-cppc",
        ::rpmi::cppc::SERVICE_GROUP_ID,
    )?
    else {
        return Ok(None);
    };
    Ok(match rpmi::RpmiCppc::init(bus) {
        Ok(Some(backend)) => {
            for range in backend.private_ranges() {
                handoff.deny_pmp(range);
            }
            Some(Box::new(backend))
        }
        Ok(None) => None,
        Err(error) => {
            warn!("CPPC: RPMI initialization failed: {:?}", error);
            None
        }
    })
}
