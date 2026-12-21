mod apply_plan;
mod driver;
pub mod nvapi;
mod runtime_controls;

use super::{CommonControllerInfo, DEFAULT_FAN_INTERVAL_MS, FanControlHandle, GpuController};
use crate::{
    bindings::nvidia::NvPhysicalGpuHandle,
    server::gpu_controller::{
        common::{fan_control::FanCurveExt, resolve_process_name},
        nvidia::nvapi::{
            CLOCK_CLIENT_CLK_VF_POINT_TYPE_PROG, ClockClientClkVfPointInfoV1,
            ClockClientClkVfPointsControlV1, ClockClientClkVfPointsInfoV1,
            ClockClientClkVfPointsStatusV3, NvApiThermChannelInfo, NvGpuClockDomainId,
        },
    },
};
use amdgpu_sysfs::{
    gpu_handle::{PowerLevelId, fan_control::FanInfo, power_profile_mode::PowerProfileModesTable},
    hw_mon::Temperature,
};
use anyhow::{Context, anyhow, bail, ensure};
use driver::{ClockDomainOffset, DriverHandle};
use futures::{FutureExt, future::LocalBoxFuture};
use indexmap::IndexMap;
use lact_schema::{
    ActivePowerStates, CacheInfo, ClocksInfo, ClocksTable, ClockspeedStats, DeviceApiInfo,
    DeviceFlag, DeviceInfo, DeviceStats, DeviceType, DrmInfo, DrmMemoryInfo, FanControlMode,
    FanStats, IntelDrmInfo, LinkInfo, NvidiaClockDomainOffset, NvidiaClockOffset, NvidiaClockRatio,
    NvidiaClocksTable, NvidiaDomainVfCurve, NvidiaDomainVfPoint, NvidiaThermalInfo, NvidiaVfPoint,
    NvidiaVoltageBoost, PowerState, PowerStates, PowerStats, ProcessInfo, ProcessList, ProcessType,
    ProcessUtilizationType, TemperatureEntry, TemperatureKey, VoltageStats, VramStats,
    config::{ClocksConfiguration, FanControlSettings, FanCurve, GpuConfig, NvidiaCurvePoint},
};
use nvapi::NvApi;
use nvml_wrapper::{
    Device, Nvml,
    bitmasks::device::{PowerMizerModes, ThrottleReasons},
    enum_wrappers::device::{Clock, PerformanceState, TemperatureSensor, TemperatureThreshold},
    enums::device::{DeviceArchitecture, GpuLockedClocksSetting, PowerMizerMode, UsedGpuMemory},
    error::NvmlError,
};
use runtime_controls::{PreparedRails, RailDeferral, RailPreparation, RuntimeControls};
use std::{
    cell::{Cell, RefCell},
    cmp,
    collections::{BTreeMap, HashMap, btree_map::Entry},
    fmt::Write,
    ops::RangeInclusive,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::{select, sync::Notify, time::sleep};
use tracing::{debug, error, info, trace, warn};

const SUPPORTED_UTIL_TYPES: &[ProcessUtilizationType] = &[
    ProcessUtilizationType::Graphics,
    ProcessUtilizationType::Memory,
    ProcessUtilizationType::Encode,
    ProcessUtilizationType::Decode,
];

const VOLTAGE_BOOST_RANGE: RangeInclusive<i32> = 0..=100;

/// The driver reports no range for per-domain rail offsets anywhere in the domain
/// info, and reading the control block back only echoes whatever was written, so
/// there is nothing to derive a limit from.
///
/// This is a guard rail, not a safe range: the only envelope anyone has actually
/// tested end to end on Blackwell is +-50mV, and offsets well inside it are enough
/// to make a card fail. It is deliberately not widened past what has been
/// exercised, because an offset that the board does not honour cannot be observed
/// through any readback, and one it honours badly corrupts memory traffic rather
/// than failing cleanly.
const MAX_MSVDD_OFFSET_MV: i32 = 50;

/// Guard rails for the GPC to XBAR ratio, as a percentage. The driver reports no
/// range for it; the factory value is 90% and the alternate relationships the
/// hardware lists span 80% to 200%.
const XBAR_RATIO_RANGE: RangeInclusive<i32> = 50..=200;

/// NVML cannot always report the last lock or offset. These values also
/// tell a later reset which settings this controller is responsible for.
#[derive(Default)]
struct ClockCache {
    offsets: RefCell<HashMap<Clock, HashMap<PerformanceState, i32>>>,
    gpu_locked: Cell<Option<(u32, u32)>>,
    vram_locked: Cell<Option<(u32, u32)>>,
}

impl ClockCache {
    fn resume(&self, clocks: &ClocksConfiguration) -> anyhow::Result<()> {
        fn bounds(min: Option<i32>, max: Option<i32>) -> anyhow::Result<Option<(u32, u32)>> {
            match (min, max) {
                (None, None) => Ok(None),
                (Some(min), Some(max)) if min <= max => {
                    Ok(Some((min.try_into()?, max.try_into()?)))
                }
                _ => bail!("Invalid locked clock range in restart state"),
            }
        }

        let gpu = bounds(clocks.min_core_clock, clocks.max_core_clock)?;
        let vram = bounds(clocks.min_memory_clock, clocks.max_memory_clock)?;
        let mut offsets = HashMap::new();
        for (clock, values) in [
            (Clock::Graphics, &clocks.gpu_clock_offsets),
            (Clock::Memory, &clocks.mem_clock_offsets),
        ] {
            for (&index, &value) in values {
                let pstate = PerformanceState::try_from(index)
                    .map_err(|_| anyhow!("Invalid pstate {index} in restart state"))?;
                offsets
                    .entry(clock)
                    .or_insert_with(HashMap::new)
                    .insert(pstate, value);
            }
        }
        self.gpu_locked.set(gpu);
        self.vram_locked.set(vram);
        self.offsets.replace(offsets);
        Ok(())
    }
}

pub struct NvidiaGpuController {
    nvml: Rc<Nvml>,
    common: CommonControllerInfo,
    /// Whether the last lookup failed, so that a GPU that left the bus is
    /// logged once rather than on every poll.
    device_lost: Cell<bool>,
    fan_control_handle: RefCell<Option<FanControlHandle>>,
    /// The target temperature before the first one set here, read at startup
    /// or, when unreadable then, just before that first change.
    initial_target_temp: Cell<Option<u32>>,

    nvapi: Option<(Rc<NvApi>, NvPhysicalGpuHandle)>,
    driver_handle: Option<DriverHandle>,
    nvapi_thermals_info: Option<NvApiThermChannelInfo>,

    last_util_timestamp: Cell<Option<u64>>,
    clock_cache: ClockCache,
    // Reset intent for uncertain SETs is separate from successfully applied values.
    attempted_clock_offsets: RefCell<HashMap<Clock, Vec<PerformanceState>>>,
    gpu_locked_clocks_attempted: Cell<bool>,
    vram_locked_clocks_attempted: Cell<bool>,
    // Check if reset is needed to avoid unnecessarily going to nvapi
    vf_curve_written: Cell<bool>,
    voltage_boost_written: Cell<bool>,
    clock_domain_offsets_written: Cell<bool>,
    xbar_ratio_written: Cell<bool>,
    runtime_controls: Option<RuntimeControls>,
    restart_uuid: Option<String>,
    missing_recovery_helper: Cell<bool>,
    applied_state: RefCell<apply_plan::AppliedState>,
    deferred_rails: RefCell<Option<RailDeferral>>,
    frequency_recovery_needed: Cell<bool>,
    frequency_recovery_discovery_needed: Cell<bool>,
}

impl NvidiaGpuController {
    pub fn new(
        common: CommonControllerInfo,
        nvml: Rc<Nvml>,
        nvapi: Option<Rc<NvApi>>,
        runtime_helper: Option<crate::config::NvidiaRuntimeHelperConfig>,
        preserve_on_restart: bool,
    ) -> anyhow::Result<Self> {
        let device = nvml
            .device_by_pci_bus_id(common.pci_slot_name.as_str())
            .with_context(|| {
                format!(
                    "Could not get PCI device '{}' from NVML",
                    common.pci_slot_name
                )
            })?;

        let (nvapi_handle, nvapi_thermals_info) = match nvapi.as_ref() {
            Some(nvapi) => {
                let bus_id = common.get_slot_info()?.bus;
                let gpu_handle = nvapi
                    .find_matching_gpu(u32::from(bus_id))
                    .inspect_err(|err| error!("Could not get NvAPI GPU handle: {err}"))
                    .ok()
                    .flatten();

                let thermals_info = gpu_handle.and_then(|handle| unsafe {
                    nvapi
                        .therm_channel_get_info(handle)
                        .inspect(|info| {
                            debug!(
                                "NvAPI therm channel mask {:x}, hotspot channel {:?}, vram channel {:?}",
                                info.mask(),
                                info.hotspot_channel(),
                                info.vram_channel()
                            );
                        })
                        .inspect_err(|err| {
                            error!("could not get NvAPI therm channel info: {err:#}");
                        })
                        .ok()
                });

                (gpu_handle, thermals_info)
            }
            None => (None, None),
        };
        debug!("initialized NvAPI device handle {nvapi_handle:?}");

        let minor_number = device.minor_number()?;

        let driver_handle = match DriverHandle::open(minor_number, &common.get_slot_info()?) {
            Ok(handle) => {
                debug!("opened Nvidia driver handle");
                Some(handle)
            }
            Err(err) => {
                error!("could not get Nvidia driver handle: {err:#}");
                None
            }
        };

        let target_temp = device
            .temperature_threshold(TemperatureThreshold::AcousticCurr)
            .ok();

        let uuid = (runtime_helper.is_some() || preserve_on_restart)
            .then(|| device.uuid().ok())
            .flatten()
            .filter(|uuid| !uuid.is_empty());
        let runtime_controls = runtime_helper.map(|config| {
            RuntimeControls::new(
                config,
                lact_schema::NvidiaRuntimeDevice {
                    uuid: uuid.clone().unwrap_or_default(),
                    bdf: common.pci_slot_name.clone(),
                },
            )
        });

        Ok(Self {
            nvml,
            nvapi: nvapi.zip(nvapi_handle),
            common,
            device_lost: Cell::new(false),
            driver_handle,
            nvapi_thermals_info,
            initial_target_temp: Cell::new(target_temp),
            last_util_timestamp: Cell::new(None),
            fan_control_handle: RefCell::new(None),
            clock_cache: ClockCache::default(),
            attempted_clock_offsets: RefCell::new(HashMap::new()),
            gpu_locked_clocks_attempted: Cell::new(false),
            vram_locked_clocks_attempted: Cell::new(false),
            vf_curve_written: Cell::new(false),
            voltage_boost_written: Cell::new(false),
            clock_domain_offsets_written: Cell::new(false),
            xbar_ratio_written: Cell::new(false),
            runtime_controls,
            restart_uuid: uuid,
            missing_recovery_helper: Cell::new(false),
            applied_state: RefCell::new(apply_plan::AppliedState::default()),
            deferred_rails: RefCell::new(None),
            frequency_recovery_needed: Cell::new(false),
            frequency_recovery_discovery_needed: Cell::new(false),
        })
    }

    /// Fails once the GPU has left the bus or is otherwise inaccessible, so
    /// that only this GPU's operations fail instead of the whole daemon.
    fn device(&self) -> anyhow::Result<Device<'_>> {
        let result = lookup_device(&self.nvml, &self.common.pci_slot_name);
        if lookup_state_changed(&self.device_lost, result.is_ok()) {
            if let Err(err) = &result {
                error!("{err:#}");
            } else {
                info!(
                    "NVIDIA GPU {} is accessible again",
                    self.common.pci_slot_name
                );
            }
        }
        result
    }

    fn get_nvidia_thermal_info(&self) -> NvidiaThermalInfo {
        NvidiaThermalInfo {
            target_temp: self.get_target_temp(),
            target_temp_default: self.initial_target_temp.get(),
        }
    }

    fn get_target_temp(&self) -> Option<FanInfo> {
        let device = self.device().ok()?;
        let current = device
            .temperature_threshold(TemperatureThreshold::AcousticCurr)
            .ok()?;
        let min = device
            .temperature_threshold(TemperatureThreshold::AcousticMin)
            .ok()?;
        let max = device
            .temperature_threshold(TemperatureThreshold::AcousticMax)
            .ok()?;

        Some(FanInfo {
            current,
            allowed_range: Some((min, max)),
        })
    }

    async fn start_curve_fan_control_task(
        &self,
        curve: FanCurve,
        settings: FanControlSettings,
    ) -> anyhow::Result<()> {
        // Stop existing task to re-apply new curve
        self.stop_fan_control().await?;

        let device = self.device()?;
        let sensor = FanSensor::new(
            settings
                .temperature_key
                .as_ref()
                .unwrap_or(&TemperatureKey::Edge),
            self.nvapi.as_ref(),
            self.nvapi_thermals_info.as_ref(),
            || Ok(device.architecture()?),
        )?;
        sensor
            .read(&device)
            .context("Could not read fan curve temperature")?;

        let fan_count = device.num_fans().context("Could not read fan count")?;
        if fan_count == 0 {
            return Err(anyhow!("Device has no fans"));
        }

        let mut notify_guard = self
            .fan_control_handle
            .try_borrow_mut()
            .map_err(|err| anyhow!("Lock error: {err}"))?;

        let notify = Rc::new(Notify::new());
        let task_notify = notify.clone();

        let interval_ms = settings.interval_ms.unwrap_or(DEFAULT_FAN_INTERVAL_MS);
        let nvml = self.nvml.clone();
        let pci_slot_id = self.common.pci_slot_name.clone();
        debug!("spawning new fan control task");

        let handle = tokio::task::spawn_local(async move {
            match lookup_device(&nvml, &pci_slot_id) {
                Ok(mut device) => {
                    run_fan_curve(
                        &mut device,
                        fan_count,
                        &curve,
                        &settings,
                        &task_notify,
                        &sensor,
                    )
                    .await;
                }
                Err(err) => error!("fan control was not started: {err:#}"),
            }
            debug!("exited fan control task");
        });

        *notify_guard = Some((notify, handle));

        debug!("started fan control with interval {interval_ms}ms");

        Ok(())
    }

    async fn stop_fan_control(&self) -> anyhow::Result<()> {
        let mut fail_on_error = false;

        let maybe_notify = self
            .fan_control_handle
            .try_borrow_mut()
            .map_err(|err| anyhow!("Lock error: {err}"))?
            .take();
        if let Some(task) = maybe_notify {
            stop_fan_task(task).await;
            fail_on_error = true;
        }

        let mut device = self.device()?;
        let fan_count = device.num_fans().context("Could not get fan count")?;
        for i in 0..fan_count {
            if let Err(err) = device
                .set_default_fan_speed(i)
                .context("Could not reset fan control to default")
            {
                if fail_on_error {
                    return Err(err);
                }
                error!("{err:#?}");
            }
        }

        Ok(())
    }

    /// Whether the curve fan control loop ended without being stopped, for
    /// example after handing the fans back to the driver.
    fn fan_curve_stopped_itself(&self) -> bool {
        fan_task_finished(&self.fan_control_handle)
    }

    /// Stops the fan loop and hands every fan back to the driver without touching
    /// clocks or rails, for cleanups that cannot run their full reset.
    async fn release_fan_control_to_driver(&self) -> anyhow::Result<()> {
        // The same fan settings must be written again by the next Apply.
        self.applied_state
            .borrow_mut()
            .invalidate(apply_plan::Group::Fans);
        let mut errors = Vec::new();
        let task = self.fan_control_handle.take();
        if let Some((notify, handle)) = task {
            notify.notify_one();
            if let Err(err) = handle.await {
                errors.push(format!("fan control task failed: {err}"));
            }
        }
        // The GPU may be gone during a reload, so look it up without panicking.
        match self
            .nvml
            .device_by_pci_bus_id(self.common.pci_slot_name.as_str())
        {
            Ok(mut device) => match device.num_fans() {
                Ok(count) => {
                    for fan in 0..count {
                        if let Err(err) = device.set_default_fan_speed(fan) {
                            errors.push(format!("fan {fan}: {err}"));
                        }
                    }
                }
                Err(err) => errors.push(format!("could not get fan count: {err}")),
            },
            Err(err) => errors.push(format!("could not access the GPU: {err}")),
        }
        if errors.is_empty() {
            Ok(())
        } else {
            bail!(
                "Could not return fan control to the driver: {}",
                errors.join("; ")
            )
        }
    }

    fn try_get_power_states(&self) -> anyhow::Result<PowerStates> {
        let device = self.device()?;

        let supported_states = device
            .supported_performance_states()
            .context("Could not get supported pstates")?;

        let mut power_states = PowerStates::default();

        for pstate in supported_states {
            let (gpu_min, gpu_max) = device
                .min_max_clock_of_pstate(Clock::Graphics, pstate)
                .context("Could not read GPU pstates")?;

            power_states.core.push(PowerState {
                enabled: true,
                min_value: Some(u64::from(gpu_min)),
                value: u64::from(gpu_max),
                id: Some(PowerLevelId::Index(
                    pstate
                        .as_c()
                        .try_into()
                        .expect("Power state always fits in u8"),
                )),
            });

            let (mem_min, mem_max) = device
                .min_max_clock_of_pstate(Clock::Memory, pstate)
                .context("Could not read memory pstates")?;

            power_states.vram.push(PowerState {
                enabled: true,
                min_value: Some(u64::from(mem_min)),
                value: u64::from(mem_max),
                id: Some(PowerLevelId::Index(
                    pstate
                        .as_c()
                        .try_into()
                        .expect("Power state always fits in u8"),
                )),
            });
        }

        Ok(power_states)
    }

    fn get_vf_curve(&self) -> anyhow::Result<Vec<NvidiaVfPoint>> {
        let (nvapi, handle) = self.nvapi.as_ref().context("NvAPI not available")?;

        let info;
        let status;
        let control;

        unsafe {
            info = nvapi.clock_client_clk_vf_points_get_info(*handle)?;
            status = nvapi.clock_client_clk_vf_points_get_status(*handle, info.vf_points_mask)?;
            control = nvapi.clock_client_clk_vf_points_get_control(*handle, info.vf_points_mask)?;
        }

        Ok(build_vf_curve(&info, &status, &control))
    }

    fn apply_vf_curve(&self, curve: &IndexMap<u8, NvidiaCurvePoint>) -> anyhow::Result<()> {
        let (nvapi, handle) = self.nvapi.as_ref().context("NvAPI not available")?;

        debug!("applying curve with {} points", curve.len());

        let offset_info = self
            .device()?
            .clock_offset(Clock::Graphics, PerformanceState::Zero)
            .context("Could not get offset info")?;

        let info;
        let status;
        let control;

        unsafe {
            info = nvapi.clock_client_clk_vf_points_get_info(*handle)?;
            status = nvapi.clock_client_clk_vf_points_get_status(*handle, info.vf_points_mask)?;
            control = nvapi.clock_client_clk_vf_points_get_control(*handle, info.vf_points_mask)?;
        }

        let control = build_curve_control(
            curve,
            &info,
            &status,
            control,
            (
                offset_info.min_clock_offset_mhz,
                offset_info.max_clock_offset_mhz,
            ),
        )?;

        self.vf_curve_written.set(true);
        unsafe {
            nvapi.clock_client_clk_vf_points_set_control(*handle, control)?;
        }

        Ok(())
    }

    fn reset_vf_curve(&self) -> anyhow::Result<()> {
        let (nvapi, handle) = self.nvapi.as_ref().context("NvAPI not available")?;

        let info = unsafe { nvapi.clock_client_clk_vf_points_get_info(*handle)? };
        let mut curve_control =
            unsafe { nvapi.clock_client_clk_vf_points_get_control(*handle, info.vf_points_mask)? };

        for i in 0..point_count_from_mask(info.vf_points_mask) {
            let point_info = info.vf_points[i];
            if vf_curve_point_is_editable(point_info) {
                curve_control.vf_points[i].data.prog.freq_offset_khz = 0;
            }
        }

        unsafe {
            nvapi.clock_client_clk_vf_points_set_control(*handle, curve_control)?;
        }

        Ok(())
    }

    fn get_voltage_boost(&self) -> anyhow::Result<NvidiaVoltageBoost> {
        let (nvapi, handle) = self.nvapi.as_ref().context("NvAPI not available")?;

        let current = unsafe { nvapi.client_volt_rails_get_control(*handle)? };

        Ok(NvidiaVoltageBoost {
            default: 0,
            current: current.into(),
            min: *VOLTAGE_BOOST_RANGE.start(),
            max: *VOLTAGE_BOOST_RANGE.end(),
        })
    }

    fn apply_voltage_boost(&self, percent: i32) -> anyhow::Result<()> {
        let (nvapi, handle) = self.nvapi.as_ref().context("NvAPI not available")?;

        if !VOLTAGE_BOOST_RANGE.contains(&percent) {
            bail!("Configured voltage boost {percent}% is outside of the allowed range");
        }
        let percent = u8::try_from(percent).expect("Validated value fits into u8");

        debug!("applying voltage boost {percent}%");

        self.voltage_boost_written.set(true);
        unsafe {
            nvapi.client_volt_rails_set_control(*handle, percent)?;
        }

        let applied = unsafe { nvapi.client_volt_rails_get_control(*handle) }
            .context("Could not verify voltage boost")?;
        ensure!(
            applied == percent,
            "Voltage boost was not applied: requested {percent}%, driver reports {applied}%"
        );

        Ok(())
    }

    fn reset_voltage_boost(&self) -> anyhow::Result<()> {
        let (nvapi, handle) = self.nvapi.as_ref().context("NvAPI not available")?;

        unsafe {
            nvapi.client_volt_rails_set_control(*handle, 0)?;
        }
        self.voltage_boost_written.set(false);

        Ok(())
    }

    /// Reports the offsets of clock domains that NVML does not expose, such as XBAR.
    fn get_clock_domain_offsets(&self) -> Vec<NvidiaClockDomainOffset> {
        let Some(handle) = &self.driver_handle else {
            return Vec::new();
        };

        let domains = match handle.get_clock_domains() {
            Ok(domains) => domains,
            Err(err) => {
                debug!("could not read clock domain offsets: {err:#}");
                return Vec::new();
            }
        };

        domains
            .into_iter()
            .filter_map(|state| {
                let domain = NvGpuClockDomainId::from_id(state.domain)?;

                Some(NvidiaClockDomainOffset {
                    domain: state.domain,
                    name: domain.to_string(),
                    freq: NvidiaClockOffset {
                        default: 0,
                        current: state.freq_offset_khz / 1000,
                        min: state.min_offset_mhz,
                        max: state.max_offset_mhz,
                    },
                    voltage: Some(NvidiaClockOffset {
                        default: 0,
                        current: state.msvdd_offset_uv / 1000,
                        min: -MAX_MSVDD_OFFSET_MV,
                        max: MAX_MSVDD_OFFSET_MV,
                    }),
                })
            })
            .collect()
    }

    /// The V/F curve of every clock domain that keeps one, for display only.
    fn get_domain_vf_curves(&self) -> Vec<NvidiaDomainVfCurve> {
        let Some(handle) = &self.driver_handle else {
            return Vec::new();
        };

        let curves = match handle.get_domain_vf_curves() {
            Ok(curves) => curves,
            Err(err) => {
                debug!("could not read domain V/F curves: {err:#}");
                return Vec::new();
            }
        };

        curves
            .into_iter()
            .filter_map(|(domain, points)| {
                // GPC already has its own editor, and unnamed domains are ones we
                // deliberately do not surface.
                let name = NvGpuClockDomainId::from_id(domain)?.to_string();
                Some(NvidiaDomainVfCurve {
                    domain,
                    name,
                    // These are the domains whose offsets go to the MSVDD slot, so
                    // their curves are of that rail rather than the one GPC uses.
                    rail: "MSVDD".to_owned(),
                    points: points
                        .into_iter()
                        .map(|point| NvidiaDomainVfPoint {
                            voltage: point.voltage_mv,
                            freq: point.freq_mhz,
                        })
                        .collect(),
                })
            })
            .collect()
    }

    fn apply_clock_domain_offsets(
        &self,
        freq_offsets: &IndexMap<u32, i32>,
        voltage_offsets: &IndexMap<u32, i32>,
    ) -> anyhow::Result<()> {
        if freq_offsets.is_empty() && voltage_offsets.is_empty() {
            return Ok(());
        }

        let handle = self
            .driver_handle
            .as_ref()
            .context("Nvidia driver interface not available")?;

        let domains = freq_offsets.keys().chain(voltage_offsets.keys());

        let mut offsets = Vec::new();
        for domain in domains {
            if offsets
                .iter()
                .any(|offset: &ClockDomainOffset| offset.domain == *domain)
            {
                continue;
            }

            ensure!(
                NvGpuClockDomainId::from_id(*domain).is_some(),
                "Clock domain {domain} is not adjustable"
            );

            let voltage_offset_mv = voltage_offsets.get(domain).copied().unwrap_or(0);
            ensure!(
                (-MAX_MSVDD_OFFSET_MV..=MAX_MSVDD_OFFSET_MV).contains(&voltage_offset_mv),
                "MSVDD offset {voltage_offset_mv}mV of domain {domain} is out of range"
            );

            offsets.push(ClockDomainOffset {
                domain: *domain,
                freq_offset_khz: freq_offsets
                    .get(domain)
                    .copied()
                    .unwrap_or(0)
                    .checked_mul(1000)
                    .context("Clock domain offset overflows kHz")?,
                msvdd_offset_uv: voltage_offset_mv * 1000,
            });
        }

        if offsets.is_empty() {
            return Ok(());
        }

        debug!("applying clock domain offsets: {offsets:?}");
        self.clock_domain_offsets_written.set(true);
        handle.set_clock_domain_offsets(&offsets)?;

        Ok(())
    }

    fn reset_clock_domain_offsets(&self) -> anyhow::Result<()> {
        let handle = self
            .driver_handle
            .as_ref()
            .context("Nvidia driver interface not available")?;

        let offsets = handle
            .get_clock_domains()?
            .into_iter()
            .filter(|state| {
                NvGpuClockDomainId::from_id(state.domain).is_some()
                    && (state.freq_offset_khz != 0 || state.msvdd_offset_uv != 0)
            })
            .map(|state| ClockDomainOffset {
                domain: state.domain,
                freq_offset_khz: 0,
                msvdd_offset_uv: 0,
            })
            .collect::<Vec<_>>();

        handle.set_clock_domain_offsets(&offsets)?;
        self.clock_domain_offsets_written.set(false);

        Ok(())
    }

    /// The GPC to XBAR clock propagation ratio, if this GPU exposes one.
    fn get_xbar_ratio(&self) -> Option<NvidiaClockRatio> {
        let ratio = self
            .driver_handle
            .as_ref()?
            .get_clock_propagation_ratio()
            .inspect_err(|err| debug!("could not read clock propagation ratio: {err:#}"))
            .ok()??;

        #[allow(clippy::cast_possible_truncation)]
        Some(NvidiaClockRatio {
            current: (ratio.current * 100.0).round() as i32,
            default: (ratio.default * 100.0).round() as i32,
            min: *XBAR_RATIO_RANGE.start(),
            max: *XBAR_RATIO_RANGE.end(),
        })
    }

    fn apply_xbar_ratio(&self, percent: i32) -> anyhow::Result<()> {
        ensure!(
            XBAR_RATIO_RANGE.contains(&percent),
            "XBAR ratio {percent}% is outside of the allowed range"
        );

        let handle = self
            .driver_handle
            .as_ref()
            .context("Nvidia driver interface not available")?;

        // A card can stop offering the ratio while a profile still carries one,
        // and the row is hidden when it does. Failing here would then block every
        // other setting in the profile with no way to clear the stale value short
        // of editing the configuration by hand.
        if handle.get_clock_propagation_ratio()?.is_none() {
            warn!("GPU has no adjustable GPC to XBAR ratio, ignoring the configured {percent}%");
            return Ok(());
        }

        debug!("applying GPC to XBAR ratio {percent}%");
        self.xbar_ratio_written.set(true);
        handle.set_clock_propagation_ratio(f64::from(percent) / 100.0)?;

        Ok(())
    }

    fn reset_xbar_ratio(&self) -> anyhow::Result<()> {
        let handle = self
            .driver_handle
            .as_ref()
            .context("Nvidia driver interface not available")?;

        // The factory ratio survives writes, so stock is always recoverable.
        let ratio = handle
            .get_clock_propagation_ratio()?
            .context("GPU has no clock propagation ratio")?;
        handle.set_clock_propagation_ratio(ratio.default)?;
        self.xbar_ratio_written.set(false);

        Ok(())
    }
}

