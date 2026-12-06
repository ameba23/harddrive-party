//! Udp hole-punch logic
//! A lot of this is copied from <https://github.com/Frando/quinn-holepunch>
use futures::ready;
use log::{debug, info, warn};
use rand::{rngs::OsRng, Rng, RngCore, SeedableRng};
use std::{
    fmt,
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use thiserror::Error;
use tokio::{
    io::Interest,
    net::UdpSocket,
    select, spawn,
    sync::{broadcast, mpsc, oneshot, RwLock},
};

pub type UdpReceive = broadcast::Receiver<IncomingHolepunchPacket>;
pub type UdpSend = mpsc::Sender<OutgoingHolepunchRequest>;

/// How many attempts to holepunch
const MAX_HOLEPUNCH_ATTEMPTS: usize = 50;

/// How long to wait between holepunch attempts (milliseconds)
const HOLEPUNCH_WAIT_MILLIS: u64 = 2000;

/// How many attempts to holepunch when guessing the remote port
const MAX_UNKNOWN_PORT_HOLEPUNCH_ATTEMPTS: usize = 2048;

/// Maximum time to wait for a hole-punch response
const HOLEPUNCH_TIMEOUT: Duration = Duration::from_secs(120);

/// Maximum capacity of channel used to send/recieve holepunch pakets
const PACKET_CHANNEL_CAPACITY: usize = 1024;

/// The number of sockets to listen on
const UNKNOWN_PORT_INCOMING_SOCKETS: usize = 256;

/// The inital holepunch packet sent
const INIT_PUNCH: [u8; 1] = [0];

/// The acknowledgement holepunch packet
const ACK_PUNCH: [u8; 1] = [1];

/// UDP socket which sends holepunch packets using the [HolePuncher]
#[derive(Debug)]
pub struct PunchingUdpSocket {
    /// The underlying UDP socket
    socket: Arc<tokio::net::UdpSocket>,
    quinn_socket_state: Arc<quinn_udp::UdpSocketState>,
    udp_recv_tx: broadcast::Sender<IncomingHolepunchPacket>,
}

impl PunchingUdpSocket {
    /// Given a raw UDP socket, return a [PunchingUdpSocket] and a [HolePuncher] which allows us to
    /// send holepunch packets on the socket
    pub async fn bind(socket: tokio::net::UdpSocket) -> io::Result<(Self, HolePuncher)> {
        let socket = socket.into_std()?;

        let quinn_socket_state = Arc::new(quinn_udp::UdpSocketState::new((&socket).into())?);

        let socket = Arc::new(tokio::net::UdpSocket::from_std(socket)?);

        let (udp_recv_tx, _udp_recv) =
            broadcast::channel::<IncomingHolepunchPacket>(PACKET_CHANNEL_CAPACITY);
        let (udp_send, mut udp_send_rx) =
            mpsc::channel::<OutgoingHolepunchRequest>(PACKET_CHANNEL_CAPACITY);

        // Loop over outgoing packets from the HolePuncher
        let socket_clone = socket.clone();
        let rng_seed = next_rng_seed();
        tokio::spawn(async move {
            while let Some(request) = udp_send_rx.recv().await {
                let result = socket_clone
                    .send_to(&request.packet.data, request.packet.dest)
                    .await
                    .map(|_| ());
                if let Err(err) = &result {
                    warn!(
                        "Failed to send holepunch packet to {}: {}",
                        request.packet.dest, err
                    );
                }
                let _ = request.result_tx.send(result);
            }
        });

        Ok((
            Self {
                socket: socket.clone(),
                quinn_socket_state,
                udp_recv_tx: udp_recv_tx.clone(),
            },
            HolePuncher {
                udp_send,
                udp_recv_tx,
                rng_seed,
            },
        ))
    }

    pub fn get_port(&self) -> anyhow::Result<u16> {
        Ok(self.socket.local_addr()?.port())
    }
}

struct PunchingUdpPoller {
    inner: Arc<PunchingUdpSocket>,
    writable: Option<Pin<Box<dyn Future<Output = io::Result<()>> + Send + Sync>>>,
}

impl fmt::Debug for PunchingUdpPoller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PunchingUdpPoller")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl quinn::UdpPoller for PunchingUdpPoller {
    fn poll_writable(
        mut self: Pin<&mut PunchingUdpPoller>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        // Each poller needs its own waiter: poll_send_ready only retains one
        // waker, which other connections could overwrite on this shared socket.
        if self.writable.is_none() {
            let socket = self.inner.socket.clone();
            self.writable = Some(Box::pin(async move { socket.writable().await }));
        }
        let result = self.writable.as_mut().unwrap().as_mut().poll(cx);
        if result.is_ready() {
            // A future must not be polled again after completion.
            self.writable = None;
        }
        result
    }
}

