//! Opt-in live test for server UDP source queries.
//!
//! ```text
//! $env:SHAUL_ED2K_TEST_SERVER_LIST = 'server.met'
//! $env:SHAUL_ED2K_TEST_HASH = '0123456789ABCDEF0123456789ABCDEF'
//! $env:SHAUL_ED2K_TEST_SIZE = '123456789'
//! cargo test -p shaul-ed2k --test live_udp -- --ignored --nocapture
//! ```
//!
//! The test asks up to ten configured servers over UDP and succeeds when at
//! least one returns a non-empty source list.

use std::time::Duration;

use shaul_ed2k::server_met::read_server_met;
use shaul_ed2k::udp::query_sources_udp;

#[tokio::test]
#[ignore]
async fn downloads_sources_from_a_live_server_over_udp() {
    let list = std::env::var("SHAUL_ED2K_TEST_SERVER_LIST").unwrap();
    let hash_hex = std::env::var("SHAUL_ED2K_TEST_HASH").unwrap();
    let size: u64 = std::env::var("SHAUL_ED2K_TEST_SIZE")
        .unwrap()
        .parse()
        .unwrap();
    let mut hash = [0_u8; 16];
    hex::decode_to_slice(hash_hex, &mut hash).unwrap();

    let mut total = 0;
    for entry in read_server_met(std::path::Path::new(&list))
        .unwrap()
        .into_iter()
        .take(10)
    {
        match query_sources_udp(entry.address, hash, size, Duration::from_secs(3)).await {
            Ok(sources) => {
                println!(
                    "{} {:?} -> {} sources",
                    entry.address,
                    entry.name,
                    sources.len()
                );
                total += sources.len();
            }
            Err(error) => println!("{} {:?}: {error}", entry.address, entry.name),
        }
    }
    assert!(total > 0, "no live server returned sources over UDP");
}
