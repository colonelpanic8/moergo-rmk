#![cfg(test)]

use core::num::NonZeroU32;

use rmk::host::ReplicaDigests;
use rmk::lighting::{
    BackgroundMode, BackgroundState, BuiltinEffect, ConditionSet, LayerCondition, LayerPolicy,
    LayerState, LedSlot, LightingContext, OutputMode, OverlayBatch, OverlayCell, Rgb8,
    RuntimeConditionalSceneCell, RuntimeConditionalSceneTable, SceneTable, SceneTableCell,
    StandardMutableState, StandardReplicaState,
};
use rmk::split_app::{SPLIT_APP_MSG_MAX, SplitAppData};

mod lighting {
    use rmk::types::battery::BatteryStatus;

    pub const LEDS_PER_HALF: usize = 40;
    pub const TOTAL_LEDS: usize = 80;
    pub const OVERLAY_CAPACITY: usize = 64;
    pub const SCENE_CAPACITY: usize = 160;
    pub const RULE_CAPACITY: usize = 200;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct BatteryPair {
        pub left: BatteryStatus,
        pub right: BatteryStatus,
    }

    impl BatteryPair {
        pub const UNAVAILABLE: Self = Self {
            left: BatteryStatus::Unavailable,
            right: BatteryStatus::Unavailable,
        };
    }
}

#[path = "../../moergo-rmk/src/split_lighting.rs"]
mod split_lighting;

#[path = "../../moergo-rmk/src/lighting_output.rs"]
mod lighting_output;

use lighting::BatteryPair;
use lighting_output::ColorProfile;

const LINEAR: ColorProfile = ColorProfile::LINEAR;
const SRGB: ColorProfile = ColorProfile::SRGB;
use split_lighting::{
    AttestationDecision, AttestationRecovery, DecodeError, FrameChunkDecision, FramePageAssembly,
    Message, SnapshotStage,
};

fn mutable() -> StandardMutableState {
    StandardMutableState {
        output_enabled: true,
        output_brightness: 127,
        background: BackgroundState {
            enabled: true,
            hue: 1,
            saturation: 2,
            value: 3,
            speed: 4,
            mode: BackgroundMode::Breathe,
        },
    }
}

#[test]
fn visibility_uses_the_post_ceiling_output() {
    let reactive_idle = [Rgb8::new(0, 0, 1)];
    assert!(!lighting_output::frame_visible(&reactive_idle, LINEAR, 102));
    assert!(lighting_output::frame_visible(&reactive_idle, LINEAR, 230));
    assert!(lighting_output::frame_visible(
        &[Rgb8::new(0, 0, 2)],
        LINEAR,
        102
    ));
}

#[test]
fn the_linear_profile_reproduces_the_bare_ceiling() {
    for value in 0..=u8::MAX {
        let pixel = Rgb8::new(value, value, value);
        let limited = lighting_output::limit_channel(value, 230);
        assert_eq!(
            LINEAR.apply(pixel, 230),
            Rgb8::new(limited, limited, limited)
        );
    }
}

/// The complaint this profile answers: a hex colour written straight to the
/// chain keeps its *encoded* channel ratio, not its light ratio, so a mid
/// channel emits far more than the screen does and the hue moves with it.
#[test]
fn srgb_decode_restores_the_channel_ratio_a_display_emits() {
    // #ff8000. A display emits G/R = 0.216 here; the raw byte gives 0.5.
    let orange = Rgb8::new(0xff, 0x80, 0x00);
    assert_eq!(LINEAR.apply(orange, 230), Rgb8::new(230, 115, 0));
    assert_eq!(SRGB.apply(orange, 230), Rgb8::new(230, 50, 0));

    // Mid grey is 21.6% of white's light, not 50%.
    assert_eq!(
        SRGB.apply(Rgb8::new(0x80, 0x80, 0x80), 230),
        Rgb8::new(50, 50, 50)
    );
}

