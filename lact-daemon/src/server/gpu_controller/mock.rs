use super::{CommonControllerInfo, GpuController, read_mock_snapshot};
use crate::server::handler::SnapshotDeviceInfo;
use amdgpu_sysfs::gpu_handle::power_profile_mode::PowerProfileModesTable;
use anyhow::{Context, anyhow};
use futures::{FutureExt, future::LocalBoxFuture};
use lact_schema::{
    ClocksInfo, DeviceApiInfo, DeviceInfo, DeviceStats, DeviceType, PowerStates, ProcessList,
    config::GpuConfig,
};

pub(crate) struct MockGpuController {
    common: CommonControllerInfo,
    snapshot: SnapshotDeviceInfo,
}

impl MockGpuController {
    pub(crate) fn new(common: CommonControllerInfo) -> Option<Self> {
        read_mock_snapshot(&common.sysfs_path).map(|snapshot| Self { common, snapshot })
    }
}

impl GpuController for MockGpuController {
    fn controller_type(&self) -> &'static str {
        "mock"
    }

    fn controller_info(&self) -> &CommonControllerInfo {
        &self.common
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::Dedicated
    }

    fn friendly_name(&self) -> Option<String> {
        self.snapshot
            .info
            .drm_info
            .as_ref()
            .and_then(|info| info.device_name.clone())
            .or_else(|| self.common.pci_info.device_pci_info.model.clone())
    }

    fn get_info(
        &self,
        _unique_vendor: bool,
        include_api_info: bool,
    ) -> LocalBoxFuture<'_, DeviceInfo> {
        let mut info = self.snapshot.info.clone();
        if !include_api_info {
            info.api_info = DeviceApiInfo::default();
        }
        async move { info }.boxed_local()
    }

    fn get_api_info(&self, _unique_vendor: bool) -> LocalBoxFuture<'_, DeviceApiInfo> {
        async { self.snapshot.info.api_info.clone() }.boxed_local()
    }

    fn apply_config<'a>(
        &'a self,
        _config: &'a GpuConfig,
    ) -> LocalBoxFuture<'a, anyhow::Result<()>> {
        async {
            Err(anyhow!(
                "Applying settings is not supported on mock controllers"
            ))
        }
        .boxed_local()
    }

    fn get_stats(&self, _gpu_config: Option<&GpuConfig>) -> DeviceStats {
        self.snapshot.stats.clone()
    }

    fn get_clocks_info(&self, _gpu_config: Option<&GpuConfig>) -> anyhow::Result<ClocksInfo> {
        self.snapshot
            .clocks_info
            .clone()
            .context("No clocks info in snapshot")
    }

    fn get_power_states(&self, _gpu_config: Option<&GpuConfig>) -> PowerStates {
        self.snapshot.power_states.clone()
    }

    fn reset_clocks(&self) -> anyhow::Result<()> {
        Err(anyhow!("Reset is not supported on mock controllers"))
    }

    fn get_power_profile_modes(&self) -> anyhow::Result<PowerProfileModesTable> {
        Err(anyhow!("Not supported on mock controllers"))
    }

    fn vbios_dump(&self) -> anyhow::Result<Vec<u8>> {
        Err(anyhow!("VBIOS dump is not supported on mock controllers"))
    }

    fn process_list(&self) -> anyhow::Result<ProcessList> {
        Ok(ProcessList::default())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{build_controller_info, init_controller};
    use crate::{config::Config, server::handler::read_pci_db};
    use lact_schema::{ClocksTable, config::GpuConfig};
    use std::{fs, path::Path};

    #[tokio::test]
    async fn nvidia_fixtures_are_read_only_and_missing_data_is_an_error() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/snapshots/nvidia");
        let db = read_pci_db();
        for (name, card) in [
            ("rtx2060super", "card0"),
            ("rtx3060ti", "card0"),
            ("rtx4070super", "card1"),
            ("rtx4080", "card1"),
            ("rtx5060", "card0"),
        ] {
            let path = root.join(name).join(card).join("device");
            let common = build_controller_info(path, &db).unwrap();
            assert!(common.pci_slot_name.starts_with("ffff:"));
            let ctl = init_controller(common.clone(), &Config::default()).unwrap();
            assert_eq!(ctl.controller_type(), "mock");
            let info = ctl.get_info(false, false).await;
            assert!(info.driver.starts_with("nvidia"));
            let _ = ctl.get_api_info(false).await;
            let _ = ctl.get_stats(None);
            let Some(ClocksTable::Nvidia(table)) = ctl.get_clocks_info(None).unwrap().table else {
                panic!("Missing NVIDIA clock table for {name}");
            };
            assert!(!table.gpu_vf_curve.is_empty());
            if name == "rtx4080" {
                let drm = info.drm_info.unwrap();
                assert_eq!(drm.streaming_multiprocessors, Some(76));
                assert_eq!(drm.cuda_cores, Some(9728));
                assert_eq!(table.gpu_vf_curve.len(), 127);
                let domains = table.domain_offsets();
                assert_eq!(domains.len(), 2);
                assert_eq!((domains[0].domain, domains[0].name.as_str()), (1, "XBAR"));
                assert_eq!((domains[1].domain, domains[1].name.as_str()), (2, "SYS"));
                assert!(domains.iter().all(|entry| entry.voltage.is_none()));
            }
            if name == "rtx5060" {
                let domains = table.domain_offsets();
                assert_eq!(domains.len(), 2);
                for entry in domains.iter() {
                    let voltage = entry.voltage.unwrap();
                    assert_eq!((voltage.min, voltage.max), (-50, 50));
                }
            }
            assert!(ctl.apply_config(&GpuConfig::default()).await.is_err());
            assert!(ctl.reset_clocks().is_err());
            let dir = tempfile::tempdir().unwrap();
            let mut incomplete = common;
            incomplete.sysfs_path = dir.path().join("card0/device");
            assert!(init_controller(incomplete.clone(), &Config::default()).is_err());
            fs::write(dir.path().join("info.json"), "{").unwrap();
            assert!(init_controller(incomplete, &Config::default()).is_err());
        }
    }
}
