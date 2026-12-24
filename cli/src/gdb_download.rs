//! Downloads a GDB release published by v5gdb via GitHub releases.
//!
//! See `xtask/src/gdb.rs` for the release process.

use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use indicatif::{ProgressBar, ProgressStyle};
use sha2::{Digest, Sha256};
use tracing::{debug, warn};

/// The version of the GDB repack supported by this version of v5gdb.
pub const VERSION: &str = "15.2.1-1.1-r2";
/// Prefix of the archives' file names and the directories they're extracted to, which are followed
/// by `<version>-<platform>`.
const NAME_PREFIX: &str = "arm-none-eabi-gdb-";
const RELEASES_URL: &str = "https://github.com/vexide/v5gdb/releases/download";

/// Hashes of each platform's archive from the release's SHA256SUMS, to prevent corrupted downloads.
const SHA256SUMS: &[(&str, &str)] = &[
    (
        "darwin-arm64",
        "6f765bd59d7f59b9d336c89663bd44afa4fdbcff51693ec71bcebdc018cc8a69",
    ),
    (
        "darwin-x64",
        "2b4945a1557c6653feb8cc441c2ac835a67dfd1b4576c99487a4e8ce9b0bf855",
    ),
    (
        "linux-arm64",
        "07fb83d5f64ec7747ba0f83654557fb213539c9cb9c45b145d395b7973ae3a9a",
    ),
    (
        "linux-x64",
        "c3d7a0ca1386339771a2eca3527d21be77be9f315ebbe6709384526bd370d6ca",
    ),
    (
        "win32-x64",
        "c8851966fee34c2599290699bf5c14b89ef5b6671143c0ae77917e60a9bfe88f",
    ),
];

const ARCHIVE_EXT: &str = cfg_select! {
    windows => "zip",
    _ => "tar.gz",
};

/// Returns the newest GDB that has been downloaded, which might be outdated.
pub fn installed() -> Option<PathBuf> {
    let bundle = Bundle::current().ok()?;
    let suffix = format!("-{}", bundle.platform);

    fs::read_dir(install_dir().ok()?)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            // Is this GDB? If so, what version?
            let exe = locate_gdb_exe(&entry.path());
            if exe.is_file() {
                let name = entry.file_name().into_string().ok()?;
                let version = name.strip_prefix(NAME_PREFIX)?.strip_suffix(&suffix)?;
                Some((version_key(version), exe))
            } else {
                None
            }
        })
        .max_by(|(k1, _), (k2, _)| k1.cmp(k2))
        .map(|(_, exe)| exe)
}

/// Downloads GDB [`VERSION`] if it isn't already installed, removes other versions, and returns
/// the path to its executable.
pub fn install() -> Result<PathBuf> {
    let bundle = Bundle::current()?;
    let install_dir = install_dir()?;
    let name = bundle.name();
    let exe = locate_gdb_exe(&install_dir.join(&name));

    if !exe.is_file() {
        let archive = bundle.download()?;
        bundle.extract(&archive, &install_dir)?;
        if !exe.is_file() {
            bail!("the downloaded GDB doesn't contain {}", exe.display());
        }
        eprintln!("Installed GDB to {}", install_dir.join(&name).display());
    }

    remove_other_versions(&install_dir, &name);
    Ok(exe)
}

/// Attempts to remove every downloaded GDB except `keep`.
///
/// This can be used to prevent older versions from continuing to take up space.
fn remove_other_versions(install_dir: &Path, keep: &str) {
    let Ok(entries) = fs::read_dir(install_dir) else {
        warn!("Couldn't find & remove older GDB versions: directory was unreadable");
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        if name == keep {
            continue;
        }

        if name.to_string_lossy().starts_with(NAME_PREFIX) {
            debug!(path = ?entry.path(), "Removing old GDB");
            if let Err(err) = fs::remove_dir_all(entry.path()) {
                warn!(
                    "Couldn't remove old GDB at {}: {err}",
                    entry.path().display()
                );
            }
        }
    }
}

/// Builds a list of components that can be used for comparing versions like `15.2.1-1.1-r2`.
fn version_key(version: &str) -> Vec<u64> {
    version
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse().ok())
        .collect()
}

/// Gets the path of the GDB executable inside an extracted archive.
fn locate_gdb_exe(dir: &Path) -> PathBuf {
    let name = format!("arm-none-eabi-gdb-py3{}", env::consts::EXE_SUFFIX);
    dir.join("bin").join(name)
}

