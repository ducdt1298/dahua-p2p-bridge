<div align="center">

# dahua-p2p-bridge

**Watch a Dahua NVR that you can only reach by its serial number, in Home Assistant, go2rtc, Frigate or VLC.**

[![Latest release](https://img.shields.io/github/v/release/ducdt1298/dahua-p2p-bridge?label=release)](https://github.com/ducdt1298/dahua-p2p-bridge/releases/latest)
[![CI](https://github.com/ducdt1298/dahua-p2p-bridge/actions/workflows/ci.yml/badge.svg)](https://github.com/ducdt1298/dahua-p2p-bridge/actions/workflows/ci.yml)
![Rust](https://img.shields.io/badge/Rust-2021-000000?logo=rust&logoColor=white)
![Docker](https://img.shields.io/badge/Docker-image%20~5%20MB-2496ED?logo=docker&logoColor=white)
![Home Assistant](https://img.shields.io/badge/Home%20Assistant-via%20go2rtc-41BDF5?logo=homeassistant&logoColor=white)
![Platform](https://img.shields.io/badge/platform-Linux%20%C2%B7%20Windows%20%C2%B7%20macOS-informational)
![License](https://img.shields.io/badge/license-MIT-blue)

[Install](#install) · [Features](#features) · [How it works](#how-it-works) · [Configuration](#configuration) · [Build from source](#build-from-source) · [Documentation](#documentation)

</div>

## Why dahua-p2p-bridge

Many Dahua NVRs and cameras are set up the "easy" way. Nobody forwards a port.
You scan a QR code into the DMSS app, and the app finds the device by its
serial number through Dahua's Easy4IP cloud. That works on a phone, but RTSP and
ONVIF are not reachable from anywhere else, so Home Assistant has nothing to
connect to.

dahua-p2p-bridge speaks the same P2P protocol as the app. It opens a session to
the device through the Easy4IP relay and gives you the device's ports as
ordinary local TCP ports. Your RTSP URL becomes `rtsp://bridge:8554/…`.

| | DMSS app / SmartPSS | dahua-p2p-bridge |
|---|---|---|
| **Where you can watch** | The vendor's apps only | Anything that speaks RTSP: Home Assistant, go2rtc, Frigate, VLC, ffmpeg |
| **Port forwarding on the NVR's network** | Not needed | Not needed |
| **Runs on** | A phone, or a Windows desktop session | A headless server, in a 5 MB container |
| **Device ports you can reach** | What the app shows | Any TCP port: RTSP 554, the web UI on 80, the SDK port 37777 |
| **When nobody is watching** | — | About 0 % CPU and 2 MB RAM. The video stream stops, and only a heartbeat stays open |

## Features

- **The serial number is all it needs.** Give it the serial from the DMSS QR code
  or the device label. It does the Easy4IP handshake, opens a relay session and
  listens on the ports you map.
- **Streams that keep running.** The P2P transport (PTCP over UDP) gets a real
  reliability layer: cumulative ACKs, an out-of-order buffer, retransmission and
  heartbeats. In testing, one 15-minute stream through the relay came out with
  every frame decodable, after about 0.7 % of datagrams had arrived out of
  order and been put back in sequence.
- **Heals itself.** When the relay drops the session, the bridge notices, does a
  new handshake (about 0.6 s) and accepts connections again. go2rtc then
  reconnects without help.
- **Many connections, one session.** Each TCP client gets its own channel inside
  the same P2P session, so the RTSP stream, the web UI and a second player can
  run side by side.
- **Reports its health.** A Docker healthcheck says whether the P2P session is up, and why not
  when it is down.
- **Free when idle.** The bridge has no polling loop: it wakes only when a
  packet arrives or a timer is due. With go2rtc in front, the device sends no
  video unless someone is watching.
- **No vendor code.** It does not need the Dahua NetSDK, SmartPSS or any other
  binary. It is a single static Rust executable.

## Install

> [!NOTE]
> **Unofficial.** Use this only with devices you own or are allowed to access.
> The bridge does not get past device authentication: RTSP still asks for the
> device's user name and password.

<details open>
<summary><b>Docker Compose, with go2rtc (recommended)</b></summary>

```bash
git clone https://github.com/ducdt1298/dahua-p2p-bridge.git
cd dahua-p2p-bridge/deploy
cp .env.example .env      # set DH_SERIAL, DH_RTSP_USER, DH_RTSP_PASS, DH_CHANNEL
docker compose up -d
docker compose logs -f dahua-bridge   # wait for "session up"
```

This pulls the released image (about 5 MB) rather than building; set `DH_VERSION` in `.env`
to pin a version instead of following `latest`.

Open `http://<host>:1984` (go2rtc) and click `camera1`.

| Stream | What it is |
|---|---|
| `camera1` | Main stream, in the device's own codec (often H.265) |
| `camera1_sub` | Sub stream, low resolution and bitrate |
| `camera1_h264` | H.264 transcode for players without H.265. Uses CPU only while someone watches |

go2rtc connects only while someone is watching, and gives every viewer the same
upstream connection.

</details>

<details>
<summary><b>Home Assistant</b></summary>

Add the **Generic Camera** integration:

- Stream source: `rtsp://<host>:8554/camera1` (or `camera1_h264`)
- RTSP transport: TCP
- Still image URL: `http://<host>:1984/api/frame.jpeg?src=camera1`

For low latency, use the [WebRTC Camera](https://github.com/AlexxIT/WebRTC)
card and point it at go2rtc.

> [!IMPORTANT]
> Leave **Preload stream** off. When it is on, Home Assistant keeps the stream
> open around the clock. For `camera1_h264` that also means a transcode running
> all the time.

</details>

<details>
<summary><b>Bridge only, with Home Assistant's built-in go2rtc</b></summary>

Home Assistant already ships with go2rtc for WebRTC playback. When Home Assistant runs on the same
host with `network_mode: host`, you only need the bridge:

```bash
git clone https://github.com/ducdt1298/dahua-p2p-bridge.git
cd dahua-p2p-bridge
cp .env.example .env      # set DH_SERIAL
docker compose up -d
```

The RTSP port is published on `127.0.0.1:8554` only. In Home Assistant, add **Generic Camera**
with stream source `rtsp://127.0.0.1:8554/cam/realmonitor?channel=<n>&subtype=0`, the
device's user name and password, Digest authentication and RTSP transport TCP. Leave the still
image empty.

</details>

<details>
<summary><b>Prebuilt image from ghcr.io (no build)</b></summary>

Each release is also published as a container image for `linux/amd64` and `linux/arm64`, so
it runs on a Raspberry Pi 4/5 too. Tags: `latest`, `<major>.<minor>` and the exact version, for
example `0.1.1`.

```bash
docker run -d --name dahua-p2p-bridge --restart unless-stopped --init \
  -e DH_SERIAL=<serial> -p 127.0.0.1:8554:8554 \
  ghcr.io/ducdt1298/dahua-p2p-bridge:latest
```

Both Compose files already use this image, so there is nothing to change: set `DH_VERSION` in
`.env` to pin a version, or leave it unset to follow `latest`.

</details>

<details>
<summary><b>Binary, no Docker</b></summary>

Download the binary for your platform from the
[Releases](https://github.com/ducdt1298/dahua-p2p-bridge/releases/latest) page. Each file has a
`.sha256` next to it, and the builds are not code-signed.

| File | Platform |
|---|---|
| `dahua-p2p-bridge-<version>-linux-x86_64` | Linux x86-64, statically linked, any distribution |
| `dahua-p2p-bridge-<version>-linux-aarch64` | Linux ARM64 (Raspberry Pi 4/5, ARM servers), statically linked |
| `dahua-p2p-bridge-<version>-windows-x86_64.exe` | Windows 10/11 x64 |
| `dahua-p2p-bridge-<version>-macos-aarch64` | macOS on Apple silicon |

```bash
chmod +x dahua-p2p-bridge-*-linux-x86_64
DH_SERIAL=<serial> ./dahua-p2p-bridge-*-linux-x86_64 --forward 127.0.0.1:8554:554
ffplay -rtsp_transport tcp "rtsp://user:pass@127.0.0.1:8554/cam/realmonitor?channel=1&subtype=0"
```

</details>

## How it works

```
NVR ──Easy4IP relay · PTCP over UDP──► dahua-p2p-bridge :8554 ──RTSP──► go2rtc ──► Home Assistant
```

1. **Signalling.** Requests that look like HTTP go over UDP to the Easy4IP servers
   to find the device by its serial number, take a relay agent and ask the
   device to join it.
2. **Session.** A PTCP session is opened with the device through the agent.
3. **Tunnels.** Every TCP client that connects to a mapped port gets a Bind for
   the device port it is mapped to. From then on, bytes are relayed both ways in
   order.

The protocol is written up in [docs/protocol.md](docs/protocol.md). That
includes the details that decide whether a stream keeps running or stalls at
the first lost datagram.

## Configuration

| Option / env | Default | Meaning |
|---|---|---|
| `--serial` / `DH_SERIAL` | (required) | Device serial number |
| `--forward` / `DH_FORWARD` | `0.0.0.0:8554:554` | `[addr:]local_port:device_port`, comma separated |
| `--cloud` / `DH_CLOUD` | `www.easy4ipcloud.com:8800` | P2P signalling server |
| `--dead-after` / `DH_DEAD_AFTER` | `20` | Seconds without traffic before the session is rebuilt |
| `--client-wait` / `DH_CLIENT_WAIT` | `30` | Seconds a new client waits for the session to come up |
| `DH_HEALTH_FILE` | `<temp dir>/dahua-p2p-bridge.health` | Status file read by `dahua-p2p-bridge healthcheck` |
| `RUST_LOG` | `info` | `info,dahua_p2p_bridge=debug` (or `trace`) for details |

Every 60 s the log prints a `session stats` line. It counts retransmissions
(`rexmit`), datagrams that arrived out of order (`ooo`) and duplicates (`dup`).

**Healthcheck.** The image has a Docker `HEALTHCHECK`. The container is *healthy* while the
P2P session is up, and turns *unhealthy* once the session has been down for about 1.5 minutes
(three failed checks, 30 s apart). It is also unhealthy when the bridge stops updating its status
file. You can run the check yourself; it prints the reason when the session is down:

```bash
docker exec dahua-p2p-bridge dahua-p2p-bridge healthcheck
# healthy: P2P session up for 3605s
# unhealthy: P2P session down for 95s: handshake failed: device offline: /probe/device/…: 404 Not Found
```

**Which channel can my account see?** An account may be allowed only some
channels. Run [`tools/rtsp_scan.py`](tools/rtsp_scan.py) through a running
bridge. It reports `200` (allowed) or `403` (no permission) for each channel,
and stops at the first `401` so it cannot lock the account:

```bash
echo '{"username": "...", "password": "..."}' > creds.local.json
python tools/rtsp_scan.py 8554 creds.local.json 1 16
```

## Limitations

- **Relay only.** Direct (hole-punched) P2P is not implemented, so all traffic
  goes through Dahua's relay. Use the sub stream on slow links.
- **No P2P-level authentication yet.** Devices that answer `403` to
  `p2p-channel` are not supported.
- **Easy4IP only.** Rebranded clouds, such as Amcrest's, use their own client
  credentials.
- **Reverse engineered.** A change on Dahua's side can break the bridge.

## Build from source

```bash
git clone https://github.com/ducdt1298/dahua-p2p-bridge.git
cd dahua-p2p-bridge
cargo test
cargo build --release                  # → target/release/dahua-p2p-bridge
docker build -t dahua-p2p-bridge:dev . # → ~5 MB Alpine image
```

To run that image from Compose instead of the released one, put
`DH_IMAGE=dahua-p2p-bridge` and `DH_VERSION=dev` in `.env`.

**CI and releases** run on GitHub Actions:
- `ci.yml`: every push and pull request runs `cargo fmt --check`, clippy with `-D warnings`
  and the tests, and checks that the Dockerfile builds.
- `release.yml`: pushing a tag `v*` builds the four binaries above, creates the GitHub release
  with the binaries and their `.sha256` attached, and pushes the multi-arch image to `ghcr.io`.
  Run it manually with an existing tag to rebuild that release.

| Layer | Choice |
|---|---|
| Language | Rust 2021 |
| Async runtime | Tokio |
| Transport | UDP: Easy4IP text signalling, then PTCP |
| Container | Static musl build on Alpine, runs as a non-root user. Release images: `linux/amd64`, `linux/arm64` on `ghcr.io` |
| Restreaming | go2rtc (separate container) |

## Documentation

| Document | Contents |
|---|---|
| [docs/protocol.md](docs/protocol.md) | Easy4IP signalling, the relay handshake, the PTCP wire format and its reliability rules |
| [docker-compose.yml](docker-compose.yml) | Bridge only, published on `127.0.0.1:8554`, for Home Assistant's built-in go2rtc |
| [deploy/](deploy/) | Docker Compose with go2rtc, and an example `.env` |
| [tools/rtsp_scan.py](tools/rtsp_scan.py) | Lists the channels an account may view |

## License

[MIT](LICENSE).

dahua-p2p-bridge is a personal project maintained by **ducdt1298**. It is not
affiliated with, endorsed by or supported by Dahua Technology. Dahua, DMSS,
SmartPSS and Easy4IP are trademarks of their respective owners.
