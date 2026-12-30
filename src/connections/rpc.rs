//! Remote procedure call for share index queries and file uploading

use crate::{
    connections::{
        discovery::{DiscoveryMethod, PeerConnect},
        known_peers::KnownPeers,
    },
    peer::Peer,
    shares::{EntryParseError, ResolvePathError, Shares},
    ui_messages::{PeerInfo, UiEvent, UploadInfo},
    SharedState,
};
use futures::FutureExt;
use harddrive_party_shared::{
    codec::{deserialize, serialize, DecodeError},
    wire_messages::{AnnouncePeer, IndexQuery, LsResponse, LsResponseError, ReadQuery, Request},
    PeerId,
};
use log::{debug, error, info, warn};
use quinn::WriteError;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt},
    sync::{broadcast, mpsc::Sender, Mutex},
};

use super::{
    speedometer::{self, Speedometer},
    uploads::{self, UploadSender},
};

/// Application error codes for QUIC RESET_STREAM on file responses.
pub(crate) mod read_reset {
    use quinn::VarInt;

    pub const FILE_NOT_FOUND: VarInt = VarInt::from_u32(1);
    pub const INVALID_RANGE: VarInt = VarInt::from_u32(2);
    pub const FILE_CHANGED: VarInt = VarInt::from_u32(3);
    pub const IO_ERROR: VarInt = VarInt::from_u32(4);

    pub fn reason(code: VarInt) -> &'static str {
        match code {
            FILE_NOT_FOUND => "remote file not found",
            INVALID_RANGE => "invalid read range",
            FILE_CHANGED => "remote file changed since indexing",
            IO_ERROR => "remote I/O error",
            _ => "unknown remote read error",
        }
    }
}

/// Number of bytes uploaded at a time
const UPLOAD_BLOCK_SIZE: usize = 64 * 1024;
/// Minimum bytes written before emitting upload progress.
const MIN_UPLOAD_UI_UPDATE_BYTES: u64 = 256 * 1024;
/// Minimum time between upload progress updates on fast links.
const MIN_UPLOAD_UI_UPDATE_INTERVAL: Duration = Duration::from_millis(300);
/// Maximum time between upload progress updates on slow links.
const MAX_UPLOAD_UI_UPDATE_INTERVAL: Duration = Duration::from_secs(2);

struct ReadRequest {
    path: String,
    start: Option<u64>,
    end: Option<u64>,
    output: quinn::SendStream,
    requester: PeerInfo,
}

/// Cache a verified announcement and report whether its address needs relaying.
fn cache_verified_announcement(
    announcements: &mut HashMap<PeerId, AnnouncePeer>,
    incoming: &AnnouncePeer,
) -> bool {
    // ML-DSA can produce different signatures for the same address.
    if announcements
        .get(&incoming.peer_id())
        .is_some_and(|cached| cached.announce_address == incoming.announce_address)
    {
        return false;
    }
    announcements.insert(incoming.peer_id(), incoming.clone());
    true
}

/// Remote Procedure Call - process remote requests
#[derive(Clone)]
pub struct Rpc {
    /// The file index database
    pub shares: Shares,
    /// Channel for sending upload requests
    upload_tx: UploadSender<ReadRequest>,
    peer_announce_tx: Sender<PeerConnect>,
    peers: Arc<Mutex<HashMap<PeerId, Peer>>>,
    known_peers: KnownPeers,
    verified_announcements: Arc<Mutex<HashMap<PeerId, AnnouncePeer>>>,
}

impl Rpc {
    pub fn new(
        shares: Shares,
        event_broadcaster: broadcast::Sender<UiEvent>,
        peer_announce_tx: Sender<PeerConnect>,
        peers: Arc<Mutex<HashMap<PeerId, Peer>>>,
        known_peers: KnownPeers,
        verified_announcements: Arc<Mutex<HashMap<PeerId, AnnouncePeer>>>,
    ) -> Rpc {
        let uploader = Uploader {
            shares: shares.clone(),
            event_broadcaster,
        };
        let (upload_tx, _) = uploads::spawn(move |request: ReadRequest| {
            let uploader = uploader.clone();
            async move { uploader.upload(request).await }
        });

        Rpc {
            shares,
            upload_tx,
            peer_announce_tx,
            peers,
            known_peers,
            verified_announcements,
        }
    }

