use std::{
    cell::OnceCell,
    env::current_dir,
    ffi::OsString,
    path::PathBuf,
    process::{ExitCode, exit},
    time::Duration,
};

use anyhow::{Context, bail};
use clap::{
    Parser,
    builder::{FalseyValueParser, styling},
};
use tokio::io::AsyncWrite;
use tracing::{debug, error, trace, warn};
use tracing_subscriber::EnvFilter;
use vex_v5_serial::serial::{SerialConnection, SerialDevice, find_devices};

use crate::{
    debugger::{Debugger, DebuggerKind, GdbDownload},
    framework::{Project, ProjectKind},
    input::UserInput,
    serial::{ErrorHandler, SerialStreamError, pros::ProsDecoder},
};

mod debugger;
mod framework;
mod gdb_download;
mod input;
mod serial;
mod server;
mod terminal;

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    let args = Args::parse();
    init_logging(args.debug_io)?;
    args.warn_if_ignored_args();

    if let Err(err) = run(args).await {
        error!("{err:?}");
        Ok(ExitCode::FAILURE)
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

async fn run(args: Args) -> anyhow::Result<()> {
    if let Some(what) = args.print {
        return args.print(what);
    }

    // This might ask to download GDB, which is easier to read before any program output appears and
    // doesn't need a brain to be connected.
    let debugger = if args.tcp.is_none() && !args.terminal {
        Some(args.make_debugger()?)
    } else {
        None
    };

    debug!("Scanning for VEX V5 devices to connect to...");
    let mut all_devices = find_devices()?;
    if all_devices.is_empty() {
        error!("No V5 device is connected");
        exit(1);
    }
    let device = all_devices.remove(0);
    debug!(device = ?device, "We'll use this device");

    let mut app = App::new(args, device, debugger)?;
    app.run().await?;

    Ok(())
}

/// A format which can be used to decode user serial output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum UserIoMode {
    /// The format to use is inferred from the current directory.
    Auto,
    /// Program output is decoded using the PROS serial wire format.
    Pros,
    /// No extra processing is applied.
    Raw,
}

/// Information that `--print` can print instead of starting the debugger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum PrintKind {
    /// Path to the debug client that v5gdb would start, as plain text. May attempt to install it if
    /// needed. Compatible with `--download-gdb`.
    ClientPath,
}

pub const STYLES: styling::Styles = styling::Styles::styled()
    .header(styling::AnsiColor::Green.on_default().bold())
    .usage(styling::AnsiColor::Green.on_default().bold())
    .literal(styling::AnsiColor::Blue.on_default().bold())
    .placeholder(styling::AnsiColor::Cyan.on_default());

