use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::Context;
use object::{Object, elf::EF_ARM_ABI_FLOAT_HARD, read::FileFlags};
use thiserror::Error;
use tokio::process::{Child, Command};
use tracing::{debug, trace};
use which::which;

use crate::gdb_download;

/// The error for when no debugger could be found.
#[derive(Debug, Error)]
pub enum FindDebuggerError {
    #[error(
        "v5gdb uses GDB to debug your program, but GDB isn't installed.\n\
        To install it, run v5gdb again with --download-gdb.\n\n\
        If you'd rather use your own GDB, install e.g. arm-none-eabi-gdb or pass its path with \
        --client."
    )]
    NoGdb,
    #[error("v5gdb couldn't find LLDB. Install it, or pass its path with --client.")]
    NoLldb,
}

/// Commands which are fed to GDB before connecting to the V5 Brain to improve performance and
/// compatibility.
const GDB_STARTUP_COMMANDS: [&str; 3] = [
    // Ask GDB to cache RAM data instead of asking the target to re-send it every single time.
    // GDB clears the cache whenever the program resumes. This overwrites the memory map that the
    // v5gdb library sends, so it should be kept in sync with:
    // `firmware/src/gdb_target/arch/memory_map.xml`
    "mem 0x100000 0x2c00000 ro cache",
    "mem 0x2c00000 0x8000000 rw cache",
    // Ask GDB to send larger 1024-byte-sized chunks of memory when it needs to read from the
    // target. This should help reduce the number of packet round trips. See:
    // <https://sourceware.org/gdb/current/onlinedocs/gdb.html/Caching-Target-Data.html>
    "set dcache line-size 1024",
];

/// Commands which are fed to LLDB before connecting to the V5 Brain. These mirror
/// [`GDB_STARTUP_COMMANDS`] where LLDB has an equivalent.
const LLDB_STARTUP_COMMANDS: [&str; 1] = [
    // Read 1024-byte-sized chunks of memory to reduce the number of packet round trips.
    "settings set target.process.memory-cache-line-size 1024",
];

/// Commands which are fed to LLDB after connecting to the V5 Brain.
const LLDB_CONNECTED_COMMANDS: [&str; 1] = [
    // LLDB has no `monitor` command, so add one that works like GDB's.
    // ("process plugin" doesn't resolve properly until after we've connected.)
    // This is a really verbose command, isn't it...
    "command alias monitor process plugin packet monitor",
];

/// The command-line interface that a debug client uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebuggerKind {
    Gdb,
    Lldb,
}

impl DebuggerKind {
    /// Guesses the kind of a debugger from its executable name.
    pub fn guess_from_path(path: &Path) -> Self {
        let is_lldb = path
            .file_stem()
            .is_some_and(|stem| stem.to_string_lossy().contains("lldb"));
        if is_lldb { Self::Lldb } else { Self::Gdb }
    }
}

#[derive(Debug, Error)]
#[error("couldn't find the specified debugger '{}'", path.display())]
pub struct UserDebuggerError {
    path: PathBuf,
    source: which::Error,
}

/// Controls when v5gdb is allowed to download its own GDB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GdbDownload {
    /// Download GDB (or update it) and use it, even if another GDB is installed.
    Always,
    /// Ask before downloading GDB if no other GDB is installed.
    Ask,
    /// Never download GDB.
    Never,
}

#[derive(Debug)]
pub struct Debugger {
    path: PathBuf,
    kind: DebuggerKind,
}

impl Debugger {
    /// Finds (or installs) a debugger of the given kind.
    ///
    /// `download` controls whether GDB may be downloaded. LLDB is never downloaded.
    pub fn find(kind: DebuggerKind, download: GdbDownload) -> anyhow::Result<Self> {
        match kind {
            DebuggerKind::Gdb => Self::find_gdb(download),
            DebuggerKind::Lldb => Ok(Self::find_lldb()?),
        }
    }

