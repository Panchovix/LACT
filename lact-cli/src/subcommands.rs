use crate::CliContext;
use amdgpu_sysfs::gpu_handle::PowerLevelId;
use anyhow::{Context, Result};
use lact_schema::{
    ClocksTable, DeviceStats, FanControlMode, NvidiaClocksTable, NvidiaRail, NvidiaRailSettings,
    args::cli::{
        CreateProfileArgs, CurveArgs, DeleteProfileArgs, LockArgs, LockLimit, PowerLimitCmd,
        ProfileArgs, ProfileAutoSwitchArgs, ProfileRuleArgs, SetArgs, SetProfileArgs, StatsArgs,
    },
    config::GpuConfig,
    format_rail_units,
    request::ConfirmCommand,
};
use std::{
    fmt::{Debug, Display},
    time::Duration,
};

const PROFILE_DEFAULT: &str = "Default";

pub async fn list_gpus(ctx: CliContext<'_>) -> Result<()> {
    let entries = ctx.client.list_devices().await?;
    if ctx.args.json {
        return print_json(&entries);
    }
    for (i, entry) in entries.into_iter().enumerate() {
        if entry.name.is_some() {
            println!("{i}: {} ({entry}) [{}]", entry.id, entry.device_type);
        } else {
            println!("{i}: {} [{}]", entry.id, entry.device_type);
        }
    }
    Ok(())
}

pub async fn info(ctx: CliContext<'_>) -> Result<()> {
    let id = ctx.current_gpu_id().await?;
    let info = ctx.client.get_device_info(&id, Some(false)).await?;
    if ctx.args.json {
        return print_json(&info);
    }

    let gpu_line = format!("GPU {id}:");
    println!("{gpu_line}");
    println!("{}", "=".repeat(gpu_line.len()));

    let elements = info.info_elements();
    for (name, value) in elements {
        if let Some(value) = value {
            println!("{name}: {value}");
        }
    }

    Ok(())
}

pub async fn stats(args: &StatsArgs, ctx: CliContext<'_>) -> Result<()> {
    let id = ctx.current_gpu_id().await?;

    loop {
        let stats = ctx.client.get_device_stats(&id).await?;
        if ctx.args.json {
            println!("{}", serde_json::to_string(&stats)?);
        } else {
            print_stats(&id, &stats);
        }

        match args.watch {
            Some(interval) => tokio::time::sleep(Duration::from_secs(interval)).await,
            None => return Ok(()),
        }
    }
}

pub async fn curve(args: &CurveArgs, ctx: CliContext<'_>) -> Result<()> {
    let id = ctx.current_gpu_id().await?;
    let info = ctx.client.get_device_clocks_info(&id).await?;
    let Some(ClocksTable::Nvidia(table)) = info.table else {
        anyhow::bail!("The V/F curve is only available on NVIDIA GPUs");
    };

    let Some(curve) = args.build_curve(&table)? else {
        if ctx.args.json {
            println!("{}", serde_json::to_string_pretty(&table)?);
        } else {
            print_curve(&table, args.full);
        }
        return Ok(());
    };

    let points = curve.len();
    ctx.edit_gpu_config(&id, |config| {
        if args.clear {
            config.clocks_configuration.nvidia_gpu_vf_curve.clear();
        } else {
            config
                .clocks_configuration
                .nvidia_gpu_vf_curve
                .extend(curve);
        }
    })
    .await?;
    if ctx.args.json {
        println!("{}", serde_json::json!({"gpu": id, "points": points}));
    } else {
        println!("GPU {id} V/F curve set ({points} points)");
    }
    Ok(())
}

pub async fn pstates(ctx: CliContext<'_>) -> Result<()> {
    let id = ctx.current_gpu_id().await?;
    let info = ctx.client.get_device_clocks_info(&id).await?;
    if ctx.args.json {
        println!("{}", serde_json::to_string_pretty(&info)?);
        return Ok(());
    }
    if let Some(ClocksTable::Nvidia(table)) = &info.table {
        for line in nvidia_pstates_lines(table) {
            println!("{line}");
        }
    } else {
        println!("max_sclk: {}", fmt_setting(info.max_sclk, "MHz"));
        println!("max_mclk: {}", fmt_setting(info.max_mclk, "MHz"));
        println!("max_voltage: {}", fmt_setting(info.max_voltage, "mV"));
        println!("Use --json for the full clocks table");
    }
    Ok(())
}

