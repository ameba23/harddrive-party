//! Peer discovery
use self::{
    hole_punch::{birthday_hard_side, birthday_symmetric_side, PunchingUdpSocket},
    mdns::MdnsServer,
    stun::stun_test,
};
use crate::{
    connections::known_peers::KnownPeers, errors::UiServerErrorWrapper, peer::Peer,
    wire_messages::AnnounceAddress,
};
use harddrive_party_shared::{
    ui_messages::{PeerInfo, UiServerError},
    wire_messages::PeerConnectionDetails,
    PeerId,
};
use hole_punch::HolePuncher;
use local_ip_address::{local_ip, local_ipv6};
use log::{debug, error, info, warn};
use quinn::AsyncUdpSocket;
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::{Arc, RwLock},
};
use tokio::{
    net::UdpSocket,
    sync::{
        mpsc::{channel, Receiver, Sender},
        oneshot, Mutex,
    },
};

pub mod hole_punch;
pub mod mdns;
pub mod stun;

/// Details of a peer found through one of the discovery methods
#[derive(Debug)]
pub struct DiscoveredPeer {
    pub socket_address: SocketAddr,
    pub socket_option: Option<UdpSocket>,
    pub discovery_method: DiscoveryMethod,
    pub announce_address: AnnounceAddress,
}

/// The way by which a peer was discovered
#[derive(Debug, Clone, PartialEq)]
pub enum DiscoveryMethod {
    /// User provided the announce address
    Direct,
    /// Another peer provided the announce address
    Gossip,
    /// Discovered over local network
    Mdns,
}

/// Handles the different peer discovery methods
pub struct PeerDiscovery {
    pub peers_rx: Receiver<DiscoveredPeer>,
    /// Our own connection details
    pub announce_address: AnnounceAddress,
    pending_peer_connections: Arc<RwLock<HashMap<SocketAddr, (DiscoveryMethod, AnnounceAddress)>>>,
    /// Channel used to announce peers
    pub peer_announce_tx: Sender<PeerConnect>,
    peers: Arc<Mutex<HashMap<PeerId, Peer>>>,
    pub known_peers: KnownPeers,
}

