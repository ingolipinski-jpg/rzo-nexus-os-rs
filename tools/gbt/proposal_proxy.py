"""A proxy between a miner (GBT solo mining) and a mainnet Bitcoin Core node
that lets the miner find "blocks" on real templates and has the node check
them completely -- everything but the proof of work (BIP 23 block proposal).

- getblocktemplate / getmininginfo: forwarded, the bits replaced by an easy
  target (so shares become "blocks")
- submitblock: NEVER forwarded; the real bits go back into the header and
  the block is sent as getblocktemplate {"mode":"proposal"}; the node's
  verdict goes back to the miner (null = valid)
- everything else: forwarded as it is

    python3 proposal_proxy.py <listen ip> <listen port> <node host:port>

Point the miner's GBT pool at the proxy instead of the node, with the same
RPC user and password (they are passed through; the user needs
getblocktemplate, which block proposals use too). Raise the miner's
suggested difficulty (e.g. to 100000): it is the share floor, and with the
easy target every share above it becomes a proposal of a full block.
See docs/solo-mining.md, step 6.
"""
import http.client, json, re, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LISTEN = (sys.argv[1], int(sys.argv[2]))
NODE = sys.argv[3]
EASY = "207fffff"
BITS = re.compile(rb'"bits":"([0-9a-f]{8})"')

real_bits = None
stats = {"valid": 0, "invalid": 0}
lock = threading.Lock()


def log(msg):
    print(time.strftime("%H:%M:%S"), msg, flush=True)


def node(body, auth):
    c = http.client.HTTPConnection(NODE, timeout=120)
    c.request("POST", "/", body, {"Authorization": auth, "Content-Type": "application/json"})
    r = c.getresponse()
    return r.status, r.read()


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, status, data):
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        global real_bits
        body = self.rfile.read(int(self.headers["Content-Length"]))
        auth = self.headers.get("Authorization", "")
        head = body[:200]
        if b'"submitblock"' in head:
            return self.submit(body, auth)
        status, data = node(body, auth)
        if b'"getblocktemplate"' in head or b'"getmininginfo"' in head:
            m = BITS.search(data)
            if m:
                real_bits = m.group(1).decode()
            data = BITS.sub(('"bits":"%s"' % EASY).encode(), data)
            if b'"getblocktemplate"' in head:
                n = data.count(b'"txid"')
                log(f"template: {len(data)/1e6:.2f} MB, {n} transactions, real bits {real_bits}")
        self.reply(status, data)

    def submit(self, body, auth):
        req = json.loads(body)
        block = req["params"][0]
        # header: version(8) prev(64) root(64) time(8) bits(8) nonce(8) hex chars
        bits_le = bytes.fromhex(real_bits)[::-1].hex()
        fixed = block[:144] + bits_le + block[152:]
        prop = json.dumps({"jsonrpc": "1.0", "id": 1, "method": "getblocktemplate",
                           "params": [{"mode": "proposal", "data": fixed}]}).encode()
        status, data = node(prop, auth)
        verdict = json.loads(data)
        result = verdict.get("result")
        err = verdict.get("error")
        with lock:
            stats["valid" if (result is None and err is None) else "invalid"] += 1
            s = dict(stats)
        log(f"block of {len(block)//2} bytes: proposal -> "
            f"{'VALID' if result is None and err is None else (result or err)}  {s}")
        out = json.dumps({"result": result, "error": err, "id": req.get("id")}).encode()
        self.reply(status if err else 200, out)


log(f"proposal proxy on {LISTEN[0]}:{LISTEN[1]} -> {NODE} (submitblock is never forwarded)")
ThreadingHTTPServer(LISTEN, H).serve_forever()
