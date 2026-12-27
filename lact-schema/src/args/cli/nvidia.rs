use crate::{
    NvidiaRailControls,
    config::{GpuConfig, NvidiaPowerCapMode},
    parse_rail_units,
};
use anyhow::{Result, ensure};
use clap::{Args, ValueEnum};
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum PowerMode {
    Nvml,
    Ioctl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RailEdit(Option<u32>);

impl FromStr for RailEdit {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        if raw.eq_ignore_ascii_case("original") {
            return Ok(Self(None));
        }
        ensure!(!raw.trim().is_empty(), "Specify a value or 'original'");
        Ok(Self(parse_rail_units(raw)?))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct XbarRatio(Option<i32>);

impl FromStr for XbarRatio {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        if raw.eq_ignore_ascii_case("original") {
            return Ok(Self(None));
        }
        let percent: i32 = raw.parse()?;
        ensure!(
            (50..=200).contains(&percent),
            "Expected 50 to 200 percent or 'original'"
        );
        Ok(Self(Some(percent)))
    }
}

#[derive(Args, Clone, Default, PartialEq, Eq)]
#[group(multiple = true)]
#[command(next_help_heading = "NVIDIA domain, power and rail policies")]
pub struct NvidiaOptions {
    /// GPC to XBAR propagation ratio in percent (50 to 200), or original
    #[arg(long, value_name = "PERCENT|original")]
    xbar_ratio: Option<XbarRatio>,
    /// Power limit interface. ioctl opts into experimental NVIDIA controls
    #[arg(long, value_enum)]
    nvidia_power_cap_mode: Option<PowerMode>,
    /// Release all managed NVVDD and MSVDD requests
    #[arg(long, conflicts_with = "rail_edits")]
    restore_rails: bool,
    /// Requested NVVDD minimum voltage (VMIN) in mV, or original
    #[arg(long, value_name = "mV|original", group = "rail_edits")]
    nvvdd_min_mv: Option<RailEdit>,
    /// Requested NVVDD reliability ceiling (REL) in mV, or original
    #[arg(long, value_name = "mV|original", group = "rail_edits")]
    nvvdd_max_mv: Option<RailEdit>,
    /// Requested NVVDD overvoltage policy (OV) in mV, or original
    #[arg(long, value_name = "mV|original", group = "rail_edits")]
    nvvdd_ov_mv: Option<RailEdit>,
    /// Requested NVVDD current limit (OCP) in A, or original
    #[arg(long, value_name = "A|original", group = "rail_edits")]
    nvvdd_ocp_a: Option<RailEdit>,
    /// Requested MSVDD minimum voltage (VMIN) in mV, or original
    #[arg(long, value_name = "mV|original", group = "rail_edits")]
    msvdd_min_mv: Option<RailEdit>,
    /// Requested MSVDD reliability ceiling (REL) in mV, or original
    #[arg(long, value_name = "mV|original", group = "rail_edits")]
    msvdd_max_mv: Option<RailEdit>,
    /// Requested MSVDD overvoltage policy (OV) in mV, or original
    #[arg(long, value_name = "mV|original", group = "rail_edits")]
    msvdd_ov_mv: Option<RailEdit>,
    /// Requested MSVDD current limit (OCP) in A, or original
    #[arg(long, value_name = "A|original", group = "rail_edits")]
    msvdd_ocp_a: Option<RailEdit>,
}

impl NvidiaOptions {
    pub(super) fn apply(&self, config: &mut GpuConfig) {
        if let Some(ratio) = self.xbar_ratio {
            config.clocks_configuration.xbar_ratio = ratio.0;
        }
        if let Some(mode) = self.nvidia_power_cap_mode {
            config.nvidia_power_cap_mode = match mode {
                PowerMode::Nvml => NvidiaPowerCapMode::Nvml,
                PowerMode::Ioctl => NvidiaPowerCapMode::Ioctl,
            };
        }
        if self.restore_rails {
            config.nvidia_rail_controls = None;
            return;
        }
        let mut rails = config.nvidia_rail_controls.clone().unwrap_or_default();
        let mut edited = false;
        for (rail, values) in [
            (
                &mut rails.nvvdd,
                [
                    self.nvvdd_min_mv,
                    self.nvvdd_max_mv,
                    self.nvvdd_ov_mv,
                    self.nvvdd_ocp_a,
                ],
            ),
            (
                &mut rails.msvdd,
                [
                    self.msvdd_min_mv,
                    self.msvdd_max_mv,
                    self.msvdd_ov_mv,
                    self.msvdd_ocp_a,
                ],
            ),
        ] {
            let fields = [
                &mut rail.min_voltage_uv,
                &mut rail.max_voltage_uv,
                &mut rail.overvoltage_uv,
                &mut rail.ocp_limit_ma,
            ];
            for (field, change) in fields.into_iter().zip(values) {
                if let Some(RailEdit(value)) = change {
                    *field = value;
                    edited = true;
                }
            }
        }
        if edited {
            config.nvidia_rail_controls = (rails != NvidiaRailControls::default()).then_some(rails);
        }
    }
}
