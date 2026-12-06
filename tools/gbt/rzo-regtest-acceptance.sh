#!/usr/bin/env bash
# Disposable, local-only regtest; no production RPC or wallet access.
set -Eeuo pipefail
cd "$(dirname "$0")/../.."
ROOT="$PWD"
NET="rzo-gbt-test-$$"
NODE="rzo-gbt-node-$$"
CORE="bitcoin/bitcoin:31.3"
BUILDER="shufps/esp-idf-builder-rs:5.3.6"
CACHE="rzo-ap5-cargo-target"
cleanup() {
    rc=$?
    trap - EXIT
    if [ "$rc" -ne 0 ]; then docker logs --tail 50 "$NODE" 2>/dev/null || true; fi
    docker rm -fv "$NODE" >/dev/null 2>&1 || true
    docker network rm "$NET" >/dev/null 2>&1 || true
    exit "$rc"
}
trap cleanup EXIT
# Build the host example with normal dependency access, before starting the node.
docker run --rm --platform linux/amd64 --user root \
  -e CARGO_TARGET_DIR=/tmp/target -v "$CACHE:/tmp/target" \
  -v "$ROOT:/home/builder/project" -w /home/builder/project/components/rust_core \
  "$BUILDER" bash -c 'cargo build --locked --release --example rzo_gbt_e2e'
docker pull --platform linux/amd64 "$CORE"
docker network create --internal "$NET" >/dev/null
# No host ports, no persistent datadir, no connection to the production chain.
docker run -d --rm --platform linux/amd64 --name "$NODE" \
  --network "$NET" --network-alias rzo-regtest \
  --tmpfs /rzo-regtest:rw,mode=1777 --entrypoint bitcoind "$CORE" \
  -datadir=/rzo-regtest -regtest -server=1 -listen=0 -connect=0 -dnsseed=0 \
  -fallbackfee=0.0002 \
  -rpcbind=0.0.0.0 -rpcallowip=0.0.0.0/0 -rpcport=18443 \
  -rpcuser=rzo_test -rpcpassword=rzo_test_only -printtoconsole=1 >/dev/null
cli() {
    docker exec "$NODE" bitcoin-cli -datadir=/rzo-regtest -regtest \
      -rpcport=18443 -rpcuser=rzo_test -rpcpassword=rzo_test_only "$@"
}
for i in $(seq 1 60); do
    if cli getblockchaininfo >/dev/null 2>&1; then break; fi
    sleep 1
done
cli getblockchaininfo | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["chain"]=="regtest" and d["blocks"]==0, d'
cli getnetworkinfo | python3 -c 'import json,sys; d=json.load(sys.stdin); print("REGTEST CORE",d["subversion"])'
cli createwallet rzo_acceptance >/dev/null
ADDR=$(cli -rpcwallet=rzo_acceptance getnewaddress '' bech32)
case "$ADDR" in bcrt1*) ;; *) echo 'Not a regtest address'; exit 1;; esac
cli generatetoaddress 101 "$ADDR" >/dev/null
RECIPIENT=$(cli -rpcwallet=rzo_acceptance getnewaddress '' bech32)
TXID=$(cli -rpcwallet=rzo_acceptance sendtoaddress "$RECIPIENT" 1)
cli getrawmempool | python3 -c 'import json,sys; assert sys.argv[1] in json.load(sys.stdin)' "$TXID"
# Run the production-client example inside the isolated network.
docker run --rm --platform linux/amd64 --user root --network "$NET" \
  -e GBT_ADDR="$ADDR" -v "$CACHE:/tmp/target:ro" \
  "$BUILDER" bash -c 'timeout 120 /tmp/target/release/examples/rzo_gbt_e2e'
[ "$(cli getblockcount)" = 103 ]
# Independent consensus/node checks: actual block inclusion and payout in satoshis.
for HEIGHT in 102 103; do
    HASH=$(cli getblockhash "$HEIGHT")
    BLOCK=$(cli getblock "$HASH" 2)
    STATS=$(cli getblockstats "$HASH" '["subsidy","totalfee"]')
    python3 - "$BLOCK" "$STATS" "$ADDR" "$TXID" "$HEIGHT" <<'PY'
import json, sys
from decimal import Decimal
block=json.loads(sys.argv[1],parse_float=Decimal)
stats=json.loads(sys.argv[2])
addr,txid,height=sys.argv[3],sys.argv[4],int(sys.argv[5])
assert block['height']==height
assert (txid in [t['txid'] for t in block['tx']]) == (height==102)
outputs=[v for v in block['tx'][0]['vout'] if v['value']>0]
assert len(outputs)==1 and outputs[0]['scriptPubKey']['address']==addr, outputs
paid=int(outputs[0]['value']*100_000_000)
assert paid==stats['subsidy']+stats['totalfee'], (paid,stats)
if height==102: assert stats['totalfee']>0
if height==103: assert len(block['tx'])==1 and stats['totalfee']==0
print(f'PASS height={height} payout={paid} sat fee={stats["totalfee"]} sat transactions={len(block["tx"])}')
PY
done
echo 'RZO AP5.7c REGTEST ACCEPTANCE PASSED'
