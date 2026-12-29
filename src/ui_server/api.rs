use std::collections::HashMap;

use crate::{
    connections::rpc::read_reset,
    errors::UiServerErrorWrapper,
    peer::DOWNLOAD_BLOCK_SIZE,
    process_length_prefix,
    ui_messages::{FilesQuery, PeerInfo, UiServerError},
    ui_server::Bincode,
    wire_messages::{AnnounceAddress, IndexQuery, LsResponse, Request},
    RequestError, SharedState,
};
use axum::{
    body::Body,
    extract::{Query, State},
    http::StatusCode,
};
use bytes::{BufMut, BytesMut};
use futures::{channel::mpsc, pin_mut, SinkExt, StreamExt};
use harddrive_party_shared::{
    codec::serialize,
    ui_messages::{Info, PeerPath, UiDownloadRequest, UiRequestedFile},
    wire_messages::ReadQuery,
    PeerId,
};
use log::{debug, error, warn};
use serde::Serialize;

pub async fn version() -> String {
    "1".to_string()
}

/// POST `/connect`
pub async fn post_connect(
    State(shared_state): State<SharedState>,
    announce_payload: String,
) -> Result<StatusCode, UiServerErrorWrapper> {
    let announce_address = AnnounceAddress::from_string(announce_payload).map_err(|e| {
        let err: UiServerError = e.into();
        err
    })?;

    shared_state.connect_to_peer(announce_address).await?;
    Ok(StatusCode::OK)
}

/// DELETE `/connect`
pub async fn delete_connect(
    State(shared_state): State<SharedState>,
    peer_id: String,
) -> Result<StatusCode, UiServerErrorWrapper> {
    let peer_id = peer_id
        .parse::<PeerId>()
        .map_err(|error| UiServerError::RequestError(format!("Invalid peer ID: {error}")))?;
    shared_state.disconnect_peer(&peer_id).await?;
    Ok(StatusCode::OK)
}

/// POST `/files`
pub async fn post_files(
    State(shared_state): State<SharedState>,
    Bincode(files_query): Bincode<FilesQuery>,
) -> Result<(StatusCode, Body), UiServerErrorWrapper> {
    let (mut response_tx, response_rx) = mpsc::channel(256);

    // If no name given send the query to all connected peers
    let requests = match files_query.peer_id {
        Some(id) => {
            vec![(Request::Ls(files_query.query), id)]
        }
        None => {
            let peers = shared_state.peers.lock().await;
            peers
                .keys()
                .map(|peer_id| (Request::Ls(files_query.query.clone()), *peer_id))
                .collect()
        }
    };
    debug!("Making request to {} peers", requests.len());

    for (request, peer_id) in requests {
        let peer_info = PeerInfo::from_id(peer_id);
        {
            let cached_responses = {
                let peers = shared_state.peers.lock().await;
                let peer = peers.get(&peer_id).ok_or(RequestError::PeerNotFound)?;
                peer.index_cache.clone()
            };

            // First check the local cache for an existing response
            let responses = {
                let mut cache = cached_responses.lock()?;
                cache.get(&request).cloned()
            };
            if let Some(responses) = responses {
                debug!("Found existing responses in cache");
                for entries in responses {
                    let ls_response = LsResponse::Success(entries);
                    if let Ok(serialized_res) =
                        serialize(&Ok::<(LsResponse, PeerInfo), UiServerError>((
                            ls_response,
                            peer_info.clone(),
                        )))
                    {
                        let serialized_res = create_length_prefixed_message(&serialized_res);
                        if response_tx.send(serialized_res).await.is_err() {
                            warn!("Response channel closed");
                            break;
                        }
                    } else {
                        warn!("Could not serialize response");
                        break;
                    }
                }
                continue;
            }
        }
        debug!("Sending ls query to {}", peer_info.name);
        let peer_info_clone = peer_info.clone();

        let recv = shared_state.request(request.clone(), &peer_id).await?;
        let ls_response_stream = process_length_prefix(recv).await?;

        let mut response_tx = response_tx.clone();
        let shared_state = shared_state.clone();
        tokio::spawn(async move {
            pin_mut!(ls_response_stream);
            let mut cached_entries = Vec::new();
            let mut cache_full = false;

            // TODO handle error
            while let Some(Ok(ls_response)) = ls_response_stream.next().await {
                // If it is not an err, add it to the local
                // cache
                if let LsResponse::Success(ref entries) = ls_response {
                    if cached_entries.len() > 65536 {
                        cache_full = true;
                    } else {
                        cached_entries.push(entries.clone());
                    }
                }
                if let Ok(serialized_res) = serialize(&Ok::<(LsResponse, PeerInfo), UiServerError>(
                    (ls_response, peer_info_clone.clone()),
                )) {
                    let serialized_res = create_length_prefixed_message(&serialized_res);
                    if response_tx.send(serialized_res).await.is_err() {
                        warn!("Response channel closed");
                        break;
                    }
                } else {
                    warn!("Could not serialize response");
                    break;
                }
            }
            if !cached_entries.is_empty() && !cache_full {
                let peers = shared_state.peers.lock().await;
                if let Some(peer) = peers.get(&peer_id) {
                    if let Ok(mut cache) = peer.index_cache.lock() {
                        debug!("Writing {} items to index cache", cached_entries.len());
                        cache.put(request, cached_entries);
                    }
                }
            }
        });
    }

    let result_stream = response_rx.map(Ok::<_, UiServerErrorWrapper>);
    Ok((StatusCode::OK, Body::from_stream(result_stream)))
}

