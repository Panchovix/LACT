use super::{
    gpu_controller::{DynGpuController, GpuController, common::fan_control::FanCurveExt},
    profiles::ProfileWatcherCommand,
    restart::{self, Handoff},
    system::{self},
};
#[cfg(feature = "display-info")]
use crate::server::display;
use crate::system::{
    polkit::{self, PolkitWrapper},
    run_command,
};
use crate::{
    bindings::intel::IntelDrm,
    config::Config,
    server::{
        ClientContext,
        gpu_controller::{build_controller_info, init_controller},
        profiles,
        system::DAEMON_VERSION,
    },
};
use amdgpu_sysfs::gpu_handle::{
    PerformanceLevel, PowerLevelKind, power_profile_mode::PowerProfileModesTable,
};
use anyhow::{Context, anyhow, bail};
use futures::FutureExt;
use lact_schema::{
    ClocksInfo, DeviceApiInfo, DeviceInfo, DeviceListEntry, DeviceStats, DisplaysInfo,
    FanControlMode, FanOptions, GpuPciInfo, PmfwOptions, PowerStates, ProcessList, ProfileRule,
    ProfileWatcherState, ProfilesInfo,
    config::{
        FanControlSettings, FanCurve, GpuConfig, Profile, ProfileHooks, default_fan_static_speed,
    },
    default_fan_curve,
    request::{ClockspeedType, ConfirmCommand, ProfileBase, SetClocksCommand},
};
use libflate::gzip;
use nix::libc;
use pciid_parser::Database;
use serde::Serialize;
use serde_json::json;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    env,
    fs::{self, File, Permissions},
    io::{BufWriter, Cursor, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};
