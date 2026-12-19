"""DESCRIBE each channel with Digest auth through the tunnel; stop on 401 (bad creds -> avoid lockout).
usage: python tools/rtsp_scan.py <port> <secrets.json> <first> <last> [subtype]"""
import hashlib, json, re, socket, sys
port, sec = int(sys.argv[1]), json.load(open(sys.argv[2]))
first, last = int(sys.argv[3]), int(sys.argv[4])
sub = sys.argv[5] if len(sys.argv) > 5 else "1"
u, p = sec["username"], sec["password"]
md5 = lambda x: hashlib.md5(x.encode()).hexdigest()

def rtsp(s, req):
    s.sendall(req.encode()); data = b""
    while b"\r\n\r\n" not in data:
        data += s.recv(4096)
    head, _, body = data.partition(b"\r\n\r\n")
    head = head.decode(errors="replace")
    m = re.search(r"Content-Length:\s*(\d+)", head, re.I)
    while m and len(body) < int(m.group(1)):
        body += s.recv(4096)
    return head, body.decode(errors="replace")

for ch in range(first, last + 1):
    url = f"rtsp://127.0.0.1:{port}/cam/realmonitor?channel={ch}&subtype={sub}"
    s = socket.create_connection(("127.0.0.1", port), timeout=25)
    head, _ = rtsp(s, f"DESCRIBE {url} RTSP/1.0\r\nCSeq: 1\r\nAccept: application/sdp\r\n\r\n")
    realm = re.search(r'realm="([^"]+)"', head).group(1); nonce = re.search(r'nonce="([^"]+)"', head).group(1)
    resp = md5(f"{md5(f'{u}:{realm}:{p}')}:{nonce}:{md5(f'DESCRIBE:{url}')}")
    auth = f'Digest username="{u}", realm="{realm}", nonce="{nonce}", uri="{url}", response="{resp}"'
    head, body = rtsp(s, f"DESCRIBE {url} RTSP/1.0\r\nCSeq: 2\r\nAccept: application/sdp\r\nAuthorization: {auth}\r\n\r\n")
    s.close()
    status = head.splitlines()[0]
    codecs = re.findall(r"a=rtpmap:\d+ ([^\r\n]+)", body)
    print(f"channel {ch:2d}: {status}  {codecs}", flush=True)
    if " 401 " in status:
        sys.exit("401 with credentials -> stopping to avoid account lockout")
