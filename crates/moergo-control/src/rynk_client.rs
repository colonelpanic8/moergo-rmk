//! Rynk-backed keymap, lighting, and bootloader operations.
//!
//! Rynk is the sole protocol used by the current firmware and CLI.

use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use embassy_futures::select::{select, Either};
use rynk::rmk_types::action::KeyAction;
use rynk::rmk_types::protocol::rynk::{
    AbortLightingOverlayReplaceRequest, BeginLightingOverlayReplaceRequest,
    ClearLightingOverlayRequest, CommitLightingOverlayReplaceRequest, CommitLightingProgramRequest,
    LayerMetadata, LightingBackgroundMode, LightingEffect, LightingEffectFlags,
    LightingExtensionNameKind, LightingFeatureFlags, LightingFrameRequest, LightingLayerPolicy,
    LightingLedId, LightingMutableState, LightingNodeId, LightingOverlayCell, LightingRgb8,
    LightingSceneCell, LightingState, PutLightingOverlayChunkRequest,
    PutLightingProgramChunkRequest, RynkError, SetLightingExtensionParamRequest,
    SetLightingLayerPolicyRequest, SetLightingOverlayRequest, SetLightingSceneCellRequest,
    SetLightingStateRequest, StorageResetMode, UnsetLightingOverlayRequest,
    UnsetLightingSceneCellRequest, LIGHTING_PROGRAM_CHUNK,
};
use rynk::{Client, RynkDevice, RynkHostError};
use rynk_ble::BleDevice;

use crate::config::ConfigCommand;
use crate::connection::{ConnectionCommand, NameCommand};
use crate::keymap::{self, KeymapCommand};
use crate::lighting::{EffectArg, EffectSpec, LayerPolicyArg, LightingCommand};
use crate::rynk_hid::HidDevice;
use crate::transport::{select_candidate, Preference, Selector};

const RYNK_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RYNK_BOOTLOADER_TIMEOUT: Duration = Duration::from_secs(3);
// A peripheral command sits behind any already-queued split lighting frames;
// allow the BLE link time to drain them before declaring failure.
const RYNK_PERIPHERAL_BOOTLOADER_TIMEOUT: Duration = Duration::from_secs(15);
// A storage wipe erases the whole settings partition through radio-scheduled
// flash timeslots before the firmware reboots; measured around fifteen seconds.
const RYNK_STORAGE_WIPE_TIMEOUT: Duration = Duration::from_secs(30);

enum Device {
    Hid(HidDevice),
    Ble(BleDevice),
}

impl Device {
    async fn hardware_serial(&self) -> Result<String> {
        match self {
            Self::Hid(device) => crate::identity::usb_serial(device.path()),
            Self::Ble(device) => crate::identity::ble_serial(device.id()).await,
        }
    }
}

pub fn run_keymap(selector: &Selector, command: &KeymapCommand) -> Result<()> {
    let runtime =
        tokio::runtime::Runtime::new().context("could not create the Rynk async runtime")?;
    runtime.block_on(async {
        match select_device(selector).await? {
            Device::Hid(device) => run_device(device, command).await,
            Device::Ble(device) => run_device(device, command).await,
        }
    })
}

pub fn run_config(selector: &Selector, command: &ConfigCommand) -> Result<()> {
    let runtime =
        tokio::runtime::Runtime::new().context("could not create the Rynk async runtime")?;
    runtime.block_on(async {
        let device = select_device(selector).await?;
        let serial = if command.needs_identity()? {
            Some(device.hardware_serial().await?)
        } else {
            None
        };
        match device {
            Device::Hid(device) => run_config_device(device, command, serial.as_deref()).await,
            Device::Ble(device) => run_config_device(device, command, serial.as_deref()).await,
        }
    })
}

/// Run topology-aware lighting operations over the same Rynk session used by
/// keymap control. Every mutation uses the authoritative revision returned by
/// the preceding read or write.
pub fn run_lighting(selector: &Selector, command: &LightingCommand) -> Result<()> {
    let runtime =
        tokio::runtime::Runtime::new().context("could not create the Rynk async runtime")?;
    runtime.block_on(async {
        match select_device(selector).await? {
            Device::Hid(device) => run_lighting_device(device, command).await,
            Device::Ble(device) => run_lighting_device(device, command).await,
        }
    })
}

/// Query the distinct protocol, application-build, and RMK identities over
/// one Rynk session.
pub fn run_version(selector: &Selector) -> Result<()> {
    let runtime =
        tokio::runtime::Runtime::new().context("could not create the Rynk async runtime")?;
    runtime.block_on(async {
        match select_device(selector).await? {
            Device::Hid(device) => run_version_device(device).await,
            Device::Ble(device) => run_version_device(device).await,
        }
    })
}

/// Read the central and split-peripheral battery snapshots over Rynk.
pub fn run_battery(selector: &Selector, json: bool) -> Result<()> {
    let runtime =
        tokio::runtime::Runtime::new().context("could not create the Rynk async runtime")?;
    runtime.block_on(async {
        match select_device(selector).await? {
            Device::Hid(device) => run_battery_device(device, "usb-rynk", json).await,
            Device::Ble(device) => run_battery_device(device, "ble-rynk", json).await,
        }
    })
}

async fn run_battery_device<D: RynkDevice>(
    device: D,
    transport: &'static str,
    json: bool,
) -> Result<()> {
    let label = device.label();
    let (client, mut driver) = connect_device(device, &label).await?;
    match select(
        driver.run(&client),
        read_batteries(&client, transport, label, json),
    )
    .await
    {
        Either::First(error) => Err(anyhow!("Rynk connection ended: {error}")),
        Either::Second(result) => result,
    }
}

async fn read_batteries(
    client: &Client,
    transport: &'static str,
    device: String,
    json: bool,
) -> Result<()> {
    let capabilities = client.get_capabilities().await?;
    let info = client.get_device_info().await?;
    let mut batteries = Vec::with_capacity(usize::from(capabilities.num_split_peripherals) + 1);
    batteries.push(crate::battery::BatteryReading::from_status(
        "Central".into(),
        client.get_battery_status().await?,
        None,
    ));
    for slot in 0..capabilities.num_split_peripherals {
        let status = client.get_peripheral_status(slot).await?;
        batteries.push(crate::battery::BatteryReading::from_status(
            format!("Peripheral {slot}"),
            status.battery,
            Some(status.connected),
        ));
    }
    crate::battery::emit(
        &crate::battery::BatteryReport {
            transport,
            device,
            name: Some(info.product_name.as_str().into()),
            batteries,
        },
        json,
    )
}

pub fn run_watch(selector: &Selector) -> Result<()> {
    let runtime =
        tokio::runtime::Runtime::new().context("could not create the Rynk async runtime")?;
    runtime.block_on(async {
        match select_device(selector).await? {
            Device::Hid(device) => run_watch_device(device).await,
            Device::Ble(device) => run_watch_device(device).await,
        }
    })
}

