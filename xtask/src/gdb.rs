//! Repackages the GDB from xPack's GNU Arm Embedded GCC releases.
//!
//! It's difficult to install GDB on some platforms (namely Windows, where one of the easiest ways
//! is through MinGW) and often requires admin permissions, which can make it difficult for
//! students to take advantage of v5gdb (which depends on GDB proper). PROS ships GDB, but it's an
//! old version without DAP support and thus can't be used by VS Code. A nice alternative is the GDB
//! from the xPack Embedded ARM toolchain, which is relocatable and modern, but those toolchains
//! are fairly large - the compressed download is ~250 MB. This module contains functions for
//! repacking the xPack toolchain to only contain the things that v5gdb actually uses, i.e. GDB and
//! its dependencies. Everything from xPack is copied into the repack without modification.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use digest_io::IoWrapper;
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use goblin::{Object, mach::Mach};
use sha2::{Digest, Sha256};
use ureq::http::header::USER_AGENT;

/// The xPack GNU Arm Embedded GCC release that GDB is taken from.
const XPACK_VERSION: &str = "15.2.1-1.1";
/// This allows us to publish new releases of the repack without updating xPack.
///
/// After publishing a new version, update `VERSION` and `SHA256SUMS` in `cli/src/gdb_download.rs`.
const REVISION: u32 = 2;

const XPACK_URL: &str = "https://github.com/xpack-dev-tools/arm-none-eabi-gcc-xpack";

/// xPack's archives.
const PLATFORMS: &[Platform] = &[
    Platform {
        name: "darwin-arm64",
        sha256: "574082d35e49a2bcbdc355836b2a3ae5e5bb3b9456c9f5e37177db2ab4aad870",
    },
    Platform {
        name: "darwin-x64",
        sha256: "5be906a5194c3173e145a58048e5607ffff947773237802b93e55e23c415f1b6",
    },
    Platform {
        name: "linux-arm64",
        sha256: "67980c7990eba7bb7ffdf39699102effd70889f5ac427be19a8c8a6c5fab2972",
    },
    Platform {
        name: "linux-x64",
        sha256: "da6a49ad4003944b823c6c93702a8787c922ab34bd7e918ec0eaf6933a9b1ff6",
    },
    Platform {
        name: "win32-x64",
        sha256: "bae6a3d1667697ce750c3b13d6d26d80973ecedc2cc87bf04869e83447fd93ea",
    },
];

/// Parts of the Python standard library that GDB doesn't need.
const EXCLUDED_PYTHON_DIRS: &[&str] = &["test", "idlelib", "tkinter", "turtledemo", "ensurepip"];

/// This is the version of the Python license we have checked in.
const WINDOWS_PYTHON_VERSION: &str = "3.13.12";
/// There's a bug in upstream xPack that means this doesn't get included, so we have to add it in
/// manually.
const WINDOWS_PYTHON_LICENSE: &[u8] = include_bytes!("../assets/python-win-LICENSE.txt");

/// The version of the repackaged GDB, as used in the release tag (`gdb-v<version>`).
pub fn version() -> String {
    format!("{XPACK_VERSION}-r{REVISION}")
}

pub fn repack(out_dir: &Path, platforms: &[String]) -> Result<()> {
    let selected = Platform::filter(platforms)?;

    let downloads = out_dir.join("downloads");
    fs::create_dir_all(&downloads)?;
    let dist = out_dir.join("dist");
    _ = fs::remove_dir_all(&dist);
    fs::create_dir_all(&dist)?;

    let mut sums = String::new();
    let mut versions = None;
    for platform in selected {
        let (bundle, bundle_versions) = platform.repack(&downloads, &dist)?;
        let filename = bundle.file_name().unwrap().display();
        sums += &format!("{}  {filename}\n", sha256_file(&bundle)?);
        versions = Some(bundle_versions);
    }

    fs::write(dist.join("SHA256SUMS"), &sums)?;
    if let Some(versions) = versions {
        fs::write(
            out_dir.join("release-notes.md"),
            release_notes(&versions, &sums),
        )?;
    }
    print!("\n{sums}");
    Ok(())
}

struct Platform {
    /// Platform name used in xPack release bundle.
    name: &'static str,
    /// Hash of this xPack release bundle.
    sha256: &'static str,
}

/// How a file from xPack's archive is treated in the repack.
#[derive(PartialEq, Clone, Copy)]
enum Role {
    /// This file is always included in the repack.
    Root,
    /// The file is a shared library that's only kept if a [`Root`](Self::Root) links to it.
    Library,
    /// The file is not kept in the repack nor read out of the source archive.
    Skip,
}

