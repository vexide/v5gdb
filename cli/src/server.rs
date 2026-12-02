//! The GDB remote server, used by TCP mode (`--tcp`) and by the GDB subprocess in the default mode.

use std::net::SocketAddr;

use tokio::{io::stderr, net::TcpListener, task::JoinHandle};
use tracing::{debug, error, warn};
use vex_v5_serial::serial::SerialConnection;

use crate::{
    UserIoMode,
    input::UserInput,
    make_error_handler, make_user_out,
    serial::{Packet, ReadEvent, V5SerialStream},
};

/// A running GDB remote server.
pub struct Server {
    /// The address the server is listening on.
    pub local_addr: SocketAddr,
    /// The task serving clients. It finishes when the device disconnects.
    pub task: JoinHandle<()>,
}

/// Listens for GDB clients on `addr` and serves them from a background task.
///
/// The program's output is printed to stderr, and `input` is sent to the program.
pub async fn spawn(
    dev_conn: SerialConnection,
    addr: &str,
    user_io: UserIoMode,
    input: UserInput,
) -> anyhow::Result<Server> {
    let listener = TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;

    let task = tokio::spawn(async move {
        if let Err(err) = serve(dev_conn, listener, user_io, input).await {
            error!("TCP Server: {err:?}");
        }
    });

    Ok(Server { local_addr, task })
}

/// Bridges the device's serial connection to GDB clients, one at a time.
///
/// Program output and input are forwarded the whole time, including while no client is connected.
/// When a client connects, the program is interrupted so GDB can attach. After it disconnects, a
/// new client can connect. This returns when the device is unplugged.
async fn serve(
    dev_conn: SerialConnection,
    listener: TcpListener,
    user_io: UserIoMode,
    mut input: UserInput,
) -> anyhow::Result<()> {
    let mut program_output = [0; 2048];
    let mut program_input = [0; 4096];

    let user_out = make_user_out(stderr(), user_io);
    let mut stream = V5SerialStream::new(dev_conn, None, user_out, make_error_handler());

    loop {
        tokio::select! {
            event = stream.read(&mut program_output, &mut program_input) => match event {
                ReadEvent::Device(Ok(0)) => {
                    error!("Device disconnected");
                    break;
                }
                ReadEvent::Device(Ok(size)) => {
                    stream.handle_device_data(&program_output[..size]).await?;
                }
                ReadEvent::Device(Err(err)) => {
                    error!("Device disconnected: {err}");
                    break;
                }
                ReadEvent::Client(Ok(0)) => stream.remove_client(),
                ReadEvent::Client(Ok(size)) => {
                    let good = stream.handle_client_data(&program_input[..size]).await;
                    if !good {
                        // The device was likely unplugged. Exit cleanly instead of panicking on
                        // the failed write.
                        break;
                    }
                }
                ReadEvent::Client(Err(err)) => {
                    warn!("GDB connection closed: {err}");
                    stream.remove_client();
                }
            },
            accepted = listener.accept(), if stream.client().is_none() => {
                let (client, addr) = accepted?;
                debug!(%addr, "Incoming TCP connection from a debugger client");

                // Pause the program in case it's running so that GDB can attach to it. This is
                // sent before any of the client's data, so the device sees it first.
                debug!("Sending interrupt to device");
                Packet::send_interrupt(&mut stream.device).await?;
                stream.set_client(client);
            },
            // Once this hits EOF, `next` will just stop resolving. Unlike --terminal, we don't
            // exit, because a GDB might still want to talk to the device.
            Some(data) = input.next() => {
                if !stream.handle_user_input(&data).await {
                    break;
                }
            }
        }
    }

    Ok(())
}