async fn run_watch_device<D: RynkDevice>(device: D) -> Result<()> {
    let label = device.label();
    let (client, mut driver) = connect_device(device, &label).await?;
    match select(driver.run(&client), watch_topics(&client)).await {
        Either::First(error) => Err(anyhow!("Rynk connection ended: {error}")),
        Either::Second(result) => result,
    }
}

async fn watch_topics(client: &Client) -> Result<()> {
    use rynk::rmk_types::protocol::rynk::TopicEvent;

    client.get_capabilities().await?;
    let started = std::time::Instant::now();
    println!(
        "{:9.3} output mode {:?}",
        0.0,
        client.get_lighting_output_mode().await?
    );
    loop {
        let event = client.next_topic().await;
        let at = started.elapsed().as_secs_f64();
        match event {
            TopicEvent::LightingChange(_) => {
                let mode = client.get_lighting_output_mode().await?;
                println!("{at:9.3} lighting changed: {mode:?}");
            }
            TopicEvent::WpmUpdate(_) | TopicEvent::BatteryStatusChange(_) => {}
            other => println!("{at:9.3} {other:?}"),
        }
    }
}

pub fn run_maintenance(selector: &Selector) -> Result<()> {
    let runtime =
        tokio::runtime::Runtime::new().context("could not create the Rynk async runtime")?;
    runtime.block_on(async {
        match select_device(selector).await? {
            Device::Hid(device) => run_maintenance_device(device).await,
            Device::Ble(device) => run_maintenance_device(device).await,
        }
    })
}

pub fn run_device_data(selector: &Selector) -> Result<()> {
    let runtime =
        tokio::runtime::Runtime::new().context("could not create the Rynk async runtime")?;
    runtime.block_on(async {
        match select_device(selector).await? {
            Device::Hid(device) => run_device_data_device(device).await,
            Device::Ble(device) => run_device_data_device(device).await,
        }
    })
}

async fn run_device_data_device<D: RynkDevice>(device: D) -> Result<()> {
    let label = device.label();
    let (client, mut driver) = connect_device(device, &label).await?;
    match select(driver.run(&client), read_device_data(&client)).await {
        Either::First(error) => Err(anyhow!("Rynk connection to {label} ended: {error}")),
        Either::Second(result) => result,
    }
}

async fn read_device_data(client: &Client) -> Result<()> {
    let descriptor = client.get_device_data_descriptor().await?;
    let mut records = Vec::with_capacity(descriptor.record_count as usize);
    for index in 0..descriptor.record_count {
        records.push(client.get_device_data_record(index).await?);
    }
    println!("{}", crate::device_data::render(&descriptor, &records)?);
    Ok(())
}

pub fn run_connection(selector: &Selector, command: &ConnectionCommand) -> Result<()> {
    let runtime =
        tokio::runtime::Runtime::new().context("could not create the Rynk async runtime")?;
    runtime.block_on(async {
        let device = select_device(selector).await?;
        let serial = if matches!(
            command,
            ConnectionCommand::Name {
                command: NameCommand::Restore { .. }
            }
        ) {
            Some(device.hardware_serial().await?)
        } else {
            None
        };
        match device {
            Device::Hid(device) => run_connection_device(device, command, serial.as_deref()).await,
            Device::Ble(device) => run_connection_device(device, command, serial.as_deref()).await,
        }
    })
}

async fn run_connection_device<D: RynkDevice>(
    device: D,
    command: &ConnectionCommand,
    serial: Option<&str>,
) -> Result<()> {
    let label = device.label();
    let (client, mut driver) = connect_device(device, &label).await?;
    match select(
        driver.run(&client),
        operate_connection(&client, command, serial),
    )
    .await
    {
        Either::First(error) => Err(anyhow!("Rynk connection to {label} ended: {error}")),
        Either::Second(result) => result,
    }
}

async fn operate_connection(
    client: &Client,
    command: &ConnectionCommand,
    serial: Option<&str>,
) -> Result<()> {
    if matches!(
        command,
        ConnectionCommand::Switch { .. }
            | ConnectionCommand::Clear { .. }
            | ConnectionCommand::Name {
                command: NameCommand::Set { .. }
            }
            | ConnectionCommand::Split { force: Some(_) }
    ) {
        require_maintenance_mode(client).await?;
    }
    match command {
        ConnectionCommand::Status => {
            let status = client.get_connection_status().await?;
            print!("{}", crate::connection::render(&status));
        }
        ConnectionCommand::Switch { slot } => {
            client.switch_ble_profile(*slot).await?;
            // The switch drops any live BLE link and re-advertises; give the
            // loop a beat so the echoed status reflects the new slot.
            tokio::time::sleep(Duration::from_millis(400)).await;
            let status = client.get_connection_status().await?;
            print!("{}", crate::connection::render(&status));
        }
        ConnectionCommand::Clear { slot } => {
            client.clear_ble_profile(*slot).await?;
            println!("cleared the bond in slot {slot}");
        }
        ConnectionCommand::Name {
            command: NameCommand::Get,
        } => {
            println!("{}", client.get_ble_name().await?.template);
        }
        ConnectionCommand::Name {
            command: NameCommand::Set { template },
        } => {
            let name = rynk::rmk_types::protocol::rynk::BleName {
                template: heapless::String::try_from(template.as_str()).map_err(|_| {
                    anyhow!(
                        "BLE names are limited to {} UTF-8 bytes",
                        rynk::rmk_types::protocol::rynk::BLE_NAME_MAX_LEN
                    )
                })?,
            };
            if name.template.is_empty() {
                return Err(anyhow!("BLE name must not be empty"));
            }
            client.set_ble_name(&name).await?;
            println!("{}", client.get_ble_name().await?.template);
        }
        ConnectionCommand::Name {
            command: NameCommand::Restore { file, dry_run },
        } => {
            crate::config::restore_name(
                client,
                file,
                serial.context("missing hardware serial")?,
                *dry_run,
            )
            .await?;
        }
        ConnectionCommand::Split { force: None } => {
            let state = client.get_split_transport().await?;
            print!("{}", crate::connection::render_split(&state));
        }
        ConnectionCommand::Split { force: Some(mode) } => {
            client.set_split_transport_force((*mode).into()).await?;
            // A force that flips the transport tears the split session down
            // and re-establishes it on the other link; let that settle so
            // the echoed state shows where the halves landed.
            tokio::time::sleep(Duration::from_millis(800)).await;
            let state = client.get_split_transport().await?;
            print!("{}", crate::connection::render_split(&state));
        }
    }
    Ok(())
}

