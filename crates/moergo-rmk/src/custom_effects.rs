//! Uploaded effect programs for the PaletteFX Custom effect.
//!
//! The central holds the program: a host stages and commits it over Rynk
//! ([`STORE`]), it is kept in RMK's user-data slots so it survives a reboot,
//! and the central offers it to the peripheral, which pulls the chunks it
//! lacks over the split link. Both halves load it into [`PROGRAM_SLOT`], which
//! their PaletteFX sources render from.
//!
//! Stored layout: slot [`HEADER_SLOT`] holds `[b'P', 1, len u16, crc u32]`,
//! the program follows in 16-byte slots. Data is written before the header,
//! so a write cut short leaves a header whose CRC the data fails.

use core::cell::RefCell;

use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::ThreadModeRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer};
use rmk_palettefx::program::{PROGRAM_MAX, crc32};
use rmk_palettefx::rmk_lighting::ProgramSlot;

use crate::split_lighting::{Message, PROGRAM_CHUNK_BYTES};

pub static PROGRAM_SLOT: ProgramSlot = ProgramSlot::new();

const HEADER_SLOT: u8 = 128;
const SLOT_BYTES: usize = rmk::storage::USER_DATA_MAX_SIZE;
const HEADER_MAGIC: [u8; 2] = [b'P', 1];
const _: () = assert!(HEADER_SLOT as usize + PROGRAM_MAX.div_ceil(SLOT_BYTES) <= u8::MAX as usize);

/// A program staged by the host (central) or arriving from the central
/// (peripheral), and the length and CRC-32 of the one loaded.
struct Buffer {
    bytes: [u8; PROGRAM_MAX],
    loaded: (u16, u32),
    /// Peripheral: the program being pulled, and how much has arrived.
    incoming: Option<(u16, u32, u16)>,
}

/// Every task runs on the one thread-mode executor, so this lock never masks
/// interrupts while CRCs run over the buffer.
static BUFFER: BlockingMutex<ThreadModeRawMutex, RefCell<Buffer>> =
    BlockingMutex::new(RefCell::new(Buffer {
        bytes: [0; PROGRAM_MAX],
        loaded: (0, 0),
        incoming: None,
    }));

/// Signalled when the host loads a program: persist it, and offer it now.
static CHANGED: Signal<ThreadModeRawMutex, ()> = Signal::new();

/// Load `bytes` into the slot the sources render from; empty unloads.
fn load(bytes: &[u8]) -> bool {
    PROGRAM_SLOT.install(bytes).is_ok()
}

pub struct Store;

pub static STORE: Store = Store;

impl rmk::host::LightingProgramStore for Store {
    fn capacity(&self) -> u16 {
        PROGRAM_MAX as u16
    }

    fn loaded(&self) -> (u16, u32) {
        BUFFER.lock(|buffer| buffer.borrow().loaded)
    }

    fn read(&self, offset: u16, out: &mut [u8]) -> usize {
        PROGRAM_SLOT.with_program(|program| {
            let Some(bytes) = program.map(|program| program.bytes()) else {
                return 0;
            };
            let start = (offset as usize).min(bytes.len());
            let count = out.len().min(bytes.len() - start);
            out[..count].copy_from_slice(&bytes[start..start + count]);
            count
        })
    }

    fn stage(&self, offset: u16, bytes: &[u8]) -> bool {
        let end = offset as usize + bytes.len();
        if end > PROGRAM_MAX {
            return false;
        }
        BUFFER
            .lock(|buffer| buffer.borrow_mut().bytes[offset as usize..end].copy_from_slice(bytes));
        true
    }

    fn commit(&self, len: u16, crc: u32) -> bool {
        let loaded = BUFFER.lock(|buffer| {
            let mut buffer = buffer.borrow_mut();
            let staged = &buffer.bytes[..(len as usize).min(PROGRAM_MAX)];
            if len as usize > PROGRAM_MAX || (len > 0 && crc32(staged) != crc) || !load(staged) {
                return false;
            }
            buffer.loaded = if len == 0 { (0, 0) } else { (len, crc) };
            true
        });
        if loaded {
            CHANGED.signal(());
        }
        loaded
    }
}

/// Central: answer the peripheral's request for program `crc` from `offset`
/// with one chunk, if that is still the program loaded.
pub fn serve(crc: u32, offset: u16) {
    let chunk = BUFFER.lock(|buffer| {
        let (len, loaded_crc) = buffer.borrow().loaded;
        if crc != loaded_crc || offset >= len {
            return None;
        }
        let mut bytes = [0u8; PROGRAM_CHUNK_BYTES];
        let count = PROGRAM_SLOT.with_program(|program| {
            let source = program.map_or(&[][..], |program| program.bytes());
            let end = source.len().min(offset as usize + PROGRAM_CHUNK_BYTES);
            let count = end.saturating_sub(offset as usize);
            bytes[..count].copy_from_slice(&source[offset as usize..end]);
            count
        });
        Some(Message::ProgramChunk {
            crc,
            offset,
            len: count as u8,
            bytes,
        })
    });
    if let Some(chunk) = chunk {
        let _ = rmk::split_app::SPLIT_APP_TX.try_send(chunk.encode());
    }
}