    /// Handle a request
    pub async fn request(&self, buf: Vec<u8>, output: quinn::SendStream, peer_id: PeerId) {
        let peer_info = PeerInfo::from_id(peer_id);
        let request: Result<Request, DecodeError> = deserialize(&buf);
        match request {
            Ok(req) => {
                debug!("Got request from peer {req:?}");
                match req {
                    Request::Ls(IndexQuery {
                        path,
                        searchterm,
                        recursive,
                    }) => {
                        if let Err(err) = self.ls(path, searchterm, recursive, output).await {
                            warn!("Error handling incoming index query {err}");
                        };
                    }
                    Request::Read(ReadQuery { path, start, end }) => {
                        if self
                            .read(path, start, end, output, peer_info)
                            .await
                            .is_err()
                        {
                            warn!("Could not send read request - channel closed");
                        }
                    }
                    Request::AnnouncePeer(announce_peer) => {
                        let awaiting_self_announcement = self
                            .peers
                            .lock()
                            .await
                            .get(&peer_id)
                            .is_some_and(|peer| peer.announcement.is_none());

                        if announce_peer.peer_id() == peer_id {
                            if !announce_peer.verify() {
                                warn!(
                                    "Closing connection to {} ({}) after invalid self-announcement",
                                    PeerInfo::from_id(peer_id).name,
                                    peer_id
                                );
                                if let Some(peer) = self.peers.lock().await.get(&peer_id) {
                                    peer.connection
                                        .close(1u32.into(), b"invalid self-announcement");
                                }
                                return;
                            }
                            info!("Received self-announcement from {peer_id}");
                            self.handle_self_announcement(&announce_peer, peer_id).await;
                        } else if awaiting_self_announcement {
                            warn!(
                                "Closing connection to {} ({}) after mismatched self-announcement",
                                PeerInfo::from_id(peer_id).name,
                                peer_id
                            );
                            if let Some(peer) = self.peers.lock().await.get(&peer_id) {
                                peer.connection
                                    .close(1u32.into(), b"mismatched self-announcement");
                            }
                        } else {
                            if !announce_peer.verify() {
                                warn!(
                                    "Dropping invalid gossip from {} about {}",
                                    peer_id,
                                    announce_peer.peer_id()
                                );
                                return;
                            }
                            info!(
                                "Received gossiped peer announcement from {} about {} ({:?})",
                                peer_id,
                                announce_peer.peer_id(),
                                announce_peer.announce_address.connection_candidates()
                            );
                            self.store_and_relay_verified(&announce_peer, peer_id).await;
                            if self
                                .peer_announce_tx
                                .send(PeerConnect {
                                    discovery_method: DiscoveryMethod::Gossip,
                                    announce_address: announce_peer.announce_address,
                                    response_tx: None,
                                })
                                .await
                                .is_err()
                            {
                                error!("Unable to announce peer - channel closed");
                            }
                        }
                    }
                }
            }
            Err(_) => {
                warn!("Cannot decode wire message");
            }
        }
    }

    /// Handle a self-announcement and relay it to existing peers
    async fn handle_self_announcement(&self, announce_peer: &AnnouncePeer, sender: PeerId) {
        {
            let mut peers = self.peers.lock().await;

            // Add the announce details to the Peer struct
            if let Some(sender_peer) = peers.get_mut(&sender) {
                sender_peer.announcement = Some(announce_peer.clone());
            } else {
                warn!("Got self-announcement from peer we are not connected to");
            }
        }

        // Also add it to the known peers list
        if let Err(err) = self.known_peers.add_peer(&announce_peer.announce_address) {
            warn!("Could not persist announce details for {sender}: {err}");
        }

        self.store_and_relay_verified(announce_peer, sender).await;
    }

    /// Retain a verified record for the lifetime of this process and relay a new or changed
    /// record once to every connection except the one it came from.
    async fn store_and_relay_verified(&self, announce_peer: &AnnouncePeer, sender: PeerId) {
        let should_relay = {
            let mut announcements = self.verified_announcements.lock().await;
            cache_verified_announcement(&mut announcements, announce_peer)
        };
        if !should_relay {
            return;
        }
        let other_connections = self
            .peers
            .lock()
            .await
            .iter()
            .filter(|(other_id, _)| **other_id != sender && **other_id != announce_peer.peer_id())
            .map(|(_, peer)| peer.connection.clone())
            .collect::<Vec<_>>();

        for other_connection in other_connections {
            info!(
                "Relaying verified announcement for {} to an existing peer connection",
                announce_peer.peer_id()
            );
            let request = Request::AnnouncePeer(announce_peer.clone());
            if let Err(err) = SharedState::request_connection(request, &other_connection).await {
                error!("Failed to relay announce message to peer connection: {err:?}");
            }
        }
    }