impl Platform {
    fn is_windows(&self) -> bool {
        self.name.starts_with("win32")
    }

    fn format(&self) -> ArchiveFormat {
        if self.is_windows() {
            ArchiveFormat::Zip
        } else {
            ArchiveFormat::TarGz
        }
    }

    fn gdb_exe(&self) -> &'static str {
        if self.is_windows() {
            "bin/arm-none-eabi-gdb-py3.exe"
        } else {
            "bin/arm-none-eabi-gdb-py3"
        }
    }

    /// Get all platforms with names in `platforms`. If `platforms` is empty, returns all platforms.
    fn filter(platforms: &[String]) -> Result<Vec<&Self>> {
        if platforms.is_empty() {
            Ok(PLATFORMS.iter().collect())
        } else {
            platforms
                .iter()
                .map(|name| {
                    PLATFORMS
                        .iter()
                        .find(|p| p.name == name)
                        .with_context(|| format!("xPack has no known GDB build for {name}"))
                })
                .collect::<Result<_>>()
        }
    }

    /// Returns the role of a certain file in the xPack archive for this platform.
    fn role(&self, rel: &str) -> Role {
        if rel == self.gdb_exe()
            || rel.starts_with("arm-none-eabi/share/gdb/")
            || rel.starts_with("distro-info/")
            // Windows: Python's extension modules and its standard library.
            || rel.starts_with("bin/DLLs/")
            || (rel.starts_with("bin/python") && rel.ends_with(".zip"))
        {
            return Role::Root;
        }

        // macOS and Linux: lib/python3.X/...
        if let Some(rest) = rel.strip_prefix("lib/python3") {
            let mut parts = rest.split('/').skip(1);
            let dir = parts.next().unwrap_or_default();
            let subdir = parts.next().unwrap_or_default();

            // GDB doesn't use these.
            let excluded_module = dir == "lib-dynload" && subdir.starts_with("_tkinter");
            if EXCLUDED_PYTHON_DIRS.contains(&dir) || excluded_module {
                return Role::Skip;
            }
            return Role::Root;
        }

        // The other `arm-none-eabi-*` programs are binutils, GCC, and non-Python GDB.
        if rel.starts_with("bin/arm-none-eabi-") || rel.starts_with("libexec/gcc/") {
            return Role::Skip;
        }
        if rel.starts_with("bin/") || rel.starts_with("libexec/") {
            return Role::Library;
        }
        Role::Skip
    }

    /// Downloads this xPack archive from GitHub (if needed), then checks its SHA-256.
    fn download(&self, dir: &Path) -> Result<PathBuf> {
        let file = format!(
            "xpack-arm-none-eabi-gcc-{XPACK_VERSION}-{}.{}",
            self.name,
            self.format().ext()
        );
        let path = dir.join(&file);
        if path.exists() && sha256_file(&path)? == self.sha256 {
            return Ok(path);
        }

        let url = format!("{XPACK_URL}/releases/download/v{XPACK_VERSION}/{file}");
        println!("Downloading {url}");
        let partial = dir.join(format!("{file}.partial"));

        let mut body = ureq::get(&url)
            .header(USER_AGENT, "v5gdb-xtask (https://github.com/vexide/v5gdb)")
            .call()?
            .into_body()
            .into_reader();
        let mut dest = BufWriter::new(File::create(&partial)?);
        io::copy(&mut body, &mut dest)?;

        let hash = sha256_file(&partial)?;
        if hash != self.sha256 {
            bail!("{file} has SHA-256 {hash}, expected {}", self.sha256);
        }
        fs::rename(&partial, &path)?;
        Ok(path)
    }

    /// Writes the repack for this platform to `dist`, returning its path.
    fn repack(&self, downloads: &Path, dist: &Path) -> Result<(PathBuf, ComponentVersions)> {
        let archive = self.download(downloads)?;

        println!("Reading {}", archive.display());
        let mut tree = self
            .format()
            .read(&archive, |rel| self.role(rel) != Role::Skip)?;
        // HACK: xPack doesn't include the Python license on Windows, so we have to add it manually.
        // https://github.com/xpack-dev-tools/xbb-helper-xpack/issues/3
        if self.is_windows() {
            add_windows_python_license(&mut tree)?;
        }
        let versions = ComponentVersions::detect(&tree)?;

        let needed = self.needed_files(&tree)?;
        tree.retain(|rel, _| needed.contains(rel));
        tree.insert("README.md".into(), Entry::file(self.readme(&versions)));

        let name = format!("arm-none-eabi-gdb-{}-{}", version(), self.name);
        let path = dist.join(format!("{name}.{}", self.format().ext()));
        println!("Bundling {} ({} files)", path.display(), tree.len());
        self.format().write(&path, &name, &tree)?;
        Ok((path, versions))
    }

    /// Returns all filenames that are needed in the repack from `tree`.
    fn needed_files(&self, tree: &Tree) -> Result<BTreeSet<String>> {
        if !tree.contains_key(self.gdb_exe()) {
            bail!("{} isn't in the archive", self.gdb_exe());
        }

        let files_by_role = tree
            .keys()
            .map(|rel| (rel.as_ref(), self.role(rel)))
            .collect::<BTreeMap<&str, Role>>();

        // We look up libraries by filename only, which handles Mach-O paths starting with
        // `@rpath/...`. Lowercase because Windows DLL names are case-insensitive.
        let mut libraries = HashMap::new();
        for (&rel, &role) in &files_by_role {
            if role == Role::Library
                && let Some(other) = libraries.insert(file_name(rel).to_lowercase(), rel)
            {
                // It's a bit lazy to not actually read the directory names, but it makes the
                // dependency logic a little easier. If we encounter this error then this logic
                // should be refactored.
                bail!("{rel} and {other} have the same filename, not sure which to keep");
            }
        }

        let mut queue: Vec<&str> = files_by_role
            .into_iter()
            .filter(|&(_, role)| role == Role::Root)
            .map(|(rel, _)| rel)
            .collect();

        let mut needed = BTreeSet::new();
        while let Some(rel) = queue.pop() {
            if !needed.insert(rel.to_owned()) {
                continue;
            }

            match &tree[rel].kind {
                EntryKind::Symlink(target) => {
                    let dir = rel.rsplit_once('/').map_or("", |(dir, _)| dir);
                    let target = format!("{dir}/{target}");
                    // This doesn't canonicalize, so it could also trigger if a symlink does
                    // something like `../lib/foo`.
                    let (target, _) = tree.get_key_value(&target).with_context(|| {
                        format!("{rel} links to {target}, which wasn't assigned a role")
                    })?;
                    queue.push(target);
                }
                EntryKind::File(data) => {
                    // Libraries that aren't in the archive are from the OS, like libc.
                    queue.extend(
                        linked_libraries(data)
                            .into_iter()
                            .filter_map(|lib| libraries.get(&file_name(lib).to_lowercase())),
                    );
                }
            }
        }
        Ok(needed)
    }

    /// Generates the README for a repack.
    fn readme(&self, versions: &ComponentVersions) -> String {
        let ComponentVersions { gdb, python } = versions;
        let exe = self.gdb_exe();
        format!(
            "\
# arm-none-eabi GDB for v5gdb

Repack of GDB {gdb} for `arm-none-eabi` with Python {python}, built by the xPack project and taken
unmodified from the xPack GNU Arm Embedded GCC {XPACK_VERSION} release for {platform}.

- v5gdb: <https://github.com/vexide/v5gdb>
- Base xPack release: <{XPACK_URL}/releases/tag/v{XPACK_VERSION}>

## Contents

This repack is stripped to only contain the files needed to run `{exe}`, including:

- `{exe}`
- GDB's shared library dependencies, including Python {python}
- the Python standard library (without tests, IDLE, Tkinter, turtledemo, ensurepip)
- GDB's data directory (`arm-none-eabi/share/gdb`)
- `distro-info/`, which contains licenses

Other parts of the xPack toolchain, like compilers, binutils, newlib, etc. were removed. Files have
not been changed.

## Source code and licenses

GDB is free software, licensed under the GNU General Public License version 3 or later.
Licenses for any tools included in the xPack toolchain can be found in `distro-info/licenses/`.
",
            platform = self.name,
        )
    }
}