/// Peripheral: the central has program `crc` of `len` bytes loaded. Start
/// pulling it if this half has another one, or unload when it has none.
pub fn offered(len: u16, crc: u32) {
    let request = BUFFER.lock(|buffer| {
        let mut buffer = buffer.borrow_mut();
        if buffer.loaded == (len, crc) || (len == 0 && buffer.loaded.0 == 0) {
            buffer.incoming = None;
            return None;
        }
        if len == 0 {
            buffer.incoming = None;
            load(&[]);
            buffer.loaded = (0, 0);
            return None;
        }
        if len as usize > PROGRAM_MAX {
            return None;
        }
        // An offer while a pull of the same program is under way resumes it
        // where it got to, which also recovers a lost chunk.
        let next = match buffer.incoming {
            Some((total, pulling, next)) if (total, pulling) == (len, crc) => next,
            _ => 0,
        };
        buffer.incoming = Some((len, crc, next));
        Some(Message::ProgramRequest { crc, offset: next })
    });
    if let Some(request) = request {
        let _ = rmk::split_app::SPLIT_APP_PERIPH_TX.try_send(request.encode());
    }
}

/// Peripheral: store a chunk of the program being pulled, ask for the next,
/// and load the program once all of it has arrived intact.
pub fn received(crc: u32, offset: u16, len: u8, bytes: &[u8; PROGRAM_CHUNK_BYTES]) {
    let request = BUFFER.lock(|buffer| {
        let mut buffer = buffer.borrow_mut();
        let Some((total, pulling, next)) = buffer.incoming else {
            return None;
        };
        if pulling != crc
            || offset != next
            || offset as usize + len as usize > total as usize
            || len as usize > PROGRAM_CHUNK_BYTES
            || len == 0
        {
            return None;
        }
        let end = offset as usize + len as usize;
        buffer.bytes[offset as usize..end].copy_from_slice(&bytes[..len as usize]);
        if end < total as usize {
            buffer.incoming = Some((total, crc, end as u16));
            return Some(Message::ProgramRequest {
                crc,
                offset: end as u16,
            });
        }
        buffer.incoming = None;
        let program = &buffer.bytes[..total as usize];
        if crc32(program) == crc && load(program) {
            buffer.loaded = (total, crc);
        }
        None
    });
    if let Some(request) = request {
        let _ = rmk::split_app::SPLIT_APP_PERIPH_TX.try_send(request.encode());
    }
}

async fn restore() {
    let Some(header) = rmk::storage::read_user_data(HEADER_SLOT).await else {
        return;
    };
    if header.len() < 8 || header[..2] != HEADER_MAGIC {
        return;
    }
    let len = u16::from_le_bytes([header[2], header[3]]) as usize;
    let crc = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if len == 0 || len > PROGRAM_MAX {
        return;
    }
    let mut bytes = [0u8; PROGRAM_MAX];
    for (index, chunk) in bytes[..len].chunks_mut(SLOT_BYTES).enumerate() {
        let Some(stored) = rmk::storage::read_user_data(HEADER_SLOT + 1 + index as u8).await else {
            return;
        };
        if stored.len() < chunk.len() {
            return;
        }
        chunk.copy_from_slice(&stored[..chunk.len()]);
    }
    install_restored(&bytes[..len], crc);
}

pub(crate) fn install_restored(bytes: &[u8], crc: u32) {
    // The host may already have staged or committed an upload during the flash reads.
    // Keep staging separate and let any commit (including clear) win.
    if !CHANGED.signaled() && crc32(bytes) == crc && load(bytes) {
        BUFFER.lock(|buffer| buffer.borrow_mut().loaded = (bytes.len() as u16, crc));
    }
}

pub fn offer() {
    let (len, crc) = BUFFER.lock(|buffer| buffer.borrow().loaded);
    let _ = rmk::split_app::SPLIT_APP_TX.try_send(Message::ProgramOffer { len, crc }.encode());
}

async fn persist() {
    let (len, crc) = BUFFER.lock(|buffer| buffer.borrow().loaded);
    let mut bytes = [0u8; PROGRAM_MAX];
    PROGRAM_SLOT.with_program(|program| {
        if let Some(program) = program {
            bytes[..program.bytes().len()].copy_from_slice(program.bytes());
        }
    });
    for (index, chunk) in bytes[..len as usize].chunks(SLOT_BYTES).enumerate() {
        let _ = rmk::storage::store_user_data(HEADER_SLOT + 1 + index as u8, chunk).await;
    }
    let mut header = [0u8; 8];
    header[..2].copy_from_slice(&HEADER_MAGIC);
    header[2..4].copy_from_slice(&len.to_le_bytes());
    header[4..8].copy_from_slice(&crc.to_le_bytes());
    let _ = rmk::storage::store_user_data(HEADER_SLOT, &header).await;
}

/// Central task: restore the stored program, persist each new one once the
/// host has stopped changing it, and keep offering it to the peripheral.
pub struct ProgramSync;

impl rmk::core_traits::Runnable for ProgramSync {
    async fn run(&mut self) -> ! {
        // Off the startup path: the sources render without a program until
        // it is back, as they would before one was ever loaded.
        Timer::after(Duration::from_secs(1)).await;
        restore().await;
        const OFFER_EVERY: Duration = Duration::from_secs(5);
        const SETTLE: Duration = Duration::from_secs(2);
        let mut unsaved = false;
        loop {
            if rmk::split_app::SPLIT_APP_LINK.try_get() == Some(true) {
                offer();
            }
            let wait = if unsaved { SETTLE } else { OFFER_EVERY };
            match embassy_time::with_timeout(wait, CHANGED.wait()).await {
                Ok(()) => unsaved = true,
                Err(_) if unsaved => {
                    persist().await;
                    unsaved = false;
                }
                Err(_) => {}
            }
        }
    }
}