fn nvidia_pstates_lines(table: &NvidiaClocksTable) -> Vec<String> {
    let mut lines = Vec::new();
    for (label, offsets) in [("Core", &table.gpu_offsets), ("Memory", &table.mem_offsets)] {
        for (pstate, offset) in offsets {
            lines.push(format!(
                "{label} P{pstate}: current {:+} MHz, range {}..{} MHz",
                offset.current, offset.min, offset.max
            ));
        }
    }
    for (label, range) in [
        ("Core clock range", table.gpu_clock_range),
        ("Memory clock range", table.vram_clock_range),
        ("Core locked clocks", table.gpu_locked_clocks),
        ("Memory locked clocks", table.vram_locked_clocks),
    ] {
        if let Some((min, max)) = range {
            lines.push(format!("{label}: {min}-{max} MHz"));
        }
    }
    if let Some(boost) = &table.voltage_boost {
        lines.push(format!(
            "Voltage boost: current {}%, range {}..{}%",
            boost.current, boost.min, boost.max
        ));
    }
    if let Some(ratio) = &table.gpc_xbar_ratio {
        lines.push(format!(
            "GPC to XBAR ratio: {}%, range {}..{}%",
            ratio.current, ratio.min, ratio.max
        ));
    }
    for domain in table.domain_offsets().iter() {
        let freq = domain.freq;
        let voltage = domain
            .voltage
            .map(|v| format!(", MSVDD {:+} mV, range {}..{} mV", v.current, v.min, v.max))
            .unwrap_or_default();
        lines.push(format!(
            "{} (ID {}): {:+} MHz, range {}..{} MHz{voltage}",
            domain.name, domain.domain, freq.current, freq.min, freq.max
        ));
    }
    lines
}

fn print_curve(table: &NvidiaClocksTable, full: bool) {
    let points = &table.gpu_vf_curve;
    let range = table
        .gpu_clock_range
        .map_or_else(|| "unknown".to_owned(), |(min, max)| format!("{min}-{max}"));
    let offset = table.gpu_offsets.get(&0).map_or(0, |offset| offset.current);
    println!(
        "curve: {} points, clock range {range} MHz, global offset {offset:+}",
        points.len()
    );
    for (i, point) in points.iter().enumerate() {
        if !full && i % 8 != 0 && i + 1 != points.len() {
            continue;
        }
        println!(
            "  idx {:3}  {:5} -> {:5} MHz  @ {:4} mV  offset {:+}",
            point.index, point.base_freq, point.freq, point.voltage, point.freq_offset
        );
    }
}

pub async fn lock(args: &LockArgs, ctx: CliContext<'_>) -> Result<()> {
    let id = ctx.current_gpu_id().await?;
    anyhow::ensure!(is_nvidia(&id), "Core lock requires an NVIDIA GPU");
    let mhz = match args.limit {
        LockLimit::Off => None,
        LockLimit::Mhz(limit) => Some(i32::try_from(limit)?),
    };
    ctx.edit_gpu_config(&id, |config| {
        config.clocks_configuration.min_core_clock = mhz;
        config.clocks_configuration.max_core_clock = mhz;
    })
    .await?;
    if ctx.args.json {
        return print_json(&serde_json::json!({"gpu": id, "core_lock_mhz": mhz}));
    }
    println!("GPU {id} configured core lock: {}", fmt_setting(mhz, "MHz"));
    Ok(())
}

fn is_nvidia(id: &str) -> bool {
    id.split_once(':')
        .is_some_and(|(vendor, _)| vendor.eq_ignore_ascii_case("10de"))
}

fn rail_values(rail: &NvidiaRailSettings) -> String {
    let display = |value: Option<u32>, unit: &str| {
        value.map_or_else(
            || "original".to_owned(),
            |v| format!("{} {unit}", format_rail_units(v)),
        )
    };
    format!(
        "VMIN {}, REL {}, OV {}, OCP {}",
        display(rail.min_voltage_uv, "mV"),
        display(rail.max_voltage_uv, "mV"),
        display(rail.overvoltage_uv, "mV"),
        display(rail.ocp_limit_ma, "A")
    )
}