    /// Finds LLDB on PATH and uses it as a debugger.
    fn find_lldb() -> Result<Self, FindDebuggerError> {
        const LLDB: &str = "lldb";

        let Ok(resolved_lldb) = which(LLDB) else {
            return Err(FindDebuggerError::NoLldb);
        };

        Ok(Self {
            path: resolved_lldb,
            kind: DebuggerKind::Lldb,
        })
    }

    /// Find a GDB installation on the system, downloading one if requested.
    ///
    /// If interactive and the download setting is [`Ask`](GdbDownload::Ask), this will prompt the
    /// user to download GDB when nothing is installed, then return the newly-downloaded debugger.
    fn find_gdb(download: GdbDownload) -> anyhow::Result<Self> {
        if download == GdbDownload::Always {
            return Ok(Self::new_gdb(
                gdb_download::install().context("couldn't install GDB")?,
            ));
        }

        // v5gdb's GDB is known to work well, so we prefer it if it's already installed. Otherwise
        // we prefer the system ARM GDB or PROS GDB, since it's guaranteed to support armv7. Finally
        // we check for a generic gdb that happens to support armv7.
        let found = gdb_download::installed()
            .or_else(|| which(ARM_GDB).ok())
            .or_else(find_pros_toolchain_gdb)
            .or_else(find_generic_gdb);
        if let Some(path) = found {
            debug!(?path, "Found existing GDB installation");
            return Ok(Self::new_gdb(path));
        }

        // Nothing suitable is installed right now. If we're interactive, it wouldn't hurt to ask
        // the user proactively if we should download something.
        let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
        if download == GdbDownload::Never || !interactive || !confirm_download()? {
            return Err(FindDebuggerError::NoGdb.into());
        }
        Ok(Self::new_gdb(
            gdb_download::install().context("couldn't install GDB")?,
        ))
    }

    fn new_gdb(path: PathBuf) -> Self {
        Self {
            path,
            kind: DebuggerKind::Gdb,
        }
    }

    /// Gets the path to this debugger's client executable.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Uses a debugger that the user chose.
    ///
    /// `path` can be a path or the name of an executable on PATH.
    pub fn from_user(path: &Path, kind: DebuggerKind) -> Result<Self, UserDebuggerError> {
        let resolved = which(path).map_err(|source| UserDebuggerError {
            path: path.into(),
            source,
        })?;
        Ok(Self {
            path: resolved,
            kind,
        })
    }

    /// Run the debugger interactively, using the given ELF files for symbols, and passing
    /// the given additional arguments.
    ///
    /// The debugger will be configured to immediately connect to `localhost:35537` on startup, and
    /// will run commands on startup intended to improve remote debugging performance.
    pub async fn start(&self, elf_files: &[PathBuf], extra_args: &[OsString]) -> io::Result<()> {
        debug!(
            debugger = ?self,
            elf_files = ?elf_files,
            extra_args = ?extra_args,
            "Starting up debugger subprocess"
        );

        let mut cmd = Command::new(&self.path);
        cmd.args(extra_args);

        match self.kind {
            DebuggerKind::Gdb => add_gdb_args(&mut cmd, elf_files),
            DebuggerKind::Lldb => add_lldb_args(&mut cmd, elf_files),
        }

        let mut debugger = cmd.spawn()?;
        wait(&mut debugger).await?;

        Ok(())
    }
}

/// Adds the arguments that make GDB load the given ELF files and connect to the V5 Brain.
fn add_gdb_args(cmd: &mut Command, elf_files: &[PathBuf]) {
    let mut elves = elf_files.iter();
    if let Some(main_elf_file) = elves.next() {
        cmd.arg(format!("--eval-command=file {}", quote_path(main_elf_file)));
    }
    for elf_file in elves {
        // `with confirm off` skips the "add symbol table from file" prompt.
        cmd.arg(format!(
            "--eval-command=with confirm off -- add-symbol-file {}",
            quote_path(elf_file)
        ));
    }

    for command in GDB_STARTUP_COMMANDS {
        cmd.arg(format!("--eval-command={command}"));
    }
    // GDB normally detects the float ABI from .ARM.attributes, but PROS and vexide programs don't
    // have that section, so it would assume soft-float and look for float return values in r0.
    if let Some(elf) = elf_files.first() {
        match is_hard_float(elf) {
            Ok(hf) if hf => {
                cmd.arg("--eval-command=set arm fpu vfp");
            }
            Err(err) => {
                debug!(?elf, "Couldn't check the ELF file's float ABI: {err}");
            }
            _ => {}
        }
    }
    cmd.arg("--eval-command=target remote :35537");
}