/// Use GDB to debug a VEX V5 robot running the v5gdb debug server.
///
/// This command interrupts the program on connect, so it can attach to robots that are running or
/// already stopped at a breakpoint. Use the V5GDB_LOG environment variable to enable internal CLI
/// logging. On-device logging can be controlled using GDB monitor commands.
#[derive(Debug, clap::Parser)]
#[command(name = "v5gdb", version, author, styles(STYLES))]
struct Args {
    /// Instead of starting GDB as a subprocess, open a GDB remote server on the given address.
    ///
    /// In this mode, the program's output is printed to stderr and stdin is sent to the program.
    #[clap(long)]
    #[clap(conflicts_with_all = ["terminal"])]
    tcp: Option<String>,
    /// Access a Brain's serial I/O over stdin/stdout without starting a debugger.
    ///
    /// Unlike the debugger modes, this does not pause the program when it connects. Compared to
    /// framework tools (e.g. pros terminal), this will also decode v5gdb's serial packets,
    /// allowing for less garbled output.
    #[clap(short, long)]
    #[clap(conflicts_with_all = ["tcp"])]
    terminal: bool,
    /// List of ELF files to debug with GDB (has no effect in TCP mode).
    #[clap(conflicts_with_all = ["tcp", "terminal"])]
    elf_files_to_debug: Vec<PathBuf>,
    /// Logs all decoding errors and serial I/O (same as adding `v5gdb::serial=trace` to
    /// `V5GDB_LOG`).
    #[clap(long)]
    debug_io: bool,
    /// Disables auto-discovery of ELF files when none are specified.
    #[clap(long, env = "V5GDB_NO_DISCOVER_ELF", value_parser = FalseyValueParser::new())]
    #[clap(conflicts_with_all = ["tcp", "terminal"])]
    no_discover_elf: bool,
    /// Controls the format which is used to parse user serial output.
    #[clap(long, default_value = "auto", env = "V5GDB_USER_IO")]
    user_io: UserIoMode,
    /// The debug client to use. It must accept GDB's command-line arguments (or LLDB's, if
    /// `--lldb` is specified). By default, v5gdb searches for a suitable GDB executable in various
    /// locations.
    #[clap(short, long, env = "V5GDB_CLIENT")]
    #[clap(conflicts_with_all = ["tcp", "terminal"])]
    client: Option<PathBuf>,
    /// Use LLDB as the debug client instead of GDB. This is turned on automatically if the
    /// `--client` executable's name contains "lldb".
    #[clap(long)]
    #[clap(conflicts_with_all = ["tcp", "terminal"])]
    lldb: bool,
    /// Download/update a compatible GDB and use it, even if another GDB is installed.
    ///
    /// Without this flag, v5gdb uses the GDB you already have installed (if any), and only
    /// downloads GDB if confirmed interactively.
    #[clap(long)]
    #[clap(conflicts_with_all = ["tcp", "terminal", "client", "lldb"])]
    download_gdb: bool,
    /// Don't access the internet (e.g. to download GDB).
    #[clap(long, env = "V5GDB_OFFLINE", value_parser = FalseyValueParser::new())]
    offline: bool,
    /// Print some information and exit without connecting to a robot.
    #[clap(long, value_name = "WHAT")]
    #[clap(conflicts_with_all = ["tcp", "terminal"])]
    print: Option<PrintKind>,
    /// Extra arguments to pass to the debug client.
    #[clap(short = 'C', long = "client-arg")]
    #[clap(conflicts_with_all = ["tcp", "terminal"])]
    client_args: Vec<OsString>,
}

impl Args {
    fn print(&self, what: PrintKind) -> anyhow::Result<()> {
        match what {
            PrintKind::ClientPath => println!("{}", self.make_debugger()?.path().display()),
        }
        Ok(())
    }

    fn debugger_kind(&self) -> DebuggerKind {
        if self.lldb {
            DebuggerKind::Lldb
        } else if let Some(client) = &self.client {
            let kind = DebuggerKind::guess_from_path(client);
            debug!(kind = ?kind, "Inferred debugger kind from --client");
            kind
        } else {
            DebuggerKind::Gdb
        }
    }

    fn make_debugger(&self) -> anyhow::Result<Debugger> {
        let kind = self.debugger_kind();
        if let Some(client) = &self.client {
            debug!(?kind, ?client, "Using explicitly specified client");
            Ok(Debugger::from_user(client, kind)?)
        } else {
            // Clap's `conflicts_with` would also reject `V5GDB_OFFLINE=0`.
            if self.download_gdb && self.offline {
                bail!("--download-gdb can't be used in offline mode (--offline or $V5GDB_OFFLINE)");
            }
            let download = if self.download_gdb {
                GdbDownload::Always
            } else if self.offline {
                GdbDownload::Never
            } else {
                GdbDownload::Ask
            };
            debug!(?kind, ?download, "Searching for known debuggers");
            Debugger::find(kind, download)
        }
    }

    fn warn_if_ignored_args(&self) {
        if self.tcp.is_some()
            && (self.client.is_some() || !self.client_args.is_empty() || self.lldb)
        {
            warn!(
                "--client/--client-arg/--lldb was specified, but these don't do anything when \
            --tcp is specified"
            );
        }
    }
}

struct App {
    args: Args,
    project: OnceCell<Option<Project>>,
    device: Option<SerialDevice>,
    /// The debugger that v5gdb will start as a subprocess, if any.
    ///
    /// In some modes (TCP server/terminal), no debugger is started.
    debugger: Option<Debugger>,
    dir: PathBuf,
}

impl App {
    fn new(args: Args, device: SerialDevice, debugger: Option<Debugger>) -> anyhow::Result<Self> {
        Ok(Self {
            args,
            device: Some(device),
            debugger,
            project: OnceCell::new(),
            dir: current_dir()?,
        })
    }