pub async fn rails(ctx: CliContext<'_>) -> Result<()> {
    let id = ctx.current_gpu_id().await?;
    anyhow::ensure!(is_nvidia(&id), "Rail policies require an NVIDIA GPU");
    let requested = ctx
        .client
        .get_gpu_config(&id)
        .await?
        .and_then(|c| c.nvidia_rail_controls);
    let runtime = ctx
        .client
        .get_device_info(&id, Some(false))
        .await?
        .nvidia_runtime;
    if ctx.args.json {
        return print_json(&serde_json::json!({"gpu":id,"requested":requested,"runtime":runtime}));
    }
    print_rail_requests(requested.as_ref());
    let Some(info) = runtime else {
        println!("No runtime helper configured");
        return Ok(());
    };
    println!(
        "Runtime available: {}  Pending: {}  Recovery: {}",
        info.available, info.rails_pending, info.recovery_required
    );
    if let Some(reason) = info.reason {
        println!("{reason}");
    }
    for field in info.deferred_fields {
        println!(
            "Pending {:?} {:?}: {}",
            field.rail, field.field, field.reason
        );
    }
    for rail in info.rails {
        let name = match rail.rail {
            NvidiaRail::Nvvdd => "NVVDD",
            NvidiaRail::Msvdd => "MSVDD",
        };
        println!("{name}");
        let access = |writable| if writable { "writable" } else { "read only" };
        for (label, value) in [
            ("Reported", rail.reported_voltage_uv),
            ("Effective maximum", rail.effective_max_uv),
        ] {
            if let Some(uv) = value {
                println!("  {label}: {} mV", format_rail_units(uv));
            }
        }
        for (label, policy) in [
            ("VMIN", rail.min_voltage),
            ("REL", rail.max_voltage),
            ("OV", rail.overvoltage),
        ] {
            if let Some(policy) = policy {
                println!(
                    "  {label} evaluated: {} mV ({})",
                    format_rail_units(policy.evaluated_uv),
                    access(policy.writable)
                );
            }
        }
        if let Some(limit) = rail.ocp_limit {
            println!(
                "  OCP: {} A, range {}..{} A ({})",
                format_rail_units(limit.current_ma),
                format_rail_units(limit.minimum_ma),
                format_rail_units(limit.maximum_ma),
                access(limit.writable)
            );
        }
        if let Some(uv) = rail.alt_vop.and_then(|alt| alt.evaluated_uv) {
            println!("  ALT/VOP: {} mV (read only)", format_rail_units(uv));
        }
        if let Some(t) = rail.telemetry {
            for (label, value) in [
                ("Sensed", t.sensed_uv),
                ("ADC", t.adc_uv),
                ("Target", t.target_uv),
                ("Reference", t.default_uv),
            ] {
                if let Some(uv) = value {
                    println!("  {label}: {} mV", format_rail_units(uv));
                }
            }
            if let Some(ma) = t.current_ma {
                println!("  Current: {} A", format_rail_units(ma));
            }
        }
    }
    Ok(())
}

fn print_rail_requests(controls: Option<&lact_schema::NvidiaRailControls>) {
    if let Some(rails) = controls {
        println!("Requested NVVDD: {}", rail_values(&rails.nvvdd));
        println!("Requested MSVDD: {}", rail_values(&rails.msvdd));
    } else {
        println!("No rail policies requested");
    }
}