/// Query our own share index
/// POST `/shares`
pub async fn post_shares(
    State(shared_state): State<SharedState>,
    Bincode(query): Bincode<IndexQuery>,
) -> Result<(StatusCode, Body), UiServerErrorWrapper> {
    let response_iterator =
        shared_state
            .shares
            .query(query.path, query.searchterm, query.recursive)?;
    stream_response::<LsResponse>(response_iterator).await
}

/// Download a file
/// POST `/download`
/// Responds with a request ID as a utf-8 string
pub async fn post_download(
    State(shared_state): State<SharedState>,
    Bincode(peer_path): Bincode<PeerPath>,
) -> Result<(StatusCode, String), UiServerErrorWrapper> {
    let id = shared_state.download(peer_path).await?;
    // TODO consider replacing this reponse with a DownloadResponse struct with timestamp
    //         response: Ok(UiResponse::Download(DownloadResponse {
    //             download_info: DownloadInfo::Requested(get_timestamp()),
    //             path,
    //             peer_name,
    Ok((StatusCode::OK, id.to_string()))
}

/// Get requested files associated with a given request ID
/// GET `/request`
/// Request ID given as a query string 'id'
pub async fn get_request(
    State(shared_state): State<SharedState>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<(StatusCode, Body), UiServerErrorWrapper> {
    let request_id = params.get("id").ok_or(UiServerError::RequestError(
        "Request id must be given with a parameter named `id`".to_string(),
    ))?;

    let response_iterator = shared_state
        .wishlist
        .requested_files(request_id.parse().map_err(|_| {
            UiServerError::RequestError("`id` parameter must be an integer".to_string())
        })?)?;
    stream_response::<Vec<UiRequestedFile>>(response_iterator).await
}

pub async fn get_requests(
    State(shared_state): State<SharedState>,
) -> Result<(StatusCode, Body), UiServerErrorWrapper> {
    let response_iterator = shared_state.wishlist.requested()?;
    stream_response::<Vec<UiDownloadRequest>>(response_iterator).await
}

pub async fn get_info(
    State(shared_state): State<SharedState>,
) -> Result<(StatusCode, Bincode<Info>), UiServerErrorWrapper> {
    Ok((
        StatusCode::OK,
        Bincode(Info {
            id: shared_state.id,
            name: shared_state.name.clone(),
            announce_address: shared_state.get_ui_announce_address(),
            os_home_dir: shared_state.os_home_dir,
        }),
    ))
}

/// GET `/peers`
/// Return connected peers with canonical IDs and derived display names.
pub async fn get_peers(
    State(shared_state): State<SharedState>,
) -> Result<(StatusCode, Bincode<Vec<PeerInfo>>), UiServerErrorWrapper> {
    let peers = shared_state
        .peers
        .lock()
        .await
        .keys()
        .copied()
        .map(PeerInfo::from_id)
        .collect();
    Ok((StatusCode::OK, Bincode(peers)))
}

/// GET `/known-peers`
/// Returns the list of known peer announce addresses as strings.
pub async fn get_known_peers(
    State(shared_state): State<SharedState>,
) -> Result<(StatusCode, Bincode<Vec<String>>), UiServerErrorWrapper> {
    let peers = shared_state
        .known_peers
        .iter()
        .map(|announce_address| announce_address.to_string())
        .collect::<Vec<_>>();
    Ok((StatusCode::OK, Bincode(peers)))
}

/// PUT /shares
/// Add a directory to share
/// Returns the number of items added if successful
pub async fn put_shares(
    State(mut shared_state): State<SharedState>,
    share_dir: String,
) -> Result<(StatusCode, String), UiServerErrorWrapper> {
    let num_added = shared_state.shares.scan(&share_dir).await?;
    Ok((StatusCode::OK, num_added.to_string()))
}

/// DELETE /shares
/// Stop sharing a directory
pub async fn delete_shares(
    State(mut shared_state): State<SharedState>,
    share_name: String,
) -> Result<StatusCode, UiServerErrorWrapper> {
    shared_state.shares.remove_share_dir(&share_name)?;
    Ok(StatusCode::OK)
}

/// POST read
/// Directly read a remote peer's file or a portion of a file without downloading it or adding it
/// as a request
/// This is currently not used but could be used for file previews in the UI
/// Returns a raw byte stream with 64kb chunks which may be too big for some clients
pub async fn post_read(
    State(shared_state): State<SharedState>,
    Bincode((read_query, peer_id)): Bincode<(ReadQuery, PeerId)>,
) -> Result<(StatusCode, Body), UiServerErrorWrapper> {
    let request = Request::Read(read_query);
    let mut recv = shared_state.request(request, &peer_id).await?;

    // Wait for the first chunk so early resets can still set the HTTP status.
    let first = match recv.read_chunk(DOWNLOAD_BLOCK_SIZE, true).await {
        Ok(Some(chunk)) => chunk.bytes,
        Ok(None) => return Ok((StatusCode::OK, Body::empty())),
        Err(quinn::ReadError::Reset(code)) => {
            let status = match code {
                read_reset::FILE_NOT_FOUND => StatusCode::NOT_FOUND,
                read_reset::INVALID_RANGE => StatusCode::RANGE_NOT_SATISFIABLE,
                read_reset::FILE_CHANGED => StatusCode::CONFLICT,
                _ => StatusCode::BAD_GATEWAY,
            };
            return Ok((status, Body::from(read_reset::reason(code))));
        }
        Err(_) => return Ok((StatusCode::BAD_GATEWAY, Body::from("Peer read failed"))),
    };
    // Once headers are sent, surface a reset as a failed HTTP body.
    let stream = async_stream::stream! {
        yield Ok(first);
        loop {
            match recv.read_chunk(DOWNLOAD_BLOCK_SIZE, true).await {
                Ok(Some(chunk)) => yield Ok(chunk.bytes),
                Ok(None) => break,
                Err(err) => {
                    yield Err(err);
                    break;
                }
            }
        }
    };
    Ok((StatusCode::OK, Body::from_stream(stream)))
}

/// Gracefully shut down process
pub async fn post_close(
    State(shared_state): State<SharedState>,
) -> Result<StatusCode, UiServerErrorWrapper> {
    shared_state.shut_down().await;
    Ok(StatusCode::OK)
}

/// This is used for http responses for the files and shares routes
fn create_length_prefixed_message(message: &[u8]) -> BytesMut {
    let mut buf = BytesMut::with_capacity(4 + message.len());
    buf.put_u32(message.len() as u32); // 4-byte big-endian length prefix
    buf.put_slice(message);
    buf
}

/// Given an iterator of some type, make a streamed HTTP response with length pre-fixed serialized
/// chunks
async fn stream_response<T>(
    input_iterator: Box<dyn Iterator<Item = T> + Send>,
) -> Result<(StatusCode, Body), UiServerErrorWrapper>
where
    T: Serialize + Send + 'static,
{
    let (mut response_tx, response_rx) = mpsc::channel(256);
    tokio::spawn(async move {
        for res in input_iterator {
            match serialize(&Ok::<T, UiServerError>(res)) {
                Ok(serialized_res) => {
                    let serialized_res = create_length_prefixed_message(&serialized_res);
                    if response_tx.send(serialized_res).await.is_err() {
                        warn!("Response channel closed - probably the UI client disconnected");
                        break;
                    };
                }
                Err(err) => {
                    error!("Could not serialize response: {err}");
                    continue;
                }
            }
        }
    });

    let result_stream = response_rx.map(Ok::<_, UiServerErrorWrapper>);
    Ok((StatusCode::OK, Body::from_stream(result_stream)))
}