/// Resolve a channel once. The default sensor needs only the NVML device.
enum FanSensor {
    Edge,
    Channel {
        api: Rc<NvApi>,
        handle: NvPhysicalGpuHandle,
        mask: i32,
        channel: usize,
    },
    BlackwellHotspot {
        api: Rc<NvApi>,
        handle: NvPhysicalGpuHandle,
    },
}

impl FanSensor {
    fn new(
        key: &TemperatureKey,
        nvapi: Option<&(Rc<NvApi>, NvPhysicalGpuHandle)>,
        info: Option<&NvApiThermChannelInfo>,
        architecture: impl FnOnce() -> anyhow::Result<DeviceArchitecture>,
    ) -> anyhow::Result<Self> {
        match key {
            TemperatureKey::Edge => return Ok(Self::Edge),
            TemperatureKey::Other(name) => bail!("Unsupported fan sensor '{name}'"),
            TemperatureKey::Junction | TemperatureKey::Mem => {}
        }

        let (api, handle) = nvapi.context("This fan sensor requires NvAPI")?;
        let info = info.context("No NvAPI thermal channels available")?;
        let channel = if *key == TemperatureKey::Junction {
            if architecture()?.as_c() >= DeviceArchitecture::Blackwell.as_c() {
                return Ok(Self::BlackwellHotspot {
                    api: api.clone(),
                    handle: *handle,
                });
            }
            info.hotspot_channel().context("No hotspot sensor")?
        } else {
            info.vram_channel().context("No memory sensor")?
        };
        Ok(Self::Channel {
            api: api.clone(),
            handle: *handle,
            mask: info.mask(),
            channel,
        })
    }

