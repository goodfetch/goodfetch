//! turmoil's network adapter of `transport`: turmoil's TCP streams copied
//! to and from the in-memory network's Connections, so the engine's code
//! reads and writes a Connection as it does in production. Deterministic
//! packet `drop` faults (ADR 0060) enter here at the `transport` seam without
//! ad hoc failpoints in product code.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use goodfetch_engine::tasks::TaskOwner;
use goodfetch_engine::transport::{self, Connection, Network};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use turmoil::ToSocketAddrs;
use turmoil::net::{TcpListener, TcpStream};

#[expect(
    clippy::disallowed_types,
    reason = "single-threaded simulation transport drop registry shared with Send copy tasks (ADR 0060)"
)]
pub(crate) type SharedDrops = Arc<std::sync::Mutex<DropRegistry>>;

/// Deterministic per-directed-link packet-drop state scoped to one
/// [`crate::Simulation`].
#[derive(Default)]
pub(crate) struct DropRegistry {
    pending: BTreeMap<(IpAddr, IpAddr), u64>,
    dropped: u64,
}

impl DropRegistry {
    /// Schedules one deterministic outbound packet drop on the directed link
    /// `from -> to`.
    pub(crate) fn schedule_drop(&mut self, from: IpAddr, to: IpAddr) {
        let entry = self.pending.entry((from, to)).or_insert(0);
        *entry = entry.saturating_add(1);
    }

    /// Consumes a scheduled drop on `from -> to`, returning `true` when the
    /// current outbound chunk should be dropped at the `transport` seam.
    pub(crate) fn take_drop(&mut self, from: IpAddr, to: IpAddr) -> bool {
        let Some(remaining) = self.pending.get_mut(&(from, to)) else {
            return false;
        };
        if *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        if *remaining == 0 {
            self.pending.remove(&(from, to));
        }
        self.dropped = self.dropped.saturating_add(1);
        true
    }

    /// Total outbound chunks dropped across the Simulation.
    pub(crate) const fn dropped(&self) -> u64 {
        self.dropped
    }
}

thread_local! {
    static ACTIVE_DROPS: RefCell<Option<SharedDrops>> = const { RefCell::new(None) };
}

struct ActiveDropsGuard {
    previous: Option<SharedDrops>,
}

impl Drop for ActiveDropsGuard {
    fn drop(&mut self) {
        ACTIVE_DROPS.with(|slot| {
            *slot.borrow_mut() = self.previous.take();
        });
    }
}

/// Runs `step` with `drops` installed as the active Simulation's `transport`
/// packet-drop registry on this thread, restoring any previous registry on
/// exit or panic.
pub(crate) fn with_active_drops<R>(drops: &SharedDrops, step: impl FnOnce() -> R) -> R {
    let previous = ACTIVE_DROPS.with(|slot| slot.borrow_mut().replace(Arc::clone(drops)));
    let _guard = ActiveDropsGuard { previous };
    step()
}

fn current_drops() -> Option<SharedDrops> {
    ACTIVE_DROPS.with(|slot| slot.borrow().clone())
}

/// The network a host's Daemon listens on: each connection turmoil
/// accepts on `port` reaches the listener the Daemon opens on it
/// ([`Network::listen_at`]), whatever address that listener names. Its
/// copies run as `owner`'s tasks.
///
/// # Errors
///
/// When turmoil refuses the port, such as one this host already binds.
///
/// # Cancel safety
///
/// Dropping the future binds nothing.
pub async fn listen(owner: &TaskOwner, port: u16) -> io::Result<Network> {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await?;
    let (network, dialer) = transport::in_memory();
    let copies = owner.child();
    owner.spawn(async move {
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(error) => {
                    // The listener's failure is the engine's accept's, as
                    // the OS's is; nothing listens on after it.
                    let _gone = dialer.fail_accept(error).await;
                    return;
                }
            };
            let Ok(connection) = dialer.connect().await else {
                // The Daemon no longer accepts.
                return;
            };
            carry(&copies, stream, connection);
        }
    });
    Ok(Network::InMemory(network))
}

/// The Client's end of a Connection to `address`, which turmoil carries.
/// Its copies run as `owner`'s tasks.
///
/// # Errors
///
/// When nothing listens at `address`, or the network refuses the
/// connection, such as across a partition.
///
/// # Cancel safety
///
/// Dropping the future opens no Connection.
pub async fn connect(owner: &TaskOwner, address: impl ToSocketAddrs) -> io::Result<Connection> {
    let stream = TcpStream::connect(address).await?;
    let (network, dialer) = transport::in_memory();
    // The in-memory network's listener is the one way to its far end: the
    // address it names is never bound.
    let (mut listener, _) = Network::InMemory(network)
        .listen_at(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await?;
    let client = dialer.connect().await.map_err(io::Error::other)?;
    let carried = listener.accept().await.map_err(io::Error::other)?;
    carry(owner, stream, carried);
    Ok(client)
}

/// Copies `stream`'s bytes into `connection` and back, until each side
/// ends: the end of one direction shuts the other side's writer down, so a
/// crash or a reset reaches the engine as the end of its Connection. Outbound
/// chunks (`connection -> stream`) check the Simulation's [`DropRegistry`] for
/// deterministic packet drops on `(local_ip, peer_ip)`.
fn carry(owner: &TaskOwner, stream: TcpStream, connection: Connection) {
    let local_ip = stream.local_addr().ok().map(|addr| addr.ip());
    let peer_ip = stream.peer_addr().ok().map(|addr| addr.ip());
    let drops = current_drops();
    let (mut stream_reader, mut stream_writer) = stream.into_split();
    let (mut reader, mut writer) = connection.split();
    owner.spawn(async move {
        copy(&mut stream_reader, &mut writer).await;
    });
    owner.spawn(async move {
        copy_with_drops(&mut reader, &mut stream_writer, drops, local_ip, peer_ip).await;
    });
}

async fn copy(reader: &mut (impl AsyncRead + Unpin), writer: &mut (impl AsyncWrite + Unpin)) {
    // Either side's failure ends the copy as its end does: what the other
    // side reads next is the end of its stream.
    let _copied = tokio::io::copy(reader, writer).await;
    let _closed = writer.shutdown().await;
}

async fn copy_with_drops(
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    drops: Option<SharedDrops>,
    local_ip: Option<IpAddr>,
    peer_ip: Option<IpAddr>,
) {
    let Some((drops, local_ip, peer_ip)) = drops
        .zip(local_ip.zip(peer_ip))
        .map(|(d, (l, p))| (d, l, p))
    else {
        copy(reader, writer).await;
        return;
    };
    let mut buffer = [0_u8; 4096];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(bytes) => {
                let dropped = drops
                    .lock()
                    .expect("invariant: simulation drop registry lock is never poisoned")
                    .take_drop(local_ip, peer_ip);
                if dropped {
                    continue;
                }
                if writer.write_all(&buffer[..bytes]).await.is_err() {
                    break;
                }
            }
        }
    }
    let _closed = writer.shutdown().await;
}