fn print_stats(id: &str, stats: &DeviceStats) {
    let gpu_line = format!("GPU {id}:");
    println!("{gpu_line}");
    println!("{}", "=".repeat(gpu_line.len()));

    if let Some(gpu_clock) = stats.clockspeed.gpu_clockspeed {
        println!("GPU Clockspeed: {gpu_clock} MHz");
    }

    if let Some(vram_clock) = stats.clockspeed.vram_clockspeed {
        println!("VRAM Clockspeed: {vram_clock} MHz");
    }

    if let Some(gpu_voltage) = stats.voltage.gpu {
        println!("GPU Voltage: {gpu_voltage} mV");
    }

    if let (Some(power_usage), Some(power_cap)) = (stats.power.current, stats.power.cap_current) {
        println!("Power Usage: {power_usage:.1}/{power_cap} W");
    }

    for (label, value) in &stats.power.sensors {
        println!("Power Sensor {label}: {value:.1} W");
    }

    if !stats.temps.is_empty() {
        print!("Temperatures: ");
        for (i, (name, value)) in stats.temps.iter().enumerate() {
            if i > 0 {
                print!(", ");
            }
            if let Some(value) = value.value.current {
                print!("{name}: {value}°C");
            }
        }
        println!();
    }

    if let (Some(vram_current), Some(vram_total)) = (stats.vram.used, stats.vram.total) {
        println!(
            "VRAM Usage: {}/{} MiB",
            vram_current / 1024 / 1024,
            vram_total / 1024 / 1024
        );
    }

    if stats.throttle_info.is_some() {
        let throttles = crate::bench::throttle_kinds(stats);
        println!(
            "Throttling: {}",
            if throttles.is_empty() {
                "No".to_owned()
            } else {
                throttles.join(", ")
            }
        );
    }

    if let Some(busy) = stats.busy_percent {
        println!("Busy: {busy}%");
    }

    if let Some(states) = &stats.active_power_states {
        let mut parts = Vec::new();
        if let Some(core) = states.core {
            parts.push(format!("core {}", power_level_label(core)));
        }
        if let Some(memory) = states.memory {
            parts.push(format!("memory {}", power_level_label(memory)));
        }
        if let Some(pcie) = states.pcie {
            parts.push(format!("pcie {}", power_level_label(pcie)));
        }
        if !parts.is_empty() {
            println!("Power states: {}", parts.join(", "));
        }
    }

    if let Some(percent) = stats.fan.percent() {
        print!("Fan Speed: {percent}%");

        if let Some(rpm) = stats.fan.speed_current {
            print!(" ({rpm} RPM)");
        }

        println!();
    }

    println!(
        "Fan Control Mode: {}",
        if stats.fan.control_enabled {
            match stats.fan.control_mode {
                Some(FanControlMode::Curve) => "Curve",
                Some(FanControlMode::Static) => "Static",
                None => panic!("Invalid fan control config"),
            }
        } else {
            "Automatic"
        }
    );
}

pub async fn snapshot(ctx: CliContext<'_>) -> Result<()> {
    let path = ctx.client.generate_debug_snapshot().await?;
    if ctx.args.json {
        return print_json(&serde_json::json!({"snapshot": path}));
    }
    println!("Generated debug snapshot in {path}");
    Ok(())
}

pub async fn set(args: &SetArgs, ctx: CliContext<'_>) -> Result<()> {
    let id = ctx.current_gpu_id().await?;
    let json = ctx.args.json;
    let mut config = ctx.client.get_gpu_config(&id).await?.unwrap_or_default();

    let previous = config.clone();
    if !args.is_empty() {
        anyhow::ensure!(
            !args.has_nvidia_options() || is_nvidia(&id),
            "NVIDIA options require an NVIDIA GPU"
        );
        args.apply(&mut config)?;
        if is_nvidia(&id) {
            anyhow::ensure!(
                args.max_voltage.is_none()
                    && args.min_voltage.is_none()
                    && args.voltage_offset.is_none(),
                "Use --nvvdd-min-mv / --nvvdd-max-mv or the MSVDD fields for NVIDIA voltage policies"
            );
            let clocks = &config.clocks_configuration;
            for (label, min, max) in [
                ("core", clocks.min_core_clock, clocks.max_core_clock),
                ("memory", clocks.min_memory_clock, clocks.max_memory_clock),
            ] {
                match (min, max) {
                    (None, None) => (),
                    (Some(lo), Some(hi)) if lo >= 0 && lo <= hi => (),
                    _ => anyhow::bail!(
                        "Invalid {label} lock. Supply both minimum and maximum in MHz"
                    ),
                }
            }
        } else {
            anyhow::ensure!(
                config.nvidia_rail_controls.is_none()
                    && config.clocks_configuration.xbar_ratio.is_none()
                    && config.clocks_configuration.clock_domain_offsets.is_empty()
                    && config
                        .clocks_configuration
                        .clock_domain_voltage_offsets
                        .is_empty()
                    && config.nvidia_power_cap_mode
                        == lact_schema::config::NvidiaPowerCapMode::Nvml,
                "NVIDIA only configuration"
            );
        }
    }
    if !args.dry_run && config != previous {
        let delay = ctx
            .client
            .set_gpu_config(&id, config.clone())
            .await
            .context("Failed to apply config")?;
        let started = std::time::Instant::now();
        let keep = !args.confirm || prompt_keep();
        anyhow::ensure!(
            started.elapsed().as_secs() < delay,
            "Confirmation window elapsed"
        );
        let command = if keep {
            ConfirmCommand::Confirm
        } else {
            ConfirmCommand::Revert
        };
        ctx.client
            .confirm_pending_config(command)
            .await
            .context("Failed to confirm config")?;
        if !keep {
            anyhow::bail!("Revert requested");
        }
        let saved = ctx.client.get_gpu_config(&id).await?.unwrap_or_default();
        anyhow::ensure!(
            saved == config,
            "The stored settings differ from the request"
        );
        if previous.nvidia_rail_controls != config.nvidia_rail_controls {
            eprintln!(
                "Rail request saved. Check 'lact cli rails' for evaluated and pending policies."
            );
        }
    }
    if json {
        print_json(&config)
    } else {
        if args.dry_run {
            println!("Preview only. No settings submitted.");
        }
        print_settings(&id, &config);
        Ok(())
    }
}