#[test]
fn srgb_decode_leaves_the_endpoints_where_they_are() {
    // Fully-on and fully-off channels are already correct, which is why
    // primary-colour configurations never showed the fault.
    assert_eq!(SRGB.apply(Rgb8::BLACK, 230), Rgb8::BLACK);
    assert_eq!(
        SRGB.apply(Rgb8::new(0xff, 0xff, 0xff), 230),
        LINEAR.apply(Rgb8::new(0xff, 0xff, 0xff), 230)
    );
    assert_eq!(
        SRGB.apply(Rgb8::new(0xff, 0x00, 0xff), 230),
        Rgb8::new(230, 0, 230)
    );
}

#[test]
fn srgb_decode_is_monotonic_so_a_ramp_never_steps_backwards() {
    let mut previous = 0;
    for value in 0..=u8::MAX {
        let duty = SRGB.apply(Rgb8::new(value, 0, 0), 230).r;
        assert!(duty >= previous, "{value} decoded below {}", value - 1);
        previous = duty;
    }
}

#[test]
fn a_white_trim_attenuates_only_the_channel_it_names() {
    let trimmed = LINEAR.with_trim(Rgb8::new(255, 128, 255));
    assert_eq!(
        trimmed.apply(Rgb8::new(0xff, 0xff, 0xff), 255),
        Rgb8::new(255, 128, 255)
    );
}

/// A frame that decodes to nothing must also read as dark, or the rail stays
/// powered for a chain showing black.
#[test]
fn visibility_follows_the_profile_that_will_be_written() {
    let barely_lit = [Rgb8::new(0, 0, 3)];
    assert!(lighting_output::frame_visible(&barely_lit, LINEAR, 230));
    assert!(!lighting_output::frame_visible(&barely_lit, SRGB, 230));
}

#[test]
fn go60_keeps_the_led_rail_powered_through_suspend() {
    assert!(lighting_output::chain_should_power(
        false, false, false, true, true
    ));
    assert!(lighting_output::chain_should_power(
        false, true, false, true, true
    ));
    assert!(lighting_output::chain_should_power(
        false, true, true, true, true
    ));
}

#[test]
fn glove80_retains_the_existing_frame_and_usb_power_policy() {
    assert!(!lighting_output::chain_should_power(
        false, false, false, false, false
    ));
    assert!(lighting_output::chain_should_power(
        true, false, false, false, false
    ));
    assert!(lighting_output::chain_should_power(
        false, false, true, false, false
    ));
    assert!(!lighting_output::chain_should_power(
        false, true, true, false, false
    ));
    assert!(!lighting_output::chain_should_power(
        true, true, false, false, false
    ));
}

#[test]
fn existing_split_messages_round_trip() {
    let messages = [
        Message::Begin {
            generation: 7,
            revision: 0x1234_5678,
            cell_count: 1,
            scene_count: 2,
            scene_policy: LayerPolicy::ActiveStack,
            sample_time_ms: u64::MAX - 1,
            mutable: mutable(),
            output_mode: OutputMode::PoweredOnly,
        },
        Message::WakeLayers {
            generation: 7,
            revision: 0x1234_5678,
            wake_layers: 1 << 2,
        },
        Message::Context {
            generation: 7,
            revision: 0x1234_5678,
            context: LightingContext::default().into(),
            batteries: BatteryPair::UNAVAILABLE,
        },
        Message::Ack {
            generation: 7,
            revision: 0x1234_5678,
        },
        Message::EffectHit { slot: LedSlot(39) },
        Message::Attestation {
            generation: 7,
            digests: ReplicaDigests {
                schema: 1,
                revision: 0x1234_5678,
                settings: u32::MAX,
                overlay: 0x8000_0001,
                scenes: 0x7fff_ffff,
                conditional_scenes: 0x0102_0304,
            },
        },
        Message::ReplicaProbe { generation: 7 },
        Message::StatusRequest { request_id: 9 },
        Message::StatusReport {
            request_id: 9,
            applied_revision: Some(0x1234_5678),
            engine_revision: 11,
            layers: rmk::lighting::LayerState::new(2, 1, 0b111),
            powered: true,
            wake_active: false,
            effective_output_enabled: true,
        },
        Message::FrameChunkRequest {
            request_id: 10,
            offset: 24,
        },
        Message::TransportStatus {
            auto: true,
            wired: false,
        },
        Message::TransportStatus {
            auto: false,
            wired: true,
        },
        Message::FrameChunk {
            request_id: 10,
            revision: Some(0x1234_5678),
            total: 80,
            start: 24,
            len: 4,
            cells: [
                Rgb8::new(1, 2, 3),
                Rgb8::new(4, 5, 6),
                Rgb8::new(7, 8, 9),
                Rgb8::new(10, 11, 12),
            ],
        },
        Message::ProgramOffer {
            len: 1024,
            crc: 0xCBF4_3926,
        },
        Message::ProgramRequest {
            crc: 0xCBF4_3926,
            offset: 1020,
        },
        Message::ProgramChunk {
            crc: 0xCBF4_3926,
            offset: 1020,
            len: 4,
            bytes: [1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 17],
        },
    ];

    for message in messages {
        assert_eq!(Message::decode(message.encode()), Ok(message));
    }
}