/// Files from an archive, by path relative to its top-level directory.
type Tree = BTreeMap<String, Entry>;

struct Entry {
    mode: u32,
    kind: EntryKind,
}

enum EntryKind {
    File(Vec<u8>),
    Symlink(String),
}

impl Entry {
    fn file(data: impl Into<Vec<u8>>) -> Self {
        Self {
            mode: 0o644, // rw- r-- r--
            kind: EntryKind::File(data.into()),
        }
    }
}

#[derive(Clone, Copy)]
enum ArchiveFormat {
    TarGz,
    Zip,
}

impl ArchiveFormat {
    fn ext(self) -> &'static str {
        match self {
            Self::TarGz => "tar.gz",
            Self::Zip => "zip",
        }
    }

    /// Reads the files of an archive that `keep` accepts.
    ///
    /// Paths passed to `keep` and in the resulting tree are relative to the archive's top-level
    /// directory.
    fn read(self, archive: &Path, keep: impl Fn(&str) -> bool) -> Result<Tree> {
        let reader = BufReader::new(File::open(archive)?);
        let mut tree = Tree::new();
        let wanted = |path: &str| {
            strip_top_dir(path)
                .filter(|rel| keep(rel))
                .map(str::to_owned)
        };

        match self {
            Self::TarGz => Self::read_tgz(reader, &mut tree, wanted)?,
            Self::Zip => Self::read_zip(reader, &mut tree, wanted)?,
        }
        Ok(tree)
    }

    /// Reads a tar.gz archive from `reader` into `tree`.
    ///
    /// `filter` is called on each file to decide whether to include it and what its path in `tree`
    /// should be.
    fn read_tgz(
        reader: BufReader<File>,
        tree: &mut Tree,
        filter: impl Fn(&str) -> Option<String>,
    ) -> Result<()> {
        let mut tar = tar::Archive::new(GzDecoder::new(reader));
        for entry in tar.entries()? {
            let mut entry = entry?;
            let kind = entry.header().entry_type();

            let path = entry.path()?.to_string_lossy().into_owned();
            let Some(dest) = filter(&path).filter(|_| !kind.is_dir()) else {
                continue;
            };

            let mode = entry.header().mode()?;
            let kind = if kind.is_symlink() {
                let target = entry.link_name()?.context("symlink without target")?;
                EntryKind::Symlink(target.to_string_lossy().into_owned())
            } else if kind.is_file() {
                let mut data = Vec::new();
                entry.read_to_end(&mut data)?;
                EntryKind::File(data)
            } else {
                bail!("{path}: unsupported tar entry type {kind:?}");
            };

            tree.insert(dest, Entry { mode, kind });
        }
        Ok(())
    }

    /// Reads a zip archive from `reader` into `tree`.
    ///
    /// `filter` is called on each file to decide whether to include it and what its path in `tree`
    /// should be.
    fn read_zip(
        reader: BufReader<File>,
        tree: &mut Tree,
        filter: impl Fn(&str) -> Option<String>,
    ) -> Result<()> {
        let mut zip = zip::ZipArchive::new(reader)?;
        for i in 0..zip.len() {
            let mut file = zip.by_index(i)?;
            if file.is_dir() {
                continue;
            }
            let path = file
                .enclosed_name()
                .with_context(|| format!("unsafe path in archive: {:?}", file.name()))?
                .to_string_lossy()
                // Windows.
                .replace('\\', "/");

            let Some(rel) = filter(&path) else {
                continue;
            };
            // Windows doesn't like them.
            if file.is_symlink() {
                bail!("{path}: symlinks in zip archives aren't supported");
            }

            let mut data = Vec::new();
            file.read_to_end(&mut data)?;
            let mode = file.unix_mode().unwrap_or(0o644);
            tree.insert(
                rel,
                Entry {
                    mode,
                    kind: EntryKind::File(data),
                },
            );
        }
        Ok(())
    }

    /// Writes `tree` to an archive under a `prefix/` directory.
    ///
    /// Timestamps and owners are fixed so the output is reproducible.
    fn write(self, archive: &Path, prefix: &str, tree: &Tree) -> Result<()> {
        let writer = BufWriter::new(File::create(archive)?);
        let archive_path = |rel: &str| format!("{prefix}/{rel}");

        match self {
            Self::TarGz => Self::write_tgz(writer, tree, archive_path)?,
            Self::Zip => Self::write_zip(writer, tree, archive_path)?,
        }
        Ok(())
    }

    /// Writes `tree` to `writer` as a tar.gz archive.
    ///
    /// `archive_path` is called on each file to get its path in the archive.
    fn write_tgz(
        writer: BufWriter<File>,
        tree: &Tree,
        archive_path: impl Fn(&str) -> String,
    ) -> Result<()> {
        let mut tar = tar::Builder::new(GzEncoder::new(writer, Compression::best()));
        for (rel, entry) in tree {
            let path = archive_path(rel);
            // A new header has a zero timestamp and owner.
            let mut header = tar::Header::new_gnu();
            header.set_mode(entry.mode);
            match &entry.kind {
                EntryKind::File(data) => {
                    header.set_size(data.len() as u64);
                    tar.append_data(&mut header, path, data.as_slice())?;
                }
                EntryKind::Symlink(target) => {
                    header.set_entry_type(tar::EntryType::Symlink);
                    // Without this, the size field is left blank, which the `tar` crate (used by
                    // the CLI to extract GDB) refuses to read.
                    header.set_size(0);
                    tar.append_link(&mut header, path, target)?;
                }
            }
        }
        tar.into_inner()?.finish()?.flush()?;
        Ok(())
    }

    /// Writes `tree` to `writer` as a zip archive.
    ///
    /// `archive_path` is called on each file to get its path in the archive.
    fn write_zip(
        writer: BufWriter<File>,
        tree: &Tree,
        archive_path: impl Fn(&str) -> String,
    ) -> Result<()> {
        use zip::{CompressionMethod, DateTime, write::SimpleFileOptions};

        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(9))
            .last_modified_time(DateTime::default());
        let mut zip = zip::ZipWriter::new(writer);
        for (rel, entry) in tree {
            let EntryKind::File(data) = &entry.kind else {
                bail!("{rel}: symlinks in zip archives aren't supported");
            };
            zip.start_file(archive_path(rel), options.unix_permissions(entry.mode))?;
            zip.write_all(data)?;
        }
        zip.finish()?.flush()?;
        Ok(())
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut hasher = IoWrapper(Sha256::new());
    io::copy(&mut File::open(path)?, &mut hasher)?;
    let hash = hasher.0.finalize();
    Ok(hash.iter().map(|b| format!("{b:02x}")).collect())
}