impl PeerDiscovery {
    pub async fn new(
        // Whether to use mDNS
        use_mdns: bool,
        public_key: PeerId,
        peers: Arc<Mutex<HashMap<PeerId, Peer>>>,
        local_addr: Option<SocketAddr>,
        last_used_port: Option<u16>,
        known_peers_db: sled::Tree,
        stun_servers: Option<Vec<String>>,
    ) -> anyhow::Result<(Option<PunchingUdpSocket>, Option<PunchingUdpSocket>, Self)> {
        // Channel for reporting discovered peers
        let (peers_tx, peers_rx) = channel(1024);

        // Channel for announcing peers to be handled
        let (peer_announce_tx, mut peer_announce_rx) = channel(1024);

        let configured_local_addr = local_addr.is_some();
        let mut local_addr = if let Some(local_addr) = local_addr {
            local_addr
        } else {
            SocketAddr::new(local_ip()?, 0)
        };
        anyhow::ensure!(
            local_addr.is_ipv4(),
            "the primary QUIC UDP address must be IPv4; IPv6 is configured automatically"
        );

        // Get IPV6 if available
        let ipv6_addr = local_ipv6().ok().and_then(|ip| match ip {
            IpAddr::V6(v6) if is_advertisable_ipv6(&v6) => Some(v6),
            IpAddr::V6(v6) => {
                debug!("Skipping non-advertisable local IPv6 address {v6}");
                None
            }
            IpAddr::V4(_) => None,
        });
        let (ipv6_socket, ipv6_hole_puncher) = match ipv6_addr {
            Some(addr) => {
                let raw_v6_socket = UdpSocket::bind(SocketAddr::new(IpAddr::V6(addr), 0)).await?;
                // Run STUN over the v6 socket purely for the side effect: the
                // outbound packet opens a firewall pinhole on carriers with
                // Endpoint Independent Filtering, which lets peers dial us
                // cold. The classification result itself is uninteresting for
                // v6 (v6 doesn't NAT) — we log it and move on. STUN failure is
                // non-fatal because the socket has typically still emitted at
                // least one packet before giving up.
                match stun_test(&raw_v6_socket, stun_servers.clone()).await {
                    Ok(details) => {
                        info!("IPv6 STUN test succeeded: {details:?}");
                    }
                    Err(err) => {
                        warn!("IPv6 STUN test failed (continuing anyway): {err}");
                    }
                }
                let (socket, hole_puncher) = PunchingUdpSocket::bind(raw_v6_socket).await?;
                (Some(socket), Some(hole_puncher))
            }
            None => (None, None),
        };

        // If port is unspecified, used the same port as last time
        if let Some(given_port) = last_used_port {
            if local_addr.port() == 0 {
                local_addr.set_port(given_port);
            }
        }

        // If we get an error with a given port try again with the port set to 0
        let raw_socket = match UdpSocket::bind(local_addr).await {
            Ok(socket) => socket,
            Err(err) if configured_local_addr => {
                return Err(anyhow::anyhow!(
                    "failed to bind configured QUIC UDP address {local_addr}: {err}"
                ));
            }
            Err(_) => {
                warn!("Failed to bind to {local_addr} - trying another port");
                UdpSocket::bind(SocketAddr::new(local_addr.ip(), 0)).await?
            }
        };

        // Get our public address and NAT type from a STUN server.
        // TODO make this offline-first by if we have an error and mDNS is enabled, ignore the
        // error
        let local_connection_details = stun_test(&raw_socket, stun_servers).await?;
        info!(
            "Peer discovery ready: local_bind={} announce_details={:?}",
            raw_socket.local_addr()?,
            local_connection_details
        );

        let (socket, hole_puncher) = PunchingUdpSocket::bind(raw_socket).await?;

        // Only use the hole_puncher if we are not behind symmetric NAT
        let hole_puncher = match local_connection_details {
            PeerConnectionDetails::Symmetric(_) => None,
            _ => Some(hole_puncher.clone()),
        };

        let addr = socket.local_addr()?;

        // Id is used as an identifier for MDNS services
        let id = hex::encode(public_key.as_bytes());
        let known_peers = KnownPeers::new(known_peers_db);

        let socket_option = match local_connection_details {
            // TODO probably need to give the ip address here
            PeerConnectionDetails::Symmetric(_) => None,
            _ => Some(socket),
        };

        let ipv6_connection_details = match ipv6_socket {
            Some(ref s) => Some(PeerConnectionDetails::Asymmetric(s.local_addr()?)),
            None => None,
        };

        let announce_address = AnnounceAddress::new(
            public_key,
            local_connection_details,
            ipv6_connection_details,
        );

        // Only use MDNS if we are on a local network
        let _mdns_server = if use_mdns && is_private(local_addr.ip()) {
            Some(
                MdnsServer::new(
                    &id,
                    addr,
                    peers_tx.clone(),
                    announce_address.clone(),
                    known_peers.clone(),
                )
                .await?,
            )
        } else {
            None
        };

        let peer_discovery = Self {
            peers_rx,
            announce_address,
            pending_peer_connections: Default::default(),
            peer_announce_tx,
            peers,
            known_peers: known_peers.clone(),
        };

        let pending_peer_connections = peer_discovery.pending_peer_connections.clone();
        let own_announce_address = peer_discovery.announce_address.clone();
        let peers = peer_discovery.peers.clone();

        // In a separate task, loop over peer announcements
        tokio::spawn(async move {
            while let Some(peer_connect) = peer_announce_rx.recv().await {
                let discovery_method = peer_connect.discovery_method.clone();
                info!(
                    "Handling {:?} peer announcement for {:?}",
                    discovery_method, peer_connect.announce_address
                );

                let result = handle_peer_announcement(
                    hole_puncher.clone(),
                    ipv6_hole_puncher.clone(),
                    own_announce_address.clone(),
                    peers_tx.clone(),
                    pending_peer_connections.clone(),
                    peers.clone(),
                    peer_connect.announce_address.clone(),
                    discovery_method.clone(),
                    known_peers.clone(),
                )
                .await;

                if let Some(response_tx) = peer_connect.response_tx {
                    let _ = response_tx.send(result);
                } else if let Err(err) = result {
                    warn!("Failed to handle gossiped peer announcement {err}");
                } else {
                    info!(
                        "Finished handling {:?} peer announcement for {}",
                        discovery_method,
                        PeerInfo::from_id(peer_connect.announce_address.public_key).name
                    );
                }
            }
        });

        Ok((socket_option, ipv6_socket, peer_discovery))
    }