/// Returns whether an ARM ELF file uses the hard-float calling convention.
fn is_hard_float(elf: &Path) -> anyhow::Result<bool> {
    let data = fs::read(elf)?;
    let flags = object::File::parse(&*data)?.flags();
    Ok(match flags {
        FileFlags::Elf { e_flags, .. } => e_flags.0 & EF_ARM_ABI_FLOAT_HARD != 0,
        _ => false,
    })
}

/// Adds the arguments that make LLDB load the given ELF files and connect to the V5 Brain.
fn add_lldb_args(cmd: &mut Command, elf_files: &[PathBuf]) {
    // `-o` commands run in order after LLDB starts up.
    for command in LLDB_STARTUP_COMMANDS {
        cmd.arg("-o").arg(command);
    }

    let mut elves = elf_files.iter();
    if let Some(main_elf_file) = elves.next() {
        cmd.arg("-o")
            .arg(format!("target create {}", quote_path(main_elf_file)));
    }

    cmd.arg("-o").arg("gdb-remote 35537");
    for command in LLDB_CONNECTED_COMMANDS {
        cmd.arg("-o").arg(command);
    }

    // `--slide 0` loads each extra file at the addresses in its ELF headers.
    for elf_file in elves {
        let elf_file = quote_path(elf_file);
        cmd.arg("-o")
            .arg(format!("target modules add {elf_file}"))
            .arg("-o")
            .arg(format!("target modules load --file {elf_file} --slide 0"));
    }
}

/// Quotes a path so that GDB's and LLDB's command parsers treat it as a single argument.
fn quote_path(path: &Path) -> String {
    let escaped = path
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("\"{escaped}\"")
}

const ARM_GDB: &str = "arm-none-eabi-gdb";
const GENERIC_GDB_NAMES: [&str; 2] = ["gdb-multiarch", "gdb"];

/// Asks the user whether to download GDB.
fn confirm_download() -> anyhow::Result<bool> {
    eprint!(
        "v5gdb uses GDB to debug your program, but GDB isn't installed.\n\
        Installing it will require a ~20 MB download. No admin access is needed.\n\
        Proceed with the installation? [Y/n] "
    );
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer)? == 0 {
        // Stdin was closed, e.g. with Ctrl-D.
        return Ok(false);
    }
    let answer = answer.trim();
    Ok(answer.is_empty() || answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"))
}

/// Finds a generic GDB on PATH that supports ARM.
///
/// GDB installations that do not support `armv7` will be ignored.
fn find_generic_gdb() -> Option<PathBuf> {
    GENERIC_GDB_NAMES
        .into_iter()
        .inspect(|name| trace!(name, "Looking for generic GDB"))
        .filter_map(|name| which(name).ok())
        .inspect(|path| debug!(?path, "Found a candidate generic GDB"))
        .find(|gdb| supports_arm(gdb))
}

/// Checks that `gdb` starts and can debug ARMv7 code.
fn supports_arm(gdb: &Path) -> bool {
    let mut cmd = std::process::Command::new(gdb);
    cmd.args(["-nx", "-batch"])
        .args(["-ex", "set architecture armv7", "-ex", "show architecture"])
        .stdin(Stdio::null());
    trace!(?cmd);
    let output = cmd.output();

    // If GDB doesn't know about ARM, then the "show arch" command wouldn't contain ARM.
    let supported =
        output.is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("\"armv7\""));
    debug!(?gdb, supported, "Checked whether GDB supports ARM");
    supported
}

