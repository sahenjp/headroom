//! Verify the exact official runtime archive before extracting executable code.
//! No executable override, ambient CLI lookup, update or runtime download.
use std::{
    fs::{File, Permissions},
    io::{self, Read},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    process::Stdio,
};

use ring::digest;
use tempfile::TempDir;
use tokio::process::Command;

use crate::{Error, Result};

// Source: copilot-sdk 2.0.12 / cli-version-in-process.txt, release v1.0.125.
// Check the archived bytes, not a path that could be replaced between reads.
fn package() -> Result<(&'static str, &'static str)> {
    match (
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "musl"),
    ) {
        ("linux", "x86_64", false) => Ok((
            "linux-x64",
            "c8a0933641e456b8521c001c859d0efc5f8f93965585d20c2b5d2cc96407610e",
        )),
        ("linux", "aarch64", false) => Ok((
            "linux-arm64",
            "a543a6ec575b00f38cdf3c5a0e587ca1167a3982f7cb405e52fff36a389a81f5",
        )),
        ("linux", "x86_64", true) => Ok((
            "linuxmusl-x64",
            "23a9fc2607e3122379376d8b8a3281b496eb80cbcbebf8299671005095aa31fd",
        )),
        ("linux", "aarch64", true) => Ok((
            "linuxmusl-arm64",
            "95520bbc0975f3ab23880d0603e7b2e56ea2c7ae2f452223762be798c36a4380",
        )),
        ("macos", "x86_64", _) => Ok((
            "darwin-x64",
            "ce498e5c9df3ebaf94812e5f254f325fdb8b232985839204530860f5aaee25df",
        )),
        ("macos", "aarch64", _) => Ok((
            "darwin-arm64",
            "9e747d16fe72dcb5871bee1d0203316606fb1c845b4a6363af7b531332bdaa33",
        )),
        _ => Err(Error::InvalidConfiguration),
    }
}

/// Privately staged runtime for one CLI invocation. The package is supplied
/// by the operator. Verifying it neither starts a process nor authenticates.
pub struct Runtime(TempDir);

impl Runtime {
    pub fn verify(path: &Path) -> Result<Self> {
        let (platform, expected) = package()?;
        let file = File::from(
            rustix::fs::open(
                path,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .map_err(|_| Error::InvalidConfiguration)?,
        );
        let meta = file.metadata().map_err(|_| Error::InvalidConfiguration)?;
        const LIMIT: u64 = 256 * 1024 * 1024;
        if !meta.is_file() || meta.len() > LIMIT {
            return Err(Error::InvalidConfiguration);
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Error::InvalidConfiguration)?;
        let hash = digest::digest(&digest::SHA256, &bytes);
        let hash: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        if hash != expected {
            return Err(Error::InvalidConfiguration);
        }
        Self::stage(platform, &bytes).map_err(|_| Error::InvalidConfiguration)
    }

    fn stage(platform: &str, bytes: &[u8]) -> io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("headroom-sdk-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
        let root = format!("package/prebuilds/{platform}/");
        let mut count = 0;
        for entry in archive.entries()? {
            let mut entry = entry?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let (name, mode) = match entry.path()?.to_str().and_then(|p| p.strip_prefix(&root)) {
                Some("copilot-runtime") => ("copilot-runtime", 0o700),
                Some("runtime.node") => ("runtime.node", 0o600),
                _ => continue,
            };
            // Never use an archive path, symlink or mode as an output path or permission.
            let mut output = File::options()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(dir.path().join(name))?;
            if io::copy(&mut entry, &mut output)? == 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            count += 1;
        }
        if count != 2 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self(dir))
    }

    pub(super) fn dir(&self) -> &Path {
        self.0.path()
    }

    pub(super) fn command(&self, work: &Path) -> Command {
        let mut cmd = Command::new(self.dir().join("copilot-runtime"));
        cmd.env_clear()
            .env("HOME", work)
            .env("COPILOT_HOME", work)
            .env("TMPDIR", work)
            .env("COPILOT_DISABLE_KEYTAR", "1")
            .env("COPILOT_TELEMETRY_DISABLED", "true")
            .current_dir(work)
            .args(["--server", "--stdio", "--no-auto-update", "--no-auto-login"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_non_pinned_runtime_before_execution() {
        let package = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(package.path(), b"not a runtime").unwrap();
        assert!(Runtime::verify(package.path()).is_err());
    }

    #[test]
    fn empty_environment_and_fixed_argv_for_sdk_transport() {
        let runtime = Runtime(tempfile::tempdir().unwrap());
        let work = tempfile::tempdir_in(runtime.dir()).unwrap();
        let command = runtime.command(work.path());
        let cmd = command.as_std();
        assert!(cmd.get_args().any(|s| s == "--no-auto-login"));
        assert!(!cmd.get_args().any(|s| s == "--auth-token-env"));
        assert!(cmd
            .get_envs()
            .all(|(k, _)| !k.to_string_lossy().contains("TOKEN")));
        assert_eq!(cmd.get_current_dir().unwrap(), work.path());
    }
}