    pub fn get_pending_peer(
        &self,
        socket_address: &SocketAddr,
    ) -> Option<(DiscoveryMethod, AnnounceAddress)> {
        if let Ok(mut connections) = self.pending_peer_connections.write() {
            connections.remove(socket_address)
        } else {
            // TODO can clear poison
            error!("Poisoned RwLock pending_peer_connections");
            None
        }
    }

    /// Decide whether to use client verification based on our NAT type
    ///
    /// If we are not behind NAT we allow connections without needing to
    /// know their announce address (containing public key) up front
    pub fn use_client_verification_on_ipv4(&self) -> bool {
        !self.announce_address.has_ipv4_without_nat()
    }
}

// Check if an IP appears to be private
fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip_v4_addr) => ip_v4_addr.is_private(),
        IpAddr::V6(ip_v6_addr) => {
            ip_v6_addr.is_unique_local() || ip_v6_addr.is_unicast_link_local()
        }
    }
}

/// An IPv6 address is worth advertising to peers iff it can plausibly be reached
/// off-link
fn is_advertisable_ipv6(ip: &Ipv6Addr) -> bool {
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() && !ip.is_unicast_link_local()
}

/// This is called when a peer is announced, either directly by the user or through a gossiped peer
/// announcement from another connected peer.
#[allow(clippy::too_many_arguments)]
pub async fn handle_peer_announcement(
    hole_puncher: Option<HolePuncher>,
    ipv6_hole_puncher: Option<HolePuncher>,
    our_announce_address: AnnounceAddress,
    peers_tx: Sender<DiscoveredPeer>,
    pending_peer_connections: Arc<RwLock<HashMap<SocketAddr, (DiscoveryMethod, AnnounceAddress)>>>,
    peers: Arc<Mutex<HashMap<PeerId, Peer>>>,
    their_announce_address: AnnounceAddress,
    discovery_method: DiscoveryMethod,
    known_peers: KnownPeers,
) -> Result<(), UiServerErrorWrapper> {
    info!(
        "Peer announcement received via {:?}: local={:?} remote={:?}",
        discovery_method, our_announce_address, their_announce_address,
    );
    // Check it is not ourself
    if our_announce_address.public_key == their_announce_address.public_key {
        return Err(UiServerError::PeerDiscovery("Cannot connect to ourself".to_string()).into());
    }

    // Persist as a known peer
    known_peers.add_peer(&their_announce_address)?;

    // Check that we are not already connected to this peer
    if peers
        .lock()
        .await
        .contains_key(&their_announce_address.public_key)
    {
        return Err(
            UiServerError::PeerDiscovery("Already connected to this peer".to_string()).into(),
        );
    }

    // TODO check that it is not already a pending peer connection
    debug!("Remote peer {their_announce_address:?}");
    match handle_peer(
        hole_puncher,
        ipv6_hole_puncher,
        &our_announce_address,
        their_announce_address.clone(),
        discovery_method.clone(),
    )
    .await?
    {
        (Some(discovered_peer), _) => {
            // We connect to them
            info!(
                "Peer announcement resolved to outgoing connection: peer={} addr={} via {:?}",
                PeerInfo::from_id(discovered_peer.announce_address.public_key).name,
                discovered_peer.socket_address,
                discovered_peer.discovery_method
            );
            if peers_tx.send(discovered_peer).await.is_err() {
                error!("Cannot write to channel");
            }
            Ok(())
        }
        (None, socket_address) => {
            info!(
                "Peer announcement resolved to waiting for incoming connection: peer={} expected_remote_addr={}",
                PeerInfo::from_id(their_announce_address.public_key).name, socket_address
            );
            // TODO should we clear poison here?
            // They connect to us
            pending_peer_connections
                .write()?
                .insert(socket_address, (discovery_method, their_announce_address));
            Ok(())
        }
    }
}