/// Gets the directory that GDB is downloaded into.
pub fn install_dir() -> Result<PathBuf> {
    let data_dir = dirs::data_local_dir()
        .context("couldn't find a data directory to download GDB into (is $HOME set?)")?;
    Ok(data_dir.join("v5gdb").join("gdb"))
}

/// A GDB archive for one platform.
struct Bundle {
    /// The platform name used in the archive's file name.
    platform: &'static str,
    sha256: &'static str,
}

impl Bundle {
    fn current() -> Result<Self> {
        let platform = match (env::consts::OS, env::consts::ARCH) {
            ("macos", "aarch64") => "darwin-arm64",
            ("macos", "x86_64") => "darwin-x64",
            ("linux", "aarch64") => "linux-arm64",
            ("linux", "x86_64") => "linux-x64",
            // There's no xPack Windows on ARM build, but Windows can emulate x64 programs.
            ("windows", "x86_64" | "aarch64") => "win32-x64",
            (os, arch) => bail!("v5gdb doesn't have a prebuilt GDB for {os} on {arch}"),
        };
        let (_, sha256) = SHA256SUMS
            .iter()
            .find(|(name, _)| *name == platform)
            .expect("every supported platform should have a corresponding hash");
        Ok(Self { platform, sha256 })
    }

    /// The archive's top-level directory.
    fn name(&self) -> String {
        format!("{NAME_PREFIX}{VERSION}-{}", self.platform)
    }

    /// Downloads the archive and checks its hash.
    fn download(&self) -> Result<Vec<u8>> {
        let url = format!(
            "{RELEASES_URL}/gdb-v{VERSION}/{}.{ARCHIVE_EXT}",
            self.name()
        );
        let response = ureq::get(&url)
            .call()
            .with_context(|| format!("failed to download {url}"))?;

        let body = response.into_body();
        eprintln!("Downloading GDB (v{VERSION})");
        let progress = match body.content_length() {
            Some(len) => ProgressBar::new(len),
            None => ProgressBar::no_length(),
        };
        progress.set_style(
            ProgressStyle::with_template(
                "{percent:>3.bold}% [{bar:40.blue}] ({bytes}/{total_bytes}, {eta} remaining) \
                 {bytes_per_sec}",
            )
            .expect("template is valid")
            .progress_chars("=> "),
        );

        let mut archive = vec![];
        progress
            .wrap_read(body.into_reader())
            .read_to_end(&mut archive)
            .with_context(|| format!("failed to download {url}"))?;
        progress.finish();

        let hash: String = Sha256::digest(&archive)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if hash != self.sha256 {
            bail!("{url} has SHA-256 {hash}, but {} was expected", self.sha256);
        }
        Ok(archive)
    }

    /// Extracts the archive into `install_dir`.
    ///
    /// Files are extracted into a temporary directory first so that an interrupted extraction
    /// isn't mistaken for a complete one.
    fn extract(&self, archive: &[u8], install_dir: &Path) -> Result<()> {
        let name = self.name();
        let partial = install_dir.join(format!("{name}.partial"));
        let dest = install_dir.join(&name);

        _ = fs::remove_dir_all(&partial);
        fs::create_dir_all(&partial)
            .with_context(|| format!("failed to create {}", partial.display()))?;
        unpack(archive, &partial)
            .with_context(|| format!("failed to extract GDB into {}", partial.display()))?;

        _ = fs::remove_dir_all(&dest);
        fs::rename(partial.join(&name), &dest)
            .with_context(|| format!("failed to move GDB into {}", dest.display()))?;
        _ = fs::remove_dir_all(&partial);
        Ok(())
    }
}

#[cfg(windows)]
fn unpack(archive: &[u8], dest: &Path) -> Result<()> {
    zip::ZipArchive::new(io::Cursor::new(archive))?.extract(dest)?;
    Ok(())
}

#[cfg(not(windows))]
fn unpack(archive: &[u8], dest: &Path) -> io::Result<()> {
    tar::Archive::new(flate2::read::GzDecoder::new(archive)).unpack(dest)
}

#[cfg(test)]
mod tests {
    use super::version_key;

    #[test]
    fn versions_sort_numerically() {
        assert!(version_key("15.2.1-1.1-r10") > version_key("15.2.1-1.1-r2"));
        assert!(version_key("15.2.1-1.1-r1") > version_key("9.3.1-1.1-r5"));
    }
}