use tokio::{
    process::Command,
    select,
    sync::{Mutex, OwnedMutexGuard, RwLock, RwLockReadGuard, mpsc, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};
use tracing::{debug, error, info, trace, warn};
use zbus_polkit::policykit1;

const CONTROLLERS_LOAD_RETRY_ATTEMPTS: u8 = 5;
const CONTROLLERS_LOAD_RETRY_INTERVAL: u64 = 3;

const PROFILE_WATCHER_EXIT_TIMEOUT: Duration = Duration::from_secs(1);

const SNAPSHOT_GLOBAL_PATHS: &[&str] = &[
    "/sys/module/amdgpu/parameters",
    "/etc/lact/config.yaml",
    "/run/host/root/etc/lact/config.yaml",
    "/proc/version",
    "/proc/cmdline",
    "/sys/class/kfd/kfd",
    "/etc/os-release",
];
const SNAPSHOT_EXCLUDED_FILENAME_PREFIXES: &[&str] = &[
    "serial_number",
    "autosuspend_delay_ms",
    "new_device",
    "delete_device",
    "remove",
    "rescan",
    "reset",
    "rom",
    "resource",
    "i2c",
    "drm",
    "graphics",
    "pcie_bw",
    "msi_irqs",
    "mtd",
    "intel_pmt",
];
const CONFIG_RESET_CMDLINE_ARG: &str = "lact-reset";

type ProfileHolds = Rc<RefCell<Vec<(u64, Rc<str>, mpsc::Sender<()>)>>>;
type ProfileHoldSnapshot = Rc<RefCell<Option<(Option<Rc<str>>, bool)>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cleanup {
    Stop,
    Restart,
    ProfileSwitch,
}

enum GpuConfigReset {
    Clocks,
    Pmfw,
}

struct GpuConfigChange {
    id: String,
    previous_config: Option<GpuConfig>,
    new_config: GpuConfig,
    apply_timer: u64,
    reset: Option<GpuConfigReset>,
}

#[derive(Clone)]
pub struct Handler {
    pub config: Rc<RwLock<Config>>,
    gpu_controllers: Rc<RwLock<BTreeMap<String, DynGpuController>>>,
    confirm_config_tx: Rc<RefCell<Option<oneshot::Sender<ConfirmCommand>>>>,
    config_operation: Arc<Mutex<()>>,
    reload_failed: Rc<Cell<bool>>,
    pub config_last_saved: Rc<Cell<Instant>>,
    profile_watcher_tx: Rc<RefCell<Option<mpsc::Sender<ProfileWatcherCommand>>>>,
    pub profile_watcher_state: Rc<RefCell<Option<ProfileWatcherState>>>,
    profile_watcher_join_handle: Rc<RefCell<Option<JoinHandle<()>>>>,
    profile_holds: ProfileHolds,
    profile_hold_snapshot: ProfileHoldSnapshot,
    next_hold_cookie: Rc<Cell<u64>>,
    polkit_wrapper: Option<PolkitWrapper>,
    ignored_gpu_ids: Rc<RwLock<Vec<String>>>,
    reload_tx: Rc<mpsc::Sender<Duration>>,
}

impl<'a> Handler {
    pub async fn new(
        config: Config,
        polkit_wrapper: Option<PolkitWrapper>,
        handoff: Handoff,
    ) -> anyhow::Result<Self> {
        let base_path = drm_base_path();
        let pci_db = read_pci_db();

        Self::with_base_path(&base_path, config, &pci_db, polkit_wrapper, handoff).await
    }

    pub(crate) async fn with_base_path(
        base_path: &Path,
        mut config: Config,
        pci_db: &Database,
        polkit_proxy: Option<PolkitWrapper>,
        handoff: Handoff,
    ) -> anyhow::Result<Self> {
        let mut controllers = BTreeMap::new();

        // Sometimes LACT starts too early in the boot process, before the sysfs is initialized.
        // For such scenarios there is a retry logic when no GPUs were found,
        // or if some of the PCI devices don't have a drm entry yet.
        for i in 1..=CONTROLLERS_LOAD_RETRY_ATTEMPTS {
            controllers = load_controllers(base_path, pci_db, &[], &config)?;

            let mut should_retry = false;

            if controllers.is_empty() {
                warn!("no GPUs were found");
                should_retry = true;
            }

            if should_retry {
                info!(
                    "retrying in {CONTROLLERS_LOAD_RETRY_INTERVAL}s (attempt {i}/{CONTROLLERS_LOAD_RETRY_ATTEMPTS})"
                );
                sleep(Duration::from_secs(CONTROLLERS_LOAD_RETRY_INTERVAL)).await;
            } else {
                break;
            }
        }
        info!("initialized {} GPUs", controllers.len());

        match fs::read_to_string("/proc/cmdline") {
            Ok(cmdline) => {
                if cmdline
                    .split_ascii_whitespace()
                    .any(|item| item == CONFIG_RESET_CMDLINE_ARG)
                {
                    // Save old config in a different file
                    let datetime = jiff::ZonedDateTime::now().strftime("%Y%m%d-%H%M%S");
                    let backup_filename = format!("config.reset-{datetime}.yaml");

                    if let Err(err) =
                        config.save_with_name(&Cell::new(Instant::now()), &backup_filename)
                    {
                        error!("could not back up old config: {err:#}");
                    }

                    info!(
                        "detected reset boot argument, resetting config (old config backed up to {backup_filename})"
                    );
                    config = Config::default();
                    if let Err(err) = config.save(&Cell::new(Instant::now())) {
                        error!("could not save config: {err:#}");
                    }
                }
            }
            Err(err) => {
                warn!("could not read kernel cmdline: {err}");
            }
        }

        let original_config_version = config.version;
        config.migrate_versions(&controllers);
        if config.version != original_config_version {
            config.save(&Cell::new(Instant::now()))?;
        }

        let (reload_tx, reload_rx) = mpsc::channel(16);

        let handler = Self {
            gpu_controllers: Rc::new(RwLock::new(controllers)),
            config: Rc::new(RwLock::new(config)),
            confirm_config_tx: Rc::new(RefCell::new(None)),
            config_operation: Arc::new(Mutex::new(())),
            reload_failed: Rc::new(Cell::new(false)),
            config_last_saved: Rc::new(Cell::new(Instant::now())),
            profile_watcher_tx: Rc::new(RefCell::new(None)),
            profile_watcher_state: Rc::new(RefCell::new(None)),
            profile_watcher_join_handle: Rc::new(RefCell::new(None)),
            profile_holds: Rc::new(RefCell::new(Vec::new())),
            profile_hold_snapshot: Rc::new(RefCell::new(None)),
            next_hold_cookie: Rc::new(Cell::new(1)),
            polkit_wrapper: polkit_proxy,
            ignored_gpu_ids: Rc::new(RwLock::new(Vec::new())),
            reload_tx: Rc::new(reload_tx),
        };

        if let Err(err) = handler.apply_startup(handoff).await {
            error!("could not apply config: {err:#}");
        }

        if let Some(profile_name) = &handler.config.read().await.current_profile {
            info!("using profile '{profile_name}'");
        }

        if handler.config.read().await.auto_switch_profiles {
            handler.start_profile_watcher().await;
        }

        tokio::task::spawn_local(handle_reload_events(handler.clone(), reload_rx));

        // Eagerly release memory
        // `load_controllers` allocates and deallocates the entire PCI ID database,
        // this tells the os to release it right away, lowering measured memory usage (the actual usage is low regardless as it was already deallocated)
        #[cfg(target_env = "gnu")]
        unsafe {
            libc::malloc_trim(0);
        }

        Ok(handler)
    }

    async fn apply_startup(&self, handoff: Handoff) -> anyhow::Result<()> {
        if handoff.is_empty()
            || !self
                .config
                .read()
                .await
                .daemon
                .preserve_gpu_settings_on_restart
        {
            return self.apply_current_config().await;
        }
        let _operation = self.try_config_operation()?;
        let config = self.config.read().await;
        let controllers = self.gpu_controllers.read().await;
        let mut resumed = HashSet::new();
        for (id, state) in handoff {
            if let Some(controller) = controllers.get(&id)
                && controller.accept_restart_state(state)
            {
                info!("received restart state for {id}");
                resumed.insert(id);
            } else {
                warn!("ignoring restart state for a missing or changed GPU {id}");
            }
        }
        reconcile_controllers(&controllers, &config, false, &resumed).await
    }

    pub async fn apply_current_config(&self) -> anyhow::Result<()> {
        let _operation = self.try_config_operation()?;
        self.apply_current_config_inner().await
    }

    fn ensure_controllers_available(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.reload_failed.get(),
            "GPU reload panicked; hardware state may be incomplete. Restart LACT manually before accessing GPU controls"
        );
        Ok(())
    }

    fn try_config_operation(&self) -> anyhow::Result<OwnedMutexGuard<()>> {
        self.ensure_controllers_available()?;
        self.config_operation.clone().try_lock_owned().map_err(|_| {
            anyhow!(
                "There is a configuration operation or unconfirmed configuration change pending"
            )
        })
    }

    async fn apply_current_config_inner(&self) -> anyhow::Result<()> {
        self.ensure_controllers_available()?;
        let config = self.config.read().await;
        let controllers = self.gpu_controllers.read().await;
        apply_config_to_controllers(&controllers, &config).await
    }

    /// A deferred snapshot is saved again because confirmation may have overwritten its file.
    pub(crate) async fn reload_config(&self, new_config: Config) -> anyhow::Result<()> {
        let (_operation, deferred) = match self.config_operation.clone().try_lock_owned() {
            Ok(operation) => (operation, false),
            Err(_) => (self.config_operation.clone().lock_owned().await, true),
        };
        self.ensure_controllers_available()?;
        {
            let mut config = self.config.write().await;
            *config = new_config;
            if deferred {
                config.save(&self.config_last_saved)?;
            }
        }
        self.apply_current_config_inner().await
    }

    pub async fn notify_reload_gpus(&self, accum_interval: Duration) {
        // The device event and resume listeners call this and must survive a
        // reload loop that ended.
        if let Err(err) = self.reload_tx.send(accum_interval).await {
            error!("GPU reload loop is not running, dropping reload request: {err}");
        }
    }

    async fn reload_gpus(&self) {
        let _operation = self.config_operation.clone().lock_owned().await;
        self.reload_gpus_inner().await;
    }

    async fn reload_gpus_inner(&self) {
        self.reload_gpus_from(&drm_base_path()).await;
    }

    async fn reload_gpus_from(&self, base_path: &Path) {
        self.reload_gpus_with(|config, detached_ids| {
            let pci_db = read_pci_db();
            load_controllers(base_path, &pci_db, detached_ids, config)
        })
        .await;
    }

    // The caller reserves config_operation. Injecting discovery also lets tests
    // exercise reload failures without enumerating sysfs or initializing drivers.
    async fn reload_gpus_with(
        &self,
        discover: impl FnOnce(&Config, &[String]) -> anyhow::Result<BTreeMap<String, DynGpuController>>,
    ) {
        if let Err(err) = self.ensure_controllers_available() {
            error!("skipping GPU reload: {err:#}");
            return;
        }
        let mut controllers_guard = self.gpu_controllers.write().await;
        let config = self.config.read().await;
        let detached_ids = self.ignored_gpu_ids.read().await;

        // Ordinary discovery errors leave the old map intact. A panic may also
        // poison global driver/library state, so only ordinary errors are retryable.
        let discovered =
            std::panic::catch_unwind(AssertUnwindSafe(|| discover(&config, &detached_ids)));
        let new_controllers = match discovered {
            Ok(Ok(controllers)) => controllers,
            Ok(Err(err)) => {
                error!("could not load GPU controllers: {err:#}");
                return;
            }
            Err(_) => {
                self.reload_failed.set(true);
                error!(
                    "GPU discovery panicked; keeping existing controllers and ownership untouched. GPU access disabled until LACT is restarted manually"
                );
                return;
            }
        };
        info!(
            "GPU list reloaded with {} devices, reapplying configuration",
            new_controllers.len()
        );

        let result = AssertUnwindSafe(async {
            for (id, old_controller) in controllers_guard.iter() {
                if let Err(err) = old_controller.prepare_reset().await {
                    error!("could not recover controller before reload: {err:#}");
                    release_fan_control(id, old_controller.as_ref()).await;
                    continue;
                }
                if let Err(err) = old_controller.reset_clocks() {
                    error!("could not reset clocks before controller cleanup: {err:#}");
                    release_fan_control(id, old_controller.as_ref()).await;
                    continue;
                }
                old_controller.cleanup().await;
            }
            *controllers_guard = new_controllers;
            if let Err(err) = apply_config_to_controllers(&controllers_guard, &config).await {
                error!("could not reapply config: {err:#}");
            } else {
                info!("configuration applied");
            }
        })
        .catch_unwind()
        .await;
        if result.is_err() {
            // Rust locks are released by unwinding, but device state and controller
            // caches may already have changed. Never retry writes on that state.
            self.reload_failed.set(true);
            error!("GPU reload panicked; GPU access disabled until LACT is restarted manually");
            release_all_fans(&controllers_guard).await;
        }
    }

    async fn stop_profile_watcher(&self) {
        let tx = self.profile_watcher_tx.borrow_mut().take();
        let join_handle = self.profile_watcher_join_handle.borrow_mut().take();
        if let (Some(existing_stop_notify), Some(join_handle)) = (tx, join_handle) {
            let _ = existing_stop_notify.send(ProfileWatcherCommand::Stop).await;
            let _ = join_handle.await;
        }
    }

    pub async fn start_profile_watcher(&self) {
        let _operation = self.config_operation.clone().lock_owned().await;
        if let Err(err) = self.ensure_controllers_available() {
            error!("cannot start profile watcher: {err:#}");
            return;
        }
        self.start_profile_watcher_inner().await;
    }

    async fn start_profile_watcher_inner(&self) {
        self.stop_profile_watcher().await;

        let (profile_watcher_tx, profile_watcher_rx) = mpsc::channel(5);
        *self.profile_watcher_tx.borrow_mut() = Some(profile_watcher_tx);
        *self.profile_watcher_join_handle.borrow_mut() = Some(tokio::task::spawn_local(
            profiles::run_watcher(self.clone(), profile_watcher_rx),
        ));
        info!("started new profile watcher");
    }

    async fn edit_gpu_config<F: FnOnce(&mut GpuConfig)>(
        &self,
        id: String,
        f: F,
    ) -> anyhow::Result<u64> {
        let operation = self.try_config_operation()?;
        self.edit_gpu_config_reserved(id, f, operation).await
    }

    async fn edit_gpu_config_reserved<F: FnOnce(&mut GpuConfig)>(
        &self,
        id: String,
        f: F,
        operation: OwnedMutexGuard<()>,
    ) -> anyhow::Result<u64> {
        self.edit_gpu_config_prepared(id, f, operation, None).await
    }

    async fn edit_gpu_config_prepared<F: FnOnce(&mut GpuConfig)>(
        &self,
        id: String,
        f: F,
        operation: OwnedMutexGuard<()>,
        reset: Option<GpuConfigReset>,
    ) -> anyhow::Result<u64> {
        let (previous_config, apply_timer) = {
            let config = self.config.read().await;
            let apply_timer = config.apply_settings_timer;
            let gpu_config = config.gpus()?.get(&id).cloned();
            (gpu_config, apply_timer)
        };

        let mut new_config = previous_config.clone().unwrap_or_default();
        f(&mut new_config);

        // Once native application begins, an RPC cancellation must not release ownership.
        let handler = self.clone();
        let (tx, rx) = oneshot::channel();
        tokio::task::spawn_local(async move {
            let result = handler
                .apply_config_change(
                    GpuConfigChange {
                        id,
                        previous_config,
                        new_config,
                        apply_timer,
                        reset,
                    },
                    operation,
                )
                .await;
            let _ = tx.send(result);
        });
        rx.await
            .context("Configuration operation was interrupted")?
    }

    async fn apply_config_change(
        &self,
        change: GpuConfigChange,
        operation: OwnedMutexGuard<()>,
    ) -> anyhow::Result<u64> {
        let GpuConfigChange {
            id,
            previous_config,
            new_config,
            apply_timer,
            reset,
        } = change;
        let controller = self.controller_by_id(&id).await?;

        let result = async {
            if reset.is_some() {
                controller.prepare_reset().await?;
            }
            match reset {
                Some(GpuConfigReset::Clocks) => controller.reset_clocks()?,
                Some(GpuConfigReset::Pmfw) => controller.reset_pmfw_settings(),
                None => (),
            }
            controller.apply_config(&new_config).await
        }
        .await;
        match result.or_else(accept_partial_apply) {
            Ok(()) => {
                self.config
                    .write()
                    .await
                    .gpus_mut()?
                    .insert(id.clone(), new_config);
                self.wait_config_confirm(id, previous_config, apply_timer, operation);

                Ok(apply_timer)
            }
            Err(apply_err) => {
                error!("could not apply settings: {apply_err:?}");
                match controller
                    .apply_config(&previous_config.unwrap_or_default())
                    .await
                    .or_else(accept_partial_apply)
                {
                    Ok(()) => Err(apply_err.context("Could not apply settings")),
                    Err(err) => Err(apply_err.context(err.context(
                        "Could not apply settings, and could not reset to previous settings",
                    ))),
                }
            }
        }
    }

    /// Should be called after applying new config without writing it
    fn wait_config_confirm(
        &self,
        id: String,
        previous_config: Option<GpuConfig>,
        apply_timer: u64,
        operation: OwnedMutexGuard<()>,
    ) {
        let (tx, rx) = oneshot::channel();
        *self.confirm_config_tx.borrow_mut() = Some(tx);

        let handler = self.clone();

        tokio::task::spawn_local(async move {
            let confirm = tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(apply_timer)) => {
                    info!("no confirmation received, reverting settings");
                    false
                }
                result = rx => matches!(result, Ok(ConfirmCommand::Confirm)),
            };

            let saved = if confirm {
                info!("saving updated config");
                match handler.config.read().await.save(&handler.config_last_saved) {
                    Ok(()) => true,
                    Err(err) => {
                        error!("could not save updated config, reverting: {err:#}");
                        false
                    }
                }
            } else {
                false
            };

            if !saved {
                {
                    let mut config_guard = handler.config.write().await;
                    match config_guard.gpus_mut() {
                        Ok(gpus) => match &previous_config {
                            Some(config) => {
                                gpus.insert(id.clone(), config.clone());
                            }
                            None => {
                                gpus.shift_remove(&id);
                            }
                        },
                        Err(err) => error!("could not revert config: {err}"),
                    }
                }
                match handler.controller_by_id(&id).await {
                    Ok(controller) => {
                        if let Err(err) = controller
                            .apply_config(&previous_config.unwrap_or_default())
                            .await
                            .or_else(accept_partial_apply)
                        {
                            error!("could not revert settings: {err:#}");
                        }
                    }
                    Err(err) => error!("could not find controller during revert: {err:#}"),
                }
            }

            match handler.confirm_config_tx.try_borrow_mut() {
                Ok(mut guard) => *guard = None,
                Err(err) => error!("{err}"),
            }
            drop(operation);
        });
    }

    async fn controller_by_id(
        &self,
        id: &str,
    ) -> anyhow::Result<RwLockReadGuard<'_, dyn GpuController>> {
        self.ensure_controllers_available()?;
        let guard = self.gpu_controllers.read().await;
        self.ensure_controllers_available()?;
        RwLockReadGuard::try_map(guard, |controllers| controllers.get(id).map(Box::as_ref))
            .map_err(|_| anyhow!("Controller '{id}' not found"))
    }

    pub async fn list_devices(&'a self) -> Vec<DeviceListEntry> {
        let mut entries = Vec::new();

        let controllers = self.gpu_controllers.read().await;
        if self.reload_failed.get() {
            return entries;
        }

        for (id, controller) in controllers.iter() {
            entries.push(DeviceListEntry {
                id: id.to_owned(),
                name: controller.friendly_name(),
                device_type: controller.device_type(),
            });
        }

        entries
    }

    pub async fn get_device_info(
        &'a self,
        id: &str,
        include_api_info: Option<bool>,
    ) -> anyhow::Result<DeviceInfo> {
        self.ensure_controllers_available()?;
        let controllers = self.gpu_controllers.read().await;
        self.ensure_controllers_available()?;
        let controller = controllers
            .get(id)
            .ok_or_else(|| anyhow!("Controller '{id}' not found"))?;

        let unique_vendor = controller_vendor_is_unique(controller, id, &controllers);
        let include_api_info = include_api_info.unwrap_or(true);

        Ok(controller.get_info(unique_vendor, include_api_info).await)
    }

    pub async fn get_device_api_info(&'a self, id: &str) -> anyhow::Result<DeviceApiInfo> {
        self.ensure_controllers_available()?;
        let controllers = self.gpu_controllers.read().await;
        self.ensure_controllers_available()?;
        let controller = controllers
            .get(id)
            .ok_or_else(|| anyhow!("Controller '{id}' not found"))?;

        let unique_vendor = controller_vendor_is_unique(controller, id, &controllers);

        Ok(controller.get_api_info(unique_vendor).await)
    }

    pub async fn get_gpu_stats(&'a self, id: &str) -> anyhow::Result<DeviceStats> {
        let config = self.config.read().await;
        let gpu_config = config.gpus()?.get(id);
        Ok(self.controller_by_id(id).await?.get_stats(gpu_config))
    }

    pub async fn get_clocks_info(&'a self, id: &str) -> anyhow::Result<ClocksInfo> {
        let config = self.config.read().await;
        let gpu_config = config.gpus()?.get(id);
        self.controller_by_id(id).await?.get_clocks_info(gpu_config)
    }

    #[cfg(feature = "display-info")]
    pub async fn get_displays_info(&'a self, id: &str) -> anyhow::Result<DisplaysInfo> {
        let controller = self.controller_by_id(id).await?;
        let common = controller.controller_info();

        let mut info = display::get_base_displays_info(&common.sysfs_path)?;
        if let Err(err) = controller.populate_displays_info(&mut info) {
            warn!("failed to populate displays info: {err:#}");
        }

        Ok(info)
    }

    #[cfg(not(feature = "display-info"))]
    #[expect(clippy::unused_async)]
    pub async fn get_displays_info(&'a self, _id: &str) -> anyhow::Result<DisplaysInfo> {
        Err(anyhow!("Daemon is compiled without display info support"))
    }

    pub async fn set_fan_control(&'a self, opts: FanOptions<'_>) -> anyhow::Result<u64> {
        let operation = self.try_config_operation()?;
        let settings = {
            let config_guard = self.config.read().await;
            let gpu_config = config_guard
                .gpus()?
                .get(opts.id)
                .cloned()
                .unwrap_or_default();

            match opts.mode {
                Some(mode) => match mode {
                    FanControlMode::Static => {
                        if matches!(opts.static_speed, Some(speed) if !(0.0..=1.0).contains(&speed))
                        {
                            return Err(anyhow!("static speed value out of range"));
                        }

                        if let Some(mut existing_settings) = gpu_config.fan_control_settings.clone()
                        {
                            existing_settings.mode = mode;
                            if let Some(static_speed) = opts.static_speed {
                                existing_settings.static_speed = Some(static_speed);
                            } else if existing_settings.static_speed.is_none() {
                                existing_settings.static_speed = Some(default_fan_static_speed());
                            }
                            Some(existing_settings)
                        } else {
                            Some(FanControlSettings {
                                mode,
                                static_speed: Some(
                                    opts.static_speed.unwrap_or_else(default_fan_static_speed),
                                ),
                                ..Default::default()
                            })
                        }
                    }
                    FanControlMode::Curve => {
                        if let Some(mut existing_settings) = gpu_config.fan_control_settings.clone()
                        {
                            existing_settings.mode = mode;
                            if let Some(change_threshold) = opts.change_threshold {
                                existing_settings.change_threshold = Some(change_threshold);
                            }
                            if let Some(spindown_delay) = opts.spindown_delay_ms {
                                existing_settings.spindown_delay_ms = Some(spindown_delay);
                            }

                            if let Some(raw_curve) = opts.curve {
                                let curve = FanCurve(raw_curve);
                                curve.validate()?;
                                existing_settings.curve = Some(curve);
                            } else if existing_settings.curve.is_none() {
                                existing_settings.curve = Some(FanCurve(default_fan_curve()));
                            }
                            Some(existing_settings)
                        } else {
                            let curve = FanCurve(opts.curve.unwrap_or_else(default_fan_curve));
                            curve.validate()?;
                            Some(FanControlSettings {
                                mode,
                                curve: Some(curve),
                                change_threshold: opts.change_threshold,
                                spindown_delay_ms: opts.spindown_delay_ms,
                                ..Default::default()
                            })
                        }
                    }
                },
                None => None,
            }
        };

        self.edit_gpu_config_reserved(
            opts.id.to_owned(),
            |config| {
                config.fan_control_enabled = opts.enabled;
                if let Some(settings) = settings {
                    config.fan_control_settings = Some(settings);
                }
                config.pmfw_options = opts.pmfw;
            },
            operation,
        )
        .await
        .context("Failed to edit GPU config")
    }

    pub async fn reset_pmfw(&self, id: &str) -> anyhow::Result<u64> {
        let operation = self.try_config_operation()?;
        info!("Resetting PMFW settings");
        self.edit_gpu_config_prepared(
            id.to_owned(),
            |config| {
                config.pmfw_options = PmfwOptions::default();
            },
            operation,
            Some(GpuConfigReset::Pmfw),
        )
        .await
        .context("Failed to edit GPU config and reset pmfw")
    }

    pub async fn set_power_cap(&'a self, id: &str, maybe_cap: Option<f64>) -> anyhow::Result<u64> {
        self.edit_gpu_config(id.to_owned(), |gpu_config| {
            gpu_config.power_cap = maybe_cap;
        })
        .await
        .context("Failed to edit GPU config and set power cap")
    }

    pub async fn get_power_states(&self, id: &str) -> anyhow::Result<PowerStates> {
        let config = self.config.read().await;
        let gpu_config = config.gpus()?.get(id);

        let states = self
            .controller_by_id(id)
            .await?
            .get_power_states(gpu_config);
        Ok(states)
    }

    pub async fn set_performance_level(
        &self,
        id: &str,
        level: PerformanceLevel,
    ) -> anyhow::Result<u64> {
        self.edit_gpu_config(id.to_owned(), |gpu_config| {
            gpu_config.performance_level = Some(level);

            if level != PerformanceLevel::Manual {
                gpu_config.power_states.clear();
            }
        })
        .await
        .context("Failed to edit GPU config and set performance level")
    }

    pub async fn set_clocks_value(
        &self,
        id: &str,
        command: SetClocksCommand,
    ) -> anyhow::Result<u64> {
        let operation = self.try_config_operation()?;
        let reset =
            matches!(command.r#type, ClockspeedType::Reset).then_some(GpuConfigReset::Clocks);

        self.edit_gpu_config_prepared(
            id.to_owned(),
            |gpu_config| {
                gpu_config
                    .clocks_configuration
                    .apply_clocks_command(&command);
            },
            operation,
            reset,
        )
        .await
        .context("Failed to edit GPU config and set clocks value")
    }

    pub async fn batch_set_clocks_value(
        &self,
        id: &str,
        commands: Vec<SetClocksCommand>,
    ) -> anyhow::Result<u64> {
        self.edit_gpu_config(id.to_owned(), |gpu_config| {
            for command in commands {
                gpu_config
                    .clocks_configuration
                    .apply_clocks_command(&command);
            }
        })
        .await
        .context("Failed to edit GPU config and batch set clocks")
    }

    pub async fn get_power_profile_modes(
        &self,
        id: &str,
    ) -> anyhow::Result<PowerProfileModesTable> {
        let modes_table = self.controller_by_id(id).await?.get_power_profile_modes()?;
        Ok(modes_table)
    }

    pub async fn set_power_profile_mode(
        &self,
        id: &str,
        index: Option<u16>,
        custom_heuristics: Vec<Vec<Option<i32>>>,
    ) -> anyhow::Result<u64> {
        self.edit_gpu_config(id.to_owned(), |gpu_config| {
            gpu_config.power_profile_mode_index = index;
            gpu_config.custom_power_profile_mode_hueristics = custom_heuristics;
        })
        .await
        .context("Failed to edit GPU config and set power profile mode")
    }

    pub async fn set_enabled_power_states(
        &self,
        id: &str,
        kind: PowerLevelKind,
        enabled_states: Vec<u8>,
    ) -> anyhow::Result<u64> {
        self.edit_gpu_config(id.to_owned(), |gpu| {
            if enabled_states.is_empty() {
                gpu.power_states.shift_remove(&kind);
            } else {
                gpu.power_states.insert(kind, enabled_states);
            }
        })
        .await
        .context("Failed to edit GPU config and set enabled power states")
    }

    pub async fn vbios_dump(&self, id: &str) -> anyhow::Result<Vec<u8>> {
        self.controller_by_id(id).await?.vbios_dump()
    }

    pub async fn generate_snapshot(&self) -> anyhow::Result<String> {
        self.ensure_controllers_available()?;
        let controllers = self.gpu_controllers.read().await;
        self.ensure_controllers_available()?;
        let datetime = jiff::ZonedDateTime::now().strftime("%Y%m%d-%H%M%S");
        let out_path = format!("/tmp/LACT-v{DAEMON_VERSION}-snapshot-{datetime}.tar.gz");

        let out_file = File::create_new(&out_path)
            .with_context(|| "Could not create output file at {out_path}")?;
        let out_writer = gzip::Encoder::new(BufWriter::new(out_file))
            .context("Could not create GZIP encoder")?;

        let mut archive = tar::Builder::new(out_writer);

        for path in SNAPSHOT_GLOBAL_PATHS {
            let path = Path::new(path);
            add_path_recursively(&mut archive, path, Path::new("/"))?;
        }

        for controller in controllers.values() {
            let controller_path = &controller.controller_info().sysfs_path;

            add_path_recursively(&mut archive, controller_path, controller_path)?;

            let card_path = controller_path.parent().unwrap();
            let card_files = fs::read_dir(card_path)
                .context("Could not read device dir")?
                .flatten();
            for card_entry in card_files {
                if let Ok(metadata) = card_entry.metadata()
                    && metadata.is_file()
                {
                    let full_path = controller_path.join(card_entry.path());
                    add_path_to_archive(&mut archive, &full_path)?;
                }
            }

            let gt_path = card_path.join("gt");
            if gt_path.exists() {
                add_path_recursively(&mut archive, &gt_path, card_path)?;
            }

            let gpu_od_path = controller_path.join("gpu_od");
            if gpu_od_path.exists() {
                add_path_recursively(&mut archive, &gpu_od_path, controller_path)?;
            }
        }

        let service_journal_output =
            run_command("journalctl", &["--no-hostname", "-u", "lactd", "-b"]).await;

        match service_journal_output {
            Ok(output) => {
                if !output.status.success() {
                    warn!("service log output has status code {}", output.status);
                }
                let mut header = tar::Header::new_gnu();
                header.set_size(output.stdout.len().try_into().unwrap());
                header.set_mode(0o755);
                header.set_cksum();

                archive
                    .append_data(&mut header, "lactd.log", Cursor::new(output.stdout))
                    .context("Could not write data to archive")?;
            }
            Err(err) => warn!("could not read service log: {err:#}"),
        }

        let system_info = system::info()
            .await
            .ok()
            .map(|info| serde_json::to_value(info).unwrap());

        let info = json!({
            "system_info": system_info,
            "devices": self.snapshot_device_info_from(&controllers).await,
        });
        let info_data = serde_json::to_vec_pretty(&info).unwrap();

        let mut info_header = tar::Header::new_gnu();
        info_header.set_size(info_data.len().try_into().unwrap());
        info_header.set_mode(0o755);
        info_header.set_cksum();

        archive.append_data(&mut info_header, "info.json", Cursor::new(info_data))?;

        if let Ok(clinfo_output) = Command::new("clinfo").arg("--json").output().await {
            let mut clinfo_header = tar::Header::new_gnu();
            clinfo_header.set_size(clinfo_output.stdout.len().try_into().unwrap());
            clinfo_header.set_mode(0o755);
            clinfo_header.set_cksum();

            archive.append_data(
                &mut clinfo_header,
                "clinfo.json",
                Cursor::new(clinfo_output.stdout),
            )?;
        }

        let mut writer = archive.into_inner().context("Could not finish archive")?;
        writer.flush().context("Could not flush output file")?;

        writer
            .finish()
            .into_result()
            .context("Could not finish GZIP archive")?
            .into_inner()?
            .set_permissions(Permissions::from_mode(0o775))
            .context("Could not set permissions on output file")?;

        Ok(out_path)
    }

    #[cfg(test)]
    pub(crate) async fn generate_snapshot_device_info(
        &self,
    ) -> BTreeMap<String, SnapshotDeviceInfo> {
        let controllers = self.gpu_controllers.read().await;
        if self.reload_failed.get() {
            return BTreeMap::new();
        }
        self.snapshot_device_info_from(&controllers).await
    }

    async fn snapshot_device_info_from(
        &self,
        controllers: &BTreeMap<String, DynGpuController>,
    ) -> BTreeMap<String, SnapshotDeviceInfo> {
        let config = self.config.read().await;

        let mut map = BTreeMap::new();

        for (id, controller) in controllers {
            let gpu_config = config.gpus().ok().and_then(|gpus| gpus.get(id));

            let unique_vendor = controller_vendor_is_unique(controller, id, controllers);

            let data = SnapshotDeviceInfo {
                pci_info: controller.controller_info().pci_info.clone(),
                info: controller.get_info(unique_vendor, true).await,
                stats: controller.get_stats(gpu_config),
                clocks_info: controller.get_clocks_info(gpu_config).ok(),
                power_profile_modes: controller.get_power_profile_modes().ok(),
                power_states: controller.get_power_states(gpu_config),
            };

            map.insert(id.clone(), data);
        }

        map
    }

    pub async fn list_profiles(&self, include_state: bool) -> ProfilesInfo {
        let watcher_state = if include_state {
            self.profile_watcher_state.borrow().as_ref().cloned()
        } else {
            None
        };

        let config = self.config.read().await;
        ProfilesInfo {
            profiles: config
                .profiles
                .iter()
                .map(|(name, profile)| (name.to_string(), profile.rule.clone()))
                .collect(),
            profile_hooks: config
                .profiles
                .iter()
                .map(|(name, profile)| (name.to_string(), profile.hooks.clone()))
                .collect(),
            current_profile: config.current_profile.as_ref().map(Rc::to_string),
            auto_switch: config.auto_switch_profiles,
            watcher_state,
        }
    }

    pub async fn get_profile(&self, name: Option<Rc<str>>) -> anyhow::Result<Option<Profile>> {
        let config = self.config.read().await;

        let profile = match name {
            Some(profile) => config.profiles.get(&profile).cloned(),
            None => Some(config.default_profile()),
        };
        Ok(profile)
    }

    pub async fn set_profile(
        &self,
        name: Option<Rc<str>>,
        auto_switch: bool,
    ) -> anyhow::Result<()> {
        let _operation = self.try_config_operation()?;
        if !self.profile_holds.borrow().is_empty() {
            bail!("Cannot change profile while a hold is active");
        }
        let switched = if auto_switch {
            self.start_profile_watcher_inner().await;
            Ok(())
        } else {
            self.stop_profile_watcher().await;
            self.set_current_profile_inner(name).await?
        };

        let mut config = self.config.write().await;
        config.auto_switch_profiles = auto_switch;
        config.save(&self.config_last_saved)?;

        switched
    }

    pub(super) async fn set_current_profile(&self, name: Option<Rc<str>>) -> anyhow::Result<()> {
        let _operation = self.try_config_operation()?;
        self.set_current_profile_inner(name).await?
    }

    /// The outer error means the profile did not change. The inner result
    /// reports GPU reconciliation or hook failures after the switch took effect,
    /// so callers still finish the transition and persist it before reporting.
    async fn set_current_profile_inner(
        &self,
        name: Option<Rc<str>>,
    ) -> anyhow::Result<anyhow::Result<()>> {
        let mut activation_hook = None;
        let mut deactivation_hook = None;
        {
            let config = self.config.read().await;
            // Make sure the profile exists
            if let Some(name) = &name {
                let new_profile = config.profile(name)?;
                activation_hook.clone_from(&new_profile.hooks.activated);
            }

            if let Some(old_profile) = &config.current_profile
                && let Some(old_profile) = config.profiles.get(old_profile)
            {
                deactivation_hook.clone_from(&old_profile.hooks.deactivated);
            }
        }

        self.cleanup_controllers(Cleanup::ProfileSwitch).await;
        self.config.write().await.current_profile = name;

        let reconciled = {
            let config = self.config.read().await;
            let controllers = self.gpu_controllers.read().await;
            reconcile_controllers(&controllers, &config, true, &HashSet::new()).await
        };

        let hooks = async {
            if let Some(deactivated) = &deactivation_hook {
                run_hook_command(deactivated).await?;
            }
            if let Some(activated) = &activation_hook {
                run_hook_command(activated).await?;
            }
            anyhow::Ok(())
        }
        .await;

        Ok(match (reconciled, hooks) {
            (Err(err), Err(hook_err)) => {
                Err(err.context(format!("Profile hook also failed: {hook_err:#}")))
            }
            (reconciled, hooks) => reconciled.and(hooks),
        })
    }

    pub async fn create_profile(
        &self,
        name: String,
        base: ProfileBase,
        ctx: &ClientContext,
    ) -> anyhow::Result<()> {
        let _operation = self.try_config_operation()?;
        {
            let mut config = self.config.write().await;
            if config.profiles.contains_key(name.as_str()) {
                bail!("Profile {name} already exists");
            }

            let profile = match base {
                ProfileBase::Empty => Profile::default(),
                ProfileBase::Default => config.default_profile(),
                ProfileBase::Profile(name) => config.profile(&name)?.clone(),
                ProfileBase::Provided(profile) => {
                    if !profile.hooks.is_empty() {
                        self.check_auth(
                            polkit::actions::PROFILE_HOOK,
                            "User was not authorized to set profile rule hooks",
                            ctx,
                        )
                        .await?;
                    }

                    profile
                }
            };
            config.profiles.insert(name.into(), profile);
            config.save(&self.config_last_saved)?;
        }

        let tx = self.profile_watcher_tx.borrow().clone();
        if let Some(tx) = tx {
            let _ = tx.send(ProfileWatcherCommand::Update).await;
        }

        Ok(())
    }

    pub async fn delete_profile(&self, name: String) -> anyhow::Result<()> {
        let _operation = self.try_config_operation()?;
        if self
            .profile_holds
            .borrow()
            .iter()
            .any(|(_, n, _)| n.as_ref() == name.as_str())
        {
            bail!("Cannot delete profile '{name}' while it is held");
        }
        let switched = if self.config.read().await.current_profile.as_deref() == Some(&name) {
            self.set_current_profile_inner(None).await?
        } else {
            Ok(())
        };
        self.config
            .write()
            .await
            .profiles
            .shift_remove(name.as_str());

        self.config.write().await.save(&self.config_last_saved)?;

        let tx = self.profile_watcher_tx.borrow().clone();
        if let Some(tx) = tx {
            let _ = tx.send(ProfileWatcherCommand::Update).await;
        }

        switched
    }

    pub async fn move_profile(&self, name: &str, new_position: usize) -> anyhow::Result<()> {
        let _operation = self.try_config_operation()?;
        {
            let mut config = self.config.write().await;

            let current_index = config
                .profiles
                .get_index_of(name)
                .with_context(|| format!("Profile {name} not found"))?;

            if new_position >= config.profiles.len() {
                bail!("Provided index is out of bounds");
            }

            config.profiles.move_index(current_index, new_position);
            config.save(&self.config_last_saved)?;
        }

        let tx = self.profile_watcher_tx.borrow().clone();
        if let Some(tx) = tx {
            let _ = tx.send(ProfileWatcherCommand::Update).await;
        }

        Ok(())
    }

    pub async fn rename_profile(&self, name: &str, new_name: String) -> anyhow::Result<()> {
        let _operation = self.try_config_operation()?;
        if self
            .profile_hold_snapshot
            .borrow()
            .as_ref()
            .and_then(|(profile, _)| profile.as_deref())
            == Some(name)
        {
            bail!("Cannot rename profile '{name}' while a hold needs it for restoration");
        }
        if self
            .profile_holds
            .borrow()
            .iter()
            .any(|(_, n, _)| n.as_ref() == name)
        {
            bail!("Cannot rename profile '{name}' while it is held");
        }

        {
            let mut config = self.config.write().await;

            if config.profiles.contains_key(new_name.as_str()) {
                bail!("Profile {new_name} already exists");
            }

            let (index, _, profile) = config
                .profiles
                .shift_remove_full(name)
                .with_context(|| format!("Profile {name} not found"))?;

            let new_name = Rc::<str>::from(new_name);
            config
                .profiles
                .shift_insert(index, new_name.clone(), profile);

            if config.current_profile.as_deref() == Some(name) {
                config.current_profile = Some(new_name);
            }

            config.save(&self.config_last_saved)?;
        }

        let tx = self.profile_watcher_tx.borrow().clone();
        if let Some(tx) = tx {
            let _ = tx.send(ProfileWatcherCommand::Update).await;
        }

        Ok(())
    }

    pub async fn set_profile_rule(
        &self,
        name: &str,
        rule: Option<ProfileRule>,
        hooks: ProfileHooks,
        ctx: &ClientContext,
    ) -> anyhow::Result<()> {
        let _operation = self.try_config_operation()?;
        if !hooks.is_empty() {
            self.check_auth(
                polkit::actions::PROFILE_HOOK,
                "User was not authorized to set profile rule hooks",
                ctx,
            )
            .await?;
        }

        {
            let mut config = self.config.write().await;
            let profile = config
                .profiles
                .get_mut(name)
                .with_context(|| format!("Profile {name} not found"))?;

            profile.rule = rule;
            profile.hooks = hooks;

            config.save(&self.config_last_saved)?;
        }

        let tx = self.profile_watcher_tx.borrow().clone();
        if let Some(tx) = tx {
            let _ = tx.send(ProfileWatcherCommand::Update).await;
        }

        Ok(())
    }

    pub async fn process_list(&self, id: &str) -> anyhow::Result<ProcessList> {
        self.controller_by_id(id).await?.process_list()
    }

    pub async fn get_gpu_config(&self, id: &str) -> anyhow::Result<Option<GpuConfig>> {
        let config = self.config.read().await;
        Ok(config.gpus()?.get(id).cloned())
    }

    pub async fn set_gpu_config(&self, id: &str, new_config: GpuConfig) -> anyhow::Result<u64> {
        self.edit_gpu_config(id.to_owned(), |config| *config = new_config)
            .await
    }

    pub fn evaluate_profile_rule(&self, rule: &ProfileRule) -> anyhow::Result<bool> {
        let profile_watcher_state_guard = self.profile_watcher_state.borrow();
        match profile_watcher_state_guard.as_ref() {
            Some(state) => Ok(profiles::profile_rule_matches(state, rule)),
            None => Err(anyhow!(
                "Automatic profile switching is not currently active"
            )),
        }
    }

    pub async fn detach_gpu(&self, gpu_id: &str) -> anyhow::Result<()> {
        let _operation = self.try_config_operation()?;
        let _ = self.controller_by_id(gpu_id).await?;

        self.ignored_gpu_ids.write().await.push(gpu_id.to_owned());
        self.reload_gpus_inner().await;

        Ok(())
    }

    pub async fn reattach_gpu(&self, gpu_id: &str) -> anyhow::Result<()> {
        let _operation = self.try_config_operation()?;
        self.ignored_gpu_ids.write().await.retain(|id| id != gpu_id);
        self.reload_gpus_inner().await;

        let _ = self.controller_by_id(gpu_id).await?;

        Ok(())
    }

    pub fn confirm_pending_config(&self, command: ConfirmCommand) -> anyhow::Result<()> {
        if let Some(tx) = self
            .confirm_config_tx
            .try_borrow_mut()
            .map_err(|err| anyhow!("{err}"))?
            .take()
        {
            tx.send(command)
                .map_err(|_| anyhow!("Could not confirm config"))
        } else {
            Err(anyhow!("No pending config changes"))
        }
    }

    pub async fn hold_profile(
        &self,
        name: String,
        disconnect_notify: std::sync::Arc<tokio::sync::Notify>,
    ) -> anyhow::Result<u64> {
        let _operation = self.try_config_operation()?;
        {
            let config = self.config.read().await;
            config.profile(&name)?;
        }

        // On the first hold, snapshot the current state and stop the watcher.
        if self.profile_holds.borrow().is_empty() {
            let (snapshot_profile, snapshot_auto_switch) = {
                let config = self.config.read().await;
                (config.current_profile.clone(), config.auto_switch_profiles)
            };
            self.config.write().await.auto_switch_profiles = false;
            self.stop_profile_watcher().await;
            *self.profile_hold_snapshot.borrow_mut() =
                Some((snapshot_profile, snapshot_auto_switch));
        }

        let name_rc: Rc<str> = Rc::from(name.as_str());

        let cookie = self.next_hold_cookie.get();
        self.next_hold_cookie.set(cookie + 1);

        let (release_tx, mut release_rx) = mpsc::channel::<()>(1);
        self.profile_holds
            .borrow_mut()
            .push((cookie, name_rc.clone(), release_tx));

        match self.set_current_profile_inner(Some(name_rc)).await {
            Ok(Ok(())) => (),
            // The held profile is active, so keep the hold that can restore the snapshot.
            Ok(Err(err)) => error!("profile hold {cookie} is active but incomplete: {err:#}"),
            Err(err) => {
                self.profile_holds
                    .borrow_mut()
                    .retain(|(c, _, _)| *c != cookie);
                if self.profile_holds.borrow().is_empty() {
                    self.profile_hold_snapshot.borrow_mut().take();
                }
                return Err(err);
            }
        }

        info!("profile hold {cookie} acquired for profile '{name}'");

        let handler = self.clone();
        tokio::task::spawn_local(async move {
            tokio::select! {
                () = disconnect_notify.notified() => {
                    debug!("connection for profile hold {cookie} dropped, auto-releasing");
                }
                _ = release_rx.recv() => {
                    return;
                }
            }
            if let Err(err) = handler.release_profile(cookie).await {
                error!("could not auto-release profile hold {cookie}: {err:#}");
            }
        });

        Ok(cookie)
    }

    pub async fn release_profile(&self, cookie: u64) -> anyhow::Result<()> {
        let _operation = self.config_operation.clone().lock_owned().await;
        self.ensure_controllers_available()?;
        let (idx, was_top) = {
            let holds = self.profile_holds.borrow();
            match holds.iter().rposition(|(c, _, _)| *c == cookie) {
                Some(idx) => (idx, idx == holds.len() - 1),
                None => bail!("Unknown profile hold cookie {cookie}"),
            }
        };

        let (_, _, release_tx) = self.profile_holds.borrow_mut().remove(idx);
        let _ = release_tx.send(()).await;

        info!("releasing profile hold {cookie}");

        if self.profile_holds.borrow().is_empty() {
            // Last hold released, restore the previous state.
            let (profile, auto_switch) = self
                .profile_hold_snapshot
                .borrow_mut()
                .take()
                .expect("snapshot missing while holds were active");

            // The snapshot is consumed, so finish restoring it even if a GPU fails.
            let switched = self.set_current_profile_inner(profile).await;

            if auto_switch {
                self.start_profile_watcher_inner().await;
            }

            let mut config = self.config.write().await;
            config.auto_switch_profiles = auto_switch;
            config.save(&self.config_last_saved)?;
            report_released_profile(cookie, switched)?;
        } else if was_top {
            // Active hold released, activate the hold beneath it.
            let target = self
                .profile_holds
                .borrow()
                .last()
                .map(|(_, name, _)| name.clone())
                .unwrap();
            report_released_profile(cookie, self.set_current_profile_inner(Some(target)).await)?;
        }

        Ok(())
    }

    pub async fn reset_config(&self) {
        let _operation = self.config_operation.clone().lock_owned().await;
        if let Err(err) = self.ensure_controllers_available() {
            error!("cannot reset configuration: {err:#}");
            return;
        }
        self.cleanup_inner().await;

        let mut config = self.config.write().await;
        config.clear();

        if let Err(err) = config.save(&self.config_last_saved) {
            error!("could not save config: {err:#}");
        }
    }

    pub async fn shutdown(&self, restart: bool) {
        self.shutdown_with(restart, restart::directory()).await;
    }

    async fn shutdown_with(&self, restart: bool, directory: Option<&Path>) {
        let _operation = self.config_operation.clone().lock_owned().await;
        if let Err(err) = timeout(PROFILE_WATCHER_EXIT_TIMEOUT, self.stop_profile_watcher()).await {
            error!("profile watcher cleanup timed out after {err}");
        }

        if restart
            && self
                .config
                .read()
                .await
                .daemon
                .preserve_gpu_settings_on_restart
            && !self.reload_failed.get()
        {
            let states: Handoff = self
                .gpu_controllers
                .read()
                .await
                .iter()
                .filter_map(|(id, gpu)| gpu.restart_state().map(|state| (id.clone(), state)))
                .collect();
            match directory
                .context("Missing systemd restart directory")
                .and_then(|path| restart::save(path, &states))
            {
                Ok(()) => info!(
                    "preserving NVIDIA settings for restart ({} clock records)",
                    states.len()
                ),
                Err(error) => error!(
                    "could not save restart data: {error:#}. Leaving NVIDIA settings in place without a handoff"
                ),
            }
            self.cleanup_controllers(Cleanup::Restart).await;
        } else {
            self.cleanup_inner().await;
        }
    }

    async fn cleanup_inner(&self) {
        if self.reload_failed.get() {
            let controllers = self.gpu_controllers.read().await;
            release_all_fans(&controllers).await;
            return;
        }
        self.cleanup_controllers(Cleanup::Stop).await;
    }

    async fn cleanup_controllers(&self, kind: Cleanup) {
        let disable_clocks_cleanup = self.config.read().await.daemon.disable_clocks_cleanup;

        let controllers = self.gpu_controllers.read().await;
        for (id, controller) in controllers.iter() {
            if kind == Cleanup::Restart && controller.controller_type() == "nvidia" {
                // Leave ownership and incomplete transactions with the helper.
                // A manual PWM must never outlive its controlling loop.
                release_fan_control(id, controller.as_ref()).await;
                continue;
            }
            if kind == Cleanup::ProfileSwitch && controller.supports_incremental_profile_switch() {
                continue;
            }
            if let Err(err) = controller.prepare_reset().await {
                error!("could not recover controller {id} before cleanup: {err:#}");
                release_fan_control(id, controller.as_ref()).await;
                continue;
            }
            if !disable_clocks_cleanup {
                debug!("resetting clocks table");
                if let Err(err) = controller.reset_clocks() {
                    error!("could not reset the clocks table: {err}");
                    release_fan_control(id, controller.as_ref()).await;
                    continue;
                }
            }

            controller.reset_pmfw_settings();

            if let Err(err) = controller.apply_config(&GpuConfig::default()).await {
                error!("Could not reset settings for controller {id}: {err:#}");
            }

            controller.cleanup().await;
        }
    }

    async fn check_auth(
        &self,
        action: &str,
        error_msg: &str,
        ctx: &ClientContext,
    ) -> anyhow::Result<()> {
        let polkit = self
            .polkit_wrapper
            .as_ref()
            .context("Polkit not available, cannot ask for authorization")?;

        let uid = ctx.uid.context("No client UID available")?;
        let pid = ctx.pid.context("No client PID available")?;

        let subject = match &ctx.pid_fd {
            Some(pid_fd) if polkit.supports_pidfd() => {
                policykit1::Subject::new_for_owner(pid_fd, uid)?
            }
            _ => policykit1::Subject::new_for_pid(pid, None, Some(uid))?,
        };

        let result = polkit
            .proxy
            .check_authorization(
                &subject,
                action,
                &HashMap::new(),
                policykit1::CheckAuthorizationFlags::ALLOW_USER_INTERACTION,
                "",
            )
            .await
            .context("Authorization could not be granted")?;

        if result.is_authorized {
            Ok(())
        } else {
            bail!("{error_msg}");
        }
    }
}