#[test]
fn a_program_chunk_claiming_more_bytes_than_it_carries_is_refused() {
    let mut data = Message::ProgramChunk {
        crc: 1,
        offset: 0,
        len: 17,
        bytes: [0; split_lighting::PROGRAM_CHUNK_BYTES],
    }
    .encode();
    let mut bytes = [0u8; SPLIT_APP_MSG_MAX];
    bytes[..data.payload().len()].copy_from_slice(data.payload());
    bytes[8] = 18;
    data = SplitAppData::new(&bytes[..data.payload().len()]).unwrap();
    assert_eq!(Message::decode(data), Err(DecodeError::Value));
}

#[test]
fn semantic_context_packets_reserve_but_do_not_carry_layer_state() {
    let source = LightingContext {
        layers: LayerState::new(5, 1, 0b10_1010),
        ..LightingContext::default()
    };
    let message = Message::ContextUpdate {
        generation: 7,
        revision: 0x1234_5678,
        context: source.into(),
        batteries: BatteryPair::UNAVAILABLE,
    };

    let encoded = message.encode();
    assert_eq!(&encoded.payload()[7..17], &[0; 10]);
    assert_eq!(Message::decode(encoded), Ok(message));
}

#[test]
fn unknown_or_wrong_version_packets_are_ignored_safely() {
    let unknown = SplitAppData::new(&[11, 0xff]).unwrap();
    assert_eq!(Message::decode(unknown), Err(DecodeError::Tag));

    let wrong_version = SplitAppData::new(&[9, 5, 1, 0, 0, 0, 0]).unwrap();
    assert_eq!(Message::decode(wrong_version), Err(DecodeError::Version));

    assert!(SPLIT_APP_MSG_MAX >= 26);
}

#[test]
fn staging_aborts_on_a_mismatched_generation() {
    let mut stage = SnapshotStage::new();
    assert!(
        stage
            .apply(Message::Begin {
                generation: 1,
                revision: 7,
                cell_count: 1,
                scene_count: 0,
                scene_policy: LayerPolicy::EffectiveOnly,
                sample_time_ms: 0,
                mutable: mutable(),
                output_mode: OutputMode::AlwaysOn,
            })
            .is_none()
    );
    assert!(
        stage
            .apply(Message::Cell {
                generation: 2,
                revision: 7,
                cell: OverlayCell {
                    slot: LedSlot(40),
                    effect: BuiltinEffect::Solid {
                        color: Rgb8::new(1, 2, 3),
                    },
                    ttl_ms: NonZeroU32::new(100),
                },
            })
            .is_none()
    );
    assert!(
        stage
            .apply(Message::Commit {
                generation: 1,
                revision: 7,
                cell_count: 1,
                scene_count: 0,
            })
            .is_none()
    );
}

