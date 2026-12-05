//! Remote procedure call for share index queries and file uploading

use crate::{
    connections::{
        discovery::{DiscoveryMethod, PeerConnect},
        known_peers::KnownPeers,
    },
    peer::Peer,
    shares::{EntryParseError, Shares},
    ui_messages::{PeerInfo, UiEvent, UploadInfo},
    SharedState,
};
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
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt},
    sync::{
        broadcast,
        mpsc::{channel, Receiver, Sender},
        Mutex,
    },
};

use super::speedometer::{self, Speedometer};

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

/// Remote Procedure Call - process remote requests
#[derive(Clone)]
pub struct Rpc {
    /// The file index database
    pub shares: Shares,
    /// Channel for sending upload requests
    upload_tx: Sender<ReadRequest>,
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
        let (upload_tx, upload_rx) = channel(65536);
        let shares_clone = shares.clone();

        tokio::spawn(async move {
            let mut uploader = Uploader {
                shares: shares_clone,
                upload_rx,
                event_broadcaster,
            };
            uploader.run().await;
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
                            info!("Received self-announcement {announce_peer:?}");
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
            if announcements.get(&announce_peer.peer_id()) == Some(announce_peer) {
                false
            } else {
                announcements.insert(announce_peer.peer_id(), announce_peer.clone());
                true
            }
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
        self.upload_tx
            .send(ReadRequest {
                path,
                start,
                end,
                output,
                requester,
            })
            .await
            .map_err(|_| RpcError::ChannelClosed)?;
        Ok(())
    }
}

/// Uploads are processed sequentially in a separate task
struct Uploader {
    /// Our share db
    shares: Shares,
    /// Incoming read requests
    upload_rx: Receiver<ReadRequest>,
    /// Channel for sending messages to the UI
    event_broadcaster: broadcast::Sender<UiEvent>,
}

impl Uploader {
    /// Iterate over incoming read requests
    async fn run(&mut self) {
        while let Some(read_request) = self.upload_rx.recv().await {
            if let Err(e) = self.do_read(read_request).await {
                warn!("Error uploading {e:?}");
            }
        }
    }

    /// Upload a file portion
    async fn do_read(&self, read_request: ReadRequest) -> Result<(), RpcError> {
        // Possibly here we could adjust the block size based on conjestion
        // by using output.write and checking the number of bytes written in one go

        let ReadRequest {
            path,
            start,
            end,
            mut output,
            requester,
        } = read_request;
        match self.get_file_portion(path.clone(), start, end).await {
            Ok((file, size)) => {
                // TODO output.write success header
                // io::copy(&mut Box::into_pin(file), &mut output).await?;
                let mut buf: [u8; UPLOAD_BLOCK_SIZE] = [0; UPLOAD_BLOCK_SIZE];
                let mut file = Box::into_pin(file);
                let mut bytes_read: u64 = start.unwrap_or(0);
                let mut bytes_read_since_last_ui_update: u64 = 0;
                let mut last_ui_update = Instant::now();
                let mut speedometer = Speedometer::new(speedometer::WINDOW_SIZE);
                while let Ok(n) = file.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    bytes_read += n as u64;
                    bytes_read_since_last_ui_update += n as u64;
                    speedometer.entry(n);

                    let elapsed = last_ui_update.elapsed();
                    let should_emit = (bytes_read_since_last_ui_update
                        >= MIN_UPLOAD_UI_UPDATE_BYTES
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
                        peer: requester,
                    }))
                    .is_err()
                {
                    warn!("Ui response channel closed");
                };
                output.finish()?;
                Ok(())
            }
            Err(rpc_error) => send_read_error(rpc_error, output).await,
        }
    }
    // This is what write_all does internally:
    // loop {
    //     if this.buf.is_empty() {
    //         return Poll::Ready(Ok(()));
    //     }
    //     let buf = this.buf;
    //     let n = ready!(this.stream.execute_poll(cx, |s| s.write(buf)))?;
    //     this.buf = &this.buf[n..];
    // }

    /// Get the potion of the file we want to upload
    async fn get_file_portion(
        &self,
        path: String,
        start: Option<u64>,
        end: Option<u64>,
    ) -> Result<(Box<dyn AsyncRead + Send>, u64), RpcError> {
        let start = start.unwrap_or(0);

        if let Some(end_offset) = end {
            if start > end_offset {
                return Err(RpcError::BadOffset);
            }
        }

        match self.shares.resolve_path(path) {
            Ok((resolved_path, size)) => match fs::File::open(resolved_path).await {
                Ok(mut file) => {
                    // Check file size matches what we have in the db
                    let metadata = file.metadata().await?;
                    let size_on_disk = metadata.len();
                    if size_on_disk != size {
                        error!("File size does not match that from db!");
                    }

                    // Seek to start point
                    file.seek(std::io::SeekFrom::Start(start))
                        .await
                        .map_err(|_| RpcError::BadOffset)?;

                    // If an endpoint is specified, only read until endpoint
                    match end {
                        Some(endpoint) => Ok((Box::new(file.take(endpoint - start)), size)),
                        None => Ok((Box::new(file), size)),
                    }
                }
                Err(_) => Err(RpcError::PathNotFound),
            },
            Err(_) => Err(RpcError::PathNotFound),
        }
    }
}

/// Respond with an error to a read query
// The issue here is that this is indistinguishable from actual output
// A solution might be to send a fixed length error code, and only parse it in the case that the
// stream ended prematurely
async fn send_read_error(error: RpcError, mut output: quinn::SendStream) -> Result<(), RpcError> {
    // TODO send serialised version of the error
    output.write_all(&[0]).await?;
    output.finish()?;
    Err(error)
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