#[derive(Serialize)]
#[cfg_attr(feature = "mock", derive(serde::Deserialize))]
pub(crate) struct SnapshotDeviceInfo {
    pub pci_info: GpuPciInfo,
    pub info: DeviceInfo,
    pub stats: DeviceStats,
    #[serde(default)]
    pub clocks_info: Option<ClocksInfo>,
    pub power_profile_modes: Option<PowerProfileModesTable>,
    pub power_states: PowerStates,
}

/// A partial Apply keeps the applied part under the normal confirmation; only
/// deferred rail intent still waits, so it is not rolled back.
fn accept_partial_apply(error: anyhow::Error) -> anyhow::Result<()> {
    if super::gpu_controller::is_partially_applied(&error) {
        warn!("settings were partially applied: {error:#}");
        Ok(())
    } else {
        Err(error)
    }
}

async fn apply_config_to_controllers(
    controllers: &BTreeMap<String, Box<dyn GpuController>>,
    config: &Config,
) -> anyhow::Result<()> {
    reconcile_controllers(controllers, config, false, &HashSet::new()).await
}

async fn reconcile_controllers(
    controllers: &BTreeMap<String, Box<dyn GpuController>>,
    config: &Config,
    profile_transition: bool,
    resumed: &HashSet<String>,
) -> anyhow::Result<()> {
    let gpus = config.gpus()?;
    let mut failures = Vec::new();
    for (id, controller) in controllers {
        let result = if let Some(gpu_config) = gpus.get(id) {
            debug!("applying config {gpu_config:#?} to controller {id}");
            controller.apply_config(gpu_config).await
        } else if resumed.contains(id)
            || (profile_transition && controller.supports_incremental_profile_switch())
        {
            // An omitted GPU needs defaults once, not a default Apply followed
            // by cleanup and another helper restore. Always stop its old fan loop.
            let result = controller.apply_config(&GpuConfig::default()).await;
            release_fan_control(id, controller.as_ref()).await;
            result
        } else {
            // A removed GPU/profile entry still releases externally managed
            // controls, without resetting its unrelated GPU settings.
            controller.restore_runtime_controls().await
        };
        if let Err(err) = result.or_else(accept_partial_apply) {
            // An incremental transition skips the earlier cleanup. If the new
            // configuration fails, still hand its old fan loop back to the driver.
            if profile_transition
                && gpus.contains_key(id)
                && controller.supports_incremental_profile_switch()
            {
                release_fan_control(id, controller.as_ref()).await;
            }
            error!("could not reconcile config for gpu {id}: {err:#}");
            failures.push(format!("{id}: {err:#}"));
        }
    }
    for id in gpus.keys() {
        if !controllers.contains_key(id) {
            warn!("could not find GPU with id {id} defined in configuration");
        }
    }
    if !failures.is_empty() {
        bail!(
            "Could not reconcile GPU configuration: {}",
            failures.join("; ")
        );
    }
    Ok(())
}