    /// Query the filepath index
    async fn ls(
        &self,
        path: Option<String>,
        searchterm: Option<String>,
        recursive: bool,
        mut output: quinn::SendStream,
    ) -> Result<(), RpcError> {
        match self.shares.query(path, searchterm, recursive) {
            Ok(response_iterator) => {
                for res in response_iterator {
                    let buf = serialize(&res).map_err(|e| {
                        error!("Cannot serialize query response {e:?}");
                        RpcError::SerializeError
                    })?;

                    // Write the length prefix
                    // TODO use big endian, u32
                    let length: u32 = buf
                        .len()
                        .try_into()
                        .map_err(|_| RpcError::U64ConvertError)?;
                    debug!("Writing prefix {length}");
                    output.write_all(&length.to_be_bytes()).await?;

                    output.write_all(&buf).await?;
                    debug!("Written ls response");
                }
                output.finish()?;
                Ok(())
            }
            Err(error) => {
                warn!("Error during share query {error:?}");
                send_ls_error(
                    match error {
                        EntryParseError::PathNotFound => RpcError::PathNotFound,
                        _ => RpcError::DbError,
                    },
                    output,
                )
                .await
            }
        }
    }

    /// Read a portion of a file
    /// This puts the read request, which contains a stream for the response, in a queue
    async fn read(
        &self,
        path: String,
        start: Option<u64>,
        end: Option<u64>,
        output: quinn::SendStream,
        requester: PeerInfo,
    ) -> Result<(), RpcError> {
        let peer_id = requester.id;
        let stopped = output.stopped();
        let request = ReadRequest {
            path,
            start,
            end,
            output,
            requester,
        };
        tokio::select! {
            result = self.upload_tx.send(peer_id, request) => {
                result.map_err(|_| RpcError::ChannelClosed)
            },
            _ = stopped => Ok(()),
        }
    }
}

/// Resources shared by the bounded concurrent upload tasks.
#[derive(Clone)]
struct Uploader {
    /// Our share db
    shares: Shares,
    /// Channel for sending messages to the UI
    event_broadcaster: broadcast::Sender<UiEvent>,
}

impl Uploader {
    async fn upload(&self, request: ReadRequest) -> Result<(), RpcError> {
        // Skip already canceled requests before opening their files.
        if request.output.stopped().now_or_never().is_some() {
            return Ok(());
        }
        let stopped = request.output.stopped();
        tokio::select! {
            result = self.do_read(request) => result,
            _ = stopped => Ok(()),
        }
    }

    /// Upload a file portion
    async fn do_read(&self, mut request: ReadRequest) -> Result<(), RpcError> {
        match self.send_file(&mut request).await {
            Ok(()) => Ok(request.output.finish()?),
            Err(err) => {
                let code = match err {
                    RpcError::PathNotFound => read_reset::FILE_NOT_FOUND,
                    RpcError::BadOffset => read_reset::INVALID_RANGE,
                    RpcError::FileChanged => read_reset::FILE_CHANGED,
                    _ => read_reset::IO_ERROR,
                };
                // The requester may already have canceled the stream.
                let _ = request.output.reset(code);
                Err(err)
            }
        }
    }