/// Which reset a `run_reset` call asks the keyboard for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ResetTarget {
    /// Reset the central back into the application.
    Reboot,
    /// Reset the central into its UF2 bootloader.
    Bootloader,
    /// Route a bootloader jump to the peripheral; the central stays online.
    PeripheralBootloader,
    /// Erase every persisted setting on the central. The firmware's storage
    /// task reboots the keyboard itself once the erase finishes, so the
    /// disconnect is the completion signal; a host-sent reboot would race the
    /// erase and win.
    StorageWipe,
}

pub fn run_reset(selector: &Selector, target: ResetTarget) -> Result<()> {
    let runtime =
        tokio::runtime::Runtime::new().context("could not create the Rynk async runtime")?;
    runtime.block_on(async {
        match select_device(selector).await? {
            Device::Hid(device) => run_reset_device(device, target).await,
            Device::Ble(device) => run_reset_device(device, target).await,
        }
    })
}

async fn run_lighting_device<D: RynkDevice>(device: D, command: &LightingCommand) -> Result<()> {
    let label = device.label();
    let (client, mut driver) = connect_device(device, &label).await?;
    match select(driver.run(&client), operate_lighting(&client, command)).await {
        Either::First(error) => Err(anyhow!("Rynk connection to {label} ended: {error}")),
        Either::Second(result) => result,
    }
}

async fn run_config_device<D: RynkDevice>(
    device: D,
    command: &ConfigCommand,
    serial: Option<&str>,
) -> Result<()> {
    let label = device.label();
    let (client, mut driver) = connect_device(device, &label).await?;
    match select(
        driver.run(&client),
        crate::config::operate(&client, command, serial),
    )
    .await
    {
        Either::First(error) => Err(anyhow!("Rynk connection to {label} ended: {error}")),
        Either::Second(result) => result,
    }
}

async fn run_reset_device<D: RynkDevice>(device: D, target: ResetTarget) -> Result<()> {
    let label = device.label();
    let (client, mut driver) = connect_device(device, &label).await?;
    let queued = std::cell::Cell::new(false);
    let request = async {
        if target == ResetTarget::PeripheralBootloader {
            jump_peripheral(&client).await
        } else {
            request_reset(&client, target).await?;
            queued.set(true);
            std::future::pending::<Result<()>>().await
        }
    };
    let timeout = match target {
        ResetTarget::PeripheralBootloader => RYNK_PERIPHERAL_BOOTLOADER_TIMEOUT,
        ResetTarget::StorageWipe => RYNK_STORAGE_WIPE_TIMEOUT,
        ResetTarget::Reboot | ResetTarget::Bootloader => RYNK_BOOTLOADER_TIMEOUT,
    };
    let outcome = tokio::time::timeout(timeout, select(driver.run(&client), request)).await;
    match outcome {
        // A disconnect after the frame was queued is the device reset we need
        // to observe. Merely filling the host queue is not success.
        Ok(Either::First(_)) if queued.get() => Ok(()),
        Ok(Either::First(error)) => Err(anyhow!("Rynk connection to {label} ended: {error}")),
        Ok(Either::Second(result)) => result,
        Err(_) if queued.get() => bail!(
            "the reset request was sent, but the keyboard did not disconnect within {} seconds",
            timeout.as_secs()
        ),
        Err(_) => bail!("the reset request timed out"),
    }
}