#[cfg(all(test, not(miri)))]
pub(crate) fn read_pci_db() -> Database {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tests/snapshots/pci.ids");
    Database::read_from_file(&path).unwrap()
}

#[cfg(all(test, miri))]
pub(crate) fn read_pci_db() -> Database {
    let bytes = include_bytes!("../../../tests/snapshots/pci.ids");
    Database::parse_db(std::io::Cursor::new(bytes)).unwrap()
}

#[cfg(not(test))]
pub(crate) fn read_pci_db() -> Database {
    let result = if let Some(db_path) = env::var("LACT_PCI_DB_PATH")
        .ok()
        .filter(|value| !value.is_empty())
    {
        Database::read_from_file(db_path)
    } else {
        Database::read()
    };
    result.unwrap_or_else(|err| {
        warn!("could not read PCI ID database: {err}, device information will be limited");
        Database {
            vendors: HashMap::new(),
            classes: HashMap::new(),
        }
    })
}

pub(crate) static INTEL_DRM: LazyLock<Option<IntelDrm>> = LazyLock::new(|| {
    // SAFETY: We use global LazyLock to make sure it's safe.
    match unsafe { IntelDrm::new("libdrm_intel.so.1") } {
        Ok(drm) => {
            info!("Intel DRM initialized");
            Some(drm)
        }
        Err(err) => {
            error!("failed to initialize Intel DRM: {err}");
            None
        }
    }
});

/// `sysfs_only` disables initialization of any external data sources, such as libdrm and nvml
fn load_controllers(
    base_path: &Path,
    pci_db: &Database,
    detached_ids: &[String],
    config: &Config,
) -> anyhow::Result<BTreeMap<String, DynGpuController>> {
    let mut controllers = BTreeMap::new();

    for entry in base_path
        .read_dir()
        .map_err(|error| anyhow!("Failed to read sysfs: {error}"))?
    {
        let entry = entry?;

        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow!("non-utf path"))?;
        if name.starts_with("card") && !name.contains('-') {
            trace!("trying gpu controller at {:?}", entry.path());
            let device_path = entry.path().join("device");

            let info = match build_controller_info(device_path.clone(), pci_db) {
                Ok(info) => info,
                Err(err) => {
                    error!(
                        "could not read GPU info at '{}': {err:#}",
                        device_path.display()
                    );
                    continue;
                }
            };
            let id = info.build_id();

            if detached_ids.contains(&id) {
                info!("skipping GPU '{id}', as it is currently detached");
                continue;
            }

            match init_controller(info, config) {
                Ok(controller) => {
                    let info = controller.controller_info();

                    info!(
                        "initialized {} controller for GPU {id} at '{}' ({})",
                        controller.controller_type(),
                        info.sysfs_path.display(),
                        info.pci_info
                            .device_pci_info
                            .model
                            .as_deref()
                            .unwrap_or("<Unknown>"),
                    );

                    controllers.insert(id, controller);
                }
                Err(err) => {
                    error!(
                        "could not initialize GPU controller at '{}': {err:#}",
                        device_path.display()
                    );
                }
            }
        }
    }

    Ok(controllers)
}

fn add_path_recursively(
    archive: &mut tar::Builder<impl Write>,
    entry_path: &Path,
    prefix: &Path,
) -> anyhow::Result<()> {
    if let Ok(entries) = fs::read_dir(entry_path) {
        for entry in entries.flatten() {
            if entry.file_name().to_str().is_some_and(|name| {
                SNAPSHOT_EXCLUDED_FILENAME_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
            }) {
                debug!("skipping path '{}'", entry.path().display());
                continue;
            }

            match entry.metadata() {
                Ok(metadata) => {
                    // Skip symlinks
                    if metadata.is_symlink() {
                        continue;
                    }

                    let full_path = prefix.join(entry.path());
                    if metadata.is_file() {
                        add_path_to_archive(archive, &full_path)?;
                    } else if metadata.is_dir() {
                        add_path_recursively(archive, &full_path, prefix)?;
                    }
                }
                Err(err) => {
                    warn!(
                        "could not include file '{}' in snapshot: {err}",
                        entry.path().display()
                    );
                }
            }
        }
    } else if let Ok(metadata) = fs::metadata(entry_path)
        && metadata.is_file()
    {
        let full_path = prefix.join(entry_path);
        add_path_to_archive(archive, &full_path)?;
    }

    Ok(())
}

