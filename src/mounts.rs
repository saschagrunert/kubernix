//! The mounts below the run root and the rootless CRI storage, which get
//! removed on shutdown and on the next start after an unclean exit.

use crate::{
    Config,
    config::{self, CriRuntime},
};
use anyhow::{Context, Result};
use log::{debug, warn};
use nix::mount::{MntFlags, umount2};
use std::{
    ffi::OsString,
    fs,
    io::{BufRead, BufReader},
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
    thread::sleep,
    time::{Duration, Instant},
};

/// Remove CRI storage directories while still inside the user namespace.
/// Image layers contain files owned by unmapped uids that become
/// unremovable after rootlesskit exits. Unmounts any lingering
/// container overlays first so remove_dir_all can succeed. Runs on
/// shutdown and on startup, for the leftovers of an unclean exit.
pub(crate) fn cleanup_rootless_storage(config: &Config) {
    if !config.is_rootless() {
        return;
    }
    debug!("Removing rootless CRI storage");
    let root = config.root();
    for runtime in CriRuntime::ALL {
        let dir = root.join(runtime.name());
        if !dir.exists() {
            continue;
        }
        umount_below(&dir, Duration::ZERO);
        remove_rootless_storage(&dir);
    }
}

/// Remove the storage and state directories of all nodes below the CRI
/// directory, but keep the logs and configs of the nodes. Only the
/// storage contains files of unmapped users, which cannot be removed
/// from outside of the user namespace.
fn remove_rootless_storage(dir: &Path) {
    let Ok(nodes) = fs::read_dir(dir) else {
        return;
    };
    for node in nodes.flatten().map(|x| x.path()) {
        for storage in ROOTLESS_STORAGE_DIRS
            .iter()
            .copied()
            .chain(config::OciRuntime::ALL.iter().map(|x| x.name()))
        {
            let path = node.join(storage);
            if path.exists()
                && let Err(e) = fs::remove_dir_all(&path)
            {
                debug!("Unable to remove '{}': {}", path.display(), e);
            }
        }
    }
}

/// Unmount everything below the root, deepest first. Busy mounts get
/// retried until the timeout passed and are lazily detached afterwards.
pub(crate) fn umount_below(root: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let mount_points = match read_mount_points(root) {
            Ok(mount_points) => mount_points,
            Err(e) => {
                warn!("Unable to retrieve mounts: {e:#}");
                return;
            }
        };
        if mount_points.is_empty() {
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        for dest in &mount_points {
            debug!("Removing mount: {}", dest.display());
            if let Err(e) = umount2(dest, MntFlags::empty()) {
                debug!("Unable to umount '{}': {}", dest.display(), e);
            }
        }
        sleep(Duration::from_millis(500));
    }

    for dest in read_mount_points(root).unwrap_or_default() {
        debug!("Detaching mount: {}", dest.display());
        if let Err(e) = umount2(&dest, MntFlags::MNT_DETACH) {
            debug!("Unable to detach '{}': {}", dest.display(), e);
        }
    }
    for dest in read_mount_points(root).unwrap_or_default() {
        warn!(
            "Unable to remove mount '{}', may need manual cleanup",
            dest.display()
        );
    }
}

/// The CRI storage and state directories of a node, removed on rootless
/// shutdown in addition to the OCI runtime state directories.
const ROOTLESS_STORAGE_DIRS: &[&str] = &["containers", "root", "state"];

/// Read mount points from /proc/mounts filtered by the given root path,
/// sorted deepest-first for safe unmounting.
fn read_mount_points(root: &Path) -> Result<Vec<PathBuf>> {
    let file = fs::File::open("/proc/mounts").context("Unable to open /proc/mounts")?;
    let reader = BufReader::new(file);
    let mut points: Vec<PathBuf> = reader
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| line.split_whitespace().nth(1).map(unescape_mount_path))
        .filter(|p| p.starts_with(root) && p != root)
        .collect();
    points.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    Ok(points)
}

/// Decode the octal escapes of /proc/mounts paths, for example `\040`
/// for a space.
fn unescape_mount_path(path: &str) -> PathBuf {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escape = bytes
            .get(i + 1..i + 4)
            .filter(|digits| bytes[i] == b'\\' && digits.iter().all(|d| (b'0'..=b'7').contains(d)));
        if let Some(digits) = escape {
            let value = digits
                .iter()
                .fold(0u32, |acc, d| acc * 8 + u32::from(d - b'0'));
            out.push(u8::try_from(value).unwrap_or(b'?'));
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    PathBuf::from(OsString::from_vec(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn remove_rootless_storage_keeps_logs_and_configs() -> Result<()> {
        let dir = tempdir()?;
        let node = dir.path().join("node-0");
        for storage in [
            "containers/storage",
            "root",
            "state",
            "crun",
            "runc",
            "crio.conf.d",
        ] {
            fs::create_dir_all(node.join(storage))?;
        }
        fs::write(node.join("crio.log"), "log")?;
        remove_rootless_storage(dir.path());
        let mut left = fs::read_dir(&node)?
            .map(|x| Ok(x?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>>>()?;
        left.sort();
        assert_eq!(left, ["crio.conf.d", "crio.log"]);
        Ok(())
    }

    #[test]
    fn unescape_mount_path_octal() {
        assert_eq!(
            unescape_mount_path(r"/run\040dir/a\011b\134c"),
            PathBuf::from("/run dir/a\tb\\c")
        );
        assert_eq!(
            unescape_mount_path(r"/plain\04"),
            PathBuf::from(r"/plain\04")
        );
        assert_eq!(
            unescape_mount_path(r"/no\999escape"),
            PathBuf::from(r"/no\999escape")
        );
    }

    #[test]
    fn read_mount_points_empty_for_nonexistent_root() {
        let points = read_mount_points(Path::new("/nonexistent")).unwrap();
        assert!(points.is_empty(), "{points:?}");
    }

    #[test]
    fn read_mount_points_excludes_root_itself() {
        let dir = tempdir().unwrap();
        let points = read_mount_points(dir.path()).unwrap();
        assert!(points.is_empty(), "{points:?}");
    }
}