/// Handle a peer we have discovered - depending on NAT type.
///
/// Prefers IPv6 when both peers advertise a v6 candidate; on error, falls back
/// to IPv4 if both sides have a v4 candidate.
pub async fn handle_peer(
    hole_puncher: Option<HolePuncher>,
    ipv6_hole_puncher: Option<HolePuncher>,
    local_announce_address: &AnnounceAddress,
    remote_announce_address: AnnounceAddress,
    discovery_method: DiscoveryMethod,
) -> Result<(Option<DiscoveredPeer>, SocketAddr), UiServerErrorWrapper> {
    let local_v6 = local_announce_address.get_ipv6_candidate();
    let local_v4 = local_announce_address.get_ipv4_candidate();
    // Clone the remote candidates up front so we can consume
    // `remote_announce_address` when we hand it to `handle_connection_candidate`.
    let remote_v6 = remote_announce_address.get_ipv6_candidate().cloned();
    let remote_v4 = remote_announce_address.get_ipv4_candidate().cloned();

    let can_use_v4 = local_v4.is_some() && remote_v4.is_some();

    if let (Some(l6), Some(r6)) = (local_v6, remote_v6.as_ref()) {
        match handle_connection_candidate(
            ipv6_hole_puncher,
            l6,
            r6,
            remote_announce_address.clone(),
            discovery_method.clone(),
        )
        .await
        {
            Ok(result) => return Ok(result),
            Err(err) if can_use_v4 => {
                warn!(
                    "IPv6 connection attempt for {} failed, falling back to IPv4: {err}",
                    PeerInfo::from_id(remote_announce_address.public_key).name
                );
            }
            Err(err) => return Err(err),
        }
    }

    if let (Some(l4), Some(r4)) = (local_v4, remote_v4.as_ref()) {
        return handle_connection_candidate(
            hole_puncher,
            l4,
            r4,
            remote_announce_address,
            discovery_method,
        )
        .await;
    }

    Err(UiServerErrorWrapper(UiServerError::PeerDiscovery(format!(
        "No matching IP protocol between local={local_announce_address:?} remote={remote_announce_address:?}"
    ))))
}