impl quinn::AsyncUdpSocket for PunchingUdpSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn quinn::UdpPoller>> {
        Box::pin(PunchingUdpPoller {
            inner: self,
            writable: None,
        })
    }

    fn try_send(&self, transmit: &quinn_udp::Transmit<'_>) -> io::Result<()> {
        self.socket.try_io(Interest::WRITABLE, || {
            self.quinn_socket_state
                .send((&*self.socket).into(), transmit)
        })
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [std::io::IoSliceMut<'_>],
        metas: &mut [quinn_udp::RecvMeta],
    ) -> Poll<io::Result<usize>> {
        loop {
            ready!(self.socket.poll_recv_ready(cx))?;
            match self.socket.try_io(Interest::READABLE, || {
                let res = self
                    .quinn_socket_state
                    .recv((&*self.socket).into(), bufs, metas);

                if let Ok(msg_count) = res {
                    forward_holepunch(&self.udp_recv_tx, &self.socket, bufs, metas, msg_count);
                }

                res
            }) {
                Ok(res) => return Poll::Ready(Ok(res)),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(error) => return Poll::Ready(Err(error)),
            }
        }
    }

    fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.socket.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.quinn_socket_state.max_gso_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.quinn_socket_state.gro_segments()
    }

    fn may_fragment(&self) -> bool {
        self.quinn_socket_state.may_fragment()
    }
}