/// Looks for `arm-none-eabi-gdb` in the toolchain named by `$PROS_TOOLCHAIN`, then in the
/// toolchain installed by the PROS VS Code extension's "One-Click" installer.
///
/// The One-Click install layout is based on:
/// <https://github.com/purduesigbots/pros-vsc/blob/develop/src/one-click/path.ts>
fn find_pros_toolchain_gdb() -> Option<PathBuf> {
    let gdb_name = format!("arm-none-eabi-gdb{}", env::consts::EXE_SUFFIX);

    let mut toolchain_dirs = vec![];
    if let Some(dir) = env::var_os("PROS_TOOLCHAIN") {
        toolchain_dirs.push(PathBuf::from(dir));
    }
    toolchain_dirs.extend(one_click_toolchain_dirs());

    toolchain_dirs.into_iter().find_map(|dir| {
        let gdb = dir.join("bin").join(&gdb_name);
        debug!(path = ?gdb, "Checking for PROS Toolchain GDB");
        gdb.is_file().then_some(gdb)
    })
}

/// Returns the paths where the PROS VS Code extension might have installed its toolchain.
fn one_click_toolchain_dirs() -> Vec<PathBuf> {
    let Some(config_dir) = editor_config_dir() else {
        return vec![];
    };
    // Checking all apps lets us support nonstandard editors like VS Code forks or VS Code Insiders.
    let Ok(apps) = fs::read_dir(&config_dir) else {
        return vec![];
    };

    let toolchain_subdir: &Path = if cfg!(windows) {
        Path::new("pros-toolchain-windows/usr")
    } else if cfg!(target_os = "macos") {
        Path::new("pros-toolchain-macos")
    } else {
        Path::new("pros-toolchain-linux")
    };

    apps.filter_map(Result::ok)
        .map(|editor| {
            editor
                .path()
                .join("User/globalStorage/sigbots.pros/install")
                .join(toolchain_subdir)
        })
        .filter(|dir| dir.is_dir())
        .collect()
}

/// Returns the directory where VS Code stores its user data folder on this platform.
fn editor_config_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        env::home_dir().map(|home| home.join("Library/Application Support"))
    } else {
        env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| env::home_dir().map(|home| home.join(".config")))
    }
}

async fn wait(process: &mut Child) -> io::Result<()> {
    cfg_select! {
        // On Unix, ignore SIGINT (Ctrl-C) since it's delivered to the whole foreground process
        // group including GDB, which has its own logic to handle signals.
        unix => {
            use tokio::signal::unix::{SignalKind, signal};

            let mut sigint = signal(SignalKind::interrupt())?;
            let mut sigterm = signal(SignalKind::terminate())?;

            loop {
                tokio::select! {
                    status = process.wait() => {
                        status?;
                        break;
                    }
                    _ = sigint.recv() => {}
                    _ = sigterm.recv() => {}
                }
            }
        }
        // It's similar on Windows but we receive a Ctrl-C event / a Ctrl-Break event instead.
        windows => {
            use tokio::signal::windows::{ctrl_break, ctrl_c};

            let mut ctrl_c = ctrl_c()?;
            let mut ctrl_break = ctrl_break()?;

            loop {
                tokio::select! {
                    status = process.wait() => {
                        status?;
                        break;
                    }
                    _ = ctrl_c.recv() => {}
                    _ = ctrl_break.recv() => {}
                }
            }
        }
        _ => {
            process.wait().await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdb_loads_elf_paths_with_spaces() {
        let mut cmd = Command::new("gdb");
        add_gdb_args(
            &mut cmd,
            &["my robot/hot.elf".into(), "my robot/cold.elf".into()],
        );

        let args: Vec<_> = cmd.as_std().get_args().collect();
        assert_eq!(args[0], r#"--eval-command=file "my robot/hot.elf""#);
        assert_eq!(
            args[1],
            r#"--eval-command=with confirm off -- add-symbol-file "my robot/cold.elf""#
        );
    }
}
