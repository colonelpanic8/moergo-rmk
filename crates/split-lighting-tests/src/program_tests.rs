use rmk::host::LightingProgramStore;
use rmk::split_app::{SPLIT_APP_PERIPH_TX, SPLIT_APP_TX};
use rmk_palettefx::program::{PROGRAM_MAX, crc32, op};

use crate::split_lighting::Message;

// Separate program slots, connected by the actual split queues and wire codec.
#[allow(dead_code)]
#[path = "../../moergo-rmk/src/custom_effects.rs"]
mod central;
#[allow(dead_code)]
#[path = "../../moergo-rmk/src/custom_effects.rs"]
mod peripheral;

fn program(value: f32, len: usize) -> Vec<u8> {
    let mut bytes = b"RKFX\x01\x02\0\0\0\0\0\0".to_vec();
    bytes.extend_from_slice(&((len - 22) as u16).to_le_bytes());
    bytes.extend_from_slice(&value.to_le_bytes());
    bytes.extend_from_slice(&1.0f32.to_le_bytes());
    bytes.extend([op::CONST, 0, op::DUP, op::DUP, op::CONST, 1, op::RET_RGBA]);
    bytes.resize(len, op::HALT);
    bytes
}

fn offer() {
    central::offer();
    let Message::ProgramOffer { len, crc } =
        Message::decode(SPLIT_APP_TX.try_receive().unwrap()).unwrap()
    else {
        panic!("expected offer")
    };
    peripheral::offered(len, crc);
}

fn requested_chunk() -> Message {
    let Message::ProgramRequest { crc, offset } =
        Message::decode(SPLIT_APP_PERIPH_TX.try_receive().unwrap()).unwrap()
    else {
        panic!("expected request")
    };
    central::serve(crc, offset);
    Message::decode(SPLIT_APP_TX.try_receive().unwrap()).unwrap()
}

fn deliver(chunk: Message) {
    let Message::ProgramChunk {
        crc,
        offset,
        len,
        bytes,
    } = chunk
    else {
        panic!("expected chunk")
    };
    peripheral::received(crc, offset, len, &bytes);
}

#[test]
fn program_survives_startup_packet_loss_and_clear_during_replacement() {
    // Embassy's thread-mode mutex checks the name of the simulated executor.
    std::thread::Builder::new().name("main".into()).spawn(|| {
        let store = &central::STORE;
        let old = program(45.0, 80);
        let bytes = program(128.0, PROGRAM_MAX);
        let len = bytes.len() as u16;
        let crc = crc32(&bytes);
        assert!(store.stage(0, &bytes[..128]));
        central::install_restored(&old, crc32(&old));
        assert_eq!(store.loaded(), (old.len() as u16, crc32(&old)));
        for (index, chunk) in bytes.chunks(128).enumerate().skip(1) {
            assert!(store.stage((index * 128) as u16, chunk));
        }
        assert!(!store.stage(len, &[0]));
        assert!(!store.commit(len, crc ^ 1));
        assert_eq!(store.loaded(), (old.len() as u16, crc32(&old)));
        assert!(store.commit(len, crc));
        central::install_restored(&old, crc32(&old));
        assert_eq!(store.loaded(), (len, crc));
        let mut readback = [0; PROGRAM_MAX];
        assert_eq!(store.read(0, &mut readback), bytes.len());
        assert_eq!(readback[..], bytes);

        offer();
        let first = requested_chunk();
        deliver(first);
        deliver(first);
        let lost = requested_chunk();
        assert!(SPLIT_APP_PERIPH_TX.is_empty());
        assert_eq!(peripheral::STORE.loaded(), (0, 0));
        offer();
        let retried = requested_chunk();
        assert_eq!(lost, retried);
        deliver(retried);
        while !SPLIT_APP_PERIPH_TX.is_empty() {
            deliver(requested_chunk());
        }
        assert_eq!(peripheral::STORE.loaded(), (len, crc));
        peripheral::PROGRAM_SLOT.with_program(|slot| {
            let p = slot.unwrap();
            assert_eq!(p.bytes(), bytes);
            assert_eq!(p.eval(0.7, 0.2, 2.0).unwrap().r, 128.0);
        });

        assert!(store.stage(0, &old));
        assert!(store.commit(old.len() as u16, crc32(&old)));
        offer();
        let mut last = requested_chunk();
        while !matches!(last, Message::ProgramChunk { offset, len, .. } if offset as usize + len as usize == old.len()) {
            deliver(last);
            last = requested_chunk();
        }
        assert_eq!(peripheral::STORE.loaded(), (len, crc));
        assert!(store.commit(0, 0));
        central::install_restored(&old, crc32(&old));
        offer();
        deliver(last);
        assert_eq!(peripheral::STORE.loaded(), (0, 0));
        assert_eq!(store.loaded(), (0, 0));
        assert!(peripheral::PROGRAM_SLOT.with_program(|slot| slot.is_none()));
    }).unwrap().join().unwrap();
}