async fn request_reset(client: &Client, target: ResetTarget) -> Result<()> {
    let send = || async {
        match target {
            ResetTarget::Reboot => client.reboot().await,
            ResetTarget::Bootloader => client.bootloader_jump().await,
            ResetTarget::PeripheralBootloader => client.peripheral_bootloader_jump(0).await,
            ResetTarget::StorageWipe => client.storage_reset(StorageResetMode::Full).await,
        }
    };
    match send().await {
        Ok(()) => Ok(()),
        Err(RynkHostError::Rejected(RynkError::Locked)) => {
            require_maintenance_mode(client).await?;
            send().await?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

async fn jump_peripheral(client: &Client) -> Result<()> {
    let status = client.get_peripheral_status(0).await?;
    if !status.connected {
        bail!("the right half is not connected");
    }
    request_reset(client, ResetTarget::PeripheralBootloader).await?;
    let started = tokio::time::Instant::now();
    loop {
        if !client.get_peripheral_status(0).await?.connected {
            return Ok(());
        }
        if started.elapsed() >= RYNK_PERIPHERAL_BOOTLOADER_TIMEOUT {
            bail!(
                "the right-half bootloader request was accepted, but the peripheral stayed connected for {} seconds",
                RYNK_PERIPHERAL_BOOTLOADER_TIMEOUT.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn run_version_device<D: RynkDevice>(device: D) -> Result<()> {
    let label = device.label();
    let (client, mut driver) = connect_device(device, &label).await?;
    match select(driver.run(&client), read_version(&client)).await {
        Either::First(error) => Err(anyhow!("Rynk connection to {label} ended: {error}")),
        Either::Second(result) => result,
    }
}

async fn run_maintenance_device<D: RynkDevice>(device: D) -> Result<()> {
    let label = device.label();
    let (client, mut driver) = connect_device(device, &label).await?;
    match select(driver.run(&client), read_maintenance(&client)).await {
        Either::First(error) => Err(anyhow!("Rynk connection to {label} ended: {error}")),
        Either::Second(result) => result,
    }
}

async fn read_maintenance(client: &Client) -> Result<()> {
    let mode = client.get_maintenance_mode().await?;
    let live = if mode.enabled { "unlocked" } else { "locked" };
    let default = if mode.default_enabled {
        "unlocked"
    } else {
        "locked"
    };
    println!("maintenance lock: {live} (compiled default: {default})");
    println!("toggle it with Magic+R; that key glows green when unlocked and red when locked");
    Ok(())
}

pub(crate) async fn require_maintenance_mode(client: &Client) -> Result<()> {
    if !client.get_maintenance_mode().await?.enabled {
        bail!("maintenance lock is engaged; hold Magic and tap R, then confirm that R glows green");
    }
    Ok(())
}

async fn read_version(client: &Client) -> Result<()> {
    let protocol = client.get_version().await?;
    let device = client.get_device_info().await?;
    let build = client.get_build_info().await?;
    print!("{}", crate::version::render(protocol, &device, &build));
    Ok(())
}

async fn operate_lighting(client: &Client, command: &LightingCommand) -> Result<()> {
    if matches!(
        command,
        LightingCommand::Set { .. }
            | LightingCommand::Unset { .. }
            | LightingCommand::Clear
            | LightingCommand::Replace { .. }
            | LightingCommand::Brightness { value: Some(_) }
            | LightingCommand::SceneSet { .. }
            | LightingCommand::SceneUnset { .. }
            | LightingCommand::Params {
                effect: Some(_),
                name: Some(_),
                value: Some(_),
            }
            | LightingCommand::ScenePolicy { policy: Some(_) }
            | LightingCommand::Program { file: Some(_), .. }
            | LightingCommand::Program { clear: true, .. }
    ) {
        require_maintenance_mode(client).await?;
    }
    match command {
        LightingCommand::Ping { data } => {
            if data.is_some() {
                bail!("Rynk does not accept ping payloads; omit --data");
            }
            let started = std::time::Instant::now();
            let version = client.get_version().await?;
            println!(
                "Rynk v{}.{} round trip: {:.1} ms",
                version.major,
                version.minor,
                started.elapsed().as_secs_f64() * 1000.0
            );
        }
        LightingCommand::RulesStatus => {
            let status = client.get_lighting_rule_status().await?;
            println!(
                "revision: {}\ncapacity: {}\nrules: {}\npage bytes: {}\nmax predicates: {}\npredicates: 0x{:x}",
                status.revision,
                status.capacity,
                status.rule_len,
                status.page_bytes,
                status.max_predicates,
                status.predicates,
            );
        }
        LightingCommand::RulesRewrite => {
            let (revision, rules) = client.read_all_lighting_rules().await?;
            let state = client.replace_all_lighting_rules(revision, &rules).await?;
            println!(
                "rewrote {} rules through the rule endpoints; revision {} -> {}",
                rules.len(),
                revision,
                state.revision
            );
        }
        LightingCommand::Caps => {
            let caps = client.get_lighting_capabilities().await?;
            let effects = [
                (LightingEffectFlags::SOLID, "solid"),
                (LightingEffectFlags::BLINK, "blink"),
                (LightingEffectFlags::BREATHE, "breathe"),
            ]
            .into_iter()
            .filter_map(|(bit, name)| caps.effects.contains(bit).then_some(name))
            .collect::<Vec<_>>()
            .join(", ");
            let features = [
                (LightingFeatureFlags::OVERLAY_TTL, "overlay TTL"),
                (
                    LightingFeatureFlags::ATOMIC_OVERLAY_REPLACE,
                    "atomic replace",
                ),
                (LightingFeatureFlags::LAYER_AWARE, "layer-aware"),
                (LightingFeatureFlags::LAYER_SCENES, "durable layer scenes"),
                (LightingFeatureFlags::PHYSICAL_GEOMETRY, "physical geometry"),
                (LightingFeatureFlags::ZONES, "zones"),
                (LightingFeatureFlags::ROUTING, "routing"),
                (
                    LightingFeatureFlags::RUNTIME_CONDITIONAL_SCENES,
                    "runtime conditional scenes",
                ),
                (
                    LightingFeatureFlags::RUNTIME_CONNECTION_CONDITIONS,
                    "connection conditions",
                ),
                (
                    LightingFeatureFlags::RUNTIME_EFFECTS_CONDITIONS,
                    "effects conditions",
                ),
                (
                    LightingFeatureFlags::RUNTIME_LAYER_INDICATOR_CONDITIONS,
                    "layer-set and lock-indicator conditions",
                ),
            ]
            .into_iter()
            .filter_map(|(bit, name)| caps.features.contains(bit).then_some(name))
            .collect::<Vec<_>>()
            .join(", ");
            println!(
                "topology revision: {}\nLEDs: {}\nlogical keys: {}\nphysical keys: {}\noutputs: {}\nroutes: {}\noverlay capacity: {}\neffects: {}\nfeatures: {}",
                caps.topology_revision,
                caps.led_count,
                caps.logical_key_count,
                caps.physical_key_count,
                caps.output_count,
                caps.route_count,
                caps.overlay_capacity,
                effects,
                features,
            );
        }
        LightingCommand::Set {
            keys,
            color,
            effect,
            period,
            phase,
            duty,
            ttl,
        } => {
            let keys = crate::lighting::parse_key_list(keys)?;
            let effect = rynk_effect(
                *effect,
                crate::lighting::parse_color(color)?,
                *period,
                *phase,
                *duty,
            )?;
            let ttl_ms = ttl.map(positive_ttl).transpose()?;
            let mut state = client.get_lighting_state().await?;
            for key in &keys {
                state = client
                    .set_lighting_overlay(SetLightingOverlayRequest {
                        expected_revision: state.revision,
                        cell: LightingOverlayCell {
                            led_id: LightingLedId(u16::from(*key)),
                            effect,
                            ttl_ms,
                        },
                    })
                    .await?;
            }
            println!(
                "set {} LED(s); {}",
                keys.len(),
                render_lighting_state(state)
            );
        }
        LightingCommand::Unset { keys } => {
            let mut ids = Vec::new();
            for list in keys {
                ids.extend(crate::lighting::parse_key_list(list)?);
            }
            let mut state = client.get_lighting_state().await?;
            for id in &ids {
                state = client
                    .unset_lighting_overlay(UnsetLightingOverlayRequest {
                        expected_revision: state.revision,
                        led_id: LightingLedId(u16::from(*id)),
                    })
                    .await?;
            }
            println!(
                "unset {} LED(s); {}",
                ids.len(),
                render_lighting_state(state)
            );
        }
        LightingCommand::Clear => {
            let state = client.get_lighting_state().await?;
            let state = client
                .clear_lighting_overlay(ClearLightingOverlayRequest {
                    expected_revision: state.revision,
                })
                .await?;
            println!("cleared overlay; {}", render_lighting_state(state));
        }
        LightingCommand::Read => {
            let capabilities = client.get_capabilities().await?;
            let current_layer = client.get_current_layer().await?;
            let peripheral = if capabilities.is_split {
                Some(client.get_peripheral_status(0).await?)
            } else {
                None
            };
            println!(
                "current layer: {current_layer}\nright half: {}\n{}",
                match peripheral {
                    Some(status) if status.connected => "connected",
                    Some(_) => "disconnected",
                    None => "not applicable",
                },
                render_lighting_state(client.get_lighting_state().await?)
            );
        }
        LightingCommand::Frame { node, json } => {
            let node = LightingNodeId(*node);
            let mut offset = 0u16;
            let mut pages = Vec::new();
            loop {
                let page = client
                    .get_lighting_frame(LightingFrameRequest { node, offset })
                    .await?;
                let next = page.start.saturating_add(page.cells.len() as u16);
                let done = next >= page.total_leds || page.cells.is_empty();
                offset = next;
                pages.push(page);
                if done {
                    break;
                }
            }
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "node": node.0,
                        "pages": pages,
                    }))?
                );
            } else {
                for page in pages {
                    println!(
                        "node {} revision {:?} age {} ms slots {}..{} of {}",
                        node.0,
                        page.revision,
                        page.age_ms,
                        page.start,
                        page.start + page.cells.len() as u16,
                        page.total_leds,
                    );
                    for (index, cell) in page.cells.iter().enumerate() {
                        println!(
                            "  {:>3}: #{:02x}{:02x}{:02x}",
                            page.start + index as u16,
                            cell.r,
                            cell.g,
                            cell.b,
                        );
                    }
                }
            }
        }
        LightingCommand::ReplicaStatus { json } => {
            // The first read coalesces a background status request. One split
            // round trip later, the second read returns the refreshed cache.
            let _ = client.get_lighting_replica_status().await?;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let status = client.get_lighting_replica_status().await?;
            let verdict = crate::lighting::replica_verdict(&status, 30_000);
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "verdict": verdict.as_str(),
                        "status": status,
                    }))?
                );
            } else {
                println!("verdict: {}\n{status:#?}", verdict.as_str());
            }
        }
        LightingCommand::Replace { file, ttl } => {
            let spec = match file.as_deref() {
                None => read_stdin()?,
                Some(path) if path.as_os_str() == "-" => read_stdin()?,
                Some(path) => std::fs::read_to_string(path)
                    .with_context(|| format!("could not read {}", path.display()))?,
            };
            let parsed = crate::lighting::parse_replace_spec(&spec)?;
            let ttl_ms = ttl.map(positive_ttl).transpose()?;
            let state = client.get_lighting_state().await?;
            let transaction = client
                .begin_lighting_overlay_replace(BeginLightingOverlayReplaceRequest {
                    expected_revision: state.revision,
                    cell_count: u16::try_from(parsed.len()).context("too many overlay cells")?,
                })
                .await?;
            let staged = async {
                for (chunk_index, cells) in parsed.chunks(8).enumerate() {
                    let mut request = PutLightingOverlayChunkRequest {
                        transaction_id: transaction.id,
                        offset: u16::try_from(chunk_index * 8).unwrap(),
                        cells: Default::default(),
                    };
                    for cell in cells {
                        request
                            .cells
                            .push(LightingOverlayCell {
                                led_id: LightingLedId(u16::from(cell.key)),
                                effect: effect_to_rynk(cell.effect),
                                ttl_ms,
                            })
                            .map_err(|_| anyhow!("lighting transaction chunk overflow"))?;
                    }
                    client.put_lighting_overlay_chunk(request).await?;
                }
                client
                    .commit_lighting_overlay_replace(CommitLightingOverlayReplaceRequest {
                        transaction_id: transaction.id,
                    })
                    .await
                    .map_err(anyhow::Error::from)
            }
            .await;
            match staged {
                Ok(state) => println!(
                    "replaced overlay with {} LED(s); {}",
                    parsed.len(),
                    render_lighting_state(state)
                ),
                Err(error) => {
                    let _ = client
                        .abort_lighting_overlay_replace(AbortLightingOverlayReplaceRequest {
                            transaction_id: transaction.id,
                        })
                        .await;
                    return Err(error);
                }
            }
        }
        LightingCommand::Brightness { value } => {
            let state = client.get_lighting_state().await?;
            let state = if let Some(value) = value {
                client
                    .set_lighting_state(SetLightingStateRequest {
                        expected_revision: state.revision,
                        state: LightingMutableState {
                            output_enabled: state.output_enabled,
                            output_brightness: *value,
                            background: state.background,
                        },
                    })
                    .await?
            } else {
                state
            };
            println!(
                "brightness: {}; revision: {}",
                state.output_brightness, state.revision
            );
        }
        LightingCommand::SceneRead => {
            let status = client.get_lighting_scene_status().await?;
            let (_, cells) = client.read_all_lighting_scenes().await?;
            println!(
                "revision: {}\ncapacity: {}\nscene cells: {}\npolicy: {}",
                status.revision,
                status.capacity,
                status.scene_len,
                render_layer_policy(status.policy),
            );
            for cell in cells {
                println!(
                    "layer {} LED {} {}",
                    cell.layer,
                    cell.led_id.0,
                    render_effect(cell.effect),
                );
            }
        }
        LightingCommand::SceneSet {
            layer,
            keys,
            color,
            effect,
            period,
            phase,
            duty,
        } => {
            let keys = crate::lighting::parse_key_list(keys)?;
            let effect = rynk_effect(
                *effect,
                crate::lighting::parse_color(color)?,
                *period,
                *phase,
                *duty,
            )?;
            let mut state = client.get_lighting_state().await?;
            for key in &keys {
                state = client
                    .set_lighting_scene_cell(SetLightingSceneCellRequest {
                        expected_revision: state.revision,
                        cell: LightingSceneCell {
                            layer: *layer,
                            led_id: LightingLedId(u16::from(*key)),
                            effect,
                        },
                    })
                    .await?;
            }
            println!(
                "set {} durable layer-scene cell(s); revision: {}",
                keys.len(),
                state.revision,
            );
        }
        LightingCommand::SceneUnset { layer, keys } => {
            let mut ids = Vec::new();
            for list in keys {
                ids.extend(crate::lighting::parse_key_list(list)?);
            }
            ids.sort_unstable();
            ids.dedup();
            let mut state = client.get_lighting_state().await?;
            for id in &ids {
                state = client
                    .unset_lighting_scene_cell(UnsetLightingSceneCellRequest {
                        expected_revision: state.revision,
                        layer: *layer,
                        led_id: LightingLedId(u16::from(*id)),
                    })
                    .await?;
            }
            println!(
                "unset {} durable layer-scene cell(s); revision: {}",
                ids.len(),
                state.revision,
            );
        }
        LightingCommand::Program { file, clear } => {
            let bytes = match (file, clear) {
                (Some(path), _) => {
                    std::fs::read(path).with_context(|| format!("reading {}", path.display()))?
                }
                (None, true) => Vec::new(),
                (None, false) => {
                    let status = client.get_lighting_program_status().await?;
                    println!(
                        "effect program: {} of {} bytes, crc32 {:08x}",
                        status.len, status.capacity, status.crc
                    );
                    return Ok(());
                }
            };
            let capacity = client.get_lighting_program_status().await?.capacity;
            if bytes.len() > capacity as usize {
                bail!(
                    "the program is {} bytes; the keyboard takes {capacity}",
                    bytes.len()
                );
            }
            for (index, page) in bytes.chunks(LIGHTING_PROGRAM_CHUNK).enumerate() {
                client
                    .put_lighting_program_chunk(PutLightingProgramChunkRequest {
                        offset: (index * LIGHTING_PROGRAM_CHUNK) as u16,
                        bytes: heapless::Vec::from_slice(page)
                            .map_err(|_| anyhow!("program page too long"))?,
                    })
                    .await?;
            }
            let status = client
                .commit_lighting_program(CommitLightingProgramRequest {
                    len: bytes.len() as u16,
                    crc: crc32(&bytes),
                })
                .await
                .context("the keyboard refused the program")?;
            println!(
                "loaded {} byte effect program, crc32 {:08x}",
                status.len, status.crc
            );
            if !bytes.is_empty() {
                let names =
                    crate::config::read_extension_names(client, LightingExtensionNameKind::Effects)
                        .await?;
                let custom = names
                    .iter()
                    .position(|name| name == "Custom")
                    .context("the keyboard has no Custom effect to run the program")?;
                let extension = client.get_lighting_extension().await?;
                if extension.state.effect as usize != custom {
                    client
                        .set_lighting_extension_state(
                            rynk::rmk_types::protocol::rynk::SetLightingExtensionStateRequest {
                                expected_revision: client.get_lighting_state().await?.revision,
                                state: rynk::rmk_types::protocol::rynk::LightingExtensionState {
                                    effect: custom as u8,
                                    ..extension.state
                                },
                            },
                        )
                        .await?;
                }
                println!("selected the Custom effect");
            }
        }
        LightingCommand::Params {
            effect,
            name,
            value,
        } => {
            let effect_names =
                crate::config::read_extension_names(client, LightingExtensionNameKind::Effects)
                    .await?;
            let sets = crate::config::read_extension_params(client, &effect_names)
                .await?
                .context("the keyboard does not expose per-effect extension parameters")?;
            match (effect, name, value) {
                (Some(effect), Some(name), Some(value)) => {
                    let set = sets
                        .iter()
                        .find(|set| set.effect == *effect)
                        .with_context(|| format!("effect '{effect}' advertises no parameters"))?;
                    let index = set
                        .params
                        .iter()
                        .position(|param| param.name == *name)
                        .with_context(|| format!("effect '{effect}' has no parameter '{name}'"))?;
                    let param = &set.params[index];
                    if *value < param.min || *value > param.max {
                        bail!(
                            "parameter '{effect}.{name}' accepts {}..={}, got {value}",
                            param.min,
                            param.max
                        );
                    }
                    let revision = client.get_lighting_state().await?.revision;
                    let state = client
                        .set_lighting_extension_param(SetLightingExtensionParamRequest {
                            expected_revision: revision,
                            effect: set.index,
                            index: u8::try_from(index).context("parameter index exceeds u8")?,
                            value: *value,
                        })
                        .await?;
                    println!("{effect} {name} = {value}; revision: {}", state.revision);
                }
                (None, Some(_), Some(_)) => bail!("setting a parameter needs an effect name"),
                (_, Some(_), None) | (_, None, Some(_)) => {
                    bail!("setting a parameter needs both a name and a value")
                }
                (effect, None, None) => {
                    let effect = effect.as_deref();
                    let selected = sets
                        .iter()
                        .filter(|set| effect.is_none_or(|wanted| set.effect == wanted))
                        .collect::<Vec<_>>();
                    if let Some(effect) = effect {
                        if selected.is_empty() {
                            bail!("effect '{effect}' advertises no parameters");
                        }
                    }
                    if selected.is_empty() {
                        println!("no extension effect advertises parameters");
                    }
                    for set in selected {
                        println!("{}:", set.effect);
                        for param in &set.params {
                            println!(
                                "  {} = {} (range {}-{}, default {})",
                                param.name, param.value, param.min, param.max, param.default,
                            );
                        }
                    }
                }
            }
        }
        LightingCommand::ScenePolicy { policy } => {
            let status = client.get_lighting_scene_status().await?;
            let policy = if let Some(policy) = policy {
                let policy = layer_policy_to_rynk(*policy);
                client
                    .set_lighting_layer_policy(SetLightingLayerPolicyRequest {
                        expected_revision: status.revision,
                        policy,
                    })
                    .await?;
                policy
            } else {
                status.policy
            };
            println!("scene policy: {}", render_layer_policy(policy));
        }
    }
    Ok(())
}