    fn project(&self) -> Option<&Project> {
        self.project
            .get_or_init(|| {
                debug!("Looking for a project directory");
                Project::discover(&self.dir).ok().flatten()
            })
            .as_ref()
    }

    /// Resolves any arguments that are in states like "Auto" to their real values.
    fn resolve_args(&mut self) {
        if self.args.user_io == UserIoMode::Auto {
            if let Some(project) = self.project()
                && project.kind() == ProjectKind::Pros
            {
                self.args.user_io = UserIoMode::Pros;
            } else {
                self.args.user_io = UserIoMode::Raw;
            }
            debug!(resolved = ?self.args.user_io, "Resolved 'Auto' user I/O mode");
        }
    }

    fn elf_files_to_debug(&self) -> Vec<PathBuf> {
        let mut elves = self.args.elf_files_to_debug.clone();
        if elves.is_empty()
            && !self.args.no_discover_elf
            && let Some(project) = self.project()
        {
            debug!("The user didn't specify any files to debug, checking the project dir");
            elves.extend(project.discover_elf_files());
        }

        elves
    }

    async fn run(&mut self) -> anyhow::Result<()> {
        self.resolve_args();

        let device = self
            .device
            .take()
            .expect("device should not have been used yet");

        if self.args.terminal {
            return terminal::run(device, self.args.user_io).await;
        }

        // Open the device before listening so that errors (e.g. another program using the serial
        // port) are reported before anything tries to connect.
        let dev_conn = connect_device(&device)?;
        let addr = self.args.tcp.as_deref().unwrap_or("127.0.0.1:35537");
        // When GDB runs as a subprocess, it needs to use stdin itself.
        let input = if self.args.tcp.is_some() {
            UserInput::stdin()
        } else {
            UserInput::none()
        };
        let server = server::spawn(dev_conn, addr, self.args.user_io, input).await?;

        if self.args.tcp.is_some() {
            // This allows VS Code and others to know when we're ready to connect.
            eprintln!("Listening on {}", server.local_addr);
            debug!("TCP mode is on: won't spawn a debugger subprocess");
            server.task.await?;
            return Ok(());
        }

        let debugger = self
            .debugger
            .take()
            .expect("debugger should be resolved when not in TCP mode");
        let elf_files_to_debug = self.elf_files_to_debug();
        let extra_args = &self.args.client_args;

        debugger.start(&elf_files_to_debug, extra_args).await?;

        Ok(())
    }
}

/// Sets up logging to stderr.
///
/// The `V5GDB_LOG` environment variable is used as a filter. The default log level is Warn.
fn init_logging(debug_io: bool) -> anyhow::Result<()> {
    let mut filter = EnvFilter::builder()
        .with_env_var("V5GDB_LOG")
        .with_default_directive(tracing::Level::WARN.into())
        .from_env()?;
    if debug_io {
        filter = filter.add_directive("v5gdb::serial=trace".parse()?);
    }

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    Ok(())
}

fn make_error_handler() -> ErrorHandler {
    Box::new(move |err| match err {
        SerialStreamError::Serial(err) => error!("Device disconnected: {err}"),
        SerialStreamError::PacketParse { source, raw_frame } => {
            trace!(%source, raw_frame = ?String::from_utf8_lossy(&raw_frame), "unknown frame");
        }
        SerialStreamError::CobsDecode { source, raw_frame } => {
            trace!(%source, raw_frame = ?String::from_utf8_lossy(&raw_frame), "invalid COBS frame");
        }
    })
}

/// Wraps `out` in a decoder for the given user I/O format.
fn make_user_out<W: AsyncWrite + Unpin + Send + 'static>(
    out: W,
    user_io: UserIoMode,
) -> Box<dyn AsyncWrite + Unpin + Send> {
    debug!(mode = ?user_io, "Setting up user I/O decoder");
    match user_io {
        UserIoMode::Auto => unreachable!(),
        UserIoMode::Pros => Box::new(ProsDecoder::new(out)),
        UserIoMode::Raw => Box::new(out),
    }
}

/// Opens a connection to the V5's serial port.
fn connect_device(device: &SerialDevice) -> anyhow::Result<SerialConnection> {
    device
        .connect(Duration::from_secs(5))
        .context("Failed to open the V5's serial port (another program may be using it)")
}
