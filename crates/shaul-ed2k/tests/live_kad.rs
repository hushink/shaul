//! Opt-in live test for Kad DHT source lookups.
//!
//! ```text
//! $env:SHAUL_ED2K_TEST_KAD_NODES = 'nodes.dat'
//! $env:SHAUL_ED2K_TEST_HASH = '0123456789ABCDEF0123456789ABCDEF'
//! $env:SHAUL_ED2K_TEST_SIZE = '123456789'
//! cargo test -p shaul-ed2k --test live_kad -- --ignored --nocapture
//! ```
//!
//! The test loads a local eMule `nodes.dat` (versions 1, 2 or 3), bootstraps
//! into the live DHT and requires at least one source.
//! `SHAUL_ED2K_TEST_KAD_TIMEOUT_SECS` overrides the per-request timeout
//! (default 10 seconds) and `SHAUL_ED2K_TEST_KAD_BOOTSTRAP` supplies
//! comma-separated `host:port` seed addresses instead of bootstrapping from
//! the loaded contacts.

use std::net::SocketAddrV4;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use shaul_ed2k::kad::{KadClient, read_nodes_dat};

#[tokio::test]
#[ignore]
async fn finds_sources_on_the_live_kad_network() {
    let nodes = std::env::var("SHAUL_ED2K_TEST_KAD_NODES").unwrap();
    let hash_hex = std::env::var("SHAUL_ED2K_TEST_HASH").unwrap();
    let size: u64 = std::env::var("SHAUL_ED2K_TEST_SIZE")
        .unwrap()
        .parse()
        .unwrap();
    let timeout_secs: u64 = std::env::var("SHAUL_ED2K_TEST_KAD_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10);
    let mut hash = [0_u8; 16];
    hex::decode_to_slice(hash_hex, &mut hash).unwrap();

    let contacts = read_nodes_dat(Path::new(&nodes)).unwrap();
    assert!(!contacts.is_empty(), "nodes.dat contains no Kad2 contacts");
    println!("loaded {} Kad contacts", contacts.len());

    let mut client = KadClient::bind(Duration::from_secs(timeout_secs))
        .await
        .unwrap();
    client.add_contacts(contacts);

    if let Ok(raw) = std::env::var("SHAUL_ED2K_TEST_KAD_BOOTSTRAP") {
        let seeds: Vec<SocketAddrV4> = raw
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| SocketAddrV4::from_str(value).unwrap())
            .collect();
        let learned = client.bootstrap(&seeds).await.unwrap();
        println!(
            "bootstrap to {} addresses learned {} contacts",
            seeds.len(),
            learned.len()
        );
    } else {
        let seeds: Vec<_> = client.contacts().iter().take(200).copied().collect();
        let learned = client.bootstrap_contacts(&seeds).await.unwrap();
        println!(
            "bootstrap to {} contacts learned {} contacts",
            seeds.len(),
            learned.len()
        );
    }
    println!("{} known contacts", client.contacts().len());

    let sources = client.find_sources(hash, size).await.unwrap();
    println!("Kad returned {} sources", sources.len());
    for source in &sources {
        println!("{} (UDP {})", source.tcp_addr(), source.udp_port);
    }
    assert!(!sources.is_empty(), "live Kad lookup returned no sources");
}