fn layer_policy_to_rynk(policy: LayerPolicyArg) -> LightingLayerPolicy {
    match policy {
        LayerPolicyArg::EffectiveOnly => LightingLayerPolicy::EffectiveOnly,
        LayerPolicyArg::ActiveStack => LightingLayerPolicy::ActiveStack,
    }
}

fn render_layer_policy(policy: LightingLayerPolicy) -> &'static str {
    match policy {
        LightingLayerPolicy::EffectiveOnly => "effective-only",
        LightingLayerPolicy::ActiveStack => "active-stack",
    }
}

fn render_effect(effect: LightingEffect) -> String {
    match effect {
        LightingEffect::Solid { color } => {
            format!("#{:02x}{:02x}{:02x} solid", color.r, color.g, color.b)
        }
        LightingEffect::Blink {
            color,
            period_ms,
            phase_ms,
            duty,
        } => format!(
            "#{:02x}{:02x}{:02x} blink period={} phase={} duty={}",
            color.r, color.g, color.b, period_ms, phase_ms, duty,
        ),
        LightingEffect::Breathe {
            color,
            period_ms,
            phase_ms,
            step_ms,
        } => format!(
            "#{:02x}{:02x}{:02x} breathe period={} phase={} step={}",
            color.r, color.g, color.b, period_ms, phase_ms, step_ms,
        ),
    }
}