fn prompt_keep() -> bool {
    eprintln!("Press Enter to keep the settings, or type anything else to revert them:");
    let mut input = String::new();
    matches!(std::io::stdin().read_line(&mut input), Ok(n) if n > 0) && input.trim().is_empty()
}

fn append_nvidia_settings(id: &str, config: &GpuConfig, lines: &mut Vec<(String, String)>) {
    let clocks = &config.clocks_configuration;
    if is_nvidia(id) {
        lines.push((
            "Power interface".to_owned(),
            format!("{:?}", config.nvidia_power_cap_mode),
        ));
        lines.push((
            "GPC to XBAR ratio".to_owned(),
            fmt_setting(clocks.xbar_ratio, "%"),
        ));
        print_rail_requests(config.nvidia_rail_controls.as_ref());
    }
    for (kind, offsets, unit) in [
        ("clock", &clocks.clock_domain_offsets, "MHz"),
        ("MSVDD", &clocks.clock_domain_voltage_offsets, "mV"),
    ] {
        for (&domain, offset) in offsets {
            let name = match domain {
                1 => "XBAR".to_owned(),
                2 => "SYS".to_owned(),
                _ => format!("Domain {domain}"),
            };
            lines.push((
                format!("{name} {kind} offset"),
                format!("{offset:+} {unit}"),
            ));
        }
    }
}

