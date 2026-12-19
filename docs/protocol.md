# Dahua P2P (Easy4IP) protocol notes

These notes come from reverse engineering for interoperability. They build on
[khoanguyen-3fc/dh-p2p](https://github.com/khoanguyen-3fc/dh-p2p), and were
checked against one NVR (P2P version 6.6.5) during the development of this
bridge. Nothing here is official. Other firmware may behave differently.

## 1. Signalling (UDP, text)

The requests look like HTTP but travel over UDP. The method is `DHGET` or
`DHPOST`.

```
DHGET /online/p2psrv/{SN} HTTP/1.1
CSeq: 2
Authorization: WSSE profile="UsernameToken"
X-WSSE: UsernameToken Username="<client id>", PasswordDigest="<b64(sha1(nonce + created + "DHP2P:" + id + ":" + key))>", Nonce="<u32>", Created="<YYYY-MM-DDTHH:MM:SSZ>"

<optional XML body>
```

- The main server is `www.easy4ipcloud.com:8800`. The client id/key pair is the
  official app's identity, as published by dh-p2p.
- **The CSeq must be one counter shared by every socket of a handshake.** The
  device ignores `relay-channel` when its CSeq equals the CSeq of the earlier
  `p2p-channel` request. The two requests go out on different sockets, so
  separate counters produce exactly this collision. The connection then never
  comes up, and nothing reports an error.
- Responses may come first as `100 Trying` and then as a final `200`.
- Several servers are involved. Read responses by **source address**: the reply
  to a request is not always sent by the server you addressed (see below).

### Relay-mode handshake

| # | Socket | To | Request | Answer used |
|---|---|---|---|---|
| 1 | A | main | `/probe/p2psrv` | — |
| 2 | A | main | `/online/p2psrv/{SN}` | `<US>` = p2p server |
| 3 | A | main | `/online/relay` | `<Address>` = relay server |
| 4 | B | p2p server | `/probe/device/{SN}` | 200 = device online |
| 5 | A | main | `DHPOST /device/{SN}/p2p-channel` with `<Identify>`, `<IpEncrpt>`, `<LocalAddr>`, `<version>` | read at step 8 |
| 6 | B | relay | `/relay/agent` | `<Token>`, `<Agent>` |
| 7 | B | agent | `DHPOST /relay/start/{Token}` with `<Client>:0</Client>` | 200 |
| 8 | A | (main) | — | `100 Trying`, then `200 Server Nat Info!` with `PubAddr`, `LocalAddr`, `Policy` (`p2p,udprelay`), `version`. A `403` means the device wants P2P authentication |
| 9 | B | main | `DHPOST /device/{SN}/relay-channel` with `<agentAddr>` | `200 Server Nat Info!`, **sent by the agent** (sometimes by main) |
| 10 | B | agent | PTCP Sync | PTCP Sync, after which the session is up |

`/info/device/{SN}`, sent to the p2p server, returns an `<Info>` blob. The blob
is base64 of AES-256-OFB with a key shared by all devices. Inside are the
device's service ports and `RandSalt`, and the salt is needed only for P2P
authentication. Some firmware returns an empty `<Info>`.

Direct (hole-punched) mode exists, but the tested device never answered it, so
this bridge uses the relay.

## 2. PTCP (UDP, binary)

Every datagram has a 24-byte header followed by a body:

```
"PTCP" | seq u32 | ack u32 | pid u32 | lmid u32 | rmid u32 | body…   (big endian)
```

| Field | Meaning (observed) |
|---|---|
| `seq` | Byte offset of `body` in the sender's stream. The 4-byte Sync counts. |
| `ack` | Next byte expected from the peer (cumulative). |
| `pid` | `0x0002FFFF` on a Sync. Otherwise the low 16 bits act like a receive window (`0xFFFF` minus unread bytes). |
| `lmid` | Sender's id or timestamp. The device uses a millisecond clock. |
| `rmid` | Echo of the peer's last `lmid`. |

An empty body is a pure ACK and uses no sequence space.

### Bodies

| First byte | Body | Layout |
|---|---|---|
| `00` | Sync | `00 03 01 00` |
| `10` | Payload | `0x1000_0000 \| len` u32, realm u32, `0` u32, data |
| `11` | Bind (open TCP to device port) | `11 000000`, realm u32, `0` u32, port u32, `7f000001` |
| `12` | Status | `12 000000`, realm u32, `0` u32, ASCII `CONN` / `DISC` |
| `13` | Heartbeat | `13` followed by 11 zero bytes |
| `17`–`1b` | Direct-mode handshake commands | see dh-p2p |

A **realm** is a random u32 that the client picks for each tunneled TCP
connection, so one session can carry many connections. The device answers a
Bind with `Status CONN`. Either side closes with `Status DISC`, and the other
side confirms it.

### Reliability (what matters for long-running streams)

- The device **does retransmit**, but only if the client acknowledges contiguous
  data alone. If a client advances `ack` past a hole, for example by counting
  received bytes, the device's state goes out of sync and the stream stops
  within seconds of the first lost datagram.
- Through the relay, about 0.7 % of datagrams arrived out of order. All of them
  were recovered by keeping an out-of-order buffer and acknowledging only the
  contiguous prefix.
- The device acknowledges heartbeats with a delay of about 1 s. A retransmission
  timeout (RTO) below about 1.5 s therefore causes spurious retransmissions.
- The device sends payloads of at most 1280 bytes.