fn positive_ttl(value: u32) -> Result<u32> {
    if value == 0 {
        bail!("TTL must be greater than zero; omit --ttl for no expiry");
    }
    Ok(value)
}

fn rynk_effect(
    kind: EffectArg,
    rgb: (u8, u8, u8),
    period: Option<u16>,
    phase: Option<u16>,
    duty: Option<u8>,
) -> Result<LightingEffect> {
    Ok(effect_to_rynk(crate::lighting::build_effect(
        kind, rgb, period, phase, duty,
    )?))
}

fn effect_to_rynk(effect: EffectSpec) -> LightingEffect {
    let color = LightingRgb8 {
        r: effect.red,
        g: effect.green,
        b: effect.blue,
    };
    match effect.kind {
        EffectArg::Solid => LightingEffect::Solid { color },
        EffectArg::Blink => LightingEffect::Blink {
            color,
            period_ms: u32::from(effect.period_ms),
            phase_ms: u32::from(effect.phase_ms),
            duty: effect.duty_percent,
        },
        EffectArg::Breathe => LightingEffect::Breathe {
            color,
            period_ms: u32::from(effect.period_ms),
            phase_ms: u32::from(effect.phase_ms),
            step_ms: 16,
        },
    }
}

fn render_lighting_state(state: LightingState) -> String {
    let background_mode = match state.background.mode {
        LightingBackgroundMode::Solid => "solid",
        LightingBackgroundMode::Breathe => "breathe",
    };
    format!(
        "revision: {}\noutput: {}\nbrightness: {}\noverlay cells: {}\nbackground: {} (mode {}, HSV {},{},{}; speed {})",
        state.revision,
        if state.output_enabled { "on" } else { "off" },
        state.output_brightness,
        state.overlay_len,
        if state.background.enabled {
            "on"
        } else {
            "off"
        },
        background_mode,
        state.background.hue,
        state.background.saturation,
        state.background.value,
        state.background.speed,
    )
}

fn read_stdin() -> Result<String> {
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut text)
        .context("could not read the cell spec from stdin")?;
    Ok(text)
}