    async fn send_file(&self, request: &mut ReadRequest) -> Result<(), RpcError> {
        let ReadRequest {
            path,
            start,
            end,
            output,
            requester,
        } = request;
        let (resolved_path, size) =
            self.shares
                .resolve_path(path.clone())
                .map_err(|err| match err {
                    ResolvePathError::FileNotFound => RpcError::PathNotFound,
                    _ => RpcError::DbError,
                })?;
        let start = start.unwrap_or(0);
        let end = end.unwrap_or(size);
        if start > end || end > size {
            return Err(RpcError::BadOffset);
        }
        let mut file = fs::File::open(resolved_path)
            .await
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => RpcError::PathNotFound,
                _ => RpcError::ReadError(err),
            })?;
        if file.metadata().await?.len() != size {
            return Err(RpcError::FileChanged);
        }
        file.seek(std::io::SeekFrom::Start(start)).await?;
        let mut file = file.take(end - start);
        let mut buf: [u8; UPLOAD_BLOCK_SIZE] = [0; UPLOAD_BLOCK_SIZE];

        let mut bytes_read: u64 = start;
        let mut bytes_read_since_last_ui_update: u64 = 0;
        let mut last_ui_update = Instant::now();
        let mut speedometer = Speedometer::new(speedometer::WINDOW_SIZE);
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                if bytes_read != end {
                    return Err(RpcError::FileChanged);
                }
                break;
            }

            bytes_read += n as u64;
            bytes_read_since_last_ui_update += n as u64;
            speedometer.entry(n);

            let elapsed = last_ui_update.elapsed();
            let should_emit = (bytes_read_since_last_ui_update >= MIN_UPLOAD_UI_UPDATE_BYTES
                && elapsed >= MIN_UPLOAD_UI_UPDATE_INTERVAL)
                || elapsed >= MAX_UPLOAD_UI_UPDATE_INTERVAL;
            if should_emit {
                bytes_read_since_last_ui_update = 0;
                last_ui_update = Instant::now();
                if self
                    .event_broadcaster
                    .send(UiEvent::Uploaded(UploadInfo {
                        path: path.clone(),
                        bytes_read,
                        total_size: size,
                        speed: speedometer.measure(),
                        peer: requester.clone(),
                    }))
                    .is_err()
                {
                    warn!("Ui response channel closed");
                };
            }
            output.write_all(&buf[..n]).await?;
            debug!("Uploaded {bytes_read} bytes of {size}");
        }
        if self
            .event_broadcaster
            .send(UiEvent::Uploaded(UploadInfo {
                path: path.clone(),
                bytes_read,
                total_size: size,
                speed: speedometer.measure(),
                peer: requester.clone(),
            }))
            .is_err()
        {
            warn!("Ui response channel closed");
        };

        Ok(())
    }
}

/// Send an error response to an LS query
async fn send_ls_error(error: RpcError, mut output: quinn::SendStream) -> Result<(), RpcError> {
    // For LS query this should be length prefixed LsResponse::Err(LsResponseError)
    let response = LsResponse::Err(LsResponseError::InternalServer(error.to_string()));

    let buf = serialize(&response).map_err(|e| {
        error!("Cannot serialize query response {e:?}");
        RpcError::SerializeError
    })?;

    // Write the length prefix
    let length: u32 = buf
        .len()
        .try_into()
        .map_err(|_| RpcError::U64ConvertError)?;
    output.write_all(&length.to_be_bytes()).await?;

    output.write_all(&buf).await?;
    output.finish()?;
    Err(error)
}