fn add_path_to_archive(
    archive: &mut tar::Builder<impl Write>,
    full_path: &Path,
) -> anyhow::Result<()> {
    let archive_path = full_path
        .strip_prefix("/")
        .context("Path should always start at root")?;

    if let Ok(metadata) = std::fs::metadata(full_path) {
        debug!("adding {full_path:?} to snapshot");
        match std::fs::read(full_path) {
            Ok(data) => {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len().try_into().unwrap());
                header.set_mode(metadata.mode());
                header.set_uid(metadata.uid().into());
                header.set_gid(metadata.gid().into());
                header.set_cksum();

                archive
                    .append_data(&mut header, archive_path, Cursor::new(data))
                    .context("Could not write data to archive")?;
            }
            Err(err) => {
                warn!("file {full_path:?} exists, but could not be added to snapshot: {err}");
            }
        }
    } else {
        trace!("{full_path:?} does not exist, not adding to snapshot");
    }
    Ok(())
}

fn drm_base_path() -> PathBuf {
    match env::var("_LACT_DRM_SYSFS_PATH") {
        Ok(custom_path) => PathBuf::from(custom_path),
        Err(_) => PathBuf::from("/sys/class/drm"),
    }
}

/// A failed reset leaves clocks and voltages alone, but background fan
/// control must not outlive the cleanup that was skipped.
async fn release_fan_control(id: &str, controller: &dyn GpuController) {
    if let Err(err) = controller.release_fan_control().await {
        error!("could not release fan control of {id}: {err:#}");
    }
}

// A reload panic permits fan release only. Each attempt is isolated so a
// faulty controller cannot prevent the remaining fans from being released.
async fn release_all_fans(controllers: &BTreeMap<String, DynGpuController>) {
    for (id, controller) in controllers {
        if AssertUnwindSafe(release_fan_control(id, controller.as_ref()))
            .catch_unwind()
            .await
            .is_err()
        {
            error!("fan release panicked for {id}; manual recovery may be required");
        }
    }
}

/// The hold is gone once released, so a failure after its profile switch is
/// logged instead of being reported as a failed release.
fn report_released_profile(
    cookie: u64,
    switched: anyhow::Result<anyhow::Result<()>>,
) -> anyhow::Result<()> {
    if let Err(err) = switched? {
        error!("profile hold {cookie} was released, but the next profile is incomplete: {err:#}");
    }
    Ok(())
}

async fn run_hook_command(command: &str) -> anyhow::Result<()> {
    let output = Command::new("sh").arg("-c").arg(command).output().await?;

    if !output.status.success() {
        let mut error_text = String::new();
        error_text.push_str(&String::from_utf8_lossy(&output.stdout));
        error_text.push(' ');
        error_text.push_str(&String::from_utf8_lossy(&output.stderr));

        warn!(
            "command hook exited with status {}: {error_text}",
            output.status
        );
    }

    Ok(())
}

fn controller_vendor_is_unique(
    controller: &DynGpuController,
    id: &str,
    controllers: &BTreeMap<String, DynGpuController>,
) -> bool {
    let vendor_id = &controller
        .controller_info()
        .pci_info
        .device_pci_info
        .vendor_id;

    !controllers.iter().any(|(other_id, controller)| {
        other_id != id
            && controller
                .controller_info()
                .pci_info
                .device_pci_info
                .vendor_id
                == *vendor_id
    })
}

async fn handle_reload_events(handler: Handler, rx: mpsc::Receiver<Duration>) {
    handle_reload_events_with(rx, || handler.reload_gpus()).await;
}

async fn handle_reload_events_with<F, Fut>(mut rx: mpsc::Receiver<Duration>, mut reload: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // Reload events often come in quick succession (usually from DRM devices initializing),
    // this accumulation avoids unnecessarily reloading multiple times in such cases.
    while let Some(interval) = rx.recv().await {
        let timeout = sleep(interval);
        tokio::pin!(timeout);

        loop {
            select! {
                () = &mut timeout => {
                    break
                },
                Some(new_interval) = rx.recv() => {
                    let new_deadline = tokio::time::Instant::now() + new_interval;
                    if new_deadline > timeout.deadline() {
                        debug!("got another reload event in shrot interval, delaying reload");
                        timeout.as_mut().reset(new_deadline);
                    }
                }
            }
        }

        info!("got reload event, reloading GPUs");
        reload().await;
    }
}

#[cfg(test)]
mod runtime_config_reconciliation_tests {
    use super::*;
    use crate::server::gpu_controller::CommonControllerInfo;
    use futures::{FutureExt, future::LocalBoxFuture};
    use lact_schema::DeviceType;