async fn run_device<D: RynkDevice>(device: D, command: &KeymapCommand) -> Result<()> {
    let label = device.label();
    let (client, mut driver) = connect_device(device, &label).await?;
    match select(driver.run(&client), operate(&client, command)).await {
        Either::First(error) => Err(anyhow!("Rynk connection to {label} ended: {error}")),
        Either::Second(result) => result,
    }
}

async fn connect_device<D: RynkDevice>(
    device: D,
    label: &str,
) -> Result<(Client, rynk::Driver<D::Read, D::Write>)> {
    tokio::time::timeout(RYNK_CONNECT_TIMEOUT, device.connect())
        .await
        .with_context(|| format!("timed out establishing a Rynk session with {label}"))?
        .with_context(|| format!("could not establish a Rynk session with {label}"))
}

/// Time the firmware's flash queue: a layer-metadata read answers only after
/// every previously queued write has been persisted, so its latency is the
/// queue's drain time, and a write followed by that read is one item's
/// persist time. Prints per-round numbers and a summary.
async fn persist_probe(client: &Client, rounds: u32, writes: bool) -> Result<()> {
    let rounds = rounds.max(1);
    let baseline = client.get_layer_metadata(0).await?;
    let mut drain = Vec::with_capacity(rounds as usize);
    let mut persist = Vec::with_capacity(rounds as usize);
    for round in 1..=rounds {
        let started = std::time::Instant::now();
        client.get_layer_metadata(0).await?;
        let drained = started.elapsed();
        drain.push(drained);
        if writes {
            let started = std::time::Instant::now();
            client
                .set_layer_metadata(0, baseline.clone())
                .await
                .context("persist probe write rejected")?;
            client.get_layer_metadata(0).await?;
            let persisted = started.elapsed();
            persist.push(persisted);
            println!(
                "round {round}: queue drain {:.3}s, one-item persist {:.3}s",
                drained.as_secs_f64(),
                persisted.as_secs_f64()
            );
        } else {
            println!("round {round}: queue drain {:.3}s", drained.as_secs_f64());
        }
    }
    let report = |label: &str, samples: &[Duration]| {
        let min = samples.iter().min().copied().unwrap_or_default();
        let max = samples.iter().max().copied().unwrap_or_default();
        let mean = samples.iter().sum::<Duration>() / samples.len().max(1) as u32;
        println!(
            "{label}: min {:.3}s, mean {:.3}s, max {:.3}s over {} round(s)",
            min.as_secs_f64(),
            mean.as_secs_f64(),
            max.as_secs_f64(),
            samples.len()
        );
        max
    };
    let worst_drain = report("queue drain", &drain);
    let worst_persist = if writes {
        report("one-item persist", &persist)
    } else {
        Duration::ZERO
    };
    if worst_drain > Duration::from_secs(1) {
        println!(
            "note: the flash queue took over a second to drain with nothing of ours queued; \
             another writer (lighting state, bonds) or a page migration was in progress"
        );
    }
    if worst_persist > Duration::from_secs(2) {
        println!(
            "note: a single item took over two seconds to persist, which is a sequential-storage \
             page migration; the settings partition is close to full. Grow `[storage] num_sectors` \
             in the board's keyboard.toml."
        );
    } else if writes && worst_persist > Duration::from_millis(200) {
        println!(
            "note: single-item persists above 200ms mean flash timeslots are contending with the \
             radio (split link or host advertising); expect config applies to be slow but sound"
        );
    }
    Ok(())
}