/// Adds Python's license to xPack's Windows build, which leaves it out.
fn add_windows_python_license(tree: &mut Tree) -> Result<()> {
    if tree
        .keys()
        .any(|rel| rel.starts_with("distro-info/licenses/python-"))
    {
        return Ok(());
    }

    // Check that our license actually matches the version of Python xPack is using.
    let mut parts = WINDOWS_PYTHON_VERSION.split('.');
    let dll = format!(
        "bin/python{}{}.dll",
        parts.next().unwrap(),
        parts.next().unwrap()
    );
    if !tree.contains_key(&dll) {
        bail!(
            "xPack's Windows build doesn't have Python {WINDOWS_PYTHON_VERSION}; update \
             WINDOWS_PYTHON_VERSION and xtask/assets/python-win-LICENSE.txt"
        );
    }

    tree.insert(
        format!("distro-info/licenses/python-{WINDOWS_PYTHON_VERSION}/LICENSE.txt"),
        Entry::file(WINDOWS_PYTHON_LICENSE),
    );
    Ok(())
}

/// Removes the top-level directory from an archive path.
fn strip_top_dir(path: &str) -> Option<&str> {
    path.split_once('/')
        .map(|(_, rest)| rest)
        .filter(|rest| !rest.is_empty())
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap()
}

