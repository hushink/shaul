# shaul-ed2k

ED2K (eDonkey2000) link parsing and download-only backend for
[shaul](https://github.com/hushink/shaul).

The backend is intentionally **download-only**: it never shares, seeds or
serves file data, refuses upload requests from peers, never offers files to a
server, and never sends source-exchange answers.

## Features

- `ed2k://|file|...` links, including optional AICH roots (`h=`), part hashes
  (`p=`) and initial IPv4 or IPv6 sources such as `[2001:db8::1]:4662`.
- eD2K server TCP login and source queries, plus `server.met` parsing for
  configured server lists.
- Direct peer downloads with MD4 part verification and the eMule Red ED2K file
  hash. Files whose size is an exact multiple of 9,728,000 bytes get the
  protocol's extra empty part.
- AICH tree verification, `OP_HASHSETANSWER2` part hashes, and block-level
  repair: corrupt 184,320-byte blocks are re-downloaded via `OP_AICHREQUEST`
  and patched locally.
- Resume revalidates each part against MD4/AICH hashes; a complete temporary
  file can finish without touching the network.
- Receive-only SX2 source exchange: high-ID sources discovered from peers that
  advertise source-exchange version 3 or later are added to the retry queue.
- `0xD4` zlib-compressed control packets are accepted (1 MiB decompression
  cap); this crate never sends compressed packets or compressed file data.
- Files above 4 GiB use the 64-bit part request/response opcodes.
- LowID peers through server callbacks: the client advertises its callback
  listener port at login, sends `OP_CALLBACKREQUEST`, and downloads from the
  inbound connection the LowID peer opens in response. Callbacks require a TCP
  port that is reachable from the internet; behind NAT without port forwarding
  the server assigns LowID and the callback attempt is skipped.
- eMule CryptLayer obfuscation for peer TCP connections: when an SX2 source
  carries the peer's user hash and advertises crypt support, the client
  performs the RC4 handshake before `OP_HELLO`. Inbound obfuscated connections
  (including callbacks) are detected and accepted, and peers that require
  encryption are rejected on plain connections.
- Server-connection DH obfuscation: servers that advertise
  `ST_TCPPORTOBFUSCATION` in `server.met` are reached on that port and the
  client performs eMule's 768-bit Diffie-Hellman exchange before the encrypted
  login. The handshake and all following server traffic use RC4 keys derived
  from the shared secret.
- Server UDP source queries: configured servers are also asked with
  `OP_GLOBGETSOURCES`/`OP_GLOBGETSOURCES2` on their TCP port plus four, and
  the returned sources are merged with TCP results.
- Query-only Kad DHT source lookup: loads an eMule `nodes.dat` (v1, v2 or the
  v3 bootstrap edition) and/or configured bootstrap seeds, walks the DHT
  towards the file hash with `KADEMLIA2_REQ`/`KADEMLIA2_RES`, asks nodes that
  answer for a wider candidate set (`KADEMLIA_FIND_VALUE_MORE`), and finally
  asks the closest nodes with
  `KADEMLIA2_SEARCH_SOURCE_REQ`/`KADEMLIA2_SEARCH_SOURCE_RES`. Source tags
  (`TAG_SOURCEIP`, `TAG_SOURCEPORT`, `TAG_SOURCEUPORT`, `TAG_SOURCETYPE`) are
  decoded into direct TCP sources. Outgoing Kad requests use Kad2 UDP
  obfuscation (`MD5(target node ID || random)`), and zlib-compressed `0xE5`
  Kad responses are accepted. This client never publishes sources, keywords or
  notes and never answers Kad requests.

## Usage

The CLI enables the `ed2k` feature:

```console
$ shaul ed2k add-server 'ed2k://|server|1.2.3.4|4661|/'
$ shaul download 'ed2k://|file|example.bin|123456789|<ed2k-hash>|/'
```

Library users opt in with `features = ["ed2k"]` and configure the backend with
`Ed2kConfig::builder()`; the facade aggregates it through `Config::builder()`:

```rust
use shaul::{Config, Ed2kConfig};

let ed2k = Ed2kConfig::builder()
    .servers(["1.2.3.4:4661", "[2001:db8::1]:4661"])
    .server_list("~/.config/shaul/server.met") // optional, IPv4-only format
    .kad_nodes("~/.config/shaul/nodes.dat")    // optional Kad contact list
    .kad_bootstrap(["1.2.3.4:5000"])           // optional UDP seeds
    .peer_limit(8)
    .build();
let config = Config::builder().ed2k(ed2k).build();
```

Direct consumers of `shaul-ed2k` pass `&Ed2kConfig` to `Ed2kBackend::new`. The
CLI owns the `[ed2k]` table in `config.toml` and maps it to this type.

## Limits

- IPv4 and IPv6 HighID peers and configured servers are dialled directly.
  LowID peers are reached through server callbacks when `callback` is enabled
  and the advertised `listen_port` (zero picks an ephemeral port) is
  reachable. LowID callbacks, SX2, `server.met` and Kad remain IPv4-only.
- Server and peer TCP connections honor `network.proxy` / `no_proxy`
  (`http://` CONNECT or `socks5://`) and the global/task bandwidth limits.
- Kad is query-only and IPv4-only: publishing sources, keywords and notes,
  answering Kad requests, and seeding are not implemented. A Kad lookup can
  take tens of seconds on a lossy network.
- Server-connection obfuscation is used only when `server.met` advertises an
  obfuscation port. Manually configured `servers` entries are connected
  plainly.
- Peers may send zlib-compressed file parts; both `OP_COMPRESSEDPART` variants
  are decompressed and verified. This client never sends compressed data.
- Servers are never bundled or fetched automatically; use
  `shaul ed2k update-serverlist` or configure them explicitly.

## Live-network test

Hermetic tests never touch the network. The opt-in acceptance test is ignored
by default and ships no content:

```console
$env:SHAUL_ED2K_TEST_LINK = 'ed2k://|file|...'
$env:SHAUL_ED2K_TEST_SERVER = 'server.example:4661'
cargo test -p shaul-ed2k --test live_network -- --ignored --nocapture
```

`live_udp` asks up to ten servers from a `server.met` for sources over UDP and
requires at least one non-empty reply:

```console
$env:SHAUL_ED2K_TEST_SERVER_LIST = 'server.met'
$env:SHAUL_ED2K_TEST_HASH = '0123456789ABCDEF0123456789ABCDEF'
$env:SHAUL_ED2K_TEST_SIZE = '123456789'
cargo test -p shaul-ed2k --test live_udp -- --ignored --nocapture
```

`live_server_obfuscation` logs in to a server from a `server.met` that
advertises a TCP obfuscation port:

```console
$env:SHAUL_ED2K_TEST_SERVER_LIST = 'server.met'
cargo test -p shaul-ed2k --test live_server_obfuscation -- --ignored --nocapture
```

`live_kad` loads a local `nodes.dat` and performs a live DHT source lookup:

```console
$env:SHAUL_ED2K_TEST_KAD_NODES = 'nodes.dat'
$env:SHAUL_ED2K_TEST_HASH = '0123456789ABCDEF0123456789ABCDEF'
$env:SHAUL_ED2K_TEST_SIZE = '123456789'
cargo test -p shaul-ed2k --test live_kad -- --ignored --nocapture
```

For files too large to download in a test, `live_part` downloads the first
9,728,000-byte part from one peer and checks its MD4 against that peer's part
hash set:

```console
$env:SHAUL_ED2K_TEST_PEER = 'peer.example:4662'
$env:SHAUL_ED2K_TEST_HASH = '0123456789ABCDEF0123456789ABCDEF'
$env:SHAUL_ED2K_TEST_SIZE = '123456789'
cargo test -p shaul-ed2k --test live_part -- --ignored --nocapture
```