async fn operate(client: &Client, command: &KeymapCommand) -> Result<()> {
    let capabilities = client.get_capabilities().await?;
    keymap::check_grid(
        capabilities.num_rows,
        capabilities.num_cols,
        capabilities.num_layers,
    )?;

    if matches!(
        command,
        KeymapCommand::Set { .. }
            | KeymapCommand::Default { layer: Some(_) }
            | KeymapCommand::Name { name: Some(_), .. }
            | KeymapCommand::PersistProbe { writes: true, .. }
    ) {
        require_maintenance_mode(client).await?;
    }

    match command {
        KeymapCommand::Read { layer, all, raw } => {
            let actions = read_all_actions(client, &capabilities).await?;
            let layer_size =
                usize::from(capabilities.num_rows) * usize::from(capabilities.num_cols);
            let layers: Vec<u8> = if *all {
                (0..capabilities.num_layers).collect()
            } else {
                vec![layer.unwrap_or(0)]
            };
            for (index, layer) in layers.into_iter().enumerate() {
                if layer >= capabilities.num_layers {
                    bail!(
                        "layer {layer} is out of range; Rynk reports {} layer(s)",
                        capabilities.num_layers
                    );
                }
                let start = usize::from(layer) * layer_size;
                let codes = actions[start..start + layer_size]
                    .iter()
                    .copied()
                    .enumerate()
                    .map(|(offset, action)| {
                        action_to_via(action, layer, offset, capabilities.num_cols)
                    })
                    .collect::<Result<Vec<_>>>()?;
                if index > 0 {
                    println!();
                }
                println!(
                    "{}",
                    keymap::render_layer(
                        layer,
                        &codes,
                        capabilities.num_rows,
                        capabilities.num_cols,
                        keymap::holes(capabilities.num_rows, capabilities.num_cols),
                        *raw,
                    )
                );
            }
        }
        KeymapCommand::Set { entries } => {
            let parsed =
                keymap::parse_set_entries(entries, capabilities.num_rows, capabilities.num_cols)?;
            for entry in &parsed {
                if entry.layer >= capabilities.num_layers {
                    bail!(
                        "layer {} is out of range; Rynk reports {} layer(s)",
                        entry.layer,
                        capabilities.num_layers
                    );
                }
            }

            let mut readback = Vec::with_capacity(parsed.len());
            for entry in &parsed {
                let row = (entry.key / u16::from(capabilities.num_cols)) as u8;
                let col = (entry.key % u16::from(capabilities.num_cols)) as u8;
                let wanted = crate::rynk_keycode::from_via_keycode(entry.keycode);
                client
                    .set_key(entry.layer, row, col, wanted)
                    .await
                    .with_context(|| {
                        format!(
                            "Rynk could not write layer {} key {} (r{row},c{col})",
                            entry.layer, entry.key
                        )
                    })?;
                let stored = client.get_key(entry.layer, row, col).await?;
                if stored != wanted {
                    bail!(
                        "read-back verification failed at layer {} r{row},c{col}: requested {wanted:?}, stored {stored:?}",
                        entry.layer
                    );
                }
                readback.push(crate::rynk_keycode::to_via_keycode(stored));
            }
            println!(
                "{}",
                keymap::render_write_outcome(&parsed, &readback, capabilities.num_cols)
            );
        }
        KeymapCommand::Default { layer } => {
            if let Some(layer) = layer {
                if *layer >= capabilities.num_layers {
                    bail!(
                        "layer {layer} is out of range; Rynk reports {} layer(s)",
                        capabilities.num_layers
                    );
                }
                client.set_default_layer(*layer).await?;
            }
            let stored = client.get_default_layer().await?;
            println!("default layer: {stored}");
        }
        KeymapCommand::Name { layer, name } => {
            if let Some(layer) = layer {
                if *layer >= capabilities.num_layers {
                    bail!(
                        "layer {layer} is out of range; Rynk reports {} layer(s)",
                        capabilities.num_layers
                    );
                }
            } else if name.is_some() {
                bail!("renaming a layer needs both a layer and a name");
            }

            if let (Some(layer), Some(name)) = (layer, name) {
                let name = keymap::parse_layer_name(name)?;
                let current = client.get_layer_metadata(*layer).await?;
                if !current.occupied {
                    bail!("layer {layer} is vacant; only an occupied layer can be renamed");
                }
                client
                    .set_layer_metadata(
                        *layer,
                        LayerMetadata {
                            occupied: true,
                            name: heapless::String::try_from(name.as_str())
                                .map_err(|_| anyhow!("layer name does not fit the wire payload"))?,
                        },
                    )
                    .await
                    .with_context(|| format!("Rynk could not rename layer {layer}"))?;
            }

            let layers: Vec<u8> = match layer {
                Some(layer) => vec![*layer],
                None => (0..capabilities.num_layers).collect(),
            };
            let mut slots = Vec::with_capacity(layers.len());
            for layer in layers {
                let metadata = client.get_layer_metadata(layer).await?;
                slots.push(keymap::LayerName {
                    layer,
                    occupied: metadata.occupied,
                    name: metadata.name.as_str().to_owned(),
                });
            }
            println!("{}", keymap::render_layer_names(&slots));
        }
        KeymapCommand::PersistProbe { rounds, writes } => {
            persist_probe(client, *rounds, *writes).await?;
        }
        KeymapCommand::Monitor { seconds } => {
            require_maintenance_mode(client).await?;
            let duration = Duration::from_secs(*seconds);
            let started = tokio::time::Instant::now();
            let mut previous = None;
            println!(
                "monitoring the {}x{} matrix for {seconds}s",
                capabilities.num_rows, capabilities.num_cols
            );
            while started.elapsed() < duration {
                let state = client.get_matrix_state().await?;
                let positions = keymap::pressed_positions(
                    &state.pressed_bitmap,
                    capabilities.num_rows,
                    capabilities.num_cols,
                );
                if previous.as_ref() != Some(&positions) {
                    println!("{}", keymap::render_pressed(&positions));
                    previous = Some(positions);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        KeymapCommand::Find { fragment } => println!("{}", keymap::render_find(fragment)),
    }
    Ok(())
}

pub(crate) async fn read_all_actions(
    client: &Client,
    capabilities: &rynk::rmk_types::protocol::rynk::DeviceCapabilities,
) -> Result<Vec<KeyAction>> {
    keymap::check_grid(
        capabilities.num_rows,
        capabilities.num_cols,
        capabilities.num_layers,
    )?;
    if capabilities.bulk_transfer_supported {
        let bulk = match client.read_all_keymap().await {
            Ok(actions) => keymap::check_action_count(&actions, capabilities).map(|()| actions),
            Err(error) => Err(error.into()),
        };
        match bulk {
            Ok(actions) => return Ok(actions),
            Err(error) => {
                eprintln!("bulk keymap read failed ({error}); falling back to key-by-key")
            }
        }
    }

    let mut actions = Vec::with_capacity(
        usize::from(capabilities.num_layers)
            * usize::from(capabilities.num_rows)
            * usize::from(capabilities.num_cols),
    );
    for layer in 0..capabilities.num_layers {
        for row in 0..capabilities.num_rows {
            for col in 0..capabilities.num_cols {
                actions.push(client.get_key(layer, row, col).await?);
            }
        }
    }
    Ok(actions)
}

fn action_to_via(action: KeyAction, layer: u8, offset: usize, cols: u8) -> Result<u16> {
    let code = crate::rynk_keycode::to_via_keycode(action);
    if code == 0 && !matches!(action, KeyAction::No) {
        let row = offset / usize::from(cols);
        let col = offset % usize::from(cols);
        bail!(
            "Rynk action {action:?} at layer {layer} r{row},c{col} cannot be represented by the CLI's VIA-compatible keycode notation"
        );
    }
    Ok(code)
}

async fn select_device(selector: &Selector) -> Result<Device> {
    match selector.preference {
        Preference::Usb => select_usb(selector.device.as_deref()),
        Preference::Ble => select_ble(selector.device.as_deref())
            .await
            .map(Device::Ble),
        Preference::Auto => {
            if selector
                .device
                .as_deref()
                .is_some_and(crate::transport::is_ble_address)
            {
                return select_ble(selector.device.as_deref())
                    .await
                    .map(Device::Ble);
            }
            if selector.device.is_some() {
                return select_usb(selector.device.as_deref());
            }
            let devices = HidDevice::discover().context("Rynk USB HID discovery failed")?;
            if devices.is_empty() {
                select_ble(None).await.map(Device::Ble)
            } else {
                select_candidate(devices, None, "Rynk USB HID", |_, _| false).map(Device::Hid)
            }
        }
    }
}

fn select_usb(requested: Option<&str>) -> Result<Device> {
    if requested.is_some_and(crate::transport::is_ble_address) {
        bail!("a BLE address cannot be used with --usb");
    }
    if requested.is_some_and(|path| path.starts_with("/dev/tty")) {
        bail!("Rynk USB uses a vendor HID interface; pass a /dev/hidraw path");
    }
    select_hid(requested).map(Device::Hid)
}

fn select_hid(requested: Option<&str>) -> Result<HidDevice> {
    let devices = HidDevice::discover().context("Rynk USB HID discovery failed")?;
    select_candidate(devices, requested, "Rynk USB HID", |device, path| {
        device.path() == std::path::Path::new(path)
    })
}

async fn select_ble(requested: Option<&str>) -> Result<BleDevice> {
    if requested.is_some_and(|value| value.starts_with("/dev/")) {
        bail!("a device path cannot be used with --ble");
    }
    if requested.is_some_and(|value| !crate::transport::is_ble_address(value)) {
        bail!("--device must be a full BLE address (AA:BB:CC:DD:EE:FF)");
    }
    let devices = BleDevice::discover()
        .await
        .context("Rynk BLE discovery failed")?;
    select_candidate(
        devices,
        requested,
        "connected Rynk BLE",
        |device, address| {
            let needle = address.replace(':', "").to_ascii_lowercase();
            format!("{:?}", device.id())
                .chars()
                .filter(|character| character.is_ascii_hexdigit())
                .collect::<String>()
                .to_ascii_lowercase()
                .contains(&needle)
        },
    )
}

/// CRC-32 (IEEE, as zlib computes it), which the keyboard checks an uploaded
/// effect program against.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}
