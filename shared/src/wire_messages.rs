//! Wire messages for communicating with other Peers
pub use crate::announce_address::{AnnounceAddress, PeerConnectionDetails};
use crate::{codec, PeerId};
#[cfg(feature = "native")]
use aws_lc_rs::signature::{UnparsedPublicKey, ML_DSA_65, ML_DSA_65_SIGNING};
use serde::{Deserialize, Serialize};
use thiserror::Error;

// TODO read error

/// A request to a remote peer
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone, Hash, Eq)]
pub enum Request {
    /// A request to read the remote peer's shared file index
    Ls(IndexQuery),
    /// A request to download a remote peer's file (or a portion of the file)
    Read(ReadQuery),
    /// Contact details of another peer
    AnnouncePeer(AnnouncePeer),
}

/// A request to read the remote peer's shared file index
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone, Eq, Hash, Default)]
pub struct IndexQuery {
    /// Base directory to query - defaults to all shared directories
    pub path: Option<String>,
    /// Filter term to search with
    pub searchterm: Option<String>,
    /// Whether to expand directories
    pub recursive: bool,
}

/// A request to download a remote peers file (or a portion of the file)
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone, Eq, Hash)]
pub struct ReadQuery {
    /// Path of the requested file
    pub path: String,
    /// Offset to start reading
    pub start: Option<u64>,
    /// Offset to finish reading
    pub end: Option<u64>,
}

/// A response to a `Request::Ls(IndexQuery)`
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone)]
pub enum LsResponse {
    /// The found files or directories if the query was successful
    Success(Vec<Entry>),
    Err(LsResponseError),
}

/// A file or directory entry in a share query response
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone, Hash, Eq)]
pub struct Entry {
    /// Path and filename
    pub name: String,
    /// Size in bytes
    pub size: u64,
    /// Whether this is a directory or a file
    pub is_dir: bool,
}

/// Error from making a share index query
#[derive(Error, Serialize, Deserialize, PartialEq, Debug, Clone)]
pub enum LsResponseError {
    #[error("Database error")]
    DbError,
    #[error("Path not found")]
    PathNotFound,
    #[error("Internal error: {0}")]
    InternalServer(String),
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug, Clone, Hash)]
pub struct AnnouncePeer {
    pub announce_address: AnnounceAddress,
    pub public_key: Vec<u8>,
    pub signature: Vec<u8>,
}

pub const ANNOUNCE_PEER_DOMAIN: &[u8] = b"harddrive-party-v2:announce-peer\0";

impl AnnouncePeer {
    pub fn signing_bytes(
        announce_address: &AnnounceAddress,
    ) -> Result<Vec<u8>, crate::codec::EncodeError> {
        let encoded = codec::serialize(announce_address)?;
        let mut message = Vec::with_capacity(ANNOUNCE_PEER_DOMAIN.len() + encoded.len());
        message.extend_from_slice(ANNOUNCE_PEER_DOMAIN);
        message.extend_from_slice(&encoded);
        Ok(message)
    }

    #[cfg(feature = "native")]
    pub fn verify(&self) -> bool {
        if self.public_key.len() != ML_DSA_65_SIGNING.public_key_len()
            || self.signature.len() != ML_DSA_65_SIGNING.signature_len()
            || PeerId::from_public_key(&self.public_key) != self.peer_id()
        {
            return false;
        }
        let key = UnparsedPublicKey::new(&ML_DSA_65, &self.public_key);
        let Ok(message) = Self::signing_bytes(&self.announce_address) else {
            return false;
        };
        key.verify(&message, &self.signature).is_ok()
    }

    pub fn peer_id(&self) -> PeerId {
        self.announce_address.peer_id
    }
}

#[cfg(all(test, feature = "native"))]
mod announce_tests {
    use super::*;
    use aws_lc_rs::signature::{KeyPair, PqdsaKeyPair};

    fn signed(address: AnnounceAddress, key: &PqdsaKeyPair) -> AnnouncePeer {
        let mut signature = vec![0; ML_DSA_65_SIGNING.signature_len()];
        key.sign(
            &AnnouncePeer::signing_bytes(&address).unwrap(),
            &mut signature,
        )
        .unwrap();
        AnnouncePeer {
            announce_address: address,
            public_key: key.public_key().as_ref().to_vec(),
            signature,
        }
    }

    #[test]
    fn verifies_and_rejects_tampering_wrong_key_and_missing_domain() {
        let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
        let other_key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
        let address = AnnounceAddress::new(
            PeerId::from_public_key(key.public_key().as_ref()),
            PeerConnectionDetails::NoNat("127.0.0.1:4000".parse().unwrap()),
            Some(PeerConnectionDetails::NoNat("[::1]:4000".parse().unwrap())),
        );
        let announcement = signed(address.clone(), &key);
        assert!(announcement.verify());

        let mut changed_address = announcement.clone();
        changed_address.announce_address = AnnounceAddress::new(
            address.peer_id,
            PeerConnectionDetails::NoNat("127.0.0.1:4000".parse().unwrap()),
            Some(PeerConnectionDetails::NoNat("[::1]:4001".parse().unwrap())),
        );
        assert!(!changed_address.verify());

        let mut changed_signature = announcement.clone();
        changed_signature.signature[0] ^= 1;
        assert!(!changed_signature.verify());

        let wrong_key_address = AnnounceAddress::from_candidates(
            PeerId::from_public_key(other_key.public_key().as_ref()),
            address.connection_candidates().to_vec(),
        );
        // A valid signature cannot claim another key's peer ID.
        assert!(!signed(wrong_key_address, &key).verify());

        let mut no_domain = announcement;
        key.sign(
            &codec::serialize(&address).unwrap(),
            &mut no_domain.signature,
        )
        .unwrap();
        assert!(!no_domain.verify());
    }

    #[test]
    fn truncated_signature_cannot_deserialize() {
        let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).unwrap();
        let address = AnnounceAddress::new(
            PeerId::from_public_key(key.public_key().as_ref()),
            PeerConnectionDetails::Symmetric("127.0.0.1".parse().unwrap()),
            None,
        );
        let mut encoded = codec::serialize(&signed(address, &key)).unwrap();
        encoded.pop();
        assert!(codec::deserialize::<AnnouncePeer>(&encoded).is_err());
    }
}