    fn read(&self, device: &impl FanDevice) -> anyhow::Result<i32> {
        match self {
            Self::Edge => Ok(device.gpu_temperature()?.try_into()?),
            Self::Channel {
                api,
                handle,
                mask,
                channel,
            } => {
                let thermals = unsafe { api.therm_channel_get_status(*handle, *mask)? };
                thermals
                    .get_value(*channel)
                    .context("Missing fan sensor reading")
            }
            Self::BlackwellHotspot { api, handle } => {
                let value = unsafe { api.read_blackwell_hotspot(*handle)? };
                ensure!((1..255).contains(&value), "Invalid hotspot temperature");
                Ok(value.try_into()?)
            }
        }
    }
}

fn vf_curve_point_is_editable(point: ClockClientClkVfPointInfoV1) -> bool {
    point.b_voltage_based == 1 && point.type_ == CLOCK_CLIENT_CLK_VF_POINT_TYPE_PROG
}

/// The base curve for a point. Changes with GPU state(load,temps, e.tc), so it may only be used for display and validation
fn vf_curve_point_base_freq_khz(
    status: &ClockClientClkVfPointsStatusV3,
    control: &ClockClientClkVfPointsControlV1,
    i: usize,
) -> i32 {
    if status.b_vf_tuple_base_supported == 0 {
        // Cards without the base tuple (Turing) only expose the resulting curve
        status.vf_points[i].freq_khz.cast_signed()
            - unsafe { control.vf_points[i].data.prog.freq_offset_khz }
    } else {
        status.vf_points[i].vf_tuple_base.freq_khz.cast_signed()
    }
}

fn build_vf_curve(
    info: &ClockClientClkVfPointsInfoV1,
    status: &ClockClientClkVfPointsStatusV3,
    control: &ClockClientClkVfPointsControlV1,
) -> Vec<NvidiaVfPoint> {
    let point_count = point_count_from_mask(info.vf_points_mask);
    let mut curve = Vec::with_capacity(point_count);

    for i in 0..point_count {
        // Only report configurable and voltage-based points
        if !vf_curve_point_is_editable(info.vf_points[i]) {
            continue;
        }

        let point = status.vf_points[i];
        let offset_khz = unsafe { control.vf_points[i].data.prog.freq_offset_khz };

        let base_freq_khz = vf_curve_point_base_freq_khz(status, control, i);
        let base_voltage_uv = if status.b_vf_tuple_base_supported == 0 {
            point.voltage_uv
        } else {
            point.vf_tuple_base.voltage_uv
        };

        curve.push(NvidiaVfPoint {
            index: u8::try_from(i).expect("max 255 points"),
            freq: point.freq_khz / 1000,
            voltage: point.voltage_uv / 1000,
            base_freq: base_freq_khz.max(0).cast_unsigned() / 1000,
            base_voltage: base_voltage_uv / 1000,
            freq_offset: offset_khz / 1000,
        });
    }

    curve
}

fn build_curve_control(
    curve: &IndexMap<u8, NvidiaCurvePoint>,
    info: &ClockClientClkVfPointsInfoV1,
    status: &ClockClientClkVfPointsStatusV3,
    mut control: ClockClientClkVfPointsControlV1,
    (min_offset_mhz, max_offset_mhz): (i32, i32),
) -> anyhow::Result<ClockClientClkVfPointsControlV1> {
    let point_count = point_count_from_mask(info.vf_points_mask);

    for (index, configured_point) in curve {
        let i = usize::from(*index);

        if i >= point_count || !vf_curve_point_is_editable(info.vf_points[i]) {
            bail!("Point {i} is not configurable on this device");
        }

        if let Some(configured_mv) = configured_point.voltage {
            let current_mv = status.vf_points[i].voltage_uv / 1000;
            ensure!(
                configured_mv == current_mv,
                "Voltage is immutable - point {i} is at {current_mv}mV but was configured as {configured_mv}mV"
            );
        }

        let offset_mhz = configured_point.clockspeed_offset;
        let base_freq_mhz = vf_curve_point_base_freq_khz(status, &control, i) / 1000;

        let point_min_offset_mhz = cmp::min(min_offset_mhz, -base_freq_mhz);
        ensure!(
            (point_min_offset_mhz..=max_offset_mhz).contains(&offset_mhz),
            "Configured offset {offset_mhz}MHz for point {i} is outside of the allowed range {point_min_offset_mhz}..={max_offset_mhz}"
        );
        let offset_mhz = offset_mhz.max(1 - base_freq_mhz);

        trace!("writing offset {offset_mhz}MHz to point {i}");

        control.vf_points[i].data.prog.freq_offset_khz = offset_mhz * 1000;
    }

    Ok(control)
}

fn point_count_from_mask(mask: [u32; 8]) -> usize {
    let count: usize = mask.iter().map(|i| i.count_ones() as usize).sum();
    assert!(u8::try_from(count).is_ok());
    count
}

fn average_fan_value<E>(
    num_fans: u32,
    mut get_value: impl FnMut(u32) -> Result<u32, E>,
) -> Option<u32> {
    let mut sum: u32 = 0;
    let mut count: u32 = 0;

    for idx in 0..num_fans {
        if let Ok(value) = get_value(idx) {
            sum = sum.saturating_add(value);
            count += 1;
        }
    }

    (count > 0).then(|| sum / count)
}

/// Consecutive unreadable temperatures after which a fan curve hands its fans
/// back to the driver rather than hold a speed it can no longer adjust.
const FAN_CURVE_MAX_READ_FAILURES: u32 = 3;

/// The temperature and fans a curve fan control loop works with.
trait FanDevice {
    fn gpu_temperature(&self) -> Result<u32, NvmlError>;
    fn set_fan_percent(&mut self, fan: u32, percent: u32) -> Result<(), NvmlError>;
    fn release_fan(&mut self, fan: u32) -> Result<(), NvmlError>;
}

impl FanDevice for Device<'_> {
    fn gpu_temperature(&self) -> Result<u32, NvmlError> {
        self.temperature(TemperatureSensor::Gpu)
    }

    fn set_fan_percent(&mut self, fan: u32, percent: u32) -> Result<(), NvmlError> {
        self.set_fan_speed(fan, percent)
    }

    fn release_fan(&mut self, fan: u32) -> Result<(), NvmlError> {
        self.set_default_fan_speed(fan)
    }
}

/// Drives the fans along `curve` until `stop` is notified. Temperature reads
/// that keep failing hand the fans back to the driver and end the loop.
async fn run_fan_curve(
    device: &mut impl FanDevice,
    fan_count: u32,
    curve: &FanCurve,
    settings: &FanControlSettings,
    stop: &Notify,
    sensor: &FanSensor,
) {
    let mut last_pwm = (None, Instant::now());
    let mut last_temp = 0;

    let interval = Duration::from_millis(settings.interval_ms.unwrap_or(DEFAULT_FAN_INTERVAL_MS));
    let spindown_delay = Duration::from_millis(settings.spindown_delay_ms.unwrap_or(0));
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let change_threshold = settings.change_threshold.unwrap_or(0) as i32;
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let auto_threshold = settings.auto_threshold.unwrap_or(0) as i32;

    let mut manual_mode = true;
    let mut read_failures = 0;

    loop {
        select! {
            () = sleep(interval) => (),
            () = stop.notified() => break,
        }

        let current_temp = match sensor.read(device) {
            Ok(temp) => {
                read_failures = 0;
                temp
            }
            Err(err) => {
                read_failures += 1;
                if read_failures < FAN_CURVE_MAX_READ_FAILURES {
                    warn!("could not read temperature: {err}, keeping the current fan speed");
                    continue;
                }
                error!(
                    "could not read temperature {read_failures} times in a row: {err}, returning the fans to the driver"
                );
                for fan in 0..fan_count {
                    if let Err(err) = device.release_fan(fan) {
                        error!("could not return fan {fan} to the driver: {err}");
                    }
                }
                break;
            }
        };

        if (last_temp - current_temp).abs() < change_threshold {
            trace!(
                "temperature changed from {last_temp}°C to {current_temp}°C, which is less than the {change_threshold}°C threshold, skipping speed adjustment"
            );
            continue;
        }

        if current_temp < auto_threshold {
            if manual_mode {
                trace!("temperature below auto threshold, setting fan policy to auto");
                for fan in 0..fan_count {
                    if let Err(err) = device.release_fan(fan) {
                        error!("could not set fan speed to auto: {err}, disabling fan control");
                        break;
                    }
                }

                manual_mode = false;
            } else {
                trace!("temperature below auto threshold, skipping control");
            }
            continue;
        }

        let target_pwm = curve.pwm_at_temp(Temperature {
            #[allow(clippy::cast_precision_loss)]
            current: Some(current_temp as f32),
            crit: None,
            crit_hyst: None,
        });
        let now = Instant::now();

        if let (Some(previous_pwm), previous_timestamp) = last_pwm {
            let diff = now - previous_timestamp;
            if target_pwm < previous_pwm && diff < spindown_delay {
                trace!(
                    "delaying fan spindown ({}ms left)",
                    spindown_delay.checked_sub(diff).unwrap().as_millis()
                );
                continue;
            }
        }

        last_pwm = (Some(target_pwm), now);
        last_temp = current_temp;

        trace!("fan control tick: setting pwm to {target_pwm}");

        for fan in 0..fan_count {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            if let Err(err) = device.set_fan_percent(fan, (f64::from(target_pwm) / 2.55) as u32) {
                error!("could not set fan speed: {err}, disabling fan control");
                break;
            }
        }
        manual_mode = true;
    }
}

/// The fan control settings part of a GPU's stats, without any readings.
fn configured_fan_stats(gpu_config: Option<&GpuConfig>) -> FanStats {
    let fan_settings = gpu_config.and_then(|config| config.fan_control_settings.as_ref());
    FanStats {
        control_enabled: gpu_config.is_some_and(|config| config.fan_control_enabled),
        control_mode: fan_settings.map(|settings| settings.mode),
        static_speed: fan_settings.and_then(|settings| settings.static_speed),
        curve: fan_settings
            .and_then(|settings| settings.curve.as_ref().map(|curve| curve.0.clone())),
        temperature_key: fan_settings.and_then(|settings| settings.temperature_key.clone()),
        spindown_delay_ms: fan_settings.and_then(|settings| settings.spindown_delay_ms),
        change_threshold: fan_settings.and_then(|settings| settings.change_threshold),
        auto_threshold: fan_settings.and_then(|settings| settings.auto_threshold),
        ..Default::default()
    }
}

/// Records whether the last lookup found the GPU, returning whether that
/// changed, so a lost GPU is logged once rather than on every poll.
fn lookup_state_changed(lost: &Cell<bool>, found: bool) -> bool {
    lost.replace(!found) == found
}

/// Stops a curve fan control task. Its own failure is only logged: the caller
/// hands the fans back either way, and failing here would fail every later
/// Apply on this GPU.
async fn stop_fan_task((notify, handle): FanControlHandle) {
    notify.notify_one();
    if let Err(err) = handle.await {
        error!("fan control task failed: {err}");
    }
}

/// Whether the curve fan control task ended on its own. The stopping paths
/// take the task out first, so a finished task left in place stopped itself.
fn fan_task_finished(task: &RefCell<Option<FanControlHandle>>) -> bool {
    task.try_borrow().is_ok_and(|task| {
        task.as_ref()
            .is_some_and(|(_, handle)| handle.is_finished())
    })
}

/// NVML reports a GPU that left the bus, for example after Xid 79, as lost or
/// not found.
fn lookup_device<'n>(nvml: &'n Nvml, pci_slot: &str) -> anyhow::Result<Device<'n>> {
    nvml.device_by_pci_bus_id(pci_slot)
        .with_context(|| format!("NVIDIA GPU {pci_slot} is not accessible through NVML"))
}

fn apply_power_mizer_mode(
    device: &mut Device<'_>,
    configured_mode: Option<PowerMizerMode>,
) -> anyhow::Result<()> {
    let mode_info = match device.power_mizer_mode() {
        Ok(info) => info,
        Err(err) if configured_mode.is_none() && nvml_unsupported(&err) => return Ok(()),
        Err(err) => return Err(err).context("Could not get PowerMizer mode"),
    };
    let mode = configured_mode.unwrap_or(PowerMizerMode::Auto);
    let supported = supported_power_mizer_modes(mode_info.supported);

    if !supported.contains(&mode) {
        bail!("PowerMizer mode {mode:?} is not supported by this GPU");
    }

    if mode_info.current == mode {
        return Ok(());
    }

    debug!("setting PowerMizer mode to {mode:?}");
    device
        .set_power_mizer_mode(mode)
        .context("Could not set PowerMizer mode")?;

    Ok(())
}

