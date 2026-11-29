//! `Flash` over the regions in [`crate::layout::REGIONS`], backed by esp-storage.

use core::cell::RefCell;

use dagon_port::{Flash, FlashError, FlashRegion};
use esp_bootloader_esp_idf::partitions::FlashStorage;

use crate::layout::{region_for, ERASE_UNIT, REGIONS, WRITE_UNIT};

/// Chunk used to check erased state and read back writes (256 bytes of
/// stack).
const CHECK_CHUNK: usize = 1 << 8;

/// Shares the one `FlashStorage` with [`crate::boot::EspBootSelect`].
pub struct EspFlash<'a, 'd> {
    storage: &'a RefCell<FlashStorage<'d>>,
}

impl<'a, 'd> EspFlash<'a, 'd> {
    pub fn new(storage: &'a RefCell<FlashStorage<'d>>) -> Self {
        Self { storage }
    }

    /// Calls `f` on each chunk of `addr..addr + len` as read from flash.
    fn for_each_chunk(
        &mut self,
        addr: u32,
        len: usize,
        mut f: impl FnMut(usize, &[u8]) -> bool,
    ) -> Result<(), FlashError> {
        let mut storage = self.storage.borrow_mut();
        let mut chunk = [0u8; CHECK_CHUNK];
        let mut done = 0;
        while done < len {
            let n = (len - done).min(CHECK_CHUNK);
            storage
                .read(addr + done as u32, &mut chunk[..n])
                .map_err(|_| FlashError::Hw)?;
            if !f(done, &chunk[..n]) {
                return Err(FlashError::Hw);
            }
            done += n;
        }
        Ok(())
    }
}

fn check(addr: u32, len: usize) -> Result<&'static FlashRegion, FlashError> {
    let len = u32::try_from(len).map_err(|_| FlashError::Range)?;
    region_for(addr, len).ok_or(FlashError::Range)
}

/// Runs the erase `f`, timed in an `erase-time` build
/// (`dagon_node::erase_time`): the system timer `embassy-time` reads keeps
/// counting while the cache is off, so it is both the reference and the
/// app's clock.
#[cfg(feature = "erase-time")]
fn measured<R>(f: impl FnOnce() -> R) -> R {
    let reference = dagon_node::erase_time::Reference {
        // The low 32 bits: the reference wraps (`Reference`).
        ticks: || embassy_time::Instant::now().as_micros() as u32,
        per_us: 1,
    };
    dagon_node::erase_time::timed(reference, || embassy_time::Instant::now().as_micros(), f)
}

#[cfg(not(feature = "erase-time"))]
fn measured<R>(f: impl FnOnce() -> R) -> R {
    f()
}

impl Flash for EspFlash<'_, '_> {
    fn geometry(&self) -> &[FlashRegion] {
        &REGIONS
    }

    fn read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), FlashError> {
        check(addr, buf.len())?;
        self.storage
            .borrow_mut()
            .read(addr, buf)
            .map_err(|_| FlashError::Hw)
    }

    fn erase(&mut self, addr: u32, len: u32) -> Result<(), FlashError> {
        check(addr, len as usize)?;
        if !addr.is_multiple_of(ERASE_UNIT) || !len.is_multiple_of(ERASE_UNIT) {
            return Err(FlashError::Align);
        }
        measured(|| self.storage.borrow_mut().erase(addr, addr + len)).map_err(|_| FlashError::Hw)
    }

    /// Refuses (`Hw`) a write into bytes that do not read as erased, and
    /// reads every write back.
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), FlashError> {
        check(addr, data.len())?;
        if !addr.is_multiple_of(WRITE_UNIT) || !data.len().is_multiple_of(WRITE_UNIT as usize) {
            return Err(FlashError::Align);
        }
        self.for_each_chunk(addr, data.len(), |_, c| {
            c.iter().all(|&b| b == crate::ERASED_VALUE)
        })?;
        self.storage
            .borrow_mut()
            .write_nor(addr, data)
            .map_err(|_| FlashError::Hw)?;
        self.for_each_chunk(addr, data.len(), |at, c| c == &data[at..at + c.len()])
    }
}
