
![](./web-ui/public/img/hdd.png)

## harddrive-party

Allows two or more peers to share files. Peers can choose directories to share, and connect to each other by exchanging codes containing their connection details.

## Features / design goals

- Local and remote download/upload queueing.
- Minimal initial setup - don't need to wait long for shared files to index (no hashing).
- IPv4 and optional IPv6 peer connections, with UDP hole-punching for peers behind NAT or a firewall. See [Tailscale's NAT traversal article](https://tailscale.com/blog/how-nat-traversal-works) for background.
- Practical for transferring large media collections.
- Remote control via websocket / HTTP interface. Can be run on a headless device or NAS and controlled from another computer.
- Minimal reliance on centralised infrastructure - servers are only used for STUN.
- Local-network discovery using mDNS.
- Support slow / intermittent connections - downloads continue from where they left off following dropped connection or restarting the process.
- Hackable open source protocol.

## Installation

`cargo install --locked harddrive-party`

Or install from a flake:

```sh
nix profile install gitlab:pegpeg/harddrive-party#harddrive-party
```

## Usage

`harddrive-party start --share-dir ~/my-dir-to-share`

Open `http://127.0.0.1:3030` in your browser.

### CLI quick reference

- `start`
  - Starts the peer process and local UI server.
  - Options:
    - `--share-dir <PATH>` (repeatable)
    - `--storage <PATH>` (defaults to `$XDG_DATA_HOME/harddrive-party` or `~/.local/share/harddrive-party`)
    - `--download-dir <PATH>` (defaults to `~/Downloads`)
    - `--no-mdns` (disable local-network discovery)
    - `--local-address <IP:PORT>` (primary IPv4 QUIC socket address; defaults to the local IPv4 address and previously used port, or an OS-assigned port if none is stored)
    - `--stun-server <HOST:PORT>` (repeatable, overrides the built-in STUN server list)
- `connect <announce-address>`
  - Ask the running process to connect to a peer.
- `disconnect <peer-id-or-name>`
  - Disconnect from a peer and suppress automatic reconnects until you explicitly connect again.
- `ls [peer-id-or-name/path]`
  - Query remote peer indexes.
  - Options:
    - `--searchterm <TERM>` (filter paths case-insensitively)
    - `--recursive <BOOL>` (defaults to `true`)
- `shares [path]`
  - Query your own indexed shares.
  - Options:
    - `--searchterm <TERM>` (filter paths case-insensitively)
    - `--recursive <BOOL>` (defaults to `true`)
- `download <peer-id-or-name/path>`
  - Start a download request.
- `read <peer-id-or-name/path> [--start <N>] [--end <N>]`
  - Stream a remote file (or range) directly to stdout.
- `stop`
  - Gracefully shut down the running process.

Global options:

- `--ui-address <URL>` (default `http://127.0.0.1:3030`) sets where `start` serves the UI and where other commands reach it.
- `--verbose` to enable debug logging (`harddrive_party=debug`).

In CLI commands that take a peer selector, use the peer ID (43 characters of URL-safe, unpadded base64) or the exact, case-sensitive display name if it identifies a single peer. The `connect` command takes the complete announce address.

Send your 'announce address' to someone you want to connect to (using some external messaging system).

Enter the 'announce address' of the peer you sent yours to.

Once this is done you should be able to see their shared files in the 'Peers' tab.

You will automatically also connect to anyone else they are connected to - that is, peer details are 'gossiped'.

Download a file or directory by clicking the download button next to it. You can see the status of downloads and view downloaded files in the 'Transfers' tab.

Shared directories can also be added or removed at runtime from the 'Shares' tab. The display name for a share is the final path component of the directory. If that name is already in use, a unique alias is generated from the shortest useful path suffix.

![Screenshot](./screenshot.png)

## Protocol

### Peer discovery

There are 3 methods of peer discovery:
- Manual connections by entering an announce address in the UI or passing it to `connect`. The `v2:` address contains the peer's 32-byte ID and its connection candidates. Each candidate contains an IP address, a NAT type, and a port when one can be advertised.
- 'Gossiped' connections by which peers who are already connected can pass on the details of others they are also connected to. Each announcement carries the full ML-DSA-65 public key and a signature over the address. Recipients check that the key hashes to the advertised peer ID and verify the signature before relaying it.
- [Multicast DNS](https://en.wikipedia.org/wiki/Multicast_DNS) is also used to find peers connected to the same local network.

UDP hole-punching is used to connect peers who are behind a NAT or firewall.

Peers discovered manually, through gossip, or through mDNS are stored as known peers. Known peers are used for certificate verification and shown in the UI. On startup, the app attempts to reconnect to known peers with an IPv4 candidate classified as having no NAT.

Startup requires two successful IPv4 STUN responses from distinct server addresses. When an eligible local IPv6 address is detected, the app opens a separate IPv6 socket on an OS-assigned port and advertises it alongside IPv4. For manual connections and gossip, discovery tries IPv6 first when both peers advertise it. If IPv6 hole-punching fails, discovery can try IPv4 when both peers advertise it.

Hole-punching between asymmetric and symmetric NATs, or between two symmetric NATs, uses probabilistic port probing. Both peers need to attempt hole-punching, and a connection may take several tries.

### Transport

Peers connect to each other using [QUIC](https://en.wikipedia.org/wiki/QUIC), with mutual TLS 1.3 authentication using self-signed ML-DSA-65 certificates. Both peers must support hybrid X25519MLKEM768 key exchange. Connections fail if either peer offers only classical key exchange. A QUIC stream is opened for each RPC request to a peer. There are three types of wire message:

- `Ls` - for querying the shared file index (with a sub-path, optional search term, and recursive/non-recursive mode).
- `Read` - for downloading a file, or portion of a file.
- `AnnouncePeer` - for passing on signed connection details of another peer.

These [wire messages](./shared/src/wire_messages.rs) are serialized with [bincode-next](https://docs.rs/bincode-next) using the bincode 1-compatible legacy configuration.

Both sides send their signed self-announcement on every new connection. Peers can gossip these announcements to other peers. Use matching app versions when connecting peers. Older releases used different announce address and gossip formats, so exchange fresh announce addresses after upgrading.

Uploads run concurrently for up to four peers, with one active upload per peer. Each peer's requests run in order, and waiting peers take turns as slots free up. The queue holds up to 64 requests in total and up to eight per peer, in addition to active uploads.

### Shared files

To speed up file index queries, shared directories are indexed using a key-value store ([sled](https://docs.rs/sled)). The only metadata stored is filenames and sizes. Directory sizes are cumulative, and large query responses are streamed in chunks.

A 'wishlist' of requested files is also stored in the database so that if a connection is lost, the files will be re-requested next time you connect to that peer. Partially downloaded files are resumed by appending from the local file size.

The storage directory contains the sled database for the local certificate/private key, last-used port, share index, known peers, download requests, and download progress.

### HTTP / WebSocket control interface

The UI server exposes:

- WebSocket events on `/ws`
- HTTP endpoints under `/api/*` used by both the web UI and CLI client helpers:
  - `POST /api/connect` and `DELETE /api/connect`
  - `POST /api/files`, `POST /api/shares`, `PUT /api/shares`, and `DELETE /api/shares`
  - `POST /api/download` and `POST /api/read`
  - `GET /api/info`, `GET /api/peers`, `GET /api/known-peers`, `GET /api/requests`, and `GET /api/request?id=<ID>`
  - `POST /api/close`
- Static access to downloaded files under `/downloads/*`

Most `/api/*` payloads use the bincode wire format rather than JSON (see [`shared/src/client/mod.rs`](./shared/src/client/mod.rs)).

### Peer identity and names

A peer ID is the SHA-256 hash of the raw ML-DSA-65 public key. The UI derives an adjective-and-animal name from that ID, such as `PersianChinchilla`.

On the first v2 startup, the app generates a new identity and keeps the previous Ed25519 credentials and known peers in separate storage. Peer IDs and display names change. Upgrade both peers and exchange new invites. Downloads queued against old IDs need to be requested again.

## Logging

You can switch on logging by setting the environment variable `RUST_LOG=harddrive_party=debug` or by starting with the `--verbose` command line option.

## Web user interface

There is a work-in-progress web-based front end built with [Leptos](https://docs.rs/leptos) and [ThawUI](https://github.com/thaw-ui/thaw), served by default to `http://127.0.0.1:3030`. Source code is in [`./web-ui`](./web-ui).

The web UI currently has tabs for shares, peers, search, and transfers. It shows your announce address as text and a QR code, lists known peers for reconnecting, supports adding/removing share directories, and shows both download and upload progress.

## Contributing

The source code is hosted on both [github](https://github.com/ameba23/harddrive-party) and [gitlab](https://gitlab.com/pegpeg/harddrive-party). I generally use gitlab for PRs and issues, but feel free to use github if you don't have a gitlab account.

## Project status

Currently pre-alpha - expect bugs and breaking changes.

This is based on a previous NodeJS project - [pegpeg/hdp](https://gitlab.com/pegpeg/hdp) - but has many protocol-level changes.