/// Handle a peer we have discovered - depending on NAT type
pub async fn handle_connection_candidate(
    hole_puncher: Option<HolePuncher>,
    local: &PeerConnectionDetails,
    remote: &PeerConnectionDetails,
    announce_address: AnnounceAddress,
    discovery_method: DiscoveryMethod,
) -> Result<(Option<DiscoveredPeer>, SocketAddr), UiServerErrorWrapper> {
    match remote {
        PeerConnectionDetails::Symmetric(remote_ip) => match local {
            PeerConnectionDetails::Symmetric(_) => {
                let peer_name = PeerInfo::from_id(announce_address.public_key).name;
                info!(
                    "Starting birthday-paradox symmetric side: peer={} remote_ip={}",
                    peer_name, remote_ip
                );
                let (socket, socket_address) = birthday_symmetric_side(*remote_ip).await?;
                info!(
                    "Birthday-paradox symmetric side obtained socket for peer={} remote_addr={}",
                    peer_name, socket_address
                );
                Ok((
                    Some(DiscoveredPeer {
                        discovery_method,
                        announce_address,
                        socket_address,
                        socket_option: Some(socket),
                    }),
                    socket_address,
                ))
            }
            PeerConnectionDetails::Asymmetric(_) => match hole_puncher {
                Some(mut puncher) => {
                    info!(
                        "Starting asymmetric->symmetric hole punch: remote_peer={} remote_ip={}",
                        PeerInfo::from_id(announce_address.public_key).name,
                        remote_ip
                    );
                    let socket_address = puncher.hole_punch_peer_without_port(*remote_ip).await?;
                    info!(
                        "Asymmetric->symmetric hole punch found remote sender for {} at {}",
                        PeerInfo::from_id(announce_address.public_key).name,
                        socket_address
                    );
                    // Wait for them to connect to us
                    Ok((None, socket_address))
                }
                None => Err(UiServerError::PeerDiscovery(
                    "We have asymmetric NAT but no local socket".to_string(),
                )
                .into()),
            },
            PeerConnectionDetails::NoNat(socket_address) => {
                // They are symmetric (hard), we have no nat
                // Wait for them to connect
                Ok((None, *socket_address))
            }
        },
        PeerConnectionDetails::Asymmetric(socket_address) => {
            match local {
                PeerConnectionDetails::Asymmetric(our_socket_address) => {
                    match hole_puncher {
                        Some(mut puncher) => {
                            if our_socket_address.ip() != socket_address.ip() {
                                info!(
                                    "Starting asymmetric->asymmetric hole punch: peer={} local_public_addr={} remote_public_addr={}",
                                    PeerInfo::from_id(announce_address.public_key).name, our_socket_address, socket_address
                                );
                                puncher.hole_punch_peer(*socket_address).await?;
                                info!(
                                    "Asymmetric->asymmetric hole punch completed for peer={} remote_public_addr={}",
                                    PeerInfo::from_id(announce_address.public_key).name, socket_address
                                );
                            } else {
                                info!(
                                    "Skipping hole punch for peer={} because both peers share public IP {}",
                                    PeerInfo::from_id(announce_address.public_key).name,
                                    our_socket_address.ip()
                                );
                            }
                            // Decide whether to connect or let them connect, by lexicographically
                            // comparing socket addresses
                            Ok(if our_socket_address > socket_address {
                                (
                                    Some(DiscoveredPeer {
                                        discovery_method,
                                        announce_address,
                                        socket_address: *socket_address,
                                        socket_option: None,
                                    }),
                                    *socket_address,
                                )
                            } else {
                                (None, *socket_address)
                            })
                        }
                        None => Err(UiServerError::PeerDiscovery(
                            "We have asymmetric nat but no local socket".to_string(),
                        )
                        .into()),
                    }
                }
                PeerConnectionDetails::Symmetric(_) => {
                    info!(
                        "Starting birthday-paradox hard side: peer={} target_addr={}",
                        PeerInfo::from_id(announce_address.public_key).name,
                        socket_address
                    );
                    let (socket, socket_address) = birthday_hard_side(*socket_address).await?;
                    info!(
                        "Birthday-paradox hard side obtained socket for peer={} target_addr={}",
                        PeerInfo::from_id(announce_address.public_key).name,
                        socket_address
                    );
                    Ok((
                        Some(DiscoveredPeer {
                            discovery_method,
                            announce_address,
                            socket_address,
                            socket_option: Some(socket),
                        }),
                        socket_address,
                    ))
                }
                PeerConnectionDetails::NoNat(socket_address) => {
                    // They are Asymmetric (easy), we have no nat
                    // just wait for them to connect
                    Ok((None, *socket_address))
                }
            }
        }
        PeerConnectionDetails::NoNat(socket_address) => {
            // They have no nat - should be able to connect to them normally
            match local {
                PeerConnectionDetails::NoNat(our_socket_address) => {
                    // Manual/direct connects are one-sided, so the local peer must dial.
                    // Automatic discovery can be observed by both peers, so it still uses a
                    // deterministic tie-break to avoid duplicate connections.
                    let should_connect = discovery_method == DiscoveryMethod::Direct
                        || our_socket_address > socket_address;
                    Ok(if should_connect {
                        (
                            Some(DiscoveredPeer {
                                discovery_method,
                                announce_address,
                                socket_address: *socket_address,
                                socket_option: None,
                            }),
                            *socket_address,
                        )
                    } else {
                        (None, *socket_address)
                    })
                }
                PeerConnectionDetails::Symmetric(_) => {
                    let socket = UdpSocket::bind("0.0.0.0:0")
                        .await
                        .map_err(|e| UiServerError::PeerDiscovery(e.to_string()))?;
                    Ok((
                        Some(DiscoveredPeer {
                            discovery_method,
                            announce_address,
                            socket_address: *socket_address,
                            socket_option: Some(socket),
                        }),
                        *socket_address,
                    ))
                }
                _ => Ok((
                    Some(DiscoveredPeer {
                        discovery_method,
                        announce_address,
                        socket_address: *socket_address,
                        socket_option: None,
                    }),
                    *socket_address,
                )),
            }
        }
    }
}