fn supported_power_mizer_modes(modes: PowerMizerModes) -> Vec<PowerMizerMode> {
    [
        (PowerMizerMode::Auto, PowerMizerModes::AUTO),
        (PowerMizerMode::Adaptive, PowerMizerModes::ADAPTIVE),
        (
            PowerMizerMode::PreferMaximumPerformance,
            PowerMizerModes::PREFER_MAXIMUM_PERFORMANCE,
        ),
        (
            PowerMizerMode::PreferConsistentPerformance,
            PowerMizerModes::PREFER_CONSISTENT_PERFORMANCE,
        ),
    ]
    .into_iter()
    .filter_map(|(mode, flag)| modes.contains(flag).then_some(mode))
    .collect()
}

/// The NVML power limit of a GPU, in milliwatts.
trait PowerLimit {
    fn current_limit(&self) -> Result<u32, NvmlError>;
    fn default_limit(&self) -> Result<u32, NvmlError>;
    fn set_limit(&mut self, limit_mw: u32) -> Result<(), NvmlError>;
}

impl PowerLimit for Device<'_> {
    fn current_limit(&self) -> Result<u32, NvmlError> {
        self.power_management_limit()
    }

    fn default_limit(&self) -> Result<u32, NvmlError> {
        self.power_management_limit_default()
    }

    fn set_limit(&mut self, limit_mw: u32) -> Result<(), NvmlError> {
        self.set_power_management_limit(limit_mw)
    }
}

/// Whether the GPU or driver lacks the control NVML was asked about.
fn nvml_unsupported(error: &NvmlError) -> bool {
    matches!(
        error,
        NvmlError::NotSupported | NvmlError::FunctionNotFound | NvmlError::FailedToLoadSymbol(_)
    )
}

/// Sets the configured cap or, without one, restores the default limit. A
/// restore that cannot read or write the limits fails, so the group stays
/// pending for the next Apply; a GPU without power limit control has nothing
/// to restore.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn apply_power_cap(device: &mut impl PowerLimit, power_cap: Option<f64>) -> anyhow::Result<()> {
    let target = match power_cap {
        Some(cap) => (cap * 1000.0) as u32,
        None => match device.default_limit() {
            Ok(default) => default,
            Err(err) if nvml_unsupported(&err) => return Ok(()),
            Err(err) => return Err(err).context("Could not get default power cap"),
        },
    };
    let current = match device.current_limit() {
        Ok(current) => current,
        Err(err) if power_cap.is_none() && nvml_unsupported(&err) => return Ok(()),
        Err(err) => return Err(err).context("Could not get current cap"),
    };

    if current != target {
        if power_cap.is_some() {
            debug!("setting power cap to {target}");
            device
                .set_limit(target)
                .context("Could not set power cap")?;
        } else {
            debug!("resetting power cap to {target}");
            device
                .set_limit(target)
                .context("Could not reset power cap")?;
        }
    }

    Ok(())
}

fn active_pcie_link_speed(device: &Device<'_>) -> Option<String> {
    device
        .pcie_link_speed()
        .map(|v| {
            let mut output = format!("{} GT/s", v / 1000);
            if let Ok(link_gen) = device.current_pcie_link_gen() {
                let _ = write!(output, " Gen {link_gen}");
            }
            output
        })
        .ok()
}

/// The acoustic target temperature thresholds of a GPU.
trait TargetTemperature {
    fn threshold(&self, threshold: TemperatureThreshold) -> anyhow::Result<u32>;
    fn set_target(&self, target: u32) -> anyhow::Result<()>;
}

impl TargetTemperature for Device<'_> {
    fn threshold(&self, threshold: TemperatureThreshold) -> anyhow::Result<u32> {
        Ok(self.temperature_threshold(threshold)?)
    }

    fn set_target(&self, target: u32) -> anyhow::Result<()> {
        self.set_temperature_threshold(TemperatureThreshold::AcousticCurr, target.cast_signed())?;
        Ok(())
    }
}

/// Sets the `desired` target temperature or, without one, restores `default`:
/// the target before the first one set here. Any failure leaves the change
/// pending; restoring does not need the allowed range.
fn apply_target_temperature(
    device: &impl TargetTemperature,
    desired: Option<u32>,
    default: &Cell<Option<u32>>,
) -> anyhow::Result<()> {
    let target = match (desired, default.get()) {
        (Some(desired), _) => {
            let (min, max) = device
                .threshold(TemperatureThreshold::AcousticMin)
                .and_then(|min| Ok((min, device.threshold(TemperatureThreshold::AcousticMax)?)))
                .context("Could not read the target temperature range")?;
            ensure!(min <= max, "Invalid target temperature range {min}-{max}");
            desired.clamp(min, max)
        }
        (None, Some(default)) => default,
        // Nothing was set here, so nothing needs restoring.
        (None, None) => return Ok(()),
    };
    let current = device
        .threshold(TemperatureThreshold::AcousticCurr)
        .context("Could not read the target temperature")?;
    if current != target {
        if default.get().is_none() {
            default.set(Some(current));
        }
        debug!("setting target temperature to {target}");
        device
            .set_target(target)
            .context("Could not set target temperature")?;
    }
    Ok(())
}

impl NvidiaGpuController {
    #[allow(
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::too_many_lines
    )]
    fn apply_clock_settings(&self, config: &GpuConfig) -> anyhow::Result<()> {
        let mut device = self.device()?;
        let clocks = &config.clocks_configuration;

        match (clocks.min_core_clock, clocks.max_core_clock) {
            (Some(min), Some(max)) => {
                debug!("applying GPU locked clocks: {min}..{max}");
                self.gpu_locked_clocks_attempted.set(true);
                device
                    .set_gpu_locked_clocks(GpuLockedClocksSetting::Numeric {
                        min_clock_mhz: min as u32,
                        max_clock_mhz: max as u32,
                    })
                    .context("Could not apply GPU locked clocks")?;
                self.clock_cache
                    .gpu_locked
                    .set(Some((min as u32, max as u32)));
                self.gpu_locked_clocks_attempted.set(false);
            }
            (None, None) => (),
            _ => bail!("Min and max GPU clock must be set together"),
        }

        match (clocks.min_memory_clock, clocks.max_memory_clock) {
            (Some(min), Some(max)) => {
                debug!("applying VRAM locked clocks: {min}..{max}");
                self.vram_locked_clocks_attempted.set(true);
                device
                    .set_mem_locked_clocks(min as u32, max as u32)
                    .context("Could not apply VRAM locked clocks")?;
                self.clock_cache
                    .vram_locked
                    .set(Some((min as u32, max as u32)));
                self.vram_locked_clocks_attempted.set(false);
            }
            (None, None) => (),
            _ => bail!("Min and max VRAM clock must be set together"),
        }

        for (pstate, offset) in &clocks.gpu_clock_offsets {
            let pstate = PerformanceState::try_from(*pstate)
                .map_err(|_| anyhow!("Invalid pstate '{pstate}'"))?;
            debug!("applying offset {offset} for GPU pstate {pstate:?}");
            self.remember_offset_attempt(Clock::Graphics, pstate);

            device
                .set_clock_offset(Clock::Graphics, pstate, *offset)
                .with_context(|| {
                    format!("Could not set clock offset {offset} for GPU pstate {pstate:?}")
                })?;
            self.clock_cache
                .offsets
                .borrow_mut()
                .entry(Clock::Graphics)
                .or_default()
                .insert(pstate, *offset);
            self.clear_offset_attempt(Clock::Graphics, pstate);
        }

        for (pstate, offset) in &clocks.mem_clock_offsets {
            let pstate = PerformanceState::try_from(*pstate)
                .map_err(|_| anyhow!("Invalid pstate '{pstate}'"))?;
            debug!("applying offset {offset} for VRAM pstate {pstate:?}");
            self.remember_offset_attempt(Clock::Memory, pstate);

            device
                .set_clock_offset(Clock::Memory, pstate, *offset)
                .with_context(|| {
                    format!("Could not set clock offset {offset} for VRAM pstate {pstate:?}")
                })?;
            self.clock_cache
                .offsets
                .borrow_mut()
                .entry(Clock::Memory)
                .or_default()
                .insert(pstate, *offset);
            self.clear_offset_attempt(Clock::Memory, pstate);
        }

        if !clocks.nvidia_gpu_vf_curve.is_empty() {
            self.apply_vf_curve(&clocks.nvidia_gpu_vf_curve)
                .context("Could not apply VF curve")?;
        }

        self.apply_clock_domain_offsets(
            &clocks.clock_domain_offsets,
            &clocks.clock_domain_voltage_offsets,
        )
        .context("Could not apply clock domain offsets")?;

        if let Some(percent) = clocks.xbar_ratio {
            self.apply_xbar_ratio(percent)
                .context("Could not apply XBAR ratio")?;
        }

        Ok(())
    }

    fn remember_offset_attempt(&self, clock: Clock, pstate: PerformanceState) {
        let mut attempted = self.attempted_clock_offsets.borrow_mut();
        let states = attempted.entry(clock).or_default();
        if !states.contains(&pstate) {
            states.push(pstate);
        }
    }

    fn clear_offset_attempt(&self, clock: Clock, pstate: PerformanceState) {
        if let Some(states) = self.attempted_clock_offsets.borrow_mut().get_mut(&clock) {
            states.retain(|state| *state != pstate);
        }
    }

    fn apply_boost_setting(&self, config: &GpuConfig) -> anyhow::Result<()> {
        match config.clocks_configuration.voltage_boost {
            Some(percent) => self
                .apply_voltage_boost(percent)
                .context("Could not apply voltage boost"),
            None if self.voltage_boost_written.get() => self
                .reset_voltage_boost()
                .context("Could not reset voltage boost"),
            None => Ok(()),
        }
    }

    async fn apply_fan_settings(&self, config: &GpuConfig) -> anyhow::Result<()> {
        let mut device = self.device()?;
        if config.fan_control_enabled {
            let settings = config
                .fan_control_settings
                .as_ref()
                .context("Fan control enabled with no settings")?;
            match settings.mode {
                FanControlMode::Static => {
                    self.stop_fan_control()
                        .await
                        .context("Could not reset fan control")?;

                    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                    let speed = (settings
                        .static_speed
                        .context("Static fan speed not provided")?
                        * 100.0) as u32;

                    let fan_count = device.num_fans().context("Could not get fan count")?;
                    for fan in 0..fan_count {
                        device
                            .set_fan_speed(fan, speed)
                            .context("Could not reset fan speed to default")?;
                    }
                }

                FanControlMode::Curve => {
                    let (min_speed, max_speed) = device
                        .min_max_fan_speed()
                        .context("Could not get fan speed range")?;

                    let curve = settings.curve.as_ref().context("Fan curve not provided")?;
                    if curve.0.is_empty() {
                        bail!("Cannot use empty fan curve");
                    }
                    for point in curve.0.values() {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        if !(min_speed..=max_speed).contains(&((*point * 100.0) as u32)) {
                            bail!(
                                "Fan speed {}% outside of the allowed range {min_speed}% to {max_speed}%",
                                point * 100.0
                            );
                        }
                    }

                    self.start_curve_fan_control_task(curve.clone(), settings.clone())
                        .await?;
                }
            }
        } else {
            self.stop_fan_control()
                .await
                .context("Could not reset fan control")?;
        }

        Ok(())
    }

    fn apply_thermal_settings(&self, config: &GpuConfig) -> anyhow::Result<()> {
        apply_target_temperature(
            &self.device()?,
            config.nvidia_thermal_options.target_temperature,
            &self.initial_target_temp,
        )
    }

    #[allow(clippy::too_many_lines)]
    fn reset_frequency_basics(&self, discovery: bool) -> anyhow::Result<()> {
        let mut device = self.device()?;

        let mut pstates = match device.supported_performance_states() {
            Ok(states) => states,
            Err(error) if discovery => {
                return Err(error)
                    .context("Could not discover frequency states for profile recovery");
            }
            Err(_) => Vec::new(),
        };
        for pstate in self
            .clock_cache
            .offsets
            .borrow()
            .values()
            .flat_map(|offsets| offsets.keys())
        {
            if !pstates.contains(pstate) {
                pstates.push(*pstate);
            }
        }
        for pstate in self.attempted_clock_offsets.borrow().values().flatten() {
            if !pstates.contains(pstate) {
                pstates.push(*pstate);
            }
        }
        for pstate in pstates {
            for clock_type in [Clock::Graphics, Clock::Memory] {
                let attempted = self
                    .clock_cache
                    .offsets
                    .borrow()
                    .get(&clock_type)
                    .is_some_and(|offsets| offsets.contains_key(&pstate));
                let uncertain = self
                    .attempted_clock_offsets
                    .borrow()
                    .get(&clock_type)
                    .is_some_and(|states| states.contains(&pstate));
                let current = match device.clock_offset(clock_type, pstate) {
                    Ok(offset) => Some(offset),
                    Err(error) if discovery => return Err(error).with_context(|| {
                        format!("Could not discover {clock_type:?} pstate {pstate:?} offset for profile recovery")
                    }),
                    Err(_) => None,
                };
                if discovery {
                    let offset = current
                        .as_ref()
                        .context("Missing discovered frequency offset")?;
                    ensure!(
                        offset.min_clock_offset_mhz <= 0 && offset.max_clock_offset_mhz >= 0,
                        "Zero frequency offset is outside the discovered {clock_type:?} pstate {pstate:?} range"
                    );
                }
                // An unsuccessful GET must not hide a SET we already attempted.
                if discovery
                    || attempted
                    || uncertain
                    || current.is_some_and(|offset| offset.clock_offset_mhz != 0)
                {
                    debug!("resetting clock offset for {clock_type:?} pstate {pstate:?}");
                    device
                        .set_clock_offset(clock_type, pstate, 0)
                        .with_context(|| {
                            format!("Could not reset {clock_type:?} pstate {pstate:?}")
                        })?;
                }
                self.clear_offset_attempt(clock_type, pstate);
                if let Some(offsets) = self.clock_cache.offsets.borrow_mut().get_mut(&clock_type) {
                    offsets.remove(&pstate);
                }
            }
        }

        if discovery
            || self.clock_cache.gpu_locked.get().is_some()
            || self.gpu_locked_clocks_attempted.get()
        {
            if discovery {
                let (min, max) = device
                    .min_max_clock_of_pstate(Clock::Graphics, PerformanceState::Zero)
                    .context("Could not discover locked-clock range for profile recovery")?;
                ensure!(min <= max, "Invalid discovered locked-clock range");
            }
            device
                .reset_gpu_locked_clocks()
                .context("Could not reset locked GPU clocks")?;
            self.clock_cache.gpu_locked.take();
            self.gpu_locked_clocks_attempted.set(false);
        }

        if discovery
            || self.clock_cache.vram_locked.get().is_some()
            || self.vram_locked_clocks_attempted.get()
        {
            if discovery {
                let (min, max) = device
                    .min_max_clock_of_pstate(Clock::Memory, PerformanceState::Zero)
                    .context("Could not discover locked-clock range for profile recovery")?;
                ensure!(min <= max, "Invalid discovered locked-clock range");
            }
            device
                .reset_mem_locked_clocks()
                .context("Could not reset locked GPU clocks")?;
            self.clock_cache.vram_locked.take();
            self.vram_locked_clocks_attempted.set(false);
        }

        if apply_plan::frequency_reset_required(
            self.vf_curve_written.get(),
            discovery,
            self.nvapi.is_some(),
        ) {
            self.reset_vf_curve()
                .context("Could not reset VF curve frequency offsets")?;
        }

        Ok(())
    }

    fn reset_frequency_settings(&self) -> anyhow::Result<()> {
        let discovery = self.frequency_recovery_discovery_needed.get();
        self.reset_frequency_basics(discovery)?;
        if apply_plan::frequency_reset_required(
            self.clock_domain_offsets_written.get(),
            discovery,
            self.driver_handle.is_some(),
        ) {
            let handle = self
                .driver_handle
                .as_ref()
                .context("Nvidia driver interface not available")?;
            let offsets = apply_plan::frequency_reset_offsets(handle.get_clock_domains()?);
            if !offsets.is_empty() {
                handle.set_clock_domain_offsets(&offsets).context(
                    "Could not compensate domain frequencies while preserving MSVDD demands",
                )?;
                apply_plan::verify_frequency_reset(&offsets, &handle.get_clock_domains()?)?;
            }
        }

        let discover_ratio = if discovery {
            match &self.driver_handle {
                Some(handle) => handle.get_clock_propagation_ratio()?.is_some(),
                None => false,
            }
        } else {
            false
        };
        if self.xbar_ratio_written.get() || discover_ratio {
            self.reset_xbar_ratio()
                .context("Could not reset XBAR ratio")?;
        }

        Ok(())
    }

    async fn recover_runtime_controls(&self, explicit_restore: bool) -> anyhow::Result<()> {
        ensure!(
            !self.missing_recovery_helper.get(),
            "Restore the NVIDIA runtime helper to recover the interrupted transaction"
        );
        match &self.runtime_controls {
            Some(runtime) => {
                runtime
                    .recover(explicit_restore, |unknown| {
                        self.recover_frequencies(unknown)
                    })
                    .await
            }
            None => self.complete_frequency_recovery(),
        }
    }

    /// An unknown helper checkpoint means another controller instance may have
    /// written frequencies, which must be discovered and reset first.
    fn recover_frequencies(&self, unknown_checkpoint: bool) -> anyhow::Result<()> {
        if unknown_checkpoint {
            self.frequency_recovery_discovery_needed.set(true);
            self.frequency_recovery_needed.set(true);
        }
        self.complete_frequency_recovery()
    }

    fn complete_frequency_recovery(&self) -> anyhow::Result<()> {
        apply_plan::recover_frequency_if_needed(&self.frequency_recovery_needed, || {
            self.applied_state
                .borrow_mut()
                .invalidate(apply_plan::Group::Clocks);
            self.reset_frequency_settings()?;
            self.frequency_recovery_discovery_needed.set(false);
            Ok(())
        })
    }

    fn reset_clock_settings(&self, reset_boost: bool) -> anyhow::Result<()> {
        self.reset_frequency_basics(false)?;
        if self.clock_domain_offsets_written.get() {
            self.reset_clock_domain_offsets()
                .context("Could not reset clock domain voltage demands")?;
        }
        if self.xbar_ratio_written.get() {
            self.reset_xbar_ratio()
                .context("Could not reset XBAR ratio")?;
        }
        if reset_boost && self.voltage_boost_written.get() {
            self.reset_voltage_boost()
                .context("Could not reset voltage boost")?;
        }
        Ok(())
    }

    /// Resolve real recovery first. Ordinary rail unavailability defers only
    /// Rails and never prevents applying clocks, VRAM or the other groups.
    async fn prepare_runtime_controls(&self, config: &GpuConfig) -> anyhow::Result<PreparedRails> {
        ensure!(
            !self.missing_recovery_helper.get(),
            "Restore the NVIDIA runtime helper to recover the interrupted transaction"
        );
        let settings = config.nvidia_rail_controls.as_ref();
        let result = match &self.runtime_controls {
            Some(runtime) => {
                runtime
                    .prepare_apply(settings, |unknown| self.recover_frequencies(unknown))
                    .await
            }
            None if settings.is_some() => Err(runtime_controls::unavailable(anyhow!(
                "NVIDIA runtime helper is not configured"
            ))),
            None => {
                self.complete_frequency_recovery()?;
                return Ok(PreparedRails::ready());
            }
        };
        match result {
            Ok(decision) => Ok(decision),
            Err(error) if runtime_controls::is_unavailable(&error) => {
                self.complete_frequency_recovery()?;
                Ok(PreparedRails::deferred(RailDeferral::unavailable(
                    settings,
                    format!("{error:#}"),
                )))
            }
            Err(error) => Err(error),
        }
    }

    /// Writes every independent group even when an earlier one fails, so a
    /// power limit error cannot leave fan or thermal settings unapplied.
    async fn apply_independent_groups(
        &self,
        config: &GpuConfig,
        groups: Vec<apply_plan::Group>,
        deferred: &mut Vec<apply_plan::Group>,
    ) -> anyhow::Result<()> {
        let mut errors = Vec::new();
        for group in groups {
            self.applied_state.borrow_mut().attempted(group);
            if let Err(err) = self.apply_independent_group(config, group, deferred).await {
                errors.push(format!("{err:#}"));
            }
        }
        ensure!(errors.is_empty(), "{}", errors.join("; "));
        Ok(())
    }

    async fn apply_independent_group(
        &self,
        config: &GpuConfig,
        group: apply_plan::Group,
        deferred: &mut Vec<apply_plan::Group>,
    ) -> anyhow::Result<()> {
        match group {
            apply_plan::Group::PowerCap => {
                let mut device = self.device()?;
                if config.nvidia_power_cap_mode == lact_schema::config::NvidiaPowerCapMode::Ioctl {
                    driver::power_limit::apply(
                        self.driver_handle.as_ref(),
                        &device,
                        config.power_cap,
                    )?;
                } else {
                    driver::power_limit::ensure_native_range(&device, config.power_cap)?;
                    apply_power_cap(&mut device, config.power_cap)?;
                }
            }
            apply_plan::Group::PowerMizer => {
                apply_power_mizer_mode(&mut self.device()?, config.power_mizer_mode)?;
            }
            apply_plan::Group::Fans => self.apply_fan_settings(config).await?,
            apply_plan::Group::Thermal => {
                if let Err(err) = self.apply_thermal_settings(config) {
                    warn!("{err:#}; retrying on the next apply");
                    deferred.push(group);
                }
            }
            apply_plan::Group::Boost | apply_plan::Group::Rails | apply_plan::Group::Clocks => {
                bail!("{group:?} settings depend on rail policies");
            }
        }
        Ok(())
    }
}