/// Error to be sent as a wire message
#[derive(Error, Debug)]
pub enum RpcError {
    #[error("Db error")]
    DbError,
    #[error("Path not found")]
    PathNotFound,
    #[error("Bad offset")]
    BadOffset,
    #[error("File changed since indexing")]
    FileChanged,
    #[error("Read error")]
    ReadError(#[from] std::io::Error),
    #[error("Write error")]
    WriteError(#[from] WriteError),
    #[error("serialize error")]
    SerializeError,
    #[error("Channel closed")]
    ChannelClosed,
    #[error("Cannot convert to u64")]
    U64ConvertError,
    #[error("Attempted to close an already closed stream")]
    ClosedStream(#[from] quinn::ClosedStream),
}

// fn create_error_stream(err: RpcError) -> Box<dyn Stream<Item = response::Response> + Send> {
//     let response = response::Response::Err(err as i32);
//     Box::new(stream::iter(vec![response]))
// }

#[cfg(test)]
mod gossip_tests {
    use super::*;
    use aws_lc_rs::signature::{KeyPair, PqdsaKeyPair, ML_DSA_65_SIGNING};
    use harddrive_party_shared::wire_messages::{AnnounceAddress, PeerConnectionDetails};

    #[test]
    fn relay_only_new_or_changed_verified_addresses() {
        let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
        let public_key = key.public_key().as_ref();
        let id = PeerId::from_public_key(public_key);
        let sign = |port| {
            let address = AnnounceAddress::new(
                id,
                PeerConnectionDetails::NoNat(([127, 0, 0, 1], port).into()),
                None,
            );
            let mut signature = vec![0; ML_DSA_65_SIGNING.signature_len()];
            key.sign(
                &AnnouncePeer::signing_bytes(&address).unwrap(),
                &mut signature,
            )
            .unwrap();
            let announcement = AnnouncePeer {
                announce_address: address,
                public_key: public_key.to_vec(),
                signature,
            };
            assert!(announcement.verify());
            announcement
        };

        let mut cache = HashMap::new();
        let first = sign(4000);
        let resigned = sign(4000);
        assert_ne!(first.signature, resigned.signature);
        assert!(cache_verified_announcement(&mut cache, &first));
        assert!(!cache_verified_announcement(&mut cache, &resigned));
        assert_eq!(cache[&id], first);

        let updated = sign(4001);
        assert!(cache_verified_announcement(&mut cache, &updated));
        assert_eq!(cache[&id], updated);
    }
}

#[cfg(test)]
mod upload_tests {
    use super::*;
    use crate::connections::quic::generate_certificate;
    use quinn::{ClientConfig, Connection, Endpoint, RecvStream, ServerConfig, TransportConfig};
    use tempfile::TempDir;
    use tokio::time::timeout;

    struct Fixture {
        _storage: TempDir,
        uploader: Uploader,
        server: Endpoint,
        client_config: ClientConfig,
        events: broadcast::Receiver<UiEvent>,
    }

    impl Fixture {
        async fn new() -> Self {
            let storage = TempDir::new().unwrap();
            let share = storage.path().join("shared");
            fs::create_dir(&share).await.unwrap();
            let large = fs::File::create(share.join("large")).await.unwrap();
            large.set_len(1024 * 1024).await.unwrap();
            fs::write(share.join("small"), b"small").await.unwrap();
            fs::write(share.join("zero"), [0]).await.unwrap();
            fs::write(share.join("empty"), []).await.unwrap();
            let db = sled::Config::new().temporary(true).open().unwrap();
            let shares = Shares::new(db, vec![share.to_str().unwrap().into()])
                .await
                .unwrap();
            let (events_tx, events) = broadcast::channel(64);
            let uploader = Uploader {
                shares,
                event_broadcaster: events_tx,
            };

            let (cert, key) = generate_certificate().unwrap();
            let mut roots = rustls::RootCertStore::empty();
            roots.add(cert.clone()).unwrap();
            let mut client_config = ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
            let mut transport = TransportConfig::default();
            transport.stream_receive_window(16_384u32.into());
            transport.receive_window(131_072u32.into());
            client_config.transport_config(Arc::new(transport));
            let mut server_config = ServerConfig::with_single_cert(vec![cert], key).unwrap();
            let mut transport = TransportConfig::default();
            transport.send_window(16_384);
            server_config.transport_config(Arc::new(transport));
            let server = Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
            Self {
                _storage: storage,
                uploader,
                server,
                client_config,
                events,
            }
        }

        async fn connect(&self) -> (Endpoint, Connection, Connection) {
            let mut endpoint = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            endpoint.set_default_client_config(self.client_config.clone());
            let client = endpoint
                .connect(self.server.local_addr().unwrap(), "peer")
                .unwrap();
            let (client, server) = tokio::join!(client, async {
                self.server.accept().await.unwrap().await.unwrap()
            });
            (endpoint, client.unwrap(), server)
        }

        fn spawn(&self) -> (UploadSender<ReadRequest>, tokio::task::JoinHandle<()>) {
            let uploader = self.uploader.clone();
            uploads::spawn(move |request| {
                let uploader = uploader.clone();
                async move { uploader.upload(request).await }
            })
        }
    }

    const PEER_A: PeerId = PeerId::new([1; PeerId::LENGTH]);
    const PEER_B: PeerId = PeerId::new([2; PeerId::LENGTH]);

    async fn request(
        client: &Connection,
        server: &Connection,
        peer: PeerId,
        path: &str,
    ) -> (ReadRequest, RecvStream) {
        let (mut send, recv) = client.open_bi().await.unwrap();
        send.write_all(b"request").await.unwrap();
        send.finish().unwrap();
        let (output, mut input) = server.accept_bi().await.unwrap();
        input.read_to_end(32).await.unwrap();
        (
            ReadRequest {
                path: path.into(),
                start: None,
                end: None,
                output,
                requester: PeerInfo::from_id(peer),
            },
            recv,
        )
    }

    #[tokio::test]
    async fn read_failures_reset_only_the_requested_stream() {
        let fixture = Fixture::new().await;
        let (_endpoint, client, server) = fixture.connect().await;
        let share = fixture._storage.path().join("shared");
        fs::remove_file(share.join("small")).await.unwrap();
        fs::write(share.join("large"), b"changed").await.unwrap();
        for (path, start, end, code) in [
            ("shared/missing", None, None, read_reset::FILE_NOT_FOUND),
            ("shared/small", None, None, read_reset::FILE_NOT_FOUND),
            ("shared/large", None, None, read_reset::FILE_CHANGED),
            ("shared/zero", Some(1), Some(0), read_reset::INVALID_RANGE),
            ("shared/zero", None, Some(2), read_reset::INVALID_RANGE),
        ] {
            let (mut req, mut recv) = request(&client, &server, PEER_A, path).await;
            req.start = start;
            req.end = end;
            fixture.uploader.upload(req).await.unwrap_err();
            assert_eq!(
                recv.read(&mut [0; 8]).await,
                Err(quinn::ReadError::Reset(code))
            );
        }
        for (path, expected) in [("shared/zero", &[0][..]), ("shared/empty", &[][..])] {
            let (req, mut recv) = request(&client, &server, PEER_A, path).await;
            fixture.uploader.upload(req).await.unwrap();
            assert_eq!(recv.read_to_end(8).await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn truncating_an_active_upload_resets_the_stream() {
        timeout(Duration::from_secs(10), async {
            let fixture = Fixture::new().await;
            let (_endpoint, client, server) = fixture.connect().await;
            let (req, mut recv) = request(&client, &server, PEER_A, "shared/large").await;
            let uploader = fixture.uploader.clone();
            let task = tokio::spawn(async move { uploader.upload(req).await });
            // The receive window is smaller than the file, so the sender is still active.
            recv.read_exact(&mut [0; 1]).await.unwrap();
            fs::write(fixture._storage.path().join("shared/large"), [])
                .await
                .unwrap();
            let mut buf = [0; 8192];
            loop {
                match recv.read(&mut buf).await {
                    Ok(Some(_)) => continue,
                    result => {
                        assert_eq!(
                            result,
                            Err(quinn::ReadError::Reset(read_reset::FILE_CHANGED))
                        );
                        break;
                    }
                }
            }
            assert!(matches!(task.await.unwrap(), Err(RpcError::FileChanged)));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stalled_receiver_does_not_block_other_peer_and_stop_releases_its_slot() {
        timeout(Duration::from_secs(10), async {
            let mut fixture = Fixture::new().await;
            let (_endpoint_a, client_a, server_a) = fixture.connect().await;
            let (_endpoint_b, client_b, server_b) = fixture.connect().await;
            let (sender, handle) = fixture.spawn();
            let (large, mut large_recv) =
                request(&client_a, &server_a, PEER_A, "shared/large").await;
            sender.send(PEER_A, large).await.unwrap();
            // Observe that uploading began, then leave almost all data unread. The
            // file exceeds both receive credit and send buffering by a large margin.
            large_recv.read_exact(&mut [0; 1]).await.unwrap();
            let (next_a, mut next_a_recv) =
                request(&client_a, &server_a, PEER_A, "shared/small").await;
            sender.send(PEER_A, next_a).await.unwrap();
            let (mut next_b, mut next_b_recv) =
                request(&client_b, &server_b, PEER_B, "shared/small").await;
            next_b.start = Some(1);
            next_b.end = Some(4);
            sender.send(PEER_B, next_b).await.unwrap();
            assert_eq!(next_b_recv.read_to_end(16).await.unwrap(), b"mal");
            assert!(next_a_recv.read(&mut [0; 1]).now_or_never().is_none());
            let progress = loop {
                if let UiEvent::Uploaded(progress) = fixture.events.recv().await.unwrap() {
                    if progress.peer.id == PEER_B {
                        break progress;
                    }
                }
            };
            assert_eq!(progress.path, "shared/small");
            assert_eq!(progress.bytes_read, 4);
            assert_eq!(progress.total_size, 5);
            large_recv.stop(0u32.into()).unwrap();
            assert_eq!(next_a_recv.read_to_end(16).await.unwrap(), b"small");
            drop(sender);
            handle.await.unwrap();
        })
        .await
        .expect("uploads must progress despite a stalled receiver");
    }

    #[tokio::test]
    async fn queued_cancellation_is_skipped_before_opening_the_file() {
        timeout(Duration::from_secs(10), async {
            let fixture = Fixture::new().await;
            let (_endpoint, client, server) = fixture.connect().await;
            let (sender, handle) = fixture.spawn();
            let (large, mut large_recv) = request(&client, &server, PEER_A, "shared/large").await;
            sender.send(PEER_A, large).await.unwrap();
            large_recv.read_exact(&mut [0; 1]).await.unwrap();
            let (canceled, mut canceled_recv) =
                request(&client, &server, PEER_A, "shared/missing").await;
            let stopped = canceled.output.stopped();
            sender.send(PEER_A, canceled).await.unwrap();
            canceled_recv.stop(0u32.into()).unwrap();
            stopped.await.unwrap();
            let (next, mut next_recv) = request(&client, &server, PEER_A, "shared/small").await;
            sender.send(PEER_A, next).await.unwrap();
            large_recv.stop(0u32.into()).unwrap();
            assert_eq!(next_recv.read_to_end(16).await.unwrap(), b"small");
            drop(sender);
            handle.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn disconnected_upload_releases_peer_for_replacement_connection() {
        timeout(Duration::from_secs(10), async {
            let fixture = Fixture::new().await;
            let (_old_endpoint, old_client, old_server) = fixture.connect().await;
            let (_new_endpoint, new_client, new_server) = fixture.connect().await;
            let (sender, handle) = fixture.spawn();
            let (large, mut recv) = request(&old_client, &old_server, PEER_A, "shared/large").await;
            sender.send(PEER_A, large).await.unwrap();
            recv.read_exact(&mut [0; 1]).await.unwrap();
            let (next, mut next_recv) =
                request(&new_client, &new_server, PEER_A, "shared/small").await;
            sender.send(PEER_A, next).await.unwrap();
            old_client.close(0u32.into(), b"test disconnect");
            assert_eq!(next_recv.read_to_end(16).await.unwrap(), b"small");
            drop(sender);
            handle.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn uploader_returns_without_opening_a_canceled_request() {
        timeout(Duration::from_secs(10), async {
            let fixture = Fixture::new().await;
            let (_endpoint, client, server) = fixture.connect().await;
            let (canceled, mut recv) = request(&client, &server, PEER_A, "shared/missing").await;
            let stopped = canceled.output.stopped();
            recv.stop(0u32.into()).unwrap();
            stopped.await.unwrap();
            // Opening this nonexistent file would return PathNotFound instead.
            fixture.uploader.upload(canceled).await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn canceled_read_does_not_wait_for_queue_capacity() {
        timeout(Duration::from_secs(10), async {
            let fixture = Fixture::new().await;
            let (_endpoint, client, server) = fixture.connect().await;
            let (sender, handle) = fixture.spawn();
            let (large, mut large_recv) = request(&client, &server, PEER_A, "shared/large").await;
            sender.send(PEER_A, large).await.unwrap();
            large_recv.read_exact(&mut [0; 1]).await.unwrap();
            let mut queued_receivers = Vec::new();
            for _ in 0..8 {
                let (next, recv) = request(&client, &server, PEER_A, "shared/small").await;
                sender.send(PEER_A, next).await.unwrap();
                queued_receivers.push(recv);
            }
            let db = sled::Config::new().temporary(true).open().unwrap();
            let rpc = Rpc {
                shares: fixture.uploader.shares.clone(),
                upload_tx: sender.clone(),
                peer_announce_tx: tokio::sync::mpsc::channel(1).0,
                peers: Default::default(),
                known_peers: KnownPeers::new(db.open_tree("peers").unwrap()),
                verified_announcements: Default::default(),
            };
            let (next, mut recv) = request(&client, &server, PEER_A, "shared/small").await;
            let mut admission =
                Box::pin(rpc.read(next.path, next.start, next.end, next.output, next.requester));
            assert!(admission.as_mut().now_or_never().is_none());
            recv.stop(0u32.into()).unwrap();
            admission.await.unwrap();
            // The active receiver remains stalled throughout canceled admission.
            large_recv.stop(0u32.into()).unwrap();
            drop(queued_receivers);
            drop(rpc);
            drop(sender);
            handle.await.unwrap();
        })
        .await
        .unwrap();
    }
}