fn print_settings(id: &str, config: &GpuConfig) {
    let gpu_line = format!("GPU {id} settings:");
    println!("{gpu_line}");
    println!("{}", "=".repeat(gpu_line.len()));

    let clocks = &config.clocks_configuration;
    let pmfw = &config.pmfw_options;
    let mut lines = vec![
        ("Power limit".to_owned(), fmt_setting(config.power_cap, "W")),
        (
            "Max core clock".to_owned(),
            fmt_setting(clocks.max_core_clock, "MHz"),
        ),
        (
            "Min core clock".to_owned(),
            fmt_setting(clocks.min_core_clock, "MHz"),
        ),
        (
            "Max memory clock".to_owned(),
            fmt_setting(clocks.max_memory_clock, "MHz"),
        ),
        (
            "Min memory clock".to_owned(),
            fmt_setting(clocks.min_memory_clock, "MHz"),
        ),
        (
            "Max voltage".to_owned(),
            fmt_setting(clocks.max_voltage, "mV"),
        ),
        (
            "Min voltage".to_owned(),
            fmt_setting(clocks.min_voltage, "mV"),
        ),
        (
            "Performance level".to_owned(),
            debug_setting(config.performance_level),
        ),
        (
            "PowerMizer mode".to_owned(),
            debug_setting(config.power_mizer_mode),
        ),
        (
            "Target temperature".to_owned(),
            fmt_setting(config.nvidia_thermal_options.target_temperature, "°C"),
        ),
        (
            "Voltage boost".to_owned(),
            fmt_setting(clocks.voltage_boost, "%"),
        ),
        (
            "Core clock offsets".to_owned(),
            fmt_offsets(&clocks.gpu_clock_offsets),
        ),
        (
            "Memory clock offsets".to_owned(),
            fmt_offsets(&clocks.mem_clock_offsets),
        ),
        (
            "Voltage offset".to_owned(),
            fmt_setting(clocks.voltage_offset, "mV"),
        ),
    ];

    append_nvidia_settings(id, config, &mut lines);

    for (label, points) in [
        ("GPU V/F curve", clocks.gpu_vf_curve.len()),
        ("Memory V/F curve", clocks.mem_vf_curve.len()),
        ("NVIDIA V/F curve", clocks.nvidia_gpu_vf_curve.len()),
    ] {
        if points > 0 {
            lines.push((label.to_owned(), format!("{points} points")));
        }
    }

    for (label, value) in [
        (
            "PMFW acoustic limit",
            pmfw.acoustic_limit.map(|v| format!("{v} RPM")),
        ),
        (
            "PMFW acoustic target",
            pmfw.acoustic_target.map(|v| format!("{v} RPM")),
        ),
        ("PMFW minimum PWM", pmfw.minimum_pwm.map(|v| v.to_string())),
        (
            "PMFW target temperature",
            pmfw.target_temperature.map(|v| format!("{v} °C")),
        ),
        ("Zero RPM", pmfw.zero_rpm.map(|v| v.to_string())),
        (
            "Zero RPM threshold",
            pmfw.zero_rpm_threshold.map(|v| format!("{v} °C")),
        ),
    ] {
        if let Some(value) = value {
            lines.push((label.to_owned(), value));
        }
    }

    if let Some(index) = config.power_profile_mode_index {
        lines.push(("Power profile mode".to_owned(), index.to_string()));
    }
    if !config.custom_power_profile_mode_hueristics.is_empty() {
        lines.push((
            "Power profile heuristics".to_owned(),
            format!(
                "{} components",
                config.custom_power_profile_mode_hueristics.len()
            ),
        ));
    }
    if !config.power_states.is_empty() {
        let states = config
            .power_states
            .iter()
            .map(|(kind, indexes)| {
                let indexes = indexes
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{kind:?}: [{indexes}]")
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(("Power states".to_owned(), states));
    }

    let fan = match &config.fan_control_settings {
        _ if !config.fan_control_enabled => "auto".to_owned(),
        Some(settings) if settings.mode == FanControlMode::Static => {
            format!(
                "static {:.0}%",
                settings.static_speed.unwrap_or_default() * 100.0
            )
        }
        _ => "curve".to_owned(),
    };
    lines.push(("Fan control".to_owned(), fan));

    if let Some(settings) = &config.fan_control_settings
        && config.fan_control_enabled
    {
        if settings.mode == FanControlMode::Curve {
            lines.push((
                "Fan curve".to_owned(),
                format!(
                    "{} points",
                    settings.curve.as_ref().map_or(0, |curve| curve.0.len())
                ),
            ));
        }
        lines.push((
            "Fan temperature key".to_owned(),
            settings
                .temperature_key
                .as_ref()
                .map_or_else(|| "not set".to_owned(), ToString::to_string),
        ));
        lines.push((
            "Fan interval".to_owned(),
            fmt_setting(settings.interval_ms, "ms"),
        ));
        for (label, value) in [
            (
                "Fan spindown delay",
                settings.spindown_delay_ms.map(|v| format!("{v} ms")),
            ),
            (
                "Fan change threshold",
                settings.change_threshold.map(|v| v.to_string()),
            ),
            (
                "Fan auto threshold",
                settings.auto_threshold.map(|v| v.to_string()),
            ),
        ] {
            if let Some(value) = value {
                lines.push((label.to_owned(), value));
            }
        }
    }

    for (label, value) in lines {
        println!("{label}: {value}");
    }
}

pub(crate) fn power_level_label(id: PowerLevelId) -> String {
    match id {
        PowerLevelId::Index(index) => format!("P{index}"),
        PowerLevelId::Sleep => "S".to_owned(),
    }
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn fmt_setting<T: Display>(value: Option<T>, unit: &str) -> String {
    value.map_or_else(|| "not set".to_owned(), |value| format!("{value} {unit}"))
}

fn debug_setting<T: Debug>(value: Option<T>) -> String {
    value.map_or_else(|| "not set".to_owned(), |value| format!("{value:?}"))
}

fn fmt_offsets<'a>(offsets: impl IntoIterator<Item = (&'a u32, &'a i32)>) -> String {
    let entries = offsets
        .into_iter()
        .map(|(pstate, offset)| format!("pstate {pstate}: {offset:+} MHz"))
        .collect::<Vec<_>>();
    if entries.is_empty() {
        "not set".to_owned()
    } else {
        entries.join(", ")
    }
}

pub async fn power_limit(ctx: CliContext<'_>, cmd: Option<&PowerLimitCmd>) -> Result<()> {
    let id = ctx.current_gpu_id().await?;
    match cmd {
        Some(PowerLimitCmd::Get) | None => {
            let stats = ctx.client.get_device_stats(&id).await?;
            let cap = stats
                .power
                .cap_current
                .context("No cap reported by the GPU")?;

            if ctx.args.json {
                print_json(&serde_json::json!({
                    "current": cap,
                    "min": stats.power.cap_min,
                    "max": stats.power.cap_max,
                }))?;
                return Ok(());
            }

            print!("Current power limit: {cap}W");

            if let (Some(min), Some(max)) = (stats.power.cap_min, stats.power.cap_max) {
                print!(" (Configurable Range: {min}W to {max}W)");
            }
            println!();
        }
        Some(PowerLimitCmd::Set { limit }) => {
            ctx.edit_gpu_config(&id, |config| {
                config.power_cap = Some((*limit).into());
            })
            .await?;
            if ctx.args.json {
                print_json(&serde_json::json!({"power_cap": limit}))?;
            } else {
                println!("Updated power limit to {limit}W");
            }
        }
    }
    Ok(())
}

pub async fn list_profiles(_: &ProfileArgs, ctx: CliContext<'_>) -> Result<()> {
    let profiles_info = ctx.client.list_profiles(false).await?;
    if ctx.args.json {
        return print_json(&profiles_info);
    }
    println!("{PROFILE_DEFAULT}");
    for (name, _rule) in profiles_info.profiles {
        println!("{name}");
    }
    Ok(())
}

pub async fn current_profile(_: &ProfileArgs, ctx: CliContext<'_>) -> Result<()> {
    let profiles_info = ctx.client.list_profiles(false).await?;
    let current = profiles_info
        .current_profile
        .as_deref()
        .unwrap_or(PROFILE_DEFAULT);
    if ctx.args.json {
        return print_json(&serde_json::json!({"profile": current}));
    }
    println!("{current}");
    Ok(())
}

pub async fn set_profile(args: &SetProfileArgs, ctx: CliContext<'_>) -> Result<()> {
    let new_profile = args.name.trim();

    let name = if new_profile.eq_ignore_ascii_case(PROFILE_DEFAULT) {
        ctx.client.set_profile(None, false).await?;
        PROFILE_DEFAULT.to_owned()
    } else {
        ctx.client
            .set_profile(Some(new_profile.to_string()), false)
            .await?;
        new_profile.to_owned()
    };
    if ctx.args.json {
        return print_json(&serde_json::json!({"profile": name}));
    }
    println!("{name}");
    Ok(())
}

pub async fn create_profile(args: &CreateProfileArgs, ctx: CliContext<'_>) -> Result<()> {
    let name = args.name.trim();
    if name.is_empty() {
        anyhow::bail!("Profile name cannot be empty");
    }
    if name.eq_ignore_ascii_case(PROFILE_DEFAULT) {
        anyhow::bail!("Cannot create a profile named {PROFILE_DEFAULT}");
    }
    ctx.client
        .create_profile(name.to_owned(), args.base())
        .await?;
    if ctx.args.json {
        return print_json(&serde_json::json!({"profile": name}));
    }
    println!("{name}");
    Ok(())
}

pub async fn delete_profile(args: &DeleteProfileArgs, ctx: CliContext<'_>) -> Result<()> {
    if args.name.eq_ignore_ascii_case(PROFILE_DEFAULT) {
        anyhow::bail!("Cannot delete the {PROFILE_DEFAULT} profile");
    }
    ctx.client
        .get_profile(Some(args.name.clone()))
        .await?
        .with_context(|| format!("Profile '{}' not found", args.name))?;
    ctx.client.delete_profile(args.name.clone()).await?;
    if ctx.args.json {
        return print_json(&serde_json::json!({"deleted": args.name}));
    }
    Ok(())
}

pub async fn set_profile_rule(args: &ProfileRuleArgs, ctx: CliContext<'_>) -> Result<()> {
    let profile = ctx
        .client
        .get_profile(Some(args.name.clone()))
        .await?
        .with_context(|| format!("Profile '{}' not found", args.name))?;
    let rule = args.rule();
    let message = if rule.is_some() {
        "Profile rule set"
    } else {
        "Profile rule cleared"
    };
    let has_rule = rule.is_some();
    ctx.client
        .set_profile_rule(args.name.clone(), rule, profile.hooks)
        .await?;
    if ctx.args.json {
        return print_json(&serde_json::json!({"profile": args.name, "rule": has_rule}));
    }
    println!("{message}");
    Ok(())
}

pub async fn current_auto_switch(_: &ProfileAutoSwitchArgs, ctx: CliContext<'_>) -> Result<()> {
    let auto_switch = ctx.client.list_profiles(false).await?.auto_switch;
    if ctx.args.json {
        return print_json(&serde_json::json!({"auto_switch": auto_switch}));
    }
    if auto_switch {
        println!("enabled");
    } else {
        println!("disabled");
    }
    Ok(())
}

pub async fn set_auto_switch(
    _: &ProfileAutoSwitchArgs,
    ctx: CliContext<'_>,
    enable: bool,
) -> Result<()> {
    ctx.client.set_profile(None, enable).await?;
    if ctx.args.json {
        return print_json(&serde_json::json!({"auto_switch": enable}));
    }
    if enable {
        println!("enabled");
    } else {
        println!("disabled");
    }
    Ok(())
}

pub async fn detach(ctx: CliContext<'_>) -> Result<()> {
    let id = ctx
        .args
        .gpu_id
        .as_deref()
        .context("`--gpu-id` must be passed explicitly for detaching")?;
    let name = ctx.name_for_id(id).await?;
    ctx.client.detach(id).await?;

    if ctx.args.json {
        return print_json(&serde_json::json!({"gpu": id, "name": name, "detached": true}));
    }
    if let Some(name) = name {
        println!("Detached GPU '{id}' ({name})");
    } else {
        println!("Detached GPU '{id}'");
    }

    Ok(())
}

pub async fn reattach(ctx: CliContext<'_>) -> Result<()> {
    let id = ctx
        .args
        .gpu_id
        .as_deref()
        .context("`--gpu-id` must be passed explicitly for reattaching")?;
    ctx.client.reattach(id).await?;

    let name = ctx.name_for_id(id).await?;

    if ctx.args.json {
        return print_json(&serde_json::json!({"gpu": id, "name": name, "detached": false}));
    }
    if let Some(name) = name {
        println!("Reattached GPU '{id}' ({name})");
    } else {
        println!("Reattached GPU '{id}'");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;
    use lact_schema::{NvidiaClockOffset, NvidiaClocksTable, NvidiaVoltageBoost};

    fn table() -> NvidiaClocksTable {
        NvidiaClocksTable {
            gpu_offsets: IndexMap::from([(
                0,
                NvidiaClockOffset {
                    current: 100,
                    default: 0,
                    min: -1000,
                    max: 1000,
                },
            )]),
            mem_offsets: IndexMap::from([(
                2,
                NvidiaClockOffset {
                    current: 500,
                    default: 0,
                    min: -2000,
                    max: 3000,
                },
            )]),
            gpu_clock_range: Some((210, 2257)),
            vram_clock_range: Some((405, 7501)),
            voltage_boost: Some(NvidiaVoltageBoost {
                current: 0,
                default: 0,
                min: 0,
                max: 100,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn nvidia_pstates_lines_format_ranges() {
        let lines = nvidia_pstates_lines(&table());
        assert!(lines.contains(&"Core P0: current +100 MHz, range -1000..1000 MHz".to_owned()));
        assert!(lines.contains(&"Memory P2: current +500 MHz, range -2000..3000 MHz".to_owned()));
        assert!(lines.contains(&"Core clock range: 210-2257 MHz".to_owned()));
        assert!(lines.contains(&"Memory clock range: 405-7501 MHz".to_owned()));
        assert!(lines.contains(&"Voltage boost: current 0%, range 0..100%".to_owned()));
    }

    #[test]
    fn upstream_snapshot_domains_are_visible_without_duplicate_rows() {
        let mut table = table();
        let domains = lact_schema::NvidiaClockDomains {
            xbar_clock_offset: Some(NvidiaClockOffset {
                current: 25,
                min: -1000,
                max: 1000,
                default: 0,
            }),
            ..Default::default()
        };
        table.clock_domains = Some(domains);
        let lines = nvidia_pstates_lines(&table);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("XBAR (ID 1): +25 MHz"))
        );
        assert!(table.clock_domain_offsets.is_empty());
        table
            .clock_domain_offsets
            .push(lact_schema::NvidiaClockDomainOffset {
                domain: 1,
                name: "XBAR".into(),
                freq: NvidiaClockOffset {
                    current: 50,
                    min: -500,
                    max: 500,
                    default: 0,
                },
                voltage: None,
            });
        let lines = nvidia_pstates_lines(&table);
        assert_eq!(lines.iter().filter(|line| line.contains("XBAR")).count(), 1);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("XBAR (ID 1): +50 MHz"))
        );
    }

    #[test]
    fn power_level_labels() {
        assert_eq!(power_level_label(PowerLevelId::Index(2)), "P2");
        assert_eq!(power_level_label(PowerLevelId::Sleep), "S");
    }
}
