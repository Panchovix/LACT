//! One-shot state for the native systemd service. Never an alternative config
//! source: the next process writes only settings from its own configuration.
use anyhow::{Context, ensure};
use lact_schema::config::ClocksConfiguration;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use tracing::warn;

const DIRECTORY: &str = "/run/lactd-restart";
const STATE: &str = "handoff.json";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreservedGpu {
    pub uuid: String,
    pub clocks: Option<ClocksConfiguration>,
    pub recovery_required: bool,
    pub original_target: Option<u32>,
}

impl PreservedGpu {
    #[cfg(any(feature = "nvidia", test))]
    pub(crate) fn matches(&self, uuid: Option<&str>) -> bool {
        !self.uuid.is_empty() && Some(self.uuid.as_str()) == uuid
    }
}

pub(crate) type Handoff = BTreeMap<String, PreservedGpu>;

// Only use the directory managed by this unit. It is removed on a normal
// stop and on reboot. Never create it ourselves or follow a substituted link.
pub(crate) fn directory() -> Option<&'static Path> {
    let path = Path::new(DIRECTORY);
    std::env::split_paths(&std::env::var_os("RUNTIME_DIRECTORY")?)
        .any(|entry| entry == path)
        .then_some(path)
}

fn check_directory(path: &Path) -> anyhow::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir()
            && meta.uid() == nix::unistd::getuid().as_raw()
            && meta.mode() & 0o777 == 0o700,
        "Invalid restart directory permissions"
    );
    Ok(())
}

pub(crate) fn save(path: &Path, cards: &Handoff) -> anyhow::Result<()> {
    check_directory(path)?;
    let temp = path.join(format!("handoff-{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        serde_json::to_writer(&mut file, cards)?;
        fs::rename(&temp, path.join(STATE))?;
        anyhow::Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

pub(super) fn take(path: &Path) -> anyhow::Result<Handoff> {
    check_directory(path)?;
    let src = path.join(STATE);
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(&src)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Handoff::new()),
        Err(e) => return Err(e.into()),
    };
    // Unlink before parsing or accessing any GPU. Even a crash during startup
    // cannot turn this into authority for a later invocation.
    fs::remove_file(src)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == nix::unistd::getuid().as_raw()
            && meta.mode() & 0o777 == 0o600,
        "Invalid restart file permissions"
    );
    serde_json::from_reader(std::io::BufReader::new(&mut file)).context("Invalid restart data")
}

pub(crate) fn consume() -> Handoff {
    directory().map_or_else(Handoff::new, |path| {
        take(path).unwrap_or_else(|err| {
            warn!("ignoring restart handoff: {err:#}");
            Handoff::new()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn round_trip_preserves_negative_offsets_and_original_target_once() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let mut clocks = ClocksConfiguration::default();
        clocks.mem_clock_offsets.insert(0, -2000);
        clocks.clock_domain_offsets.insert(1, 450);
        clocks.clock_domain_voltage_offsets.insert(2, -10);
        let state = PreservedGpu {
            uuid: "GPU-test".into(),
            clocks: Some(clocks.clone()),
            recovery_required: false,
            original_target: Some(83),
        };
        save(dir.path(), &Handoff::from([("card".into(), state)])).unwrap();
        let card = take(dir.path()).unwrap().remove("card").unwrap();
        assert!(card.matches(Some("GPU-test")));
        assert!(!card.matches(Some("other")));
        assert!(!card.matches(None));
        assert_eq!(card.clocks, Some(clocks));
        assert_eq!(card.original_target, Some(83));
        assert!(take(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn invalid_state_is_consumed_and_insecure_directories_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(save(dir.path(), &Handoff::new()).is_err());
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let state = dir.path().join(STATE);
        fs::write(&state, b"invalid").unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(take(dir.path()).is_err());
        assert!(!state.exists());
        let source = dir.path().join("untouched");
        fs::write(&source, b"{}").unwrap();
        symlink(&source, &state).unwrap();
        assert!(take(dir.path()).is_err());
        assert!(source.exists());
    }
}
