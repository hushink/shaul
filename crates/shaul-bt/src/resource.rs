//! BitTorrent resource metadata and protocol identifiers.

use serde::{Deserialize, Serialize};
use shaul_core::{Error, Resource, ResourceKind, Result};

/// Protocol identifier stored in [`ResourceKind::Custom`] for BitTorrent
/// resources.
pub const BT_PROTOCOL: &str = "bittorrent";

/// Metadata key holding the original magnet link.
pub const META_MAGNET: &str = "bt.magnet";
/// Metadata key holding the absolute path of a `.torrent` file.
pub const META_TORRENT_PATH: &str = "bt.torrent_path";

/// Where the metadata for a BitTorrent resource comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BitTorrentSource {
    /// A magnet link, or a bare v1 info hash.
    Magnet,
    /// A local `.torrent` file.
    TorrentFile,
}

/// Decodes the torrent source from a BitTorrent resource's metadata.
pub(crate) fn source_from_resource(resource: &Resource) -> Result<BitTorrentSource> {
    if !matches!(
        &resource.kind,
        ResourceKind::Custom { protocol } if protocol == BT_PROTOCOL
    ) {
        return Err(Error::NoBackend(
            "BtBackend received a non-BitTorrent resource".to_string(),
        ));
    }
    if resource.metadata.contains_key(META_MAGNET) {
        Ok(BitTorrentSource::Magnet)
    } else if resource.metadata.contains_key(META_TORRENT_PATH) {
        Ok(BitTorrentSource::TorrentFile)
    } else {
        Err(Error::InvalidLink(
            "BitTorrent resource has neither a magnet link nor a torrent path".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn resource(metadata: BTreeMap<String, String>) -> Resource {
        Resource {
            kind: ResourceKind::Custom {
                protocol: BT_PROTOCOL.to_string(),
            },
            name: "torrent".to_string(),
            files: Vec::new(),
            request: Default::default(),
            checksum: None,
            revision: None,
            metadata,
        }
    }

    #[test]
    fn distinguishes_magnet_from_torrent_file() {
        let magnet = resource(BTreeMap::from([(
            META_MAGNET.to_string(),
            "magnet:?xt=urn:btih:abc".to_string(),
        )]));
        assert_eq!(
            source_from_resource(&magnet).unwrap(),
            BitTorrentSource::Magnet
        );

        let torrent = resource(BTreeMap::from([(
            META_TORRENT_PATH.to_string(),
            "/tmp/a.torrent".to_string(),
        )]));
        assert_eq!(
            source_from_resource(&torrent).unwrap(),
            BitTorrentSource::TorrentFile
        );
    }

    #[test]
    fn rejects_missing_metadata_and_other_protocols() {
        assert!(source_from_resource(&resource(BTreeMap::new())).is_err());

        let mut other = resource(BTreeMap::new());
        other.kind = ResourceKind::Custom {
            protocol: "other".to_string(),
        };
        assert!(source_from_resource(&other).is_err());
    }
}