pub struct PeerConnect {
    pub discovery_method: DiscoveryMethod,
    pub announce_address: AnnounceAddress,
    pub response_tx: Option<oneshot::Sender<Result<(), UiServerErrorWrapper>>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn direct_no_nat_connects_even_when_tie_break_would_wait() {
        let local = AnnounceAddress::new(
            PeerId::new([1; 32]),
            PeerConnectionDetails::NoNat("127.0.0.1:1000".parse().unwrap()),
            None,
        );
        let remote_addr = "127.0.0.1:2000".parse().unwrap();
        let remote = AnnounceAddress::new(
            PeerId::new([2; 32]),
            PeerConnectionDetails::NoNat(remote_addr),
            None,
        );

        let (direct_peer, _) =
            handle_peer(None, None, &local, remote.clone(), DiscoveryMethod::Direct)
                .await
                .unwrap();
        assert!(direct_peer.is_some());

        let (mdns_peer, _) = handle_peer(None, None, &local, remote, DiscoveryMethod::Mdns)
            .await
            .unwrap();
        assert!(mdns_peer.is_none());
    }

    #[tokio::test]
    async fn reflected_self_announcement_is_rejected_before_persistence() {
        let storage = TempDir::new().unwrap();
        let db = sled::open(storage.path()).unwrap();
        let known_peers = KnownPeers::new(db.open_tree(b"known").unwrap());
        let public_key = PeerId::new([7; 32]);
        let ours = AnnounceAddress::new(
            public_key,
            PeerConnectionDetails::NoNat("127.0.0.1:1000".parse().unwrap()),
            None,
        );
        let reflected_old_address = AnnounceAddress::new(
            public_key,
            PeerConnectionDetails::NoNat("127.0.0.1:2000".parse().unwrap()),
            None,
        );
        let (peers_tx, _peers_rx) = channel(1);

        let error = handle_peer_announcement(
            None,
            None,
            ours,
            peers_tx,
            Default::default(),
            Default::default(),
            reflected_old_address,
            DiscoveryMethod::Gossip,
            known_peers.clone(),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("Cannot connect to ourself"));
        assert!(!known_peers.has(&public_key));
    }

    #[test]
    fn ipv6_local_addresses_are_private_for_mdns() {
        assert!(is_private("fd00::1".parse().unwrap()));
        assert!(is_private("fe80::1".parse().unwrap()));
        assert!(!is_private("2001:4860:4860::8888".parse().unwrap()));
    }
}