/// The shared planner's successful non-rail completion under a synthetic outage.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct HelperOutage(RefCell<apply_plan::AppliedState>);

#[cfg(test)]
impl HelperOutage {
    pub(crate) fn apply_config(&self, config: &GpuConfig) -> anyhow::Error {
        self.0
            .borrow_mut()
            .complete_with_deferred(config, &[apply_plan::Group::Rails]);
        super::partially_applied(anyhow!(
            "Rail settings remain pending during a synthetic helper outage"
        ))
    }
}

impl GpuController for NvidiaGpuController {
    fn controller_type(&self) -> &'static str {
        "nvidia"
    }

    fn supports_incremental_profile_switch(&self) -> bool {
        true
    }

    fn restart_state(&self) -> Option<crate::server::restart::PreservedGpu> {
        let recovery_required = self.missing_recovery_helper.get()
            || self.frequency_recovery_needed.get()
            || self
                .runtime_controls
                .as_ref()
                .is_some_and(RuntimeControls::needs_restart_recovery);
        Some(crate::server::restart::PreservedGpu {
            uuid: self.restart_uuid.clone()?,
            clocks: if self.device_lost.get() || recovery_required {
                None
            } else {
                self.applied_state.borrow().restart_clocks()
            },
            recovery_required,
            original_target: self.initial_target_temp.get(),
        })
    }

    fn accept_restart_state(&self, state: crate::server::restart::PreservedGpu) -> bool {
        if !state.matches(self.restart_uuid.as_deref()) {
            return false;
        }
        if let Some(original) = state.original_target {
            self.initial_target_temp.set(Some(original));
        }
        if state.recovery_required {
            if let Some(runtime) = &self.runtime_controls {
                runtime.require_restart_recovery();
            } else {
                self.missing_recovery_helper.set(true);
            }
            return false;
        }
        let Some(clocks) = state.clocks else {
            return false;
        };
        // The previous process confirmed these values. Restore both the GUI
        // cache and reset ownership without issuing any driver calls.
        if let Err(err) = self.clock_cache.resume(&clocks) {
            warn!("Ignoring invalid NVIDIA restart clocks: {err:#}");
            return false;
        }
        self.clock_domain_offsets_written.set(
            !clocks.clock_domain_offsets.is_empty()
                || !clocks.clock_domain_voltage_offsets.is_empty(),
        );
        self.vf_curve_written
            .set(!clocks.nvidia_gpu_vf_curve.is_empty());
        self.xbar_ratio_written.set(clocks.xbar_ratio.is_some());
        self.voltage_boost_written
            .set(clocks.voltage_boost.is_some());
        self.applied_state.borrow_mut().resume_clocks(clocks);
        true
    }

    fn controller_info(&self) -> &CommonControllerInfo {
        &self.common
    }

    fn device_type(&self) -> DeviceType {
        // No clue what happens on Tegra chips
        DeviceType::Dedicated
    }

    fn friendly_name(&self) -> Option<String> {
        self.device()
            .ok()
            .and_then(|device| device.name().ok())
            .or_else(|| self.common.pci_info.device_pci_info.model.clone())
    }

    fn get_info(
        &self,
        unique_vendor: bool,
        include_api_info: bool,
    ) -> LocalBoxFuture<'_, DeviceInfo> {
        Box::pin(async move {
            let api_info = if include_api_info {
                self.get_api_info(unique_vendor).await
            } else {
                DeviceApiInfo::default()
            };

            // A GPU that left the bus still reports what does not need NVML.
            let device = self.device().ok();
            let driver_handle = self.driver_handle.as_ref();

            DeviceInfo {
                nvidia_runtime: match &self.runtime_controls {
                    Some(runtime) => {
                        let mut info = runtime.status().await;
                        if let Some(reason) = self.deferred_rails.borrow().as_ref() {
                            reason.annotate(&mut info);
                        }
                        info.rails_pending |= self.applied_state.borrow().rails_pending();
                        Some(info)
                    }
                    None => None,
                },
                pci_info: Some(self.common.pci_info.clone()),
                api_info,
                driver: format!(
                    "nvidia {}",
                    self.nvml.sys_driver_version().unwrap_or_default()
                ), // NVML should always be "nvidia"
                vbios_version: device.as_ref().and_then(|device| {
                    device
                        .vbios_version()
                        .map_err(|err| error!("could not get VBIOS version: {err}"))
                        .ok()
                }),
                link_info: device
                    .as_ref()
                    .map(|device| LinkInfo {
                        current_width: device.current_pcie_link_width().map(|v| v.to_string()).ok(),
                        current_speed: active_pcie_link_speed(device),
                        max_width: device.max_pcie_link_width().map(|v| v.to_string()).ok(),
                        max_speed: device
                            .max_pcie_link_speed()
                            .ok()
                            .and_then(|v| v.as_integer())
                            .map(|v| {
                                let mut output = format!("{} GT/s", v / 1000);
                                if let Ok(link_gen) = device.max_pcie_link_gen() {
                                    let _ = write!(output, " Gen {link_gen}");
                                }
                                output
                            }),
                    })
                    .unwrap_or_default(),
                drm_info: device.as_ref().map(|device| DrmInfo {
                    device_name: device.name().ok(),
                    pci_revision_id: None,
                    family_name: device.architecture().map(|arch| arch.to_string()).ok(),
                    family_id: None,
                    asic_name: None,
                    chip_class: device.architecture().map(|arch| arch.to_string()).ok(),
                    compute_units: None,
                    streaming_multiprocessors: driver_handle.and_then(|handle| {
                        handle
                            .get_sm_count()
                            .inspect_err(|err| warn!("could not get SM count: {err:#}"))
                            .ok()
                    }),
                    cuda_cores: device.num_cores().ok(),
                    vram_type: driver_handle
                        .and_then(|handle| {
                            handle
                                .get_ram_type()
                                .inspect_err(|err| warn!("could not get VRAM type: {err:#}"))
                                .ok()
                        })
                        .map(str::to_owned),
                    vram_clock_ratio: 1.0,
                    isa: None,
                    vram_vendor: driver_handle
                        .and_then(|handle| {
                            handle
                                .get_ram_vendor()
                                .inspect_err(|err| warn!("could not get VRAM vendor: {err:#}"))
                                .ok()
                        })
                        .map(str::to_owned),
                    vram_bit_width: driver_handle.and_then(|handle| {
                        handle
                            .get_bus_width()
                            .inspect_err(|err| warn!("could not get VRAM bus width: {err:#}"))
                            .ok()
                    }),
                    vram_max_bw: None,
                    cache_info: driver_handle
                        .and_then(|handle| {
                            handle
                                .get_l2_cache_size()
                                .inspect_err(|err| warn!("could not get L2 cache size: {err:#}"))
                                .ok()
                        })
                        .map(|size| CacheInfo::Nvidia { l2: size }),
                    rop_info: driver_handle.as_ref().and_then(|handle| {
                        handle
                            .get_rop_info()
                            .inspect_err(|err| warn!("could not get ROP info: {err:#}"))
                            .ok()
                    }),
                    memory_info: device
                        .bar1_memory_info()
                        .map(|bar_info| DrmMemoryInfo {
                            cpu_accessible_used: bar_info.used,
                            cpu_accessible_total: bar_info.total,
                            resizeable_bar: device
                                .memory_info()
                                .ok()
                                .map(|memory_info| bar_info.total >= memory_info.total),
                        })
                        .ok(),
                    amd_ip_info: vec![],
                    intel: IntelDrmInfo::default(),
                    ..Default::default()
                }),
                vram_size: device
                    .as_ref()
                    .and_then(|device| device.memory_info().ok())
                    .map(|info| info.total),
                flags: vec![
                    DeviceFlag::ConfigurableFanControl,
                    DeviceFlag::AutoFanThreshold,
                ],
            }
        })
    }

    #[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
    fn get_stats(&self, gpu_config: Option<&GpuConfig>) -> DeviceStats {
        let Ok(device) = self.device() else {
            // A GPU that left the bus has no readings, only its configuration.
            return DeviceStats {
                fan: configured_fan_stats(gpu_config),
                ..Default::default()
            };
        };

        let mut temps = IndexMap::new();

        if let Ok(temp) = device.temperature(TemperatureSensor::Gpu) {
            let crit = device
                .temperature_threshold(TemperatureThreshold::Shutdown)
                .map(|value| value as f32)
                .ok();

            let value = Temperature {
                current: Some(temp as f32),
                crit,
                crit_hyst: None,
            };

            temps.insert(
                TemperatureKey::Edge,
                TemperatureEntry {
                    value,
                    primary: true,
                    display_only: false,
                },
            );
        }

        let mut extra_clocks = [
            ("SM", device.clock_info(Clock::SM)),
            ("Video", device.clock_info(Clock::Video)),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some((name.to_owned(), u64::from(value.ok()?))))
        .collect::<IndexMap<String, u64>>();

        let mut voltage = None;

        if let Some((nvapi, handle)) = self.nvapi.as_ref() {
            let arch = device.architecture().ok();

            unsafe {
                if let Some(thermals_info) = &self.nvapi_thermals_info
                    && let Ok(thermals) =
                        nvapi.therm_channel_get_status(*handle, thermals_info.mask())
                {
                    if let Some(hotspot) = nvapi.read_hotspot(
                        &thermals,
                        thermals_info.hotspot_channel(),
                        *handle,
                        arch.as_ref(),
                    ) {
                        temps.insert(
                            TemperatureKey::Junction,
                            TemperatureEntry {
                                value: Temperature {
                                    current: Some(hotspot as f32),
                                    crit: None,
                                    crit_hyst: None,
                                },
                                primary: true,
                                display_only: false,
                            },
                        );
                    }

                    let vram_type = self
                        .driver_handle
                        .as_ref()
                        .and_then(|driver| driver.get_ram_type().ok());

                    if let Some(vram) = thermals_info
                        .vram_channel()
                        .and_then(|channel| thermals.get_value(channel))
                    {
                        temps.insert(
                            TemperatureKey::Mem,
                            TemperatureEntry {
                                value: Temperature {
                                    current: Some(vram as f32),
                                    crit: None,
                                    crit_hyst: None,
                                },
                                primary: true,
                                display_only: false,
                            },
                        );
                    }

                    match nvapi.read_vram_temps(*handle, vram_type) {
                        Ok(sensors) => {
                            for (label, value) in sensors {
                                temps.insert(
                                    TemperatureKey::Other(format!("VRAM Chip {label}")),
                                    TemperatureEntry {
                                        value: Temperature {
                                            current: Some(value as f32),
                                            crit: None,
                                            crit_hyst: None,
                                        },
                                        primary: false,
                                        display_only: true,
                                    },
                                );
                            }
                        }
                        Err(err) => {
                            warn!("could not read VRAM sensors: {err:#}");
                        }
                    }
                }

                if let Ok(value) = nvapi.client_volt_rails_get_status(*handle) {
                    voltage = Some(u64::from(value) / 1000);
                }

                if let Ok(clocks) = nvapi.get_all_clocks(*handle) {
                    for domain in NvGpuClockDomainId::EXTRA {
                        if let Some(info) = clocks.get_domain(domain) {
                            extra_clocks
                                .insert(domain.to_string(), u64::from(info.frequency) / 1000);
                        }
                    }
                }
            }
        }

        let num_fans = device.num_fans().unwrap_or(0);

        let (pwm_current, speed_current) = if num_fans == 0 {
            (None, None)
        } else {
            let pwm_current = average_fan_value(num_fans, |idx| device.fan_speed(idx))
                .map(|avg_speed| (avg_speed as f32 / 100.0).min(1.0));

            let speed_current = average_fan_value(num_fans, |idx| device.fan_speed_rpm(idx));

            (pwm_current, speed_current)
        };

        let vram = device
            .memory_info()
            .map(|info| VramStats {
                total: Some(info.total),
                used: Some(info.used),
                gtt_total_usable: None,
                gtt_used: None,
            })
            .unwrap_or_default();

        let active_pstate = device
            .performance_state()
            .map(|pstate| {
                PowerLevelId::Index(
                    pstate
                        .as_c()
                        .try_into()
                        .expect("Power state always fits in u8"),
                )
            })
            .ok();

        let fan_range = device.min_max_fan_speed().ok();
        let power_mizer_info = device.power_mizer_mode().ok();
        let power_constraints = device.power_management_limit_constraints().ok();

        DeviceStats {
            temps,
            fan: FanStats {
                speed_current,
                pwm_current,
                pwm_max: fan_range.map(|(_, max)| max as f32 / 100.0),
                pwm_min: fan_range.map(|(min, _)| min as f32 / 100.0),
                ..configured_fan_stats(gpu_config)
            },
            nvidia_thermal_info: self.get_nvidia_thermal_info(),
            active_power_mizer_mode: power_mizer_info.as_ref().map(|info| info.current),
            supported_power_mizer_modes: power_mizer_info
                .map(|info| supported_power_mizer_modes(info.supported)),
            power: PowerStats {
                average: None,
                current: device.power_usage().map(|mw| f64::from(mw) / 1000.0).ok(),
                cap_current: device
                    .power_management_limit()
                    .map(|mw| f64::from(mw) / 1000.0)
                    .ok(),
                cap_max: power_constraints
                    .as_ref()
                    .map(|constraints| f64::from(constraints.max_limit) / 1000.0),
                cap_min: power_constraints
                    .as_ref()
                    .map(|constraints| f64::from(constraints.min_limit) / 1000.0),
                cap_default: device
                    .power_management_limit_default()
                    .map(|mw| f64::from(mw) / 1000.0)
                    .ok(),
                sensors: HashMap::new(),
            },
            busy_percent: device
                .utilization_rates()
                .map(|utilization| u8::try_from(utilization.gpu).expect("Invalid percentage"))
                .ok(),
            vram,
            clockspeed: ClockspeedStats {
                gpu_clockspeed: device.clock_info(Clock::Graphics).map(Into::into).ok(),
                vram_clockspeed: device.clock_info(Clock::Memory).map(Into::into).ok(),
                target_gpu_clockspeed: None,
                sensors: extra_clocks,
            },
            throttle_info: device.current_throttle_reasons().ok().map(|reasons| {
                reasons
                    .iter()
                    .filter(|reason| *reason != ThrottleReasons::GPU_IDLE)
                    .map(|reason| {
                        let mut name = String::new();
                        bitflags::parser::to_writer(&reason, &mut name).unwrap();
                        (name, vec![])
                    })
                    .collect()
            }),
            voltage: VoltageStats {
                gpu: voltage,
                ..Default::default()
            },
            performance_level: None,
            active_power_states: active_pstate.map(|active_pstate| ActivePowerStates {
                core: Some(active_pstate),
                memory: Some(active_pstate),
                pcie: None,
            }),
            active_pcie_link_speed: active_pcie_link_speed(&device),
        }
    }

    #[allow(clippy::cast_possible_wrap)]
    fn get_clocks_info(&self, _gpu_config: Option<&GpuConfig>) -> anyhow::Result<ClocksInfo> {
        let device = self.device()?;

        let mut gpu_offsets = IndexMap::new();
        let mut mem_offsets = IndexMap::new();
        let mut gpu_clock_range = None;
        let mut vram_clock_range = None;

        let supported_pstates = device.supported_performance_states()?;

        let mut clock_types = [
            (Clock::Graphics, &mut gpu_offsets, &mut gpu_clock_range),
            (Clock::Memory, &mut mem_offsets, &mut vram_clock_range),
        ];

        for pstate in supported_pstates.iter().rev() {
            for (clock_type, offsets, clock_range) in &mut clock_types {
                if let Ok(offset) = device.clock_offset(*clock_type, *pstate) {
                    let mut offset = NvidiaClockOffset {
                        default: 0,
                        current: offset.clock_offset_mhz,
                        min: offset.min_clock_offset_mhz,
                        max: offset.max_clock_offset_mhz,
                    };

                    // On some driver versions, the applied offset values are not reported.
                    // In these scenarios we must store them manually for reporting.
                    if offset.current == 0
                        && let Some(applied_offsets) =
                            self.clock_cache.offsets.borrow().get(clock_type)
                        && let Some(applied_offset) = applied_offsets.get(pstate)
                    {
                        offset.current = *applied_offset;
                    }

                    offsets.insert(pstate.as_c(), offset);
                }

                // Find min and max clockspeeds from any pstate
                if let Ok((pstate_min, pstate_max)) =
                    device.min_max_clock_of_pstate(*clock_type, *pstate)
                {
                    match clock_range {
                        Some((current_min, current_max)) => {
                            *current_min = cmp::min(*current_min, pstate_min);
                            *current_max = cmp::max(*current_max, pstate_max);
                        }
                        None => {
                            **clock_range = Some((pstate_min, pstate_max));
                        }
                    }
                }
            }
        }

        let gpu_vf_curve = self
            .get_vf_curve()
            .inspect_err(|err| warn!("could not get VF curve: {err:#}"))
            .unwrap_or_default();

        let voltage_boost = self
            .get_voltage_boost()
            .inspect_err(|err| warn!("could not get voltage boost: {err:#}"))
            .ok();

        let clock_domain_offsets = self.get_clock_domain_offsets();
        let table = NvidiaClocksTable {
            clock_domains: lact_schema::NvidiaClockDomains::from_offsets(&clock_domain_offsets),
            gpu_offsets,
            mem_offsets,
            gpu_locked_clocks: self.clock_cache.gpu_locked.get(),
            vram_locked_clocks: self.clock_cache.vram_locked.get(),
            gpu_clock_range,
            vram_clock_range,
            gpu_vf_curve,
            voltage_boost,
            clock_domain_offsets,
            gpc_xbar_ratio: self.get_xbar_ratio(),
            domain_vf_curves: self.get_domain_vf_curves(),
        };

        Ok(ClocksInfo {
            table: Some(ClocksTable::Nvidia(table)),
            ..Default::default()
        })
    }

    fn get_power_states(&self, _gpu_config: Option<&GpuConfig>) -> PowerStates {
        self.try_get_power_states().unwrap_or_else(|err| {
            warn!("could not get pstates info: {err:#}");
            PowerStates::default()
        })
    }

    fn get_power_profile_modes(&self) -> anyhow::Result<PowerProfileModesTable> {
        Err(anyhow!("Not supported on Nvidia"))
    }

    fn vbios_dump(&self) -> anyhow::Result<Vec<u8>> {
        Err(anyhow!("Not supported on Nvidia"))
    }

    #[allow(clippy::too_many_lines)]
    fn apply_config<'a>(&'a self, config: &'a GpuConfig) -> LocalBoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async {
            super::common::fan_control::validate_fan_settings(config)?;
            runtime_controls::validate_settings(config.nvidia_rail_controls.as_ref())?;
            let preparation = self.prepare_runtime_controls(config).await?;
            let mut rail_deferral = match &preparation.decision {
                RailPreparation::Ready => None,
                RailPreparation::Deferred(reason) => Some(reason.clone()),
            };
            let mut preparation = Some(preparation);
            if rail_deferral.is_some() {
                self.deferred_rails.replace(rail_deferral.clone());
            }
            if self.fan_curve_stopped_itself() {
                // It handed the fans back to the driver, so start it again.
                self.applied_state
                    .borrow_mut()
                    .invalidate(apply_plan::Group::Fans);
            }
            let plan = self.applied_state.borrow().plan(config);
            if !plan.includes(apply_plan::Group::Clocks) {
                debug!(
                    "keeping NVIDIA clocks unchanged for {} (no reset or clock writes)",
                    self.common.pci_slot_name
                );
            }
            let mut transaction = None;
            // Groups that failed with a warning are retried by the next Apply.
            let mut deferred = Vec::new();
            let result: anyhow::Result<()> = async {
                self.apply_independent_groups(config, plan.independent_groups(), &mut deferred)
                    .await?;
                for step in plan.voltage_steps() {
                    match step {
                        apply_plan::Step::ResetClocks => {
                            self.applied_state
                                .borrow_mut()
                                .attempted(apply_plan::Group::Clocks);
                            self.reset_clock_settings(false)?;
                        }
                        apply_plan::Step::Apply(group) => {
                            if group == apply_plan::Group::Rails && rail_deferral.is_some() {
                                deferred.push(group);
                                continue;
                            }
                            self.applied_state.borrow_mut().attempted(group);
                            match group {
                                apply_plan::Group::Boost => {
                                    if let Err(err) = self.apply_boost_setting(config) {
                                        warn!("{err:#}; retrying on the next apply");
                                        deferred.push(group);
                                    }
                                }
                                apply_plan::Group::Rails => {
                                    if let Some(runtime) = &self.runtime_controls {
                                        let staged = runtime
                                            .stage_prepared(
                                                config.nvidia_rail_controls.as_ref(),
                                                preparation
                                                    .take()
                                                    .context("Rail preparation already consumed")?,
                                            )
                                            .await?;
                                        if let Some(reason) = staged.deferral() {
                                            rail_deferral = Some(reason.clone());
                                            self.deferred_rails.replace(rail_deferral.clone());
                                            deferred.push(group);
                                        }
                                        transaction = Some(staged);
                                    }
                                }
                                apply_plan::Group::Clocks => {
                                    if transaction.as_ref().is_some_and(
                                        runtime_controls::RuntimeTransaction::is_staged,
                                    ) {
                                        // Persist before the first frequency SET, including a partial failure.
                                        self.frequency_recovery_needed.set(true);
                                    }
                                    self.apply_clock_settings(config)?;
                                }
                                independent => {
                                    bail!("{independent:?} is not a voltage-coupled group");
                                }
                            }
                        }
                    }
                }
                if let (Some(runtime), Some(transaction)) = (&self.runtime_controls, &transaction)
                    && let Err(error) = runtime.commit(transaction).await
                {
                    if !transaction.is_staged() && runtime_controls::is_unavailable(&error) {
                        rail_deferral = Some(runtime_controls::deferred_reason(
                            &error,
                            config.nvidia_rail_controls.as_ref(),
                        ));
                        self.deferred_rails.replace(rail_deferral.clone());
                        deferred.push(apply_plan::Group::Rails);
                    } else {
                        return Err(error);
                    }
                }
                Ok(())
            }
            .await;
            if let Err(error) = result {
                // Compensate attempted frequencies while keeping the staged rail
                // policies, boost and MSVDD demands. Zero is a software baseline;
                // it is not guaranteed to lower the GPU's physical frequency.
                if let Err(recovery) = self.complete_frequency_recovery() {
                    return Err(error.context(format!("NVIDIA frequency compensation unconfirmed; rail checkpoint retained: {recovery:#}")));
                }
                // Only after frequency compensation may the staged rails be rolled back.
                if let (Some(runtime), Some(transaction)) = (&self.runtime_controls, &transaction)
                    && let Err(recovery) = runtime.rollback(transaction).await
                {
                    return Err(
                        error.context(format!("NVIDIA rail rollback unconfirmed: {recovery:#}"))
                    );
                }
                return Err(error);
            }
            self.frequency_recovery_needed.set(false);
            self.frequency_recovery_discovery_needed.set(false);
            let mut applied = self.applied_state.borrow_mut();
            applied.complete_with_deferred(config, &deferred);
            if let Some(reason) = rail_deferral {
                return Err(super::partially_applied(anyhow!(
                    "Rail settings are pending; other settings applied: {}",
                    reason.reason
                )));
            }
            self.deferred_rails.take();
            Ok(())
        })
    }

    fn restore_runtime_controls(&self) -> LocalBoxFuture<'_, anyhow::Result<()>> {
        async {
            self.applied_state
                .borrow_mut()
                .invalidate(apply_plan::Group::Rails);
            let preparation = self.prepare_runtime_controls(&GpuConfig::default()).await?;
            match &preparation.decision {
                RailPreparation::Deferred(reason) => {
                    self.deferred_rails.replace(Some(reason.clone()));
                    return Err(super::partially_applied(anyhow!(
                        "Rail restoration is pending: {}",
                        reason.reason
                    )));
                }
                RailPreparation::Ready => (),
            }
            if let Some(runtime) = &self.runtime_controls {
                let transaction = runtime.stage_prepared(None, preparation).await?;
                if let Some(reason) = transaction.deferral() {
                    self.deferred_rails.replace(Some(reason.clone()));
                    return Err(super::partially_applied(anyhow!(
                        "Rail restoration is pending: {}",
                        reason.reason
                    )));
                }
                if let Err(error) = runtime.commit(&transaction).await {
                    if !transaction.is_staged() && runtime_controls::is_unavailable(&error) {
                        let reason = runtime_controls::deferred_reason(&error, None);
                        self.deferred_rails.replace(Some(reason.clone()));
                        return Err(super::partially_applied(anyhow!(
                            "Rail restoration is pending: {}",
                            reason.reason
                        )));
                    }
                    if let Err(recovery) = runtime.rollback(&transaction).await {
                        return Err(error.context(format!(
                            "NVIDIA rail restoration rollback unconfirmed: {recovery:#}"
                        )));
                    }
                    return Err(error);
                }
            }
            self.deferred_rails.take();
            self.applied_state.borrow_mut().rails_released();
            Ok(())
        }
        .boxed_local()
    }

    fn prepare_reset(&self) -> LocalBoxFuture<'_, anyhow::Result<()>> {
        async {
            match self.recover_runtime_controls(false).await {
                Err(error) if runtime_controls::is_unavailable(&error) => {
                    self.complete_frequency_recovery()?;
                    self.deferred_rails
                        .replace(Some(RailDeferral::unavailable(None, format!("{error:#}"))));
                    Ok(())
                }
                result => result,
            }
        }
        .boxed_local()
    }

    fn release_fan_control(&self) -> LocalBoxFuture<'_, anyhow::Result<()>> {
        self.release_fan_control_to_driver().boxed_local()
    }

    fn reset_clocks(&self) -> anyhow::Result<()> {
        ensure!(
            !self.frequency_recovery_needed.get(),
            "NVIDIA frequency compensation must complete before resetting voltage settings"
        );
        self.applied_state
            .borrow_mut()
            .invalidate(apply_plan::Group::Clocks);
        self.applied_state
            .borrow_mut()
            .invalidate(apply_plan::Group::Boost);
        self.reset_clock_settings(true)
    }

    fn cleanup(&self) -> LocalBoxFuture<'_, ()> {
        async {
            self.applied_state.borrow_mut().invalidate_all();
            // A failed restore keeps the unresolved helper state as it is.
            if let Err(err) = self.restore_runtime_controls().await {
                if super::is_partially_applied(&err) {
                    warn!("rail restoration is deferred during cleanup: {err:#}");
                } else {
                    error!("could not restore NVIDIA runtime controls during cleanup: {err:#}");
                }
            }
            // A dropped or detached controller must not leave its fans at the
            // last manual duty with nothing driving them.
            if let Err(err) = self.release_fan_control_to_driver().await {
                error!("{err:#}");
            }
            debug!("finished controller cleanup");
        }
        .boxed_local()
    }

    fn process_list(&self) -> anyhow::Result<ProcessList> {
        fn map_process(
            process: &nvml_wrapper::struct_wrappers::device::ProcessInfo,
            process_type: ProcessType,
        ) -> ProcessInfo {
            #[allow(clippy::cast_possible_wrap)]
            let (name, args) = resolve_process_name((process.pid as i32).into())
                .unwrap_or_else(|_| ("<Unknown>".to_owned(), String::new()));

            ProcessInfo {
                name,
                args,
                memory_used: match process.used_gpu_memory {
                    UsedGpuMemory::Used(size) => size,
                    UsedGpuMemory::Unavailable => 0,
                },
                types: vec![process_type],
                util: SUPPORTED_UTIL_TYPES.iter().map(|util| (*util, 0)).collect(),
            }
        }

        let device = self.device()?;

        let mut processes = BTreeMap::new();

        for process in device
            .running_graphics_processes()
            .context("Could not get graphics processes")?
        {
            processes.insert(process.pid, map_process(&process, ProcessType::Graphics));
        }

        for process in device
            .running_compute_processes()
            .context("Could not get compute processes")?
        {
            match processes.entry(process.pid) {
                Entry::Vacant(entry) => {
                    entry.insert(map_process(&process, ProcessType::Compute));
                }
                Entry::Occupied(mut entry) => {
                    entry.get_mut().types.push(ProcessType::Compute);
                }
            }
        }

        match device.process_utilization_stats(self.last_util_timestamp.get()) {
            Ok(stats) => {
                if let Some(stat) = stats.first() {
                    self.last_util_timestamp.set(Some(stat.timestamp));
                }

                for stat in stats {
                    if let Some(info) = processes.get_mut(&stat.pid) {
                        info.util
                            .insert(ProcessUtilizationType::Graphics, stat.sm_util);
                        info.util
                            .insert(ProcessUtilizationType::Memory, stat.mem_util);
                        info.util
                            .insert(ProcessUtilizationType::Encode, stat.enc_util);
                        info.util
                            .insert(ProcessUtilizationType::Decode, stat.dec_util);
                    }
                }
            }
            Err(NvmlError::NotFound) => (),
            Err(err) => {
                error!("could not get process util stats: {err}");
            }
        }
        Ok(ProcessList {
            processes,
            supported_util_types: SUPPORTED_UTIL_TYPES.iter().copied().collect(),
        })
    }

    #[cfg(feature = "display-info")]
    fn populate_displays_info(&self, info: &mut lact_schema::DisplaysInfo) -> anyhow::Result<()> {
        use lact_schema::DisplayConnector;
        use std::os::fd::AsRawFd as _;

        if let Some(handle) = &self.driver_handle {
            let drm_file = self
                .common
                .open_drm_render()
                .context("Could not open DRM file")?;

            for (key, display_info) in &mut info.displays {
                match driver::connector_id_to_display_id(
                    display_info.connector_id,
                    drm_file.as_raw_fd(),
                ) {
                    Ok(display_id) => {
                        if let DisplayConnector::DisplayPort {
                            lanes, bandwidth, ..
                        } = &mut display_info.connector_type
                        {
                            match handle.get_dp_link_config(display_id) {
                                Ok(params) => {
                                    *lanes = Some(params.laneCount.try_into()?);
                                    *bandwidth = Some(if params.linkBW != 0 {
                                        crate::server::display::dp1_rate_to_bandwidth(params.linkBW)
                                    } else {
                                        crate::server::display::dp2_rate_to_bandwidth(
                                            params.dp2LinkBW,
                                        )
                                    });
                                }
                                Err(err) => {
                                    warn!("could not fetch DP info for display {key}: {err:#}");
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!(
                            "could not resolve display '{key}' into the driver display id: {err:#}"
                        );
                    }
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CLOCK_CLIENT_CLK_VF_POINT_TYPE_PROG, ClockClientClkVfPointInfoV1,
        ClockClientClkVfPointsControlV1, ClockClientClkVfPointsInfoV1,
        ClockClientClkVfPointsStatusV3, FanControlHandle, FanDevice, NvmlError, PowerLimit,
        TargetTemperature, TemperatureThreshold, apply_power_cap, apply_target_temperature,
        build_curve_control, build_vf_curve, fan_task_finished, lookup_state_changed,
        run_fan_curve, stop_fan_task,
    };
    use anyhow::Context;
    use indexmap::IndexMap;
    use lact_schema::config::{FanControlSettings, FanCurve, NvidiaCurvePoint};
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        rc::Rc,
        time::Duration,
    };
    use tokio::sync::Notify;

    #[test]
    fn restart_restores_locks_and_signed_offsets_for_reporting_and_later_resets() {
        use super::{Clock, ClockCache, ClocksConfiguration, PerformanceState};

        let cache = ClockCache::default();
        let mut clocks = ClocksConfiguration {
            min_core_clock: Some(180),
            max_core_clock: Some(2466),
            min_memory_clock: Some(405),
            max_memory_clock: Some(810),
            gpu_clock_offsets: [(0, 500)].into(),
            mem_clock_offsets: [(0, -2000)].into(),
            ..Default::default()
        };
        cache.resume(&clocks).unwrap();
        assert_eq!(cache.gpu_locked.get(), Some((180, 2466)));
        assert_eq!(cache.vram_locked.get(), Some((405, 810)));
        assert_eq!(
            cache.offsets.borrow()[&Clock::Graphics][&PerformanceState::Zero],
            500
        );
        assert_eq!(
            cache.offsets.borrow()[&Clock::Memory][&PerformanceState::Zero],
            -2000
        );
        clocks.max_memory_clock = None;
        assert!(ClockCache::default().resume(&clocks).is_err());
        clocks.max_memory_clock = Some(810);
        clocks.mem_clock_offsets.insert(u32::MAX, 999);
        let invalid = ClockCache::default();
        assert!(invalid.resume(&clocks).is_err());
        assert!(invalid.gpu_locked.get().is_none());
        assert!(invalid.offsets.borrow().is_empty());
    }

    const OFFSET_RANGE: (i32, i32) = (-1000, 1000);

    /// Reads of an unset threshold fail.
    #[derive(Default)]
    struct FakeTargetTemperature {
        current: Cell<Option<u32>>,
        range: Cell<Option<(u32, u32)>>,
        sets: RefCell<Vec<u32>>,
    }

    impl TargetTemperature for FakeTargetTemperature {
        fn threshold(&self, threshold: TemperatureThreshold) -> anyhow::Result<u32> {
            match threshold {
                TemperatureThreshold::AcousticCurr => self.current.get(),
                TemperatureThreshold::AcousticMin => self.range.get().map(|(min, _)| min),
                TemperatureThreshold::AcousticMax => self.range.get().map(|(_, max)| max),
                _ => None,
            }
            .context("synthetic read failure")
        }

        fn set_target(&self, target: u32) -> anyhow::Result<()> {
            self.sets.borrow_mut().push(target);
            self.current.set(Some(target));
            Ok(())
        }
    }

    #[test]
    fn removed_target_temperature_stays_pending_until_restored() {
        let device = FakeTargetTemperature::default();
        device.current.set(Some(83));
        device.range.set(Some((65, 90)));
        let default = Cell::new(Some(83));
        apply_target_temperature(&device, Some(70), &default).unwrap();
        // Nothing reads back, so the removal fails and the next Apply retries it.
        device.current.set(None);
        device.range.set(None);
        assert!(apply_target_temperature(&device, None, &default).is_err());
        assert_eq!(*device.sets.borrow(), [70]);
        // Restoring needs only the current target, not the range.
        device.current.set(Some(70));
        apply_target_temperature(&device, None, &default).unwrap();
        assert_eq!(*device.sets.borrow(), [70, 83]);
        apply_target_temperature(&device, None, &default).unwrap();
        assert_eq!(*device.sets.borrow(), [70, 83]);
    }

    #[test]
    fn target_temperature_default_is_the_target_before_the_first_change() {
        let device = FakeTargetTemperature::default();
        // Unreadable at startup: nothing was changed, so nothing is restored.
        let default = Cell::new(None);
        apply_target_temperature(&device, None, &default).unwrap();
        assert!(apply_target_temperature(&device, Some(70), &default).is_err());
        device.current.set(Some(83));
        device.range.set(Some((90, 65)));
        assert!(apply_target_temperature(&device, Some(70), &default).is_err());
        device.range.set(Some((65, 90)));
        apply_target_temperature(&device, Some(70), &default).unwrap();
        assert_eq!(default.get(), Some(83));
        apply_target_temperature(&device, None, &default).unwrap();
        assert_eq!(*device.sets.borrow(), [70, 83]);
    }

    #[derive(Clone, Copy)]
    enum LimitRead {
        Value(u32),
        Unsupported,
        Lost,
    }

    /// Power limits of a fake GPU; `set_fails` makes every write fail.
    struct FakePowerLimit {
        current: LimitRead,
        default: LimitRead,
        set_fails: bool,
        sets: Vec<u32>,
    }

    impl FakePowerLimit {
        fn new(current: u32, default: u32) -> Self {
            Self {
                current: LimitRead::Value(current),
                default: LimitRead::Value(default),
                set_fails: false,
                sets: Vec::new(),
            }
        }
    }

    fn read_limit(read: LimitRead) -> Result<u32, NvmlError> {
        match read {
            LimitRead::Value(value) => Ok(value),
            LimitRead::Unsupported => Err(NvmlError::NotSupported),
            LimitRead::Lost => Err(NvmlError::GpuLost),
        }
    }

    impl PowerLimit for FakePowerLimit {
        fn current_limit(&self) -> Result<u32, NvmlError> {
            read_limit(self.current)
        }

        fn default_limit(&self) -> Result<u32, NvmlError> {
            read_limit(self.default)
        }

        fn set_limit(&mut self, limit_mw: u32) -> Result<(), NvmlError> {
            if self.set_fails {
                return Err(NvmlError::Unknown);
            }
            self.sets.push(limit_mw);
            self.current = LimitRead::Value(limit_mw);
            Ok(())
        }
    }

    #[test]
    fn configured_power_cap_is_written_only_when_it_differs() {
        let mut device = FakePowerLimit::new(300_000, 300_000);
        apply_power_cap(&mut device, Some(250.0)).unwrap();
        apply_power_cap(&mut device, Some(250.0)).unwrap();
        assert_eq!(device.sets, [250_000]);
        // A configured cap must be applied, even without power limit control.
        for current in [LimitRead::Lost, LimitRead::Unsupported] {
            device.current = current;
            assert!(apply_power_cap(&mut device, Some(200.0)).is_err());
        }
        assert_eq!(device.sets, [250_000]);
    }

    #[test]
    fn removed_power_cap_stays_pending_until_the_default_is_restored() {
        let mut device = FakePowerLimit::new(250_000, 300_000);
        device.default = LimitRead::Lost;
        let error = apply_power_cap(&mut device, None).unwrap_err();
        assert!(
            format!("{error:#}").contains("default power cap"),
            "{error:#}"
        );
        device.default = LimitRead::Value(300_000);
        device.current = LimitRead::Lost;
        assert!(apply_power_cap(&mut device, None).is_err());
        device.current = LimitRead::Value(250_000);
        device.set_fails = true;
        let error = apply_power_cap(&mut device, None).unwrap_err();
        assert!(
            format!("{error:#}").contains("reset power cap"),
            "{error:#}"
        );
        assert!(device.sets.is_empty());
        // The retry restores the default once everything works again.
        device.set_fails = false;
        apply_power_cap(&mut device, None).unwrap();
        apply_power_cap(&mut device, None).unwrap();
        assert_eq!(device.sets, [300_000]);
    }

    #[test]
    fn removed_power_cap_needs_nothing_without_power_limit_control() {
        let mut device = FakePowerLimit::new(250_000, 300_000);
        device.default = LimitRead::Unsupported;
        apply_power_cap(&mut device, None).unwrap();
        device.default = LimitRead::Value(300_000);
        device.current = LimitRead::Unsupported;
        apply_power_cap(&mut device, None).unwrap();
        assert!(device.sets.is_empty());
    }

    #[test]
    fn default_fan_sensor_needs_neither_nvapi_nor_an_architecture_query() {
        use super::{FanSensor, TemperatureKey};
        let no_arch = || panic!("unexpected architecture query");
        let sensor = FanSensor::new(&TemperatureKey::default(), None, None, no_arch).unwrap();
        let device = FakeFanDevice::new(&[Some(59)]);
        assert_eq!(sensor.read(&device).unwrap(), 59);
        for key in [
            TemperatureKey::Junction,
            TemperatureKey::Mem,
            TemperatureKey::Other("unknown".into()),
        ] {
            assert!(FanSensor::new(&key, None, None, no_arch).is_err());
        }
    }

    /// Reads scripted temperatures, `None` being a failed read, and stops the
    /// loop it drives once they run out.
    struct FakeFanDevice {
        temperatures: RefCell<VecDeque<Option<u32>>>,
        stop: Rc<Notify>,
        speeds: Vec<u32>,
        released: Vec<u32>,
    }

    impl FakeFanDevice {
        fn new(temperatures: &[Option<u32>]) -> Self {
            Self {
                temperatures: RefCell::new(temperatures.iter().copied().collect()),
                stop: Rc::new(Notify::new()),
                speeds: Vec::new(),
                released: Vec::new(),
            }
        }

        /// Runs a two-fan curve until it stops by itself or is stopped.
        async fn run(&mut self) {
            let settings = FanControlSettings {
                interval_ms: Some(1),
                ..Default::default()
            };
            let stop = self.stop.clone();
            tokio::time::timeout(
                Duration::from_secs(10),
                run_fan_curve(
                    self,
                    2,
                    &FanCurve::default(),
                    &settings,
                    &stop,
                    &super::FanSensor::Edge,
                ),
            )
            .await
            .expect("the fan curve loop did not end");
        }
    }

    impl FanDevice for FakeFanDevice {
        fn gpu_temperature(&self) -> Result<u32, NvmlError> {
            match self.temperatures.borrow_mut().pop_front() {
                Some(Some(temperature)) => Ok(temperature),
                Some(None) => Err(NvmlError::Unknown),
                None => {
                    self.stop.notify_one();
                    Err(NvmlError::Unknown)
                }
            }
        }

        fn set_fan_percent(&mut self, fan: u32, _percent: u32) -> Result<(), NvmlError> {
            self.speeds.push(fan);
            Ok(())
        }

        fn release_fan(&mut self, fan: u32) -> Result<(), NvmlError> {
            self.released.push(fan);
            Ok(())
        }
    }

    #[tokio::test]
    async fn unreadable_temperature_hands_the_fans_back_to_the_driver() {
        // Fewer failures than the limit would keep the loop running.
        let mut device = FakeFanDevice::new(&[Some(60), None, None, None, Some(70)]);
        device.run().await;
        assert_eq!(device.speeds, [0, 1]);
        assert_eq!(device.released, [0, 1]);
        assert_eq!(device.temperatures.borrow().len(), 1);
    }

    #[test]
    fn a_lost_gpu_is_logged_once_and_its_return_once() {
        let lost = Cell::new(false);
        let logged: Vec<_> = [false, false, true, true, false]
            .into_iter()
            .map(|found| lookup_state_changed(&lost, found))
            .collect();
        assert_eq!(logged, [true, false, true, false, true]);
    }

    /// A fan task doing `work` until it is stopped.
    fn fan_task(work: impl Future<Output = ()> + 'static) -> RefCell<Option<FanControlHandle>> {
        let notify = Rc::new(Notify::new());
        let stop = notify.clone();
        let handle = tokio::task::spawn_local(async move {
            tokio::select! {
                () = work => (),
                () = stop.notified() => (),
            }
        });
        RefCell::new(Some((notify, handle)))
    }

    async fn wait_until_finished(task: &RefCell<Option<FanControlHandle>>) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !fan_task_finished(task) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the fan task did not finish");
    }

    #[tokio::test]
    async fn a_fan_task_that_ended_or_failed_is_detected_and_stops_without_error() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let running = fan_task(std::future::pending());
                tokio::task::yield_now().await;
                assert!(!fan_task_finished(&running));
                let (notify, handle) = running.take().unwrap();
                stop_fan_task((notify, handle)).await;
                assert!(!fan_task_finished(&running));

                let ended = fan_task(async {});
                wait_until_finished(&ended).await;
                stop_fan_task(ended.take().unwrap()).await;

                // A failed task must not fail the stop that hands its fans back.
                let failed = fan_task(async { panic!("synthetic fan task failure") });
                wait_until_finished(&failed).await;
                stop_fan_task(failed.take().unwrap()).await;
                assert!(!fan_task_finished(&failed));
            })
            .await;
    }

    #[tokio::test]
    async fn occasional_unreadable_temperatures_keep_the_curve_running() {
        let mut device = FakeFanDevice::new(&[None, None, Some(60), None, None, Some(70)]);
        device.run().await;
        assert_eq!(device.speeds, [0, 1, 0, 1]);
        assert!(device.released.is_empty());
    }

    #[derive(Clone, Copy)]
    struct TestPoint {
        voltage_mv: u32,
        base_freq_mhz: u32,
        offset_mhz: i32,
        /// Difference between the materialized frequency and `base + offset`
        correction_mhz: i32,
    }

    impl TestPoint {
        fn new(voltage_mv: u32, base_freq_mhz: u32, offset_mhz: i32) -> Self {
            Self {
                voltage_mv,
                base_freq_mhz,
                offset_mhz,
                correction_mhz: 0,
            }
        }

        fn with_correction(mut self, correction_mhz: i32) -> Self {
            self.correction_mhz = correction_mhz;
            self
        }
    }

    fn tables(
        points: &[TestPoint],
        base_tuple_supported: bool,
    ) -> (
        ClockClientClkVfPointsInfoV1,
        ClockClientClkVfPointsStatusV3,
        ClockClientClkVfPointsControlV1,
    ) {
        let mut info = ClockClientClkVfPointsInfoV1::default();
        let mut status = ClockClientClkVfPointsStatusV3::default();
        let mut control = ClockClientClkVfPointsControlV1::default();

        status.b_vf_tuple_base_supported = u8::from(base_tuple_supported);

        for (i, point) in points.iter().enumerate() {
            info.vf_points_mask[i / 32] |= 1 << (i % 32);

            info.vf_points[i] = ClockClientClkVfPointInfoV1 {
                type_: CLOCK_CLIENT_CLK_VF_POINT_TYPE_PROG,
                b_voltage_based: 1,
                rsvd: [0; 16],
            };

            let materialized_mhz =
                point.base_freq_mhz.cast_signed() + point.offset_mhz + point.correction_mhz;

            status.vf_points[i].voltage_uv = point.voltage_mv * 1000;
            status.vf_points[i].freq_khz = (materialized_mhz * 1000).cast_unsigned();
            status.vf_points[i].vf_tuple_base.voltage_uv = point.voltage_mv * 1000;
            status.vf_points[i].vf_tuple_base.freq_khz = point.base_freq_mhz * 1000;

            control.vf_points[i].data.prog.freq_offset_khz = point.offset_mhz * 1000;
        }

        (info, status, control)
    }

    fn written_offsets(control: &ClockClientClkVfPointsControlV1, count: usize) -> Vec<i32> {
        (0..count)
            .map(|i| unsafe { control.vf_points[i].data.prog.freq_offset_khz })
            .collect()
    }

    fn offset_curve(points: &[(u8, i32)]) -> IndexMap<u8, NvidiaCurvePoint> {
        points
            .iter()
            .map(|(index, offset)| {
                (
                    *index,
                    NvidiaCurvePoint {
                        clockspeed_offset: *offset,
                        voltage: None,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn reports_offset_and_base_from_the_tables() {
        let points = [
            TestPoint::new(450, 270, 90),
            TestPoint::new(1195, 2880, -60).with_correction(15),
        ];
        let (info, status, control) = tables(&points, true);

        let curve = build_vf_curve(&info, &status, &control);

        assert_eq!(2, curve.len());

        assert_eq!(0, curve[0].index);
        assert_eq!(450, curve[0].voltage);
        assert_eq!(270, curve[0].base_freq);
        assert_eq!(90, curve[0].freq_offset);
        assert_eq!(360, curve[0].freq);

        assert_eq!(2880, curve[1].base_freq);
        assert_eq!(-60, curve[1].freq_offset);
        assert_eq!(2835, curve[1].freq);
    }

    #[test]
    fn derives_base_from_the_offset_without_the_base_tuple() {
        let points = [TestPoint::new(450, 270, 90), TestPoint::new(600, 1000, -45)];
        let (info, status, control) = tables(&points, false);

        let curve = build_vf_curve(&info, &status, &control);

        assert_eq!(270, curve[0].base_freq);
        assert_eq!(90, curve[0].freq_offset);
        assert_eq!(1000, curve[1].base_freq);
        assert_eq!(-45, curve[1].freq_offset);
    }

    #[test]
    fn skips_non_editable_points() {
        let points = [TestPoint::new(450, 270, 90), TestPoint::new(600, 1000, 0)];
        let (mut info, status, control) = tables(&points, true);
        info.vf_points[0].b_voltage_based = 0;

        let curve = build_vf_curve(&info, &status, &control);

        assert_eq!(1, curve.len());
        assert_eq!(1, curve[0].index);
    }

    #[test]
    fn keeps_the_offsets_of_unconfigured_points() {
        let points = [TestPoint::new(450, 270, 90), TestPoint::new(600, 1000, 45)];
        let (info, status, control) = tables(&points, true);

        let result = build_curve_control(
            &offset_curve(&[(0, -15)]),
            &info,
            &status,
            control,
            OFFSET_RANGE,
        )
        .expect("apply failed");

        assert_eq!(vec![-15_000, 45_000], written_offsets(&result, 2));
    }

    #[test]
    fn rejects_an_offset_outside_of_the_range() {
        let points = [TestPoint::new(450, 270, 0)];
        let (info, status, control) = tables(&points, true);

        let err = build_curve_control(
            &offset_curve(&[(0, 1500)]),
            &info,
            &status,
            control,
            OFFSET_RANGE,
        )
        .map(|_| ())
        .expect_err("out of range offset was accepted");
        assert!(
            err.to_string().contains("outside of the allowed range"),
            "{err}"
        );
    }

    #[test]
    fn clamps_an_offset_that_would_reduce_the_frequency_to_zero() {
        let points = [TestPoint::new(450, 270, 0)];
        let (info, status, control) = tables(&points, true);

        // Below the reported minimum and equal to `-base`, so clamp to a 1 MHz frequency
        let result = build_curve_control(
            &offset_curve(&[(0, -270)]),
            &info,
            &status,
            control,
            (-100, 1000),
        )
        .expect("apply failed");
        assert_eq!(vec![-269_000], written_offsets(&result, 1));
    }

    #[test]
    fn rejects_points_that_do_not_exist_or_do_not_match() {
        let points = [TestPoint::new(450, 270, 0)];

        let invalid_curves = [
            IndexMap::from([(
                0,
                NvidiaCurvePoint {
                    clockspeed_offset: 90,
                    // Stale voltage, the point layout changed under the configuration
                    voltage: Some(500),
                },
            )]),
            offset_curve(&[(7, 45)]),
            // The point arrays hold 255 entries, so this index cannot be used to index them
            offset_curve(&[(u8::MAX, 30)]),
        ];

        for curve in invalid_curves {
            let (info, status, control) = tables(&points, true);

            build_curve_control(&curve, &info, &status, control, OFFSET_RANGE)
                .map(|_| ())
                .expect_err("an invalid point was accepted");
        }
    }
}
