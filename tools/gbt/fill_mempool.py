"""Fills a regtest mempool with transactions of large witnesses, so the
next template is a maximally full block (~3.7 MB with 1400 transactions):
the worst case for a solo miner (docs/solo-mining.md, step 4).

Each transaction spends a P2WSH output whose witness script is six 520-byte
data pushes and OP_1, so it needs no signature: ~3.1 KB of witness.

    python3 fill_mempool.py <datadir> <count>

Needs a funded wallet on the regtest node (BITCOIN_WALLET, default
"miner"); BITCOIN_CLI points to bitcoin-cli (default: the one in PATH)."""
import hashlib, json, os, subprocess, sys

D = sys.argv[1]
N = int(sys.argv[2])
CLI = [os.environ.get("BITCOIN_CLI", "bitcoin-cli"), f"-datadir={D}"]
W = [f"-rpcwallet={os.environ.get('BITCOIN_WALLET', 'miner')}"]

AMOUNT = 100_000  # sat per output
FEE = 5_000


def cli(*args, wallet=False, stdin=None):
    cmd = CLI + (W if wallet else []) + (["-stdin"] if stdin else []) + list(args)
    out = subprocess.run(cmd, capture_output=True, text=True, input=stdin)
    if out.returncode != 0:
        raise SystemExit(f"{args[0]}: {out.stderr}")
    return out.stdout.strip()


def witness_script(k):
    """6 x (<520 bytes> OP_DROP) OP_1: no signature, 3145 bytes; `k` makes
    each one (and its address) unique."""
    tag = k.to_bytes(4, "little")
    ws = b""
    for i in range(6):
        data = (tag + bytes([i])) * 104  # 520 bytes
        ws += bytes([0x4D]) + (520).to_bytes(2, "little") + data + bytes([0x75])
    return ws + bytes([0x51])


def varint(n):
    if n < 0xFD:
        return bytes([n])
    if n <= 0xFFFF:
        return bytes([0xFD]) + n.to_bytes(2, "little")
    return bytes([0xFE]) + n.to_bytes(4, "little")


def p2wsh(ws):
    return bytes([0x00, 0x20]) + hashlib.sha256(ws).digest()


scripts = [witness_script(k) for k in range(N)]
addrs = [json.loads(cli("decodescript", ws.hex()))["segwit"]["address"] for ws in scripts]
print("witness script", len(scripts[0]), "bytes")

# fund them in batches; the funding transactions go into a block of the
# node's own, so the spends below have confirmed inputs
funding = {}  # k -> (txid, vout)
for start in range(0, N, 400):
    ks = range(start, min(start + 400, N))
    txid = cli("sendmany", "", json.dumps({addrs[k]: AMOUNT / 1e8 for k in ks}), wallet=True)
    tx = json.loads(cli("getrawtransaction", txid, "true"))
    by_addr = {o["scriptPubKey"].get("address"): o["n"] for o in tx["vout"]}
    for k in ks:
        funding[k] = (txid, by_addr[addrs[k]])
mine_to = cli("getnewaddress", wallet=True)
cli("generatetoaddress", "1", mine_to)
print("funded", len(funding), "outputs")

# the spends: one input (witness = the script), one output back to it
sent = 0
for k in range(N):
    txid, vout = funding[k]
    ws = scripts[k]
    tx = (2).to_bytes(4, "little") + b"\x00\x01"
    tx += varint(1) + bytes.fromhex(txid)[::-1] + vout.to_bytes(4, "little") + b"\x00" + b"\xff" * 4
    out_spk = p2wsh(ws)
    tx += varint(1) + (AMOUNT - FEE).to_bytes(8, "little") + varint(len(out_spk)) + out_spk
    tx += varint(1) + varint(len(ws)) + ws
    tx += (0).to_bytes(4, "little")
    cli("sendrawtransaction", stdin=tx.hex())
    sent += 1
info = json.loads(cli("getmempoolinfo"))
print("sent", sent, "mempool", info["size"], "txs", info["bytes"], "vbytes")