    #[derive(Debug, PartialEq)]
    enum Call {
        Apply(&'static str, Option<f64>),
        Restore(&'static str),
        ReleaseFans(&'static str),
    }

    struct RecordingController {
        name: &'static str,
        calls: Rc<RefCell<Vec<Call>>>,
        fail: bool,
        gate: Option<Rc<ApplyGate>>,
        incremental: bool,
    }

    struct ApplyGate {
        started: mpsc::UnboundedSender<Option<f64>>,
        permits: tokio::sync::Semaphore,
    }

    impl GpuController for RecordingController {
        fn controller_type(&self) -> &'static str {
            "test"
        }
        fn controller_info(&self) -> &CommonControllerInfo {
            unreachable!()
        }
        fn device_type(&self) -> DeviceType {
            unreachable!()
        }
        fn get_info(&self, _: bool, _: bool) -> LocalBoxFuture<'_, DeviceInfo> {
            unreachable!()
        }
        fn friendly_name(&self) -> Option<String> {
            None
        }
        fn supports_incremental_profile_switch(&self) -> bool {
            self.incremental
        }
        fn release_fan_control(&self) -> LocalBoxFuture<'_, anyhow::Result<()>> {
            async move {
                self.calls.borrow_mut().push(Call::ReleaseFans(self.name));
                Ok(())
            }
            .boxed_local()
        }
        fn apply_config<'a>(
            &'a self,
            config: &'a GpuConfig,
        ) -> LocalBoxFuture<'a, anyhow::Result<()>> {
            async move {
                self.calls
                    .borrow_mut()
                    .push(Call::Apply(self.name, config.power_cap));
                if let Some(gate) = &self.gate {
                    gate.started.send(config.power_cap).unwrap();
                    gate.permits.acquire().await.unwrap().forget();
                }
                if self.fail {
                    bail!("synthetic apply failure");
                }
                Ok(())
            }
            .boxed_local()
        }
        fn restore_runtime_controls(&self) -> LocalBoxFuture<'_, anyhow::Result<()>> {
            async move {
                self.calls.borrow_mut().push(Call::Restore(self.name));
                if self.fail {
                    bail!("synthetic restore failure");
                }
                Ok(())
            }
            .boxed_local()
        }
        fn get_stats(&self, _: Option<&GpuConfig>) -> DeviceStats {
            unreachable!()
        }
        fn get_clocks_info(&self, _: Option<&GpuConfig>) -> anyhow::Result<ClocksInfo> {
            unreachable!()
        }
        fn get_power_states(&self, _: Option<&GpuConfig>) -> PowerStates {
            unreachable!()
        }
        fn reset_clocks(&self) -> anyhow::Result<()> {
            panic!("unrelated clock reset is forbidden")
        }
        fn get_power_profile_modes(&self) -> anyhow::Result<PowerProfileModesTable> {
            unreachable!()
        }
        fn vbios_dump(&self) -> anyhow::Result<Vec<u8>> {
            unreachable!()
        }
        fn process_list(&self) -> anyhow::Result<ProcessList> {
            unreachable!()
        }
    }

    fn controllers(
        calls: &Rc<RefCell<Vec<Call>>>,
        entries: &[(&'static str, bool)],
    ) -> BTreeMap<String, Box<dyn GpuController>> {
        entries
            .iter()
            .map(|(name, fail)| {
                (
                    (*name).to_owned(),
                    Box::new(RecordingController {
                        name,
                        calls: calls.clone(),
                        fail: *fail,
                        gate: None,
                        incremental: false,
                    }) as Box<dyn GpuController>,
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn omitted_gpu_releases_runtime_without_applying_default_clock_settings() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let controllers = controllers(&calls, &[("configured", false), ("omitted", false)]);
        let mut config = Config::default();
        config.gpus_mut().unwrap().insert(
            "configured".into(),
            GpuConfig {
                power_cap: Some(123.0),
                ..Default::default()
            },
        );
        apply_config_to_controllers(&controllers, &config)
            .await
            .unwrap();
        assert_eq!(
            *calls.borrow(),
            vec![
                Call::Apply("configured", Some(123.0)),
                Call::Restore("omitted")
            ]
        );
    }

    #[tokio::test]
    async fn reconciliation_attempts_all_gpus_and_reports_restore_and_apply_failures() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let controllers = controllers(&calls, &[("a", true), ("b", true), ("c", false)]);
        let mut config = Config::default();
        config
            .gpus_mut()
            .unwrap()
            .insert("b".into(), GpuConfig::default());
        let error = apply_config_to_controllers(&controllers, &config)
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("a: synthetic restore failure"));
        assert!(message.contains("b: synthetic apply failure"));
        assert_eq!(
            *calls.borrow(),
            vec![
                Call::Restore("a"),
                Call::Apply("b", None),
                Call::Restore("c")
            ]
        );
    }

    #[tokio::test]
    async fn active_profile_omission_restores_even_if_default_profile_contains_gpu() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let controllers = controllers(&calls, &[("gpu", false)]);
        let mut config = Config::default();
        config
            .gpus_mut()
            .unwrap()
            .insert("gpu".into(), GpuConfig::default());
        config
            .profiles
            .insert(Rc::from("empty"), Profile::default());
        config.current_profile = Some(Rc::from("empty"));
        apply_config_to_controllers(&controllers, &config)
            .await
            .unwrap();
        assert_eq!(*calls.borrow(), vec![Call::Restore("gpu")]);
    }

    fn handler_with_gate(
        fail: bool,
        apply_timer: u64,
    ) -> (Handler, Rc<ApplyGate>, mpsc::UnboundedReceiver<Option<f64>>) {
        let (started, rx) = mpsc::unbounded_channel();
        let gate = Rc::new(ApplyGate {
            started,
            permits: tokio::sync::Semaphore::new(0),
        });
        let controller = RecordingController {
            name: "gpu",
            calls: Rc::default(),
            fail,
            gate: Some(gate.clone()),
            incremental: false,
        };
        let mut config = Config::default();
        config.apply_settings_timer = apply_timer;
        config.daemon.disable_clocks_cleanup = true;
        config.gpus_mut().unwrap().insert(
            "gpu".into(),
            GpuConfig {
                power_cap: Some(100.0),
                ..GpuConfig::default()
            },
        );
        config
            .profiles
            .insert(Rc::from("other"), Profile::default());
        let handler = handler_with(
            config,
            BTreeMap::from([("gpu".into(), Box::new(controller) as DynGpuController)]),
        );
        (handler, gate, rx)
    }

    fn handler_with(config: Config, controllers: BTreeMap<String, DynGpuController>) -> Handler {
        Handler {
            config: Rc::new(RwLock::new(config)),
            gpu_controllers: Rc::new(RwLock::new(controllers)),
            confirm_config_tx: Rc::new(RefCell::new(None)),
            config_operation: Arc::new(Mutex::new(())),
            reload_failed: Rc::new(Cell::new(false)),
            config_last_saved: Rc::new(Cell::new(Instant::now())),
            profile_watcher_tx: Rc::default(),
            profile_watcher_state: Rc::default(),
            profile_watcher_join_handle: Rc::default(),
            profile_holds: Rc::default(),
            profile_hold_snapshot: Rc::default(),
            next_hold_cookie: Rc::new(Cell::new(1)),
            polkit_wrapper: None,
            ignored_gpu_ids: Rc::new(RwLock::new(vec![])),
            reload_tx: Rc::new(mpsc::channel(1).0),
        }
    }

    fn gpu_config(cap: f64) -> GpuConfig {
        GpuConfig {
            power_cap: Some(cap),
            ..GpuConfig::default()
        }
    }

    #[tokio::test]
    async fn incremental_profile_switch_only_cleans_legacy_and_omitted_controllers() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let mut config = Config::default();
        config.daemon.disable_clocks_cleanup = true;
        let mut next = Profile::default();
        next.gpus.insert("kept".into(), gpu_config(230.0));
        next.gpus.insert("legacy".into(), gpu_config(240.0));
        config.profiles.insert(Rc::from("next"), next);
        let controllers = [("kept", true), ("legacy", false), ("omitted", true)]
            .into_iter()
            .map(|(name, incremental)| {
                config
                    .gpus_mut()
                    .unwrap()
                    .insert(name.into(), gpu_config(100.0));
                (
                    name.into(),
                    Box::new(RecordingController {
                        name,
                        calls: calls.clone(),
                        fail: false,
                        gate: None,
                        incremental,
                    }) as DynGpuController,
                )
            })
            .collect();
        let handler = handler_with(config, controllers);
        handler
            .set_current_profile_inner(Some(Rc::from("next")))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            *calls.borrow(),
            [
                Call::Apply("legacy", None),
                Call::Apply("kept", Some(230.0)),
                Call::Apply("legacy", Some(240.0)),
                Call::Apply("omitted", None),
                Call::ReleaseFans("omitted"),
            ]
        );
        calls.borrow_mut().clear();
        handler
            .set_current_profile_inner(None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            *calls.borrow(),
            [
                Call::Apply("legacy", None),
                Call::Apply("kept", Some(100.0)),
                Call::Apply("legacy", Some(100.0)),
                Call::Apply("omitted", Some(100.0)),
            ]
        );
        calls.borrow_mut().clear();
        handler.cleanup_inner().await;
        assert_eq!(
            *calls.borrow(),
            [
                Call::Apply("kept", None),
                Call::Apply("legacy", None),
                Call::Apply("omitted", None),
            ]
        );
    }

    #[tokio::test]
    async fn incremental_profile_failure_releases_fans_once_for_kept_and_omitted_gpus() {
        for present in [true, false] {
            let calls = Rc::new(RefCell::new(Vec::new()));
            let mut config = Config::default();
            let mut next = Profile::default();
            if present {
                next.gpus.insert("gpu".into(), gpu_config(230.0));
            }
            config.profiles.insert(Rc::from("next"), next);
            let controller = RecordingController {
                name: "gpu",
                calls: calls.clone(),
                fail: true,
                gate: None,
                incremental: true,
            };
            let handler = handler_with(
                config,
                BTreeMap::from([("gpu".into(), Box::new(controller) as DynGpuController)]),
            );
            let error = handler
                .set_current_profile_inner(Some(Rc::from("next")))
                .await
                .unwrap()
                .unwrap_err();
            assert!(error.to_string().contains("synthetic apply failure"));
            assert_eq!(
                *calls.borrow(),
                [
                    Call::Apply("gpu", present.then_some(230.0)),
                    Call::ReleaseFans("gpu")
                ]
            );
            assert_eq!(
                handler.config.read().await.current_profile.as_deref(),
                Some("next")
            );
        }
    }

    /// "bad" fails to apply after the switch; "other" runs an activation hook.
    fn handler_with_failing_profile(calls: &Rc<RefCell<Vec<Call>>>, marker: &Path) -> Handler {
        let mut config = Config::default();
        config.daemon.disable_clocks_cleanup = true;
        let mut profile = Profile::default();
        for id in ["bad", "good"] {
            profile.gpus.insert(id.into(), gpu_config(200.0));
        }
        config.profiles.insert(Rc::from("other2"), profile.clone());
        profile.hooks.activated = Some(format!("touch {}", marker.display()));
        config.profiles.insert(Rc::from("other"), profile);
        handler_with(
            config,
            controllers(calls, &[("bad", true), ("good", false)]),
        )
    }

    #[tokio::test]
    async fn failed_gpu_after_profile_switch_is_reported_after_hooks_and_save() {
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("activated");
        let calls = Rc::new(RefCell::new(Vec::new()));
        let handler = handler_with_failing_profile(&calls, &marker);
        let saved = handler.config_last_saved.get();
        let error = handler
            .set_profile(Some(Rc::from("other")), false)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("bad: synthetic apply failure"));
        assert!(calls.borrow().contains(&Call::Apply("good", Some(200.0))));
        assert_eq!(
            handler.config.read().await.current_profile.as_deref(),
            Some("other")
        );
        assert!(handler.config_last_saved.get() > saved);
        assert!(marker.exists());
    }

    #[tokio::test]
    async fn failed_gpu_cannot_strand_a_profile_hold_or_its_snapshot() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let marker_dir = tempfile::tempdir().unwrap();
                let marker = marker_dir.path().join("activated");
                let calls = Rc::new(RefCell::new(Vec::new()));
                let handler = handler_with_failing_profile(&calls, &marker);
                let cookie = handler
                    .hold_profile("other".into(), Arc::new(tokio::sync::Notify::new()))
                    .await
                    .expect("the held profile is active, so its hold must be returned");
                assert_eq!(
                    handler.config.read().await.current_profile.as_deref(),
                    Some("other")
                );
                let saved = handler.config_last_saved.get();
                handler.release_profile(cookie).await.unwrap();
                assert!(handler.profile_holds.borrow().is_empty());
                assert!(handler.profile_hold_snapshot.borrow().is_none());
                assert!(handler.config.read().await.current_profile.is_none());
                assert!(handler.config_last_saved.get() > saved);
            })
            .await;
    }

    #[tokio::test]
    async fn deleting_the_active_profile_with_a_failed_gpu_still_deletes_and_saves() {
        let marker_dir = tempfile::tempdir().unwrap();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let handler = handler_with_failing_profile(&calls, &marker_dir.path().join("hook"));
        handler.config.write().await.current_profile = Some(Rc::from("other"));
        let saved = handler.config_last_saved.get();
        let error = handler.delete_profile("other".into()).await.unwrap_err();
        // The default profile omits both GPUs, so "bad" fails to release.
        assert!(format!("{error:#}").contains("bad: synthetic restore failure"));
        let config = handler.config.read().await;
        assert!(config.current_profile.is_none());
        assert!(!config.profiles.contains_key("other"));
        assert!(handler.config_last_saved.get() > saved);
    }

    #[tokio::test]
    async fn nested_holds_with_a_failed_gpu_restore_their_profiles_and_snapshot() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let marker_dir = tempfile::tempdir().unwrap();
                let calls = Rc::new(RefCell::new(Vec::new()));
                let handler = handler_with_failing_profile(&calls, &marker_dir.path().join("hook"));
                let hold = |name: &str| {
                    handler.hold_profile(name.into(), Arc::new(tokio::sync::Notify::new()))
                };
                let outer = hold("other").await.unwrap();
                let inner = hold("other2").await.unwrap();
                handler.release_profile(inner).await.unwrap();
                assert_eq!(
                    handler.config.read().await.current_profile.as_deref(),
                    Some("other")
                );
                let saved = handler.config_last_saved.get();
                handler.release_profile(outer).await.unwrap();
                assert!(handler.profile_holds.borrow().is_empty());
                assert!(handler.profile_hold_snapshot.borrow().is_none());
                assert!(handler.config.read().await.current_profile.is_none());
                assert!(handler.config_last_saved.get() > saved);
            })
            .await;
    }

    async fn settled(handler: &Handler) {
        drop(handler.config_operation.clone().lock_owned().await);
    }

    #[tokio::test]
    async fn rename_reserves_before_waiting_for_configuration() {
        let mut config = Config::default();
        config.profiles.insert("old".into(), Profile::default());
        let handler = handler_with(config, BTreeMap::new());
        let write_guard = handler.config.write().await;
        let saved = handler.config_last_saved.get();
        let mut rename = Box::pin(handler.rename_profile("old", "new".into()));
        assert!(futures::poll!(rename.as_mut()).is_pending());
        assert!(handler.try_config_operation().is_err());
        assert_eq!(handler.config_last_saved.get(), saved);
        drop(write_guard);
        rename.await.unwrap();
        assert!(handler.try_config_operation().is_ok());
        assert!(handler.config.read().await.profiles.contains_key("new"));
    }

    #[tokio::test]
    async fn rename_preserves_active_profile_and_order_without_applying_it() {
        let calls = Rc::default();
        let mut config = Config::default();
        let profile = Profile {
            gpus: [("gpu".into(), gpu_config(150.0))].into(),
            hooks: ProfileHooks {
                activated: Some("exit 99".into()),
                deactivated: Some("exit 98".into()),
            },
            ..Default::default()
        };
        config.profiles.insert("first".into(), Profile::default());
        config.profiles.insert("old".into(), profile.clone());
        config.profiles.insert("last".into(), Profile::default());
        config.current_profile = Some("old".into());
        let handler = handler_with(config, controllers(&calls, &[("gpu", false)]));
        handler.rename_profile("old", "new".into()).await.unwrap();
        let saved = handler.config.read().await;
        assert_eq!(saved.current_profile.as_deref(), Some("new"));
        assert_eq!(
            saved
                .profiles
                .keys()
                .map(AsRef::as_ref)
                .collect::<Vec<&str>>(),
            ["first", "new", "last"]
        );
        assert_eq!(saved.profiles["new"], profile);
        assert!(calls.borrow().is_empty());
        drop(saved);
        let timestamp = handler.config_last_saved.get();
        assert!(handler.rename_profile("new", "last".into()).await.is_err());
        assert!(
            handler
                .rename_profile("missing", "unused".into())
                .await
                .is_err()
        );
        assert_eq!(handler.config_last_saved.get(), timestamp);
    }

    #[tokio::test]
    async fn rename_keeps_the_restore_profile_valid_during_nested_holds() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut config = Config::default();
                for name in ["original", "first", "second"] {
                    config.profiles.insert(name.into(), Profile::default());
                }
                config.current_profile = Some("original".into());
                let handler = handler_with(config, BTreeMap::new());
                let first = handler
                    .hold_profile("first".into(), Arc::new(tokio::sync::Notify::new()))
                    .await
                    .unwrap();
                let second = handler
                    .hold_profile("second".into(), Arc::new(tokio::sync::Notify::new()))
                    .await
                    .unwrap();
                for name in ["original", "first", "second"] {
                    assert!(
                        handler
                            .rename_profile(name, "renamed".into())
                            .await
                            .is_err()
                    );
                }
                handler.release_profile(second).await.unwrap();
                handler.release_profile(first).await.unwrap();
                assert_eq!(
                    handler.config.read().await.current_profile.as_deref(),
                    Some("original")
                );
                assert!(handler.profile_hold_snapshot.borrow().is_none());
            })
            .await;
    }

    #[tokio::test]
    async fn edit_reserves_before_first_await_and_rejects_parallel_rpc() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (handler, gate, mut starts) = handler_with_gate(false, 120);
                let config_write = handler.config.write().await;
                let mut first = Box::pin(handler.set_gpu_config("gpu", gpu_config(200.0)));
                assert!(futures::poll!(first.as_mut()).is_pending());
                assert!(
                    handler
                        .set_gpu_config("gpu", gpu_config(300.0))
                        .await
                        .is_err()
                );
                assert!(
                    handler
                        .set_current_profile(Some(Rc::from("other")))
                        .await
                        .is_err()
                );
                assert!(starts.try_recv().is_err());
                drop(config_write);
                let (result, ()) = tokio::join!(first, async {
                    assert_eq!(starts.recv().await.unwrap(), Some(200.0));
                    gate.permits.add_permits(1);
                });
                result.unwrap();
                handler
                    .confirm_pending_config(ConfirmCommand::Confirm)
                    .unwrap();
                assert!(
                    handler
                        .set_gpu_config("gpu", gpu_config(300.0))
                        .await
                        .is_err()
                );
                settled(&handler).await;
                assert_eq!(
                    handler
                        .get_gpu_config("gpu")
                        .await
                        .unwrap()
                        .unwrap()
                        .power_cap,
                    Some(200.0)
                );
            })
            .await;
    }

    #[tokio::test]
    async fn consumed_confirmation_keeps_reservation_through_revert_and_old_cleanup() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (handler, gate, mut starts) = handler_with_gate(false, 120);
                gate.permits.add_permits(1);
                handler
                    .set_gpu_config("gpu", gpu_config(200.0))
                    .await
                    .unwrap();
                assert_eq!(starts.recv().await.unwrap(), Some(200.0));
                let saved = handler.config_last_saved.get();
                assert!(
                    handler
                        .rename_profile("other", "renamed".into())
                        .await
                        .is_err()
                );
                assert_eq!(handler.config_last_saved.get(), saved);
                handler
                    .confirm_pending_config(ConfirmCommand::Revert)
                    .unwrap();
                assert_eq!(starts.recv().await.unwrap(), Some(100.0));
                assert!(handler.confirm_config_tx.borrow().is_none());
                assert!(
                    handler
                        .set_gpu_config("gpu", gpu_config(300.0))
                        .await
                        .is_err()
                );
                assert!(
                    handler
                        .set_profile(Some(Rc::from("other")), false)
                        .await
                        .is_err()
                );
                assert!(handler.delete_profile("other".into()).await.is_err());
                assert!(
                    handler
                        .rename_profile("other", "renamed".into())
                        .await
                        .is_err()
                );
                assert!(handler.detach_gpu("gpu").await.is_err());
                assert!(handler.reset_pmfw("gpu").await.is_err());
                assert!(handler.config.read().await.current_profile.is_none());
                gate.permits.add_permits(1);
                settled(&handler).await;
                gate.permits.add_permits(1);
                handler
                    .set_gpu_config("gpu", gpu_config(300.0))
                    .await
                    .unwrap();
                assert_eq!(starts.recv().await.unwrap(), Some(300.0));
                assert!(handler.confirm_config_tx.borrow().is_some());
                handler
                    .confirm_pending_config(ConfirmCommand::Confirm)
                    .unwrap();
                settled(&handler).await;
                assert_eq!(
                    handler
                        .get_gpu_config("gpu")
                        .await
                        .unwrap()
                        .unwrap()
                        .power_cap,
                    Some(300.0)
                );
            })
            .await;
    }

    #[tokio::test]
    async fn failed_apply_keeps_reservation_until_failed_rollback_finishes() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (handler, gate, mut starts) = handler_with_gate(true, 120);
                let task_handler = handler.clone();
                let edit = tokio::task::spawn_local(async move {
                    task_handler.set_gpu_config("gpu", gpu_config(200.0)).await
                });
                assert_eq!(starts.recv().await.unwrap(), Some(200.0));
                gate.permits.add_permits(1);
                assert_eq!(starts.recv().await.unwrap(), Some(100.0));
                assert!(
                    handler
                        .set_gpu_config("gpu", gpu_config(300.0))
                        .await
                        .is_err()
                );
                gate.permits.add_permits(1);
                assert!(edit.await.unwrap().is_err());
                assert!(handler.try_config_operation().is_ok());
                assert_eq!(
                    handler
                        .get_gpu_config("gpu")
                        .await
                        .unwrap()
                        .unwrap()
                        .power_cap,
                    Some(100.0)
                );
            })
            .await;
    }

    #[tokio::test]
    async fn cancelled_rpc_keeps_worker_and_reservation_until_timeout_rollback_finishes() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (handler, gate, mut starts) = handler_with_gate(false, 0);
                let task_handler = handler.clone();
                let edit = tokio::task::spawn_local(async move {
                    task_handler.set_gpu_config("gpu", gpu_config(200.0)).await
                });
                assert_eq!(starts.recv().await.unwrap(), Some(200.0));
                edit.abort();
                assert!(edit.await.unwrap_err().is_cancelled());
                assert!(
                    handler
                        .set_gpu_config("gpu", gpu_config(300.0))
                        .await
                        .is_err()
                );
                gate.permits.add_permits(1);
                assert_eq!(starts.recv().await.unwrap(), Some(100.0));
                assert!(
                    handler
                        .set_gpu_config("gpu", gpu_config(300.0))
                        .await
                        .is_err()
                );
                gate.permits.add_permits(1);
                settled(&handler).await;
                assert_eq!(
                    handler
                        .get_gpu_config("gpu")
                        .await
                        .unwrap()
                        .unwrap()
                        .power_cap,
                    Some(100.0)
                );
            })
            .await;
    }

    /// Writes power settings, then reports that earlier pending settings still
    /// wait, as an NVIDIA controller does while its runtime helper is down.
    struct PartialController {
        applied: Rc<RefCell<Vec<Option<f64>>>>,
    }

    impl GpuController for PartialController {
        fn controller_type(&self) -> &'static str {
            "test"
        }
        fn controller_info(&self) -> &CommonControllerInfo {
            unreachable!()
        }
        fn device_type(&self) -> DeviceType {
            unreachable!()
        }
        fn get_info(&self, _: bool, _: bool) -> LocalBoxFuture<'_, DeviceInfo> {
            unreachable!()
        }
        fn friendly_name(&self) -> Option<String> {
            None
        }
        fn apply_config<'a>(
            &'a self,
            config: &'a GpuConfig,
        ) -> LocalBoxFuture<'a, anyhow::Result<()>> {
            self.applied.borrow_mut().push(config.power_cap);
            async {
                Err(crate::server::gpu_controller::partially_applied(anyhow!(
                    "synthetic helper outage"
                )))
            }
            .boxed_local()
        }
        fn get_stats(&self, _: Option<&GpuConfig>) -> DeviceStats {
            unreachable!()
        }
        fn get_clocks_info(&self, _: Option<&GpuConfig>) -> anyhow::Result<ClocksInfo> {
            unreachable!()
        }
        fn get_power_states(&self, _: Option<&GpuConfig>) -> PowerStates {
            unreachable!()
        }
        fn reset_clocks(&self) -> anyhow::Result<()> {
            unreachable!()
        }
        fn get_power_profile_modes(&self) -> anyhow::Result<PowerProfileModesTable> {
            unreachable!()
        }
        fn vbios_dump(&self) -> anyhow::Result<Vec<u8>> {
            unreachable!()
        }
        fn process_list(&self) -> anyhow::Result<ProcessList> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn partial_apply_keeps_new_settings_under_the_normal_confirmation() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let applied = Rc::default();
                let mut config = Config::default();
                config.apply_settings_timer = 120;
                config
                    .gpus_mut()
                    .unwrap()
                    .insert("gpu".into(), gpu_config(250.0));
                let controller = PartialController {
                    applied: Rc::clone(&applied),
                };
                let handler = handler_with(
                    config,
                    BTreeMap::from([("gpu".into(), Box::new(controller) as DynGpuController)]),
                );
                let power_cap = async || {
                    handler
                        .get_gpu_config("gpu")
                        .await
                        .unwrap()
                        .unwrap()
                        .power_cap
                };
                // No rollback: the new power cap stays while confirmation is pending.
                assert_eq!(
                    handler
                        .set_gpu_config("gpu", gpu_config(230.0))
                        .await
                        .unwrap(),
                    120
                );
                assert_eq!(power_cap().await, Some(230.0));
                let saved = handler.config_last_saved.get();
                handler
                    .confirm_pending_config(ConfirmCommand::Confirm)
                    .unwrap();
                settled(&handler).await;
                assert!(handler.config_last_saved.get() > saved);
                assert_eq!(*applied.borrow(), [Some(230.0)]);
                // Reverting re-applies the previous settings the same way.
                handler
                    .set_gpu_config("gpu", gpu_config(220.0))
                    .await
                    .unwrap();
                handler
                    .confirm_pending_config(ConfirmCommand::Revert)
                    .unwrap();
                settled(&handler).await;
                assert_eq!(power_cap().await, Some(230.0));
                assert_eq!(*applied.borrow(), [Some(230.0), Some(220.0), Some(230.0)]);
            })
            .await;
    }

    /// Applies like an NVIDIA controller whose runtime helper cannot run.
    #[cfg(feature = "nvidia")]
    struct OutageController(crate::server::gpu_controller::HelperOutage);

    #[cfg(feature = "nvidia")]
    impl GpuController for OutageController {
        fn controller_type(&self) -> &'static str {
            "test"
        }
        fn controller_info(&self) -> &CommonControllerInfo {
            unreachable!()
        }
        fn device_type(&self) -> DeviceType {
            unreachable!()
        }
        fn get_info(&self, _: bool, _: bool) -> LocalBoxFuture<'_, DeviceInfo> {
            unreachable!()
        }
        fn friendly_name(&self) -> Option<String> {
            None
        }
        fn apply_config<'a>(
            &'a self,
            config: &'a GpuConfig,
        ) -> LocalBoxFuture<'a, anyhow::Result<()>> {
            let error = self.0.apply_config(config);
            async { Err(error) }.boxed_local()
        }
        fn get_stats(&self, _: Option<&GpuConfig>) -> DeviceStats {
            unreachable!()
        }
        fn get_clocks_info(&self, _: Option<&GpuConfig>) -> anyhow::Result<ClocksInfo> {
            unreachable!()
        }
        fn get_power_states(&self, _: Option<&GpuConfig>) -> PowerStates {
            unreachable!()
        }
        fn reset_clocks(&self) -> anyhow::Result<()> {
            unreachable!()
        }
        fn get_power_profile_modes(&self) -> anyhow::Result<PowerProfileModesTable> {
            unreachable!()
        }
        fn vbios_dump(&self) -> anyhow::Result<Vec<u8>> {
            unreachable!()
        }
        fn process_list(&self) -> anyhow::Result<ProcessList> {
            unreachable!()
        }
    }

    #[cfg(feature = "nvidia")]
    #[tokio::test]
    async fn first_clock_and_rail_edit_during_outage_is_confirmed_and_reverted_normally() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut config = Config::default();
                config.apply_settings_timer = 120;
                let controller =
                    OutageController(crate::server::gpu_controller::HelperOutage::default());
                let handler = handler_with(
                    config,
                    BTreeMap::from([("gpu".into(), Box::new(controller) as DynGpuController)]),
                );
                let mut desired = gpu_config(230.0);
                desired
                    .clocks_configuration
                    .gpu_clock_offsets
                    .insert(0, 100);
                desired
                    .clocks_configuration
                    .mem_clock_offsets
                    .insert(0, 200);
                desired.nvidia_rail_controls = Some(lact_schema::NvidiaRailControls {
                    nvvdd: lact_schema::NvidiaRailSettings {
                        max_voltage_uv: Some(1_125_000),
                        ..Default::default()
                    },
                    ..Default::default()
                });
                assert_eq!(
                    handler
                        .set_gpu_config("gpu", desired.clone())
                        .await
                        .unwrap(),
                    120
                );
                assert_eq!(
                    handler.get_gpu_config("gpu").await.unwrap(),
                    Some(desired.clone())
                );
                assert!(
                    handler
                        .set_gpu_config("gpu", gpu_config(200.0))
                        .await
                        .is_err()
                );
                handler
                    .confirm_pending_config(ConfirmCommand::Revert)
                    .unwrap();
                drop(handler.config_operation.clone().lock_owned().await);
                assert!(handler.get_gpu_config("gpu").await.unwrap().is_none());
                handler
                    .set_gpu_config("gpu", desired.clone())
                    .await
                    .unwrap();
                handler
                    .confirm_pending_config(ConfirmCommand::Confirm)
                    .unwrap();
                drop(handler.config_operation.clone().lock_owned().await);
                assert_eq!(handler.get_gpu_config("gpu").await.unwrap(), Some(desired));
            })
            .await;
    }

    #[tokio::test]
    async fn config_file_reload_and_reset_wait_for_pending_transaction() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (handler, gate, mut starts) = handler_with_gate(false, 120);
                gate.permits.add_permits(1);
                handler
                    .set_gpu_config("gpu", gpu_config(200.0))
                    .await
                    .unwrap();
                starts.recv().await.unwrap();
                let mut replacement = Config::default();
                replacement
                    .profiles
                    .insert(Rc::from("other"), Profile::default());
                replacement.current_profile = Some(Rc::from("other"));
                let mut reload = Box::pin(handler.reload_config(replacement));
                let mut reset = Box::pin(handler.reset_config());
                assert!(futures::poll!(reload.as_mut()).is_pending());
                assert!(futures::poll!(reset.as_mut()).is_pending());
                assert!(handler.config.read().await.current_profile.is_none());
                drop(reset);
                handler
                    .confirm_pending_config(ConfirmCommand::Revert)
                    .unwrap();
                assert_eq!(starts.recv().await.unwrap(), Some(100.0));
                assert!(futures::poll!(reload.as_mut()).is_pending());
                gate.permits.add_permits(1);
                reload.await.unwrap();
                assert_eq!(
                    handler.config.read().await.current_profile.as_deref(),
                    Some("other")
                );
                assert!(handler.confirm_config_tx.borrow().is_none());
            })
            .await;
    }

    #[tokio::test]
    async fn reverting_first_gpu_config_removes_entry_and_restores_original() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (handler, gate, mut starts) = handler_with_gate(false, 120);
                handler.config.write().await.gpus_mut().unwrap().clear();
                gate.permits.add_permits(1);
                handler
                    .set_gpu_config("gpu", gpu_config(200.0))
                    .await
                    .unwrap();
                starts.recv().await.unwrap();
                handler
                    .confirm_pending_config(ConfirmCommand::Revert)
                    .unwrap();
                assert_eq!(starts.recv().await.unwrap(), None);
                gate.permits.add_permits(1);
                settled(&handler).await;
                assert!(handler.get_gpu_config("gpu").await.unwrap().is_none());
            })
            .await;
    }

    #[tokio::test]
    async fn deferred_reload_resaves_admin_snapshot_after_old_confirmation() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (handler, gate, mut starts) = handler_with_gate(false, 120);
                gate.permits.add_permits(1);
                handler
                    .set_gpu_config("gpu", gpu_config(200.0))
                    .await
                    .unwrap();
                starts.recv().await.unwrap();
                // Queue an observer before the reload to inspect the completed old save precisely.
                let mut old_completed = Box::pin(handler.config_operation.clone().lock_owned());
                assert!(futures::poll!(old_completed.as_mut()).is_pending());
                let mut replacement = Config::default();
                replacement
                    .profiles
                    .insert(Rc::from("other"), Profile::default());
                replacement.current_profile = Some(Rc::from("other"));
                let mut reload = Box::pin(handler.reload_config(replacement));
                assert!(futures::poll!(reload.as_mut()).is_pending());
                handler
                    .confirm_pending_config(ConfirmCommand::Confirm)
                    .unwrap();
                let observer = old_completed.await;
                let old_saved = handler.config_last_saved.get();
                assert!(handler.confirm_config_tx.borrow().is_none());
                assert!(handler.config.read().await.current_profile.is_none());
                drop(observer);
                reload.await.unwrap();
                assert!(handler.config_last_saved.get() > old_saved);
                assert_eq!(
                    handler.config.read().await.current_profile.as_deref(),
                    Some("other")
                );
            })
            .await;
    }

    #[tokio::test]
    async fn ordinary_reload_does_not_rewrite_observed_file() {
        let (handler, _gate, _starts) = handler_with_gate(false, 120);
        let previous_saved = handler.config_last_saved.get();
        handler.reload_config(Config::default()).await.unwrap();
        assert_eq!(handler.config_last_saved.get(), previous_saved);
    }

    /// Every query panics: these tests must only exercise injected reload work.
    struct ReloadProbe {
        calls: Rc<RefCell<Vec<&'static str>>>,
        panic_in: &'static str,
    }

    impl ReloadProbe {
        fn call(&self, operation: &'static str) {
            self.calls.borrow_mut().push(operation);
            assert_ne!(self.panic_in, operation, "synthetic reload panic");
        }
    }

    impl GpuController for ReloadProbe {
        fn controller_type(&self) -> &'static str {
            "nvidia"
        }
        fn restart_state(&self) -> Option<restart::PreservedGpu> {
            self.call("handoff");
            Some(restart::PreservedGpu {
                uuid: "GPU-a".into(),
                clocks: Some(Default::default()),
                recovery_required: false,
                original_target: Some(83),
            })
        }
        fn accept_restart_state(&self, state: restart::PreservedGpu) -> bool {
            if !state.matches(Some("GPU-a")) {
                return false;
            }
            self.call("resume");
            true
        }
        fn restore_runtime_controls(&self) -> LocalBoxFuture<'_, anyhow::Result<()>> {
            self.call("restore");
            async { Ok(()) }.boxed_local()
        }
        fn controller_info(&self) -> &CommonControllerInfo {
            unreachable!("unexpected metadata query")
        }
        fn device_type(&self) -> DeviceType {
            unreachable!("unexpected device query")
        }
        fn friendly_name(&self) -> Option<String> {
            unreachable!("unexpected name query")
        }
        fn get_info(&self, _: bool, _: bool) -> LocalBoxFuture<'_, DeviceInfo> {
            unreachable!("unexpected info query")
        }
        fn get_stats(&self, _: Option<&GpuConfig>) -> DeviceStats {
            unreachable!("unexpected stats query")
        }
        fn get_clocks_info(&self, _: Option<&GpuConfig>) -> anyhow::Result<ClocksInfo> {
            unreachable!("unexpected clocks query")
        }
        fn get_power_states(&self, _: Option<&GpuConfig>) -> PowerStates {
            unreachable!("unexpected power query")
        }
        fn get_power_profile_modes(&self) -> anyhow::Result<PowerProfileModesTable> {
            unreachable!("unexpected modes query")
        }
        fn vbios_dump(&self) -> anyhow::Result<Vec<u8>> {
            unreachable!("unexpected VBIOS query")
        }
        fn process_list(&self) -> anyhow::Result<ProcessList> {
            unreachable!("unexpected process query")
        }
        fn prepare_reset(&self) -> LocalBoxFuture<'_, anyhow::Result<()>> {
            async {
                self.call("prepare");
                Ok(())
            }
            .boxed_local()
        }
        fn reset_clocks(&self) -> anyhow::Result<()> {
            self.call("reset");
            Ok(())
        }
        fn cleanup(&self) -> LocalBoxFuture<'_, ()> {
            async {
                self.call("cleanup");
            }
            .boxed_local()
        }
        fn apply_config<'a>(&'a self, _: &'a GpuConfig) -> LocalBoxFuture<'a, anyhow::Result<()>> {
            async {
                self.call("apply");
                Ok(())
            }
            .boxed_local()
        }
        fn release_fan_control(&self) -> LocalBoxFuture<'_, anyhow::Result<()>> {
            async {
                self.call("fans");
                Ok(())
            }
            .boxed_local()
        }
    }

    fn reload_probe(
        calls: &Rc<RefCell<Vec<&'static str>>>,
        panic_in: &'static str,
    ) -> DynGpuController {
        Box::new(ReloadProbe {
            calls: calls.clone(),
            panic_in,
        })
    }

    fn restart_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[tokio::test]
    async fn restart_hands_off_only_after_confirmation_and_releases_fans() {
        let dir = restart_dir();
        let log = Rc::default();
        let mut config = Config::default();
        config.daemon.preserve_gpu_settings_on_restart = true;
        config
            .gpus_mut()
            .unwrap()
            .insert("gpu".into(), gpu_config(400.0));
        let handler = handler_with(
            config.clone(),
            BTreeMap::from([("gpu".into(), reload_probe(&log, "reset"))]),
        );
        let pending = handler.config_operation.clone().lock_owned().await;
        let mut shutdown = Box::pin(handler.shutdown_with(true, Some(dir.path())));
        assert!(futures::poll!(shutdown.as_mut()).is_pending());
        assert!(log.borrow().is_empty());
        assert!(restart::take(dir.path()).unwrap().is_empty());
        drop(pending);
        shutdown.await;
        assert_eq!(*log.borrow(), ["handoff", "fans"]);
        let kept = restart::take(dir.path()).unwrap();
        assert_eq!(kept["gpu"].original_target, Some(83));
        assert!(restart::take(dir.path()).unwrap().is_empty());
        let fresh = handler_with(
            config,
            BTreeMap::from([("gpu".into(), reload_probe(&log, "reset"))]),
        );
        fresh.apply_startup(kept).await.unwrap();
        assert_eq!(*log.borrow(), ["handoff", "fans", "resume", "apply"]);
        assert_eq!(
            fresh.config.read().await.gpus().unwrap()["gpu"].power_cap,
            Some(400.0)
        );
    }

    #[tokio::test]
    async fn normal_stop_and_disabled_restart_keep_full_cleanup() {
        for (restart, enabled) in [(false, false), (true, false), (false, true)] {
            let dir = restart_dir();
            let calls = Rc::default();
            let mut config = Config::default();
            config.daemon.preserve_gpu_settings_on_restart = enabled;
            let handler = handler_with(
                config,
                BTreeMap::from([("gpu".into(), reload_probe(&calls, "handoff"))]),
            );
            handler.shutdown_with(restart, Some(dir.path())).await;
            assert_eq!(*calls.borrow(), ["prepare", "reset", "apply", "cleanup"]);
            assert!(restart::take(dir.path()).unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn failed_handoff_cannot_trigger_a_shutdown_reset() {
        let calls = Rc::default();
        let mut config = Config::default();
        config.daemon.preserve_gpu_settings_on_restart = true;
        let handler = handler_with(
            config,
            BTreeMap::from([("gpu".into(), reload_probe(&calls, "reset"))]),
        );
        handler.shutdown_with(true, None).await;
        assert_eq!(*calls.borrow(), ["handoff", "fans"]);
    }

    #[tokio::test]
    async fn removed_profile_entry_only_resets_the_same_gpu() {
        for (id, uuid, expected) in [
            ("gpu", "GPU-a", vec!["resume", "apply", "fans"]),
            ("gpu", "GPU-other", vec!["restore"]),
            ("other", "GPU-a", vec!["restore"]),
        ] {
            let calls = Rc::default();
            let mut config = Config::default();
            config.daemon.preserve_gpu_settings_on_restart = true;
            let handler = handler_with(
                config,
                BTreeMap::from([("gpu".into(), reload_probe(&calls, "reset"))]),
            );
            let kept = restart::PreservedGpu {
                uuid: uuid.into(),
                clocks: Some(Default::default()),
                recovery_required: false,
                original_target: None,
            };
            handler
                .apply_startup(Handoff::from([(id.to_owned(), kept)]))
                .await
                .unwrap();
            assert_eq!(*calls.borrow(), expected);
        }
    }

    #[tokio::test]
    async fn disabled_startup_ignores_old_restart_data() {
        let calls = Rc::default();
        let handler = handler_with(
            Config::default(),
            BTreeMap::from([("gpu".into(), reload_probe(&calls, "resume"))]),
        );
        let kept = restart::PreservedGpu {
            uuid: "GPU-a".into(),
            clocks: Some(Default::default()),
            recovery_required: false,
            original_target: Some(82),
        };
        handler
            .apply_startup(Handoff::from([("gpu".into(), kept)]))
            .await
            .unwrap();
        assert_eq!(*calls.borrow(), ["restore"]);
    }

    #[tokio::test]
    async fn explicit_reset_and_failed_reload_never_use_restart_handoff() {
        let calls = Rc::default();
        let mut config = Config::default();
        config.daemon.preserve_gpu_settings_on_restart = true;
        let handler = handler_with(
            config,
            BTreeMap::from([("gpu".into(), reload_probe(&calls, "handoff"))]),
        );
        handler.reset_config().await;
        assert_eq!(*calls.borrow(), ["prepare", "reset", "apply", "cleanup"]);
        calls.borrow_mut().clear();
        handler
            .config
            .write()
            .await
            .daemon
            .preserve_gpu_settings_on_restart = true;
        handler.reload_failed.set(true);
        handler.shutdown_with(true, None).await;
        assert_eq!(*calls.borrow(), ["fans"]);
    }

    #[tokio::test]
    async fn discovery_panic_keeps_controllers_untouched_and_blocks_later_discovery() {
        let calls = Rc::default();
        let handler = handler_with(
            Config::default(),
            BTreeMap::from([("gpu".into(), reload_probe(&calls, ""))]),
        );
        let _operation = handler.config_operation.clone().lock_owned().await;
        handler
            .reload_gpus_with(|_, _| panic!("synthetic discovery panic"))
            .await;
        assert!(handler.reload_failed.get());
        assert!(calls.borrow().is_empty());
        assert_eq!(handler.gpu_controllers.read().await.len(), 1);
        handler
            .reload_gpus_with(|_, _| panic!("discovery must not be retried"))
            .await;
        assert!(calls.borrow().is_empty());
        assert_eq!(handler.gpu_controllers.read().await.len(), 1);
    }

    #[tokio::test]
    async fn ordinary_discovery_error_keeps_controllers_and_remains_retryable() {
        let calls = Rc::default();
        let handler = handler_with(
            Config::default(),
            BTreeMap::from([("gpu".into(), reload_probe(&calls, ""))]),
        );
        let _operation = handler.config_operation.clone().lock_owned().await;
        handler
            .reload_gpus_with(|_, _| anyhow::bail!("synthetic discovery error"))
            .await;
        assert!(!handler.reload_failed.get());
        assert!(calls.borrow().is_empty());
        assert_eq!(handler.gpu_controllers.read().await.len(), 1);
        handler.reload_gpus_with(|_, _| Ok(BTreeMap::new())).await;
        assert_eq!(*calls.borrow(), ["prepare", "reset", "cleanup"]);
        assert!(handler.gpu_controllers.read().await.is_empty());
    }

    #[tokio::test]
    async fn queued_gpu_queries_recheck_reload_failure_after_acquiring_controllers() {
        let calls = Rc::default();
        let handler = handler_with(
            Config::default(),
            BTreeMap::from([("gpu".into(), reload_probe(&calls, ""))]),
        );
        let controllers = handler.gpu_controllers.write().await;
        let mut info = Box::pin(handler.get_device_info("gpu", Some(false)));
        let mut stats = Box::pin(handler.get_gpu_stats("gpu"));
        assert!(futures::poll!(info.as_mut()).is_pending());
        assert!(futures::poll!(stats.as_mut()).is_pending());
        handler.reload_failed.set(true);
        drop(controllers);
        assert!(info.await.is_err());
        assert!(stats.await.is_err());
        assert!(calls.borrow().is_empty());
    }

    #[tokio::test]
    async fn reload_apply_panic_blocks_mutations_and_queries_but_preserves_config_and_lock() {
        let calls = Rc::default();
        let mut config = Config::default();
        config
            .gpus_mut()
            .unwrap()
            .insert("gpu".into(), gpu_config(100.0));
        let handler = handler_with(config.clone(), BTreeMap::new());
        let operation = handler.config_operation.clone().lock_owned().await;
        handler
            .reload_gpus_with(|_, _| {
                Ok(BTreeMap::from([(
                    "gpu".into(),
                    reload_probe(&calls, "apply"),
                )]))
            })
            .await;
        assert!(handler.reload_failed.get());
        assert_eq!(*calls.borrow(), ["apply", "fans"]);
        assert!(handler.config_operation.try_lock().is_err());
        drop(operation);
        assert!(handler.config_operation.try_lock().is_ok());
        assert_eq!(*handler.config.read().await, config);
        let error = handler
            .set_gpu_config("gpu", gpu_config(200.0))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Restart LACT manually"));
        assert!(handler.reload_config(Config::default()).await.is_err());
        assert!(handler.release_profile(1).await.is_err());
        handler.reset_config().await;
        handler.start_profile_watcher().await;
        assert!(handler.profile_watcher_tx.borrow().is_none());
        assert_eq!(*handler.config.read().await, config);
        assert!(handler.get_device_info("gpu", Some(false)).await.is_err());
        assert!(handler.get_device_api_info("gpu").await.is_err());
        assert!(handler.get_gpu_stats("gpu").await.is_err());
        assert!(handler.get_clocks_info("gpu").await.is_err());
        assert!(handler.list_devices().await.is_empty());
        assert!(handler.generate_snapshot_device_info().await.is_empty());
        assert!(handler.generate_snapshot().await.is_err());
        assert_eq!(*calls.borrow(), ["apply", "fans"]);
        handler.shutdown(false).await;
        assert_eq!(*calls.borrow(), ["apply", "fans", "fans"]);
    }

    #[tokio::test]
    async fn reload_loop_survives_cleanup_panic_without_touching_controllers_on_next_event() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let calls = Rc::default();
                let handler = handler_with(
                    Config::default(),
                    BTreeMap::from([("gpu".into(), reload_probe(&calls, "cleanup"))]),
                );
                let discoveries = Rc::new(Cell::new(0));
                let (tx, rx) = mpsc::channel(2);
                let (completed_tx, mut completed_rx) = mpsc::unbounded_channel();
                let loop_handler = handler.clone();
                let loop_discoveries = discoveries.clone();
                let task = tokio::task::spawn_local(handle_reload_events_with(rx, move || {
                    let handler = loop_handler.clone();
                    let discoveries = loop_discoveries.clone();
                    let completed = completed_tx.clone();
                    async move {
                        let _operation = handler.config_operation.clone().lock_owned().await;
                        handler
                            .reload_gpus_with(|_, _| {
                                discoveries.set(discoveries.get() + 1);
                                Ok(BTreeMap::new())
                            })
                            .await;
                        completed.send(()).unwrap();
                    }
                }));
                tx.send(Duration::ZERO).await.unwrap();
                completed_rx.recv().await.unwrap();
                assert!(handler.reload_failed.get());
                assert_eq!(*calls.borrow(), ["prepare", "reset", "cleanup", "fans"]);
                tx.send(Duration::ZERO).await.unwrap();
                completed_rx.recv().await.unwrap();
                assert_eq!(discoveries.get(), 1);
                assert_eq!(*calls.borrow(), ["prepare", "reset", "cleanup", "fans"]);
                assert!(handler.config_operation.try_lock().is_ok());
                drop(tx);
                task.await.unwrap();
            })
            .await;
    }

    #[tokio::test]
    async fn fan_only_cleanup_after_reload_panic_continues_past_another_panic() {
        let calls = Rc::default();
        let handler = handler_with(
            Config::default(),
            BTreeMap::from([
                ("a".into(), reload_probe(&calls, "fans")),
                ("b".into(), reload_probe(&calls, "")),
            ]),
        );
        handler.reload_failed.set(true);
        handler.shutdown(false).await;
        assert_eq!(*calls.borrow(), ["fans", "fans"]);
    }

    /// Owns a background fan loop that only `cleanup` or `release_fan_control` stops.
    struct FanLoopController {
        log: Rc<RefCell<Vec<&'static str>>>,
        fail_prepare: bool,
        fail_reset: bool,
        ticks: Rc<Cell<u32>>,
        task: RefCell<Option<(Rc<tokio::sync::Notify>, JoinHandle<()>)>>,
    }

    impl FanLoopController {
        fn started(
            log: &Rc<RefCell<Vec<&'static str>>>,
            fail_prepare: bool,
            fail_reset: bool,
        ) -> Self {
            let notify = Rc::new(tokio::sync::Notify::new());
            let ticks = Rc::new(Cell::new(0));
            let (task_notify, task_ticks) = (notify.clone(), ticks.clone());
            let handle = tokio::task::spawn_local(async move {
                loop {
                    select! {
                        () = sleep(Duration::from_millis(2)) => task_ticks.set(task_ticks.get() + 1),
                        () = task_notify.notified() => break,
                    }
                }
            });
            Self {
                log: log.clone(),
                fail_prepare,
                fail_reset,
                ticks,
                task: RefCell::new(Some((notify, handle))),
            }
        }

        async fn stop(&self, event: &'static str) {
            self.log.borrow_mut().push(event);
            let task = self.task.take();
            if let Some((notify, handle)) = task {
                notify.notify_one();
                handle.await.unwrap();
            }
        }
    }

    impl GpuController for FanLoopController {
        fn controller_type(&self) -> &'static str {
            "test"
        }
        fn controller_info(&self) -> &CommonControllerInfo {
            unreachable!()
        }
        fn device_type(&self) -> DeviceType {
            unreachable!()
        }
        fn get_info(&self, _: bool, _: bool) -> LocalBoxFuture<'_, DeviceInfo> {
            unreachable!()
        }
        fn friendly_name(&self) -> Option<String> {
            None
        }
        fn apply_config<'a>(&'a self, _: &'a GpuConfig) -> LocalBoxFuture<'a, anyhow::Result<()>> {
            self.log.borrow_mut().push("apply");
            async { Ok(()) }.boxed_local()
        }
        fn prepare_reset(&self) -> LocalBoxFuture<'_, anyhow::Result<()>> {
            let fail = self.fail_prepare;
            async move {
                anyhow::ensure!(!fail, "synthetic recovery failure");
                Ok(())
            }
            .boxed_local()
        }
        fn reset_clocks(&self) -> anyhow::Result<()> {
            anyhow::ensure!(!self.fail_reset, "synthetic reset failure");
            Ok(())
        }
        fn release_fan_control(&self) -> LocalBoxFuture<'_, anyhow::Result<()>> {
            async {
                self.stop("release").await;
                Ok(())
            }
            .boxed_local()
        }
        fn cleanup(&self) -> LocalBoxFuture<'_, ()> {
            self.stop("cleanup").boxed_local()
        }
        fn get_stats(&self, _: Option<&GpuConfig>) -> DeviceStats {
            unreachable!()
        }
        fn get_clocks_info(&self, _: Option<&GpuConfig>) -> anyhow::Result<ClocksInfo> {
            unreachable!()
        }
        fn get_power_states(&self, _: Option<&GpuConfig>) -> PowerStates {
            unreachable!()
        }
        fn get_power_profile_modes(&self) -> anyhow::Result<PowerProfileModesTable> {
            unreachable!()
        }
        fn vbios_dump(&self) -> anyhow::Result<Vec<u8>> {
            unreachable!()
        }
        fn process_list(&self) -> anyhow::Result<ProcessList> {
            unreachable!()
        }
    }

    async fn assert_loop_stopped(ticks: &Cell<u32>) {
        let stopped = ticks.get();
        sleep(Duration::from_millis(30)).await;
        assert_eq!(ticks.get(), stopped, "the old fan loop is still running");
    }

    #[tokio::test]
    async fn failed_reset_during_reload_releases_fans_instead_of_leaking_the_loop() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let no_gpus = tempfile::tempdir().unwrap();
                for (fail_prepare, fail_reset) in [(true, false), (false, true)] {
                    let log = Rc::default();
                    let controller = FanLoopController::started(&log, fail_prepare, fail_reset);
                    let ticks = controller.ticks.clone();
                    let handler = handler_with(
                        Config::default(),
                        BTreeMap::from([("gpu".into(), Box::new(controller) as DynGpuController)]),
                    );
                    handler.reload_gpus_from(no_gpus.path()).await;
                    assert!(handler.gpu_controllers.read().await.is_empty());
                    assert_eq!(*log.borrow(), ["release"]);
                    assert_loop_stopped(&ticks).await;
                }
            })
            .await;
    }

    /// A GPU whose reset fails, as an NVIDIA GPU that left the bus now does
    /// instead of panicking, does not keep the GPUs after it from being cleaned
    /// up, on reload as on shutdown, which then returns so the daemon can exit.
    #[tokio::test]
    async fn reload_and_shutdown_clean_up_the_gpus_after_a_lost_one() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let no_gpus = tempfile::tempdir().unwrap();
                for reload in [true, false] {
                    let (lost_log, ok_log) = (Rc::default(), Rc::default());
                    let lost = FanLoopController::started(&lost_log, false, true);
                    let ok = FanLoopController::started(&ok_log, false, false);
                    let ticks = [lost.ticks.clone(), ok.ticks.clone()];
                    let handler = handler_with(
                        Config::default(),
                        BTreeMap::from([
                            ("0-lost".into(), Box::new(lost) as DynGpuController),
                            ("1-ok".into(), Box::new(ok) as DynGpuController),
                        ]),
                    );
                    if reload {
                        handler.reload_gpus_from(no_gpus.path()).await;
                        assert_eq!(*ok_log.borrow(), ["cleanup"]);
                    } else {
                        tokio::time::timeout(Duration::from_secs(10), handler.shutdown(false))
                            .await
                            .expect("shutdown cleanup must return to exit");
                        assert_eq!(*ok_log.borrow(), ["apply", "cleanup"]);
                    }
                    assert_eq!(*lost_log.borrow(), ["release"]);
                    for ticks in &ticks {
                        assert_loop_stopped(ticks).await;
                    }
                }
            })
            .await;
    }

    #[tokio::test]
    async fn reload_requests_survive_a_reload_loop_that_ended() {
        // This handler's reload receiver is already gone.
        let handler = handler_with(Config::default(), BTreeMap::new());
        handler.notify_reload_gpus(Duration::ZERO).await;
    }

    #[tokio::test]
    async fn failed_reset_during_profile_switch_releases_fans_without_cleanup() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let log = Rc::default();
                let controller = FanLoopController::started(&log, false, true);
                let ticks = controller.ticks.clone();
                let mut config = Config::default();
                config
                    .profiles
                    .insert(Rc::from("other"), Profile::default());
                let handler = handler_with(
                    config,
                    BTreeMap::from([("gpu".into(), Box::new(controller) as DynGpuController)]),
                );
                handler
                    .set_profile(Some(Rc::from("other")), false)
                    .await
                    .unwrap();
                // Neither the default settings nor the rail-releasing cleanup ran.
                assert_eq!(*log.borrow(), ["release"]);
                assert_loop_stopped(&ticks).await;
            })
            .await;
    }
}