fn forward_holepunch(
    channel: &broadcast::Sender<IncomingHolepunchPacket>,
    socket: &Arc<tokio::net::UdpSocket>,
    bufs: &[std::io::IoSliceMut<'_>],
    metas: &[quinn_udp::RecvMeta],
    msg_count: usize,
) {
    for (meta, buf) in metas.iter().zip(bufs.iter()).take(msg_count) {
        // GRO can combine several datagrams in one buffer. Its stride describes
        // their boundaries; the final datagram may be shorter than the stride.
        for datagram in buf[..meta.len].chunks(meta.stride.max(1)) {
            if datagram.len() != 1 {
                continue;
            }
            let packet = IncomingHolepunchPacket {
                data: [datagram[0]],
                from: meta.addr,
            };
            debug!("Forwarding hole punch packet");
            let _ = channel.send(packet);

            // Auto-ACK any incoming INIT so peers with an EIF-open firewall
            // can complete the punch without both sides needing an active
            // hole_punch_peer task. Sending [1] back also warms our own
            // outbound firewall state toward the sender, which is what makes
            // the subsequent QUIC dial from them reachable.
            if datagram == INIT_PUNCH {
                let socket = socket.clone();
                let dest = meta.addr;
                tokio::spawn(async move {
                    if let Err(err) = socket.send_to(&ACK_PUNCH, dest).await {
                        warn!("Failed to auto-ACK hole punch INIT from {dest}: {err}");
                    } else {
                        debug!("Auto-ACKed hole punch INIT from {dest}");
                    }
                });
            }
        }
    }
}

/// A holepunch packet we have received
#[derive(Clone, Debug)]
pub struct IncomingHolepunchPacket {
    /// This is one u8, where 0 is the initiator packet, and 1 is an acknowledgement packet
    data: [u8; 1],
    from: SocketAddr,
}

/// A holepunch packet we want to send
#[derive(Clone, Debug)]
pub struct OutgoingHolepunchPacket {
    data: [u8; 1],
    dest: SocketAddr,
}

/// An outgoing packet together with a channel for sending the result
#[derive(Debug)]
pub struct OutgoingHolepunchRequest {
    packet: OutgoingHolepunchPacket,
    result_tx: oneshot::Sender<io::Result<()>>,
}

impl OutgoingHolepunchPacket {
    fn new_init(dest: SocketAddr) -> Self {
        Self {
            data: INIT_PUNCH,
            dest,
        }
    }

    fn new_ack(dest: SocketAddr) -> Self {
        Self {
            data: ACK_PUNCH,
            dest,
        }
    }
}

/// Get a random port avoiding zero as that has a special meaning
fn random_nonzero_port(rng: &mut impl Rng) -> u16 {
    rng.gen_range(1..=u16::MAX)
}

/// Generate RNG seed used for generating random port numbers
fn next_rng_seed() -> [u8; 32] {
    let mut rng_seed = [0u8; 32];
    OsRng.fill_bytes(&mut rng_seed);
    rng_seed
}

#[derive(Clone, Copy, Debug)]
enum ExpectedPunchSender {
    SocketAddr(SocketAddr),
    IpAddr(IpAddr),
}

impl ExpectedPunchSender {
    fn matches(self, sender: SocketAddr) -> bool {
        match self {
            ExpectedPunchSender::SocketAddr(addr) => sender == addr,
            ExpectedPunchSender::IpAddr(ip) => sender.ip() == ip,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum BirthdayPunchTarget {
    KnownPort(SocketAddr),
    UnknownPort(IpAddr),
}

impl BirthdayPunchTarget {
    fn mode(self) -> &'static str {
        match self {
            BirthdayPunchTarget::KnownPort(_) => "known-port",
            BirthdayPunchTarget::UnknownPort(_) => "unknown-port",
        }
    }

    fn label(self) -> String {
        match self {
            BirthdayPunchTarget::KnownPort(addr) => addr.to_string(),
            BirthdayPunchTarget::UnknownPort(ip) => ip.to_string(),
        }
    }
}

fn is_valid_holepunch_byte(byte: u8) -> bool {
    byte == INIT_PUNCH[0] || byte == ACK_PUNCH[0]
}

fn incoming_packet_matches(
    packet: &IncomingHolepunchPacket,
    expected: ExpectedPunchSender,
) -> bool {
    expected.matches(packet.from) && is_valid_holepunch_byte(packet.data[0])
}

async fn send_socket_holepunch_packet(
    socket: &UdpSocket,
    data: [u8; 1],
    dest: SocketAddr,
) -> io::Result<()> {
    socket.send_to(&data, dest).await.map(|_| ())
}

async fn recv_expected_holepunch_sender(
    socket: &UdpSocket,
    expected: ExpectedPunchSender,
) -> io::Result<SocketAddr> {
    let mut buf = [0u8; 32];
    loop {
        let (len, sender) = socket.recv_from(&mut buf).await?;
        if len == INIT_PUNCH.len() && is_valid_holepunch_byte(buf[0]) && expected.matches(sender) {
            return Ok(sender);
        }

        if expected.matches(sender) {
            warn!("Got invalid holepunch packet from {sender}");
        } else {
            debug!("Got message from unexpected sender {sender}");
        }
    }
}

/// Handles requests to connect to a peer by holepunching using a channel to a [PunchingUdpSocket]
#[derive(Debug)]
pub struct HolePuncher {
    udp_send: UdpSend,
    udp_recv_tx: broadcast::Sender<IncomingHolepunchPacket>,
    rng_seed: [u8; 32],
}

impl Clone for HolePuncher {
    fn clone(&self) -> Self {
        Self {
            udp_send: self.udp_send.clone(),
            udp_recv_tx: self.udp_recv_tx.clone(),
            rng_seed: next_rng_seed(),
        }
    }
}

async fn send_holepunch_packet(
    udp_send: &UdpSend,
    packet: OutgoingHolepunchPacket,
) -> Result<(), HolePunchError> {
    let dest = packet.dest;
    let (result_tx, result_rx) = oneshot::channel();
    udp_send
        .send(OutgoingHolepunchRequest { packet, result_tx })
        .await
        .map_err(|_| HolePunchError::ChannelClosed)?;

    match result_rx.await {
        Ok(result) => result.map_err(HolePunchError::from),
        Err(_) => Err(HolePunchError::SendTaskClosed(dest)),
    }
}

impl HolePuncher {
    /// Make a connection by holepunching
    pub async fn hole_punch_peer(&mut self, addr: SocketAddr) -> Result<(), HolePunchError> {
        info!(
            "Hole punch started: mode=known-port remote_addr={} timeout_secs={} attempt_limit={} wait_ms={}",
            addr,
            HOLEPUNCH_TIMEOUT.as_secs(),
            MAX_HOLEPUNCH_ATTEMPTS,
            HOLEPUNCH_WAIT_MILLIS
        );
        tokio::time::timeout(HOLEPUNCH_TIMEOUT, async {
            let mut udp_recv = self.udp_recv_tx.subscribe();
            let mut packet = OutgoingHolepunchPacket::new_init(addr);
            let mut wait = false;
            let mut sent_ack = false;
            let mut received_ack = false;
            let mut attempts = 0;
            loop {
                if wait {
                    tokio::time::sleep(Duration::from_millis(HOLEPUNCH_WAIT_MILLIS)).await;
                }
                tokio::select! {
                  send_result = send_holepunch_packet(&self.udp_send, packet.clone()) => {
                      send_result?;
                      if packet.data == INIT_PUNCH {
                          attempts += 1;
                          debug!(
                              "Hole punch attempt sent: mode=known-port remote_addr={} attempt={}/{}",
                              addr,
                              attempts,
                              MAX_HOLEPUNCH_ATTEMPTS
                          );
                          if attempts >= MAX_HOLEPUNCH_ATTEMPTS {
                              return Err(HolePunchError::MaxAttempts);
                          }
                      } else {
                          debug!("Hole punch ack sent: mode=known-port remote_addr={addr}");
                          sent_ack = true;
                          if received_ack {
                              break
                          };
                      }
                      wait = true;
                  }
                  recv = udp_recv.recv() => {
                      if let Ok(recv) = recv {
                          if recv.from == addr {
                              match recv.data[0] {
                                  0 => {
                                      debug!("Received initial hole punch packet from {addr}");
                                      packet.data = [1u8];
                                  }
                                  1 => {
                                      debug!("Received ack hole punch packet from {addr}");
                                      packet.data = [1u8];
                                      received_ack = true;
                                      if sent_ack {
                                          break
                                      };
                                  },
                                  _ => warn!("Received invalid holepunch packet from {addr}")
                              }
                          } else {
                              debug!("Received unrelated packet from {}", recv.from);
                          }
                      }
                      wait = false;
                  }
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| HolePunchError::Timeout)
        .and_then(|result| result)
        .inspect(|_| info!("Hole punch succeeded: mode=known-port remote_addr={addr}"))
        .inspect_err(|err| warn!("Hole punch failed: mode=known-port remote_addr={} error={}", addr, err))
    }

    /// Hole punch to a peer for who we do not know which port
    pub async fn hole_punch_peer_without_port(
        &mut self,
        addr: IpAddr,
    ) -> Result<SocketAddr, HolePunchError> {
        info!(
            "Hole punch started: mode=unknown-port remote_ip={} timeout_secs={} probe_limit={}",
            addr,
            HOLEPUNCH_TIMEOUT.as_secs(),
            MAX_UNKNOWN_PORT_HOLEPUNCH_ATTEMPTS
        );
        let mut udp_recv = self.udp_recv_tx.subscribe();

        let stop_signal = Arc::new(RwLock::new(false));
        let stop_clone = stop_signal.clone();

        let udp_send = self.udp_send.clone();
        let seed = self.rng_seed;
        let join_handle = tokio::spawn(async move {
            let mut rng = rand::rngs::StdRng::from_seed(seed);
            for attempt in 1..=MAX_UNKNOWN_PORT_HOLEPUNCH_ATTEMPTS {
                // Send a packet to a random port
                let target_addr = SocketAddr::new(addr, random_nonzero_port(&mut rng));
                let packet = OutgoingHolepunchPacket::new_init(target_addr);
                debug!(
                    "Hole punch probe sent: mode=unknown-port remote_ip={} attempt={}/{} port={}",
                    addr,
                    attempt,
                    MAX_UNKNOWN_PORT_HOLEPUNCH_ATTEMPTS,
                    target_addr.port()
                );
                if let Err(err) = send_holepunch_packet(&udp_send, packet).await {
                    warn!("Failed to send holepunch packet to {addr}: {err}");
                    return Err(err);
                }

                if *stop_clone.read().await {
                    break;
                }
            }
            debug!("Stopped sending");
            Ok::<(), HolePunchError>(())
        });

        // Wait for a response
        let sender = tokio::time::timeout(HOLEPUNCH_TIMEOUT, async {
            loop {
                let recv = udp_recv.recv().await?;
                if incoming_packet_matches(&recv, ExpectedPunchSender::IpAddr(addr)) {
                    break Ok::<SocketAddr, HolePunchError>(recv.from);
                }
                debug!("Got message from unexpected sender - ignoring");
            }
        })
        .await
        .map_err(|_| HolePunchError::Timeout)??;

        // Signal to stop trying connections
        {
            let mut stop = stop_signal.write().await;
            *stop = true;
        }
        join_handle.await??;
        info!(
            "Hole punch probe received response: mode=unknown-port remote_ip={} sender={}",
            addr, sender
        );

        // Send a packet back
        send_holepunch_packet(&self.udp_send, OutgoingHolepunchPacket::new_ack(sender)).await?;
        info!(
            "Hole punch succeeded: mode=unknown-port remote_ip={} sender={}",
            addr, sender
        );
        Ok(sender)
    }

    pub fn spawn_hole_punch_peer(&mut self, addr: SocketAddr) {
        let mut hole_puncher_clone = self.clone();
        tokio::spawn(async move {
            info!("Attempting hole punch...");
            if let Err(err) = hole_puncher_clone.hole_punch_peer(addr).await {
                warn!("Hole punching failed: {err}");
            } else {
                info!("Hole punching succeeded");
            };
        });
    }
}

async fn send_birthday_success(
    socket: UdpSocket,
    socket_tx: mpsc::Sender<(UdpSocket, SocketAddr)>,
    sender: SocketAddr,
) {
    if let Err(error) = send_socket_holepunch_packet(&socket, ACK_PUNCH, sender).await {
        warn!("Send error: {error:?}");
    }

    if socket_tx.send((socket, sender)).await.is_err() {
        // This may happen if we get more than one successful punch
        warn!("Cannot send success socket - channel closed");
    }
}

async fn run_birthday_known_port_socket(
    socket: UdpSocket,
    socket_tx: mpsc::Sender<(UdpSocket, SocketAddr)>,
    target_addr: SocketAddr,
    mut stop_signal_rx: broadcast::Receiver<bool>,
) {
    if let Err(error) = send_socket_holepunch_packet(&socket, INIT_PUNCH, target_addr).await {
        warn!("Send error: {error:?}");
    }

    select! {
        recv_result = recv_expected_holepunch_sender(
            &socket,
            ExpectedPunchSender::SocketAddr(target_addr),
        ) => {
            match recv_result {
                Ok(sender) => {
                    send_birthday_success(socket, socket_tx, sender).await;
                }
                Err(error) => {
                    warn!("Cannot receive on socket {socket:?} - {error:?}");
                }
            }
        }
        stop_signal_result = stop_signal_rx.recv() => {
            debug!("Stop signal result {stop_signal_result:?}");
        }
    }
}

async fn run_birthday_unknown_port_socket(
    socket: UdpSocket,
    socket_tx: mpsc::Sender<(UdpSocket, SocketAddr)>,
    remote_ip: IpAddr,
    mut stop_signal_rx: broadcast::Receiver<bool>,
) {
    let mut rng = rand::rngs::StdRng::from_seed(next_rng_seed());
    let mut attempts = 0;

    loop {
        if attempts < MAX_UNKNOWN_PORT_HOLEPUNCH_ATTEMPTS {
            let target_addr = SocketAddr::new(remote_ip, random_nonzero_port(&mut rng));
            select! {
                send_result = send_socket_holepunch_packet(&socket, INIT_PUNCH, target_addr) => {
                    attempts += 1;
                    debug!(
                        "Birthday probe sent: mode=unknown-port remote_ip={} attempt={}/{} port={}",
                        remote_ip,
                        attempts,
                        MAX_UNKNOWN_PORT_HOLEPUNCH_ATTEMPTS,
                        target_addr.port()
                    );
                    if let Err(error) = send_result {
                        warn!("Send error: {error:?}");
                        return;
                    }
                }
                recv_result = recv_expected_holepunch_sender(
                    &socket,
                    ExpectedPunchSender::IpAddr(remote_ip),
                ) => {
                    match recv_result {
                        Ok(sender) => {
                            send_birthday_success(socket, socket_tx, sender).await;
                        }
                        Err(error) => {
                            warn!("Cannot receive on socket {socket:?} - {error:?}");
                        }
                    }
                    return;
                }
                stop_signal_result = stop_signal_rx.recv() => {
                    debug!("Stop signal result {stop_signal_result:?}");
                    return;
                }
            }
        } else {
            select! {
                recv_result = recv_expected_holepunch_sender(
                    &socket,
                    ExpectedPunchSender::IpAddr(remote_ip),
                ) => {
                    match recv_result {
                        Ok(sender) => {
                            send_birthday_success(socket, socket_tx, sender).await;
                        }
                        Err(error) => {
                            warn!("Cannot receive on socket {socket:?} - {error:?}");
                        }
                    }
                    return;
                }
                stop_signal_result = stop_signal_rx.recv() => {
                    debug!("Stop signal result {stop_signal_result:?}");
                    return;
                }
            }
        }
    }
}

async fn birthday_side(
    target: BirthdayPunchTarget,
) -> Result<(UdpSocket, SocketAddr), HolePunchError> {
    info!(
        "Birthday side started: mode={} target={} sockets={} timeout_secs={}",
        target.mode(),
        target.label(),
        UNKNOWN_PORT_INCOMING_SOCKETS,
        HOLEPUNCH_TIMEOUT.as_secs()
    );
    let (socket_tx, mut socket_rx) = mpsc::channel(1);
    let (stop_signal_tx, _stop_signal_rx) = broadcast::channel(1);

    for _ in 0..UNKNOWN_PORT_INCOMING_SOCKETS {
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        let socket_tx = socket_tx.clone();
        let stop_signal_rx = stop_signal_tx.subscribe();
        spawn(async move {
            match target {
                BirthdayPunchTarget::KnownPort(target_addr) => {
                    run_birthday_known_port_socket(socket, socket_tx, target_addr, stop_signal_rx)
                        .await;
                }
                BirthdayPunchTarget::UnknownPort(remote_ip) => {
                    run_birthday_unknown_port_socket(socket, socket_tx, remote_ip, stop_signal_rx)
                        .await;
                }
            }
        });
    }
    drop(socket_tx);
    let (socket, sender) = match tokio::time::timeout(HOLEPUNCH_TIMEOUT, socket_rx.recv()).await {
        Ok(Some(result)) => result,
        Ok(None) => return Err(HolePunchError::SocketChannelClosed),
        Err(_) => {
            let _ = stop_signal_tx.send(true);
            return Err(HolePunchError::Timeout);
        }
    };
    // This stops all the listener tasks
    stop_signal_tx
        .send(true)
        .map_err(|_| HolePunchError::Broadcast)?;
    info!(
        "Birthday side succeeded: mode={} target={} sender={}",
        target.mode(),
        target.label(),
        sender
    );
    Ok((socket, sender))
}

/// We are the 'hard side' meaning we need many UDP listeners.
pub async fn birthday_hard_side(
    target_addr: SocketAddr,
) -> Result<(UdpSocket, SocketAddr), HolePunchError> {
    birthday_side(BirthdayPunchTarget::KnownPort(target_addr)).await
}

/// Both peers are behind symmetric NAT, so every temporary listener also probes many ports.
pub async fn birthday_symmetric_side(
    remote_ip: IpAddr,
) -> Result<(UdpSocket, SocketAddr), HolePunchError> {
    birthday_side(BirthdayPunchTarget::UnknownPort(remote_ip)).await
}

#[derive(Error, Debug)]
pub enum HolePunchError {
    #[error("Could not send stop signal due to broadcaster error")]
    Broadcast,
    #[error("IO: {0}")]
    Io(#[from] std::io::Error),
    #[error("Reached max holepunch attempts - giving up")]
    MaxAttempts,
    #[error("Hole punching timed out")]
    Timeout,
    #[error("Broadcast receive: {0}")]
    BroadCastRecv(#[from] tokio::sync::broadcast::error::RecvError),
    #[error("Panic during task which sends outgoing packets")]
    Join(#[from] tokio::task::JoinError),
    #[error("Could not send holepunch packet - channel closed")]
    ChannelClosed,
    #[error("Hole punch send task closed before reporting send result for {0}")]
    SendTaskClosed(SocketAddr),
    #[error("No hole punch socket was returned")]
    SocketChannelClosed,
}

#[cfg(test)]
mod tests;