fn digests(revision: u32, settings: u32) -> ReplicaDigests {
    ReplicaDigests {
        schema: 1,
        revision,
        settings,
        overlay: 2,
        scenes: 3,
        conditional_scenes: 4,
    }
}

#[test]
fn attestation_recovery_halts_on_the_post_resync_mismatch() {
    let expected = digests(7, 1);
    let divergent = digests(7, 9);
    let mut recovery = AttestationRecovery::new();

    assert_eq!(
        recovery.observe(Some(expected), divergent),
        AttestationDecision::Recover
    );
    assert_eq!(recovery.mismatch_count(), 1);
    assert_eq!(
        recovery.observe(Some(expected), divergent),
        AttestationDecision::Recover
    );
    assert_eq!(recovery.mismatch_count(), 1);

    recovery.snapshot_acked(7);
    assert_eq!(
        recovery.observe(Some(expected), divergent),
        AttestationDecision::Halt
    );
    assert_eq!(recovery.mismatch_count(), 2);
}

#[test]
fn attestation_recovery_resets_on_match_new_revision_and_link_session() {
    let mut recovery = AttestationRecovery::new();
    let expected = digests(7, 1);
    assert_eq!(
        recovery.observe(Some(expected), digests(7, 9)),
        AttestationDecision::Recover
    );
    assert_eq!(
        recovery.observe(Some(expected), expected),
        AttestationDecision::Matching
    );
    assert_eq!(recovery.mismatch_count(), 0);

    assert_eq!(
        recovery.observe(Some(digests(8, 1)), digests(7, 9)),
        AttestationDecision::Stale
    );
    assert_eq!(recovery.mismatch_count(), 0);

    recovery.observe(Some(expected), digests(7, 9));
    recovery.reset();
    assert_eq!(recovery.mismatch_count(), 0);
}

fn solid(slot: u16, red: u8, ttl: Option<u32>) -> OverlayCell {
    OverlayCell {
        slot: LedSlot(slot),
        effect: BuiltinEffect::Solid {
            color: Rgb8::new(red, 2, 3),
        },
        ttl_ms: ttl.and_then(NonZeroU32::new),
    }
}

fn replica(
    overlay: OverlayBatch<64>,
    scenes: SceneTable<160>,
    conditional: RuntimeConditionalSceneTable<200>,
) -> StandardReplicaState<64, 160, 200> {
    StandardReplicaState {
        revision: 7,
        mutable: mutable(),
        output_mode: OutputMode::AlwaysOn,
        wake_layers: 1 << 2,
        overlay,
        scenes,
        runtime_conditional_scenes: conditional,
        context: LightingContext::default(),
        sample_time_ms: 123,
        extension: None,
        extension_layers: None,
        extension_params: None,
        extension_overlay_params: None,
    }
}

#[test]
fn digest_is_canonical_for_maps_and_excludes_overlay_ttl() {
    let mut overlay_a = OverlayBatch::new();
    overlay_a.push(solid(41, 10, Some(50))).unwrap();
    overlay_a.push(solid(40, 20, None)).unwrap();
    let mut overlay_b = OverlayBatch::new();
    overlay_b.push(solid(40, 20, Some(999))).unwrap();
    overlay_b.push(solid(41, 10, None)).unwrap();

    let mut scenes_a = SceneTable::new();
    scenes_a
        .set(SceneTableCell {
            layer: 2,
            slot: LedSlot(41),
            effect: solid(41, 30, None).effect,
        })
        .unwrap();
    scenes_a
        .set(SceneTableCell {
            layer: 1,
            slot: LedSlot(40),
            effect: solid(40, 40, None).effect,
        })
        .unwrap();
    let mut scenes_b = SceneTable::new();
    scenes_b
        .set(SceneTableCell {
            layer: 1,
            slot: LedSlot(40),
            effect: solid(40, 40, None).effect,
        })
        .unwrap();
    scenes_b
        .set(SceneTableCell {
            layer: 2,
            slot: LedSlot(41),
            effect: solid(41, 30, None).effect,
        })
        .unwrap();

    let a = split_lighting::replica_digests(&replica(
        overlay_a,
        scenes_a,
        RuntimeConditionalSceneTable::new(),
    ));
    let b = split_lighting::replica_digests(&replica(
        overlay_b,
        scenes_b,
        RuntimeConditionalSceneTable::new(),
    ));
    assert_eq!(a.overlay, b.overlay);
    assert_eq!(a.scenes, b.scenes);
}

