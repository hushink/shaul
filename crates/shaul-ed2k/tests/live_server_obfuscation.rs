//! Opt-in live test for eD2K server-connection DH obfuscation.
//!
//! ```text
//! $env:SHAUL_ED2K_TEST_SERVER_LIST = 'server.met'
//! cargo test -p shaul-ed2k --test live_server_obfuscation -- --ignored --nocapture
//! ```
//!
//! The test picks servers that advertise a TCP obfuscation port and requires
//! one of them to accept an encrypted login.

use std::net::SocketAddrV4;
use std::path::Path;
use std::time::Duration;

use shaul_ed2k::server::{ServerSession, ServerSessionConfig, random_user_hash};
use shaul_ed2k::server_met::read_server_met_details;

#[tokio::test]
#[ignore]
async fn logs_in_to_an_obfuscated_server() {
    let list = std::env::var("SHAUL_ED2K_TEST_SERVER_LIST").unwrap();
    let entries = read_server_met_details(Path::new(&list)).unwrap();
    let candidates: Vec<_> = entries
        .into_iter()
        .filter(|details| details.obfuscation_port.is_some())
        .take(10)
        .collect();
    println!(
        "{} servers advertise a TCP obfuscation port",
        candidates.len()
    );

    for details in candidates {
        let port = details.obfuscation_port.unwrap();
        let address = SocketAddrV4::new(*details.entry.address.ip(), port);
        let config = ServerSessionConfig {
            user_hash: random_user_hash(),
            client_id: 0,
            tcp_port: 0,
            client_name: "shaul-test".to_string(),
            connect_timeout: Duration::from_secs(10),
            io_timeout: Duration::from_secs(10),
        };
        match ServerSession::connect_with_proxy_obfuscated(address, config, None, &[]).await {
            Ok(mut session) => match session.login().await {
                Ok(outcome) => {
                    println!(
                        "{} ({:?}) -> client ID {:08X}",
                        address, details.entry.name, outcome.client_id
                    );
                    return;
                }
                Err(error) => println!("{address}: login failed: {error}"),
            },
            Err(error) => println!("{address}: handshake failed: {error}"),
        }
    }
    panic!("no server accepted an obfuscated login");
}