/// The shared libraries an ELF, Mach-O, or PE file links against. Empty for other files.
fn linked_libraries(bytes: &[u8]) -> Vec<&str> {
    match Object::parse(bytes) {
        Ok(Object::Elf(elf)) => elf.libraries,
        Ok(Object::PE(pe)) => pe.libraries,
        // The first entry is "self", the library's own install name.
        Ok(Object::Mach(Mach::Binary(macho))) => macho.libs.into_iter().skip(1).collect(),
        _ => Vec::new(),
    }
}

/// Versions of the bundled components in an xPack toolchain.
struct ComponentVersions {
    gdb: String,
    python: String,
}

impl ComponentVersions {
    /// Infers versions from the names of the toolchain's license directories.
    fn detect(tree: &Tree) -> Result<Self> {
        let find = |prefix: &str| {
            tree.keys()
                .find_map(|rel| {
                    let dir = rel
                        .strip_prefix("distro-info/licenses/")?
                        .split('/')
                        .next()?;
                    dir.strip_prefix(prefix)
                })
                .map(str::to_owned)
                .with_context(|| format!("no distro-info/licenses/{prefix}* directory"))
        };
        Ok(Self {
            gdb: find("gdb-")?,
            python: find("python-")?,
        })
    }
}

fn release_notes(versions: &ComponentVersions, sums: &str) -> String {
    let ComponentVersions { gdb, python } = versions;
    format!(
        "\
This release contains GDB {gdb} for `arm-none-eabi` with Python {python}, repackaged from
[xPack GNU Arm Embedded GCC {XPACK_VERSION}]({XPACK_URL}/releases/tag/v{XPACK_VERSION}).

```
{sums}```
"
    )
}
