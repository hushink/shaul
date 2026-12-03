//! Opt-in live test for large files: downloads one ED2K part from a peer and
//! verifies it against the part hash the peer reports.
//!
//! The full-file acceptance test is impractical for multi-gigabyte files, so
//! this test validates the same data path one 9,728,000-byte part at a time.
//! It is ignored by default so hermetic test runs never touch the network.
//!
//! ```text
//! $env:SHAUL_ED2K_TEST_PEER = 'peer.example:4662'
//! $env:SHAUL_ED2K_TEST_HASH = '0123456789ABCDEF0123456789ABCDEF'
//! $env:SHAUL_ED2K_TEST_SIZE = '123456789'
//! cargo test -p shaul-ed2k --test live_part -- --ignored --nocapture
//! ```

use std::net::SocketAddr;
use std::time::Duration;

use shaul_ed2k::hash::{BLOCK_SIZE, PART_SIZE, md4_bytes};
use shaul_ed2k::peer::{PeerSession, PeerSessionConfig};

#[tokio::test]
#[ignore = "requires SHAUL_ED2K_TEST_PEER, SHAUL_ED2K_TEST_HASH, SHAUL_ED2K_TEST_SIZE and network access"]
async fn downloads_and_verifies_the_first_live_part() {
    let address: SocketAddr = std::env::var("SHAUL_ED2K_TEST_PEER")
        .expect("set SHAUL_ED2K_TEST_PEER to a reachable ED2K peer")
        .parse()
        .expect("SHAUL_ED2K_TEST_PEER must be a host:port");
    let hash_text = std::env::var("SHAUL_ED2K_TEST_HASH")
        .expect("set SHAUL_ED2K_TEST_HASH to the file's 32-character ED2K hash");
    let mut hash = [0_u8; 16];
    hex::decode_to_slice(hash_text, &mut hash).expect("SHAUL_ED2K_TEST_HASH must be 32 hex digits");
    let size: u64 = std::env::var("SHAUL_ED2K_TEST_SIZE")
        .expect("set SHAUL_ED2K_TEST_SIZE to the file size in bytes")
        .parse()
        .expect("SHAUL_ED2K_TEST_SIZE must be a number");

    let config = PeerSessionConfig {
        user_hash: shaul_ed2k::server::random_user_hash(),
        client_id: 0,
        tcp_port: 0,
        client_name: "shaul-live-part".to_string(),
        connect_timeout: Duration::from_secs(15),
        io_timeout: Duration::from_secs(60),
        queue_timeout: Duration::from_secs(300),
    };
    let mut session = PeerSession::connect(address, config).await.unwrap();
    session.handshake().await.unwrap();
    session.wait_for_upload_slot(hash).await.unwrap();
    let hashes = session.fetch_hashset(hash).await.unwrap();
    assert!(
        !hashes.is_empty(),
        "peer {address} reports no completed parts"
    );

    let part_end = PART_SIZE.min(size);
    let mut part = Vec::with_capacity(part_end as usize);
    let mut start = 0_u64;
    while start < part_end {
        let end = (start + BLOCK_SIZE).min(part_end);
        let data = session.download_range(hash, start, end).await.unwrap();
        assert_eq!(data.len() as u64, end - start);
        part.extend_from_slice(&data);
        start = end;
    }

    let actual = md4_bytes(&part);
    assert_eq!(
        actual.as_bytes(),
        &hashes[0],
        "first part MD4 does not match the peer's hash set"
    );
    println!(
        "verified first part of {size} bytes from {address}: {}",
        actual.to_hex()
    );
}