#[test]
fn digest_preserves_conditional_scene_order() {
    let first = RuntimeConditionalSceneCell {
        conditions: ConditionSet {
            layer: Some(LayerCondition {
                layer: 1,
                active: true,
            }),
            ..ConditionSet::default()
        },
        slot: LedSlot(40),
        effect: solid(40, 10, None).effect,
    };
    let second = RuntimeConditionalSceneCell {
        conditions: ConditionSet {
            layer: Some(LayerCondition {
                layer: 2,
                active: true,
            }),
            ..ConditionSet::default()
        },
        slot: LedSlot(40),
        effect: solid(40, 20, None).effect,
    };
    let mut a = RuntimeConditionalSceneTable::new();
    a.push(first).unwrap();
    a.push(second).unwrap();
    let mut b = RuntimeConditionalSceneTable::new();
    b.push(second).unwrap();
    b.push(first).unwrap();

    let a = split_lighting::replica_digests(&replica(OverlayBatch::new(), SceneTable::new(), a));
    let b = split_lighting::replica_digests(&replica(OverlayBatch::new(), SceneTable::new(), b));
    assert_ne!(a.conditional_scenes, b.conditional_scenes);
}

fn frame_chunk(request_id: u8, revision: u32, total: u16, start: u16, len: u8) -> Message {
    Message::FrameChunk {
        request_id,
        revision: Some(revision),
        total,
        start,
        len,
        cells: [
            Rgb8::new(start as u8, 1, 2),
            Rgb8::new(start as u8 + 1, 1, 2),
            Rgb8::new(start as u8 + 2, 1, 2),
            Rgb8::new(start as u8 + 3, 1, 2),
        ],
    }
}

#[test]
fn frame_page_assembly_accepts_only_contiguous_consistent_chunks() {
    let mut assembly = FramePageAssembly::new(0);
    assert_eq!(
        assembly.accept(frame_chunk(1, 7, 6, 0, 4)),
        FrameChunkDecision::Accepted
    );
    assert_eq!(
        assembly.accept(frame_chunk(2, 7, 6, 4, 2)),
        FrameChunkDecision::Complete
    );
    assert_eq!(assembly.revision(), Some(7));
    assert_eq!(assembly.len(), 6);

    let mut wrong_start = FramePageAssembly::new(0);
    assert_eq!(
        wrong_start.accept(frame_chunk(1, 7, 8, 4, 4)),
        FrameChunkDecision::Invalid
    );

    let mut torn = FramePageAssembly::new(0);
    assert_eq!(
        torn.accept(frame_chunk(1, 7, 8, 0, 4)),
        FrameChunkDecision::Accepted
    );
    assert_eq!(
        torn.accept(frame_chunk(2, 8, 8, 4, 4)),
        FrameChunkDecision::Restart
    );
}

#[test]
fn diagnostics_only_enter_an_empty_response_queue() {
    assert!(split_lighting::diagnostic_may_enqueue(2, 2));
    assert!(!split_lighting::diagnostic_may_enqueue(1, 2));
    assert!(!split_lighting::diagnostic_may_enqueue(0, 2));
    // The regression that muted every peripheral diagnostic: the queue grew
    // to sixteen slots while the gate still demanded exactly two free.
    assert!(split_lighting::diagnostic_may_enqueue(16, 16));
    assert!(!split_lighting::diagnostic_may_enqueue(2, 16));
    assert!(!split_lighting::diagnostic_may_enqueue(15, 16));
}

#[path = "../../moergo-rmk/src/lighting_preferences.rs"]
mod lighting_preferences;
