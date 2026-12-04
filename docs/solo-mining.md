# Solo mining against your own Bitcoin Core node

nerd-os-rs can mine directly against your own Bitcoin Core node. There is no
pool, no Stratum server and no proxy in between: the miner asks your node
for a block template, builds the block itself, and hands a found block back
to your node, which broadcasts it to the network.

This document explains how that works, what its limits are, and how we made
sure it actually produces valid blocks. It is written for anyone curious
about how mining works under the hood, not only for firmware developers.

## Why this is not trivial

Normally a home miner talks Stratum to a pool. The pool runs a Bitcoin node,
picks the transactions, builds the block skeleton, and sends the miner only
the few hundred bytes it needs to hash: the parts of the coinbase
transaction around a space for the miner's extranonce, the merkle branches,
and the header fields.

Without a pool, the miner has to do the pool's work itself. The node offers
that work through `getblocktemplate` (BIP 22/23): a JSON document with every
transaction the node wants in the next block. On mainnet this document is
**around 4 MB of JSON**, up to 8 MB for a full block, with about 2,000 to
6,000 transactions in hex. The miner is
an ESP32-S3 microcontroller with 8 MB of PSRAM, of which roughly 7 MB are
free while mining.

## Configuring your node

Any Bitcoin Core node works, pruned or not. For the best results use
**Bitcoin Core 29 or newer**: two RPC calls the miner uses (`getmininginfo`
with the `next` block, and `waitfornewblock` with a tip to wait on) came with
it. Older nodes still work, with the limits described below.

The miner logs in with HTTP Basic Auth. The RPC interface has no encryption,
so the password travels unencrypted over your LAN and is stored on the miner.
That is why we recommend a separate RPC user for the miner that may only call
the five methods it needs.

Create the user with the script that ships with Bitcoin Core:

```sh
python3 share/rpcauth/rpcauth.py miner
```

It prints a line to add to `bitcoin.conf` and a newly generated password.
Keep the password; the node only stores a salted hash of it. You can also
pass your own password as a second argument.

Then add to `bitcoin.conf`, with your node's LAN address and network:

```ini
server=1
rpcbind=127.0.0.1
rpcbind=192.168.0.10
rpcallowip=127.0.0.1
rpcallowip=192.168.0.0/24
<the rpcauth=miner:… line printed by rpcauth.py>
rpcwhitelist=miner:getblocktemplate,submitblock,getbestblockhash,getmininginfo,waitfornewblock
rpcwhitelistdefault=0
```

Bind the RPC interface only to localhost and the node's LAN address, not to
`0.0.0.0`: that would open it on every network interface of the machine
(a VPN, Docker networks, a public address), and only `rpcallowip` would
still stand in the way. Never forward the RPC port to the internet.

`rpcwhitelistdefault=0` matters: as soon as any whitelist exists, Bitcoin
Core otherwise takes all rights away from users without one, including your
own main RPC user. Restart the node afterwards; `rpcallowip` and the users
are only read at startup. If a firewall runs on the node's machine, open the
RPC port (8332 on mainnet) for your LAN.

## Configuring the miner

In the pool settings, choose the protocol **"Bitcoin Core (solo,
getblocktemplate, experimental)"**. It can be the primary or the fallback
pool, and it can run in dual-pool mode next to a regular pool.

The option is still marked experimental. It only shows in the protocol list
while the Danger Zone is on (the warning triangle at the top of the settings
page), or when it is already selected.

| Field | Value |
|---|---|
| Host | the node's IP address |
| Port | the RPC port: 8332 (mainnet), 48332 (testnet4), 38332 (signet), 18443 (regtest) |
| User | your payout address; a `.worker` suffix is ignored |
| Password | `miner:<password>`, i.e. RPC user and password |

The payout address can be any address type of the Bitcoin networks: `bc1q…`,
`bc1p…` (Taproot), `1…`, `3…`, and the `tb1…`, `bcrt1…`, `m…`, `n…`, `2…`
addresses of the test networks.

The pool tile on the dashboard shows the Bitcoin symbol, the label "GBT",
the network difficulty, the height of your node's last block, and how long
ago the miner saw it arrive. Right after a boot, the age shows "–" until the
miner has seen the next block arrive: a template does not say when the last
block came.

## How it works

### From a block template to work for the ASICs

The rest of the firmware already knows Stratum V2 extended jobs: the job
format in which a pool sends coinbase prefix, coinbase suffix and merkle
branches, and the miner rolls its own extranonce in between. Instead of
building a second mining pipeline, the solo mining code turns each block
template into exactly such a job and **injects it into the existing SV2 job
pipeline**. From there on, nothing is different from mining with an SV2
pool: the same job builder, the same version rolling (mask `0x1fffe000`), the
same ASIC driver, the same result handling.

To get there, the miner builds the coinbase transaction itself:

- **Input:** the null input of a coinbase, with a scriptSig of
  - the block height as BIP 34 requires (`OP_1`…`OP_16` for heights up to
    16, a sign byte where the top bit is set),
  - the tag `/nerd-os-rs/`,
  - 8 bytes of extranonce: 4 bytes fixed per miner (the last three bytes of
    its MAC address and the pool slot, so two miners paying to the same
    address never do the same work) and 4 bytes the job builder rolls.
- **Outputs:** the whole `coinbasevalue` (block subsidy plus all fees) to
  your payout address, and the template's `default_witness_commitment` (the
  SegWit commitment, BIP 141) as a second, zero-value output.

The coinbase is split right before the extranonce: everything before it
becomes the job's coinbase prefix, everything after it the suffix, exactly
the shape an SV2 pool would send.

The **merkle branches** come from the transaction IDs in the template: the
hashes the coinbase has to be combined with, level by level, to reach the
merkle root. A block of 4,000 transactions needs 12 of them.

Version, previous block hash, `bits` and `curtime` come straight from the
template.

### When a share is found

The job pipeline filters ASIC results by a "pool difficulty". For solo
mining that is the network difficulty, so practically only results that
could be a block reach the solo mining code. One exception is the
**suggested difficulty** setting, used as a floor: on regtest or testnet
almost every result would otherwise be a block.

A result that reaches the code is rebuilt into a full block header: the
coinbase with the result's extranonce, the merkle root, the rolled version,
the time and the nonce. If its hash really meets the network target, the
block is sent to the node with `submitblock`. The node checks it and, if
valid, broadcasts it.

A full block is up to ~4 MB, and as hex for the RPC call twice that. The
miner never builds it in memory: it streams the hex straight from the
template's transactions to the network connection in 4 KB pieces.

### Receiving the template

The template is read with a **streaming JSON parser**, as it arrives over
the network. The parser keeps only what it needs (version, previous block
hash, bits, time, height, coinbase value, witness commitment, and per
transaction its ID and raw data) and skips everything else. The transaction
hex is decoded to bytes on the fly, so the 4 to 8 MB of JSON never exist in
memory at once; what stays is the raw transaction data, up to ~4 MB.

On the miner this takes **11 to 14 seconds** for a mainnet template: about
9 to 10 seconds of network transfer and about 2.5 seconds of parsing. A PC
does the same in 40 ms. The microcontroller is the limit here, not the node.

### Bridging those seconds with an empty block

Twelve seconds matter after a new block: work on the old block is worthless
from that moment on. So the miner does what pools do. The moment it learns
about a new block, it immediately starts mining an **empty block** on top of
it: only the coinbase, no transactions. It needs very little for that:

- the new block hash (from `waitfornewblock`),
- the next height and difficulty (from `getmininginfo`),
- the version and time of the previous template,
- the block subsidy, which the miner computes itself (50 BTC halved every
  210,000 blocks; every 150 blocks on regtest).

A few hundred milliseconds later, the ASICs hash on the new block. When the
full template has been read, it replaces the empty job. A block found in
between is valid; it just carries no transaction fees.

The miner does not wait for new blocks by asking repeatedly. It calls
`waitfornewblock`, and the node answers the moment a block arrives. We
measured **172 ms** from the node seeing a new mainnet block to the empty job
going to the ASICs. The call ends after one second without a block and
starts again, so stopping, pausing and updates react quickly. On nodes
older than 29, the miner asks for the best block hash every two seconds
instead, and has no empty job.

The miner reads **one template per block**. It does not fetch a fresh one
in between to pick up new transactions. This keeps only one template in
memory, and the miner never sits in the middle of a 12-second download when
the next block arrives. The price is that transactions arriving after a
block wait for the next one.

### Making sure the coinbase is right

A bug in the coinbase could send your block reward somewhere else. So every
solo mining job goes through the **coinbase verification** that the firmware
also uses for pools. It decodes the coinbase of the job as a pool's job
would be decoded, finds the outputs, and checks that your address is paid.
For solo mining the check is the strictest one, and always on: the whole
coinbase value must go to your address. If it does not, the pool is blocked
and the miner does not mine on it.

What makes this a real safety net: the verification decodes your address
with its own decoder, independent of the code that builds the coinbase. A
mistake in one of them shows up as a mismatch, and a test makes sure both
give the same result for every address type of every Bitcoin network.

### Staying healthy

- **The watchdog** restarts a miner whose pool stops answering. A node
  answers no shares, so for solo mining every answer to the long poll counts
  as a sign of life. If the node stops answering, the miner restarts after
  one to two hours, as with a silent pool.
- **A stuck node**, one that answers but has no new block for **2 hours**
  (no peers, a stalled sync), ends the connection. The miner reconnects, or
  fails over to the other pool if there is one. On mainnet a 2-hour gap
  happens by chance about once in three years, and then it only costs a
  reconnect.
- **A node that is unreachable** ends the connection within a second, and
  the dashboard shows the pool as not connected.
- **GitHub updates** need 3 MB of PSRAM for the web interface image. Before
  downloading, the update puts solo mining on hold: the template is freed,
  including one still being read, and no new one is read until the update
  ends.

## Limits

| | |
|---|---|
| Block template size | One template in memory, up to the largest possible block (~4 MB of transaction data, 8 MB of JSON). Tested with 3.67 MB. |
| Time per template | 11–14 s on mainnet, 20 s for a maximally full block. Bridged by the empty block. |
| Fees | A block found in the first seconds after a new block is empty (no fees). Transactions that arrive after a block are not in the miner's block until the next one. |
| Networks | Bitcoin only: mainnet, testnet, signet, regtest. Other SHA-256 coins differ in more than the address format (subsidy, version bits, no SegWit) and are not supported. |
| Node version | Bitcoin Core 29+ for the empty block and the instant block notice; older versions poll every 2 s and have no empty block. |
| Transport | Plain HTTP. Use a restricted RPC user (see above) and keep the node in your LAN. |
| Statistics | There are no accepted or rejected shares: nobody accepts them. The dashboard shows the node's last block instead. |
| Payout | The whole block reward goes to one address. There is no pool and no pool fee, and no reward at all unless the miner finds a block. |

## How we validated it

A solo miner might run for years without finding a block, and then
everything has to be right the first time. We could not wait for a real
mainnet block, so we tested every part on its own, and then the whole chain
against real mainnet data.

**1. A prototype on a PC.** Before any firmware code, a small program mined
real blocks on a regtest node (a private Bitcoin network where blocks are
easy). It used the same code that later went into the firmware and mined
blocks at heights 2 to 21, which covers the special encoding of small
heights, with 0 to 200 transactions each. The node accepted every block,
and the coinbase paid the subsidy plus exactly the fees.

**2. Unit tests on the host.** These cover:
- the height encoding, merkle branches for 0 to 8 transactions, targets,
  coinbase layout and every address type;
- the streaming parser against a full JSON parser, cut into pieces of every
  size;
- the client against a simulated node: one template per block, the empty
  job, long polling, the hold during updates, the stuck node rule, and the
  chunked upload of a block.

**3. The miner on regtest.** A Q1373 miner mined against regtest
nodes running Bitcoin Core 25.1 and 31.0. It mined blocks with and without
transactions, survived the node going away and coming back, and showed the
empty job and the fallback for older nodes.

**4. The largest possible block.** Normal transactions don't fill a block to
the byte limit; witness data does, as during an inscription wave. So we
filled the regtest mempool with 1,400 transactions that each carry a
~3.1 KB witness script (six 520-byte data pushes, no signature needed). The
template was 7.66 MB of JSON with 1,131 transactions. The miner read it in
20 seconds and found a block of **3,670,366 bytes and 3,990,013 weight units**
(the limit is 4,000,000), which the node accepted. Its coinbase paid the
subsidy plus exactly the template's fees, and the miner always had at
least 3 MB of memory left. The script that fills the mempool is
`tools/gbt/fill_mempool.py`.

**5. Real mainnet consensus, without real proof of work.** Bitcoin Core can
check a block without its proof of work: `getblocktemplate` in
`"proposal"` mode (BIP 23) runs every consensus check except the hash
against the difficulty. That gives the real verdict of mainnet on blocks
the miner builds:
- A block built by the firmware's code on a PC, from a mainnet template
  with 2,635 transactions, passed.
- The same block with one byte of the merkle root changed was rejected
  (`bad-txnmrklroot`), and with wrong difficulty bits too (`bad-diffbits`).
  So the check is real.
- A full-size block sent with `submitblock` was decoded completely by the
  node and refused only for its hash (`high-hash`), which shows the streamed
  upload arrives intact.

**6. The proposal proxy: the miner against mainnet.** A small proxy (about a
hundred lines of Python, `tools/gbt/proposal_proxy.py`) sits between the
miner and a mainnet node:
- It passes `getblocktemplate` and `getmininginfo` through, but replaces the
  difficulty with a very easy one. The miner then "finds blocks" on real
  mainnet templates every few minutes.
- It never forwards `submitblock`. It puts the real difficulty back into the
  block header and sends the block to the node as a proposal instead, then
  returns the node's verdict to the miner.
- Everything else (`waitfornewblock` and so on) passes through unchanged.

Over two real mainnet block changes, the miner found ten such blocks: nine
full blocks of 1.69 to 1.74 MB with 1,922 to 2,694 transactions, and one
empty block found right after a block change. Mainnet's verdict on all ten
was **valid**. That covers the coinbase, all the real transactions, the
witness commitment, version rolling, the extranonce, the empty block and
the upload, everything except a real proof of work.

**7. Long runs.** Solo mining as the only pool ran past one hour without a
watchdog restart, and survived a failed GitHub update (the template was
freed within a second). On mainnet the miner has mined across many block
changes since.

What remains untested is the one thing nobody can arrange: a real mainnet
block found by the miner. It would take exactly the path tested in steps 4
to 6.

## Where the code is

| File | What it does |
|---|---|
| `components/rust_core/src/pool/gbt.rs` | coinbase, merkle branches, header, block, payout addresses |
| `components/rust_core/src/pool/gbt_parse.rs` | the streaming template parser |
| `components/rust_core/src/pool/gbt_client.rs` | the RPC loop: long polling, the empty block, shares, `submitblock` |
| `components/rust_core/src/pool/manager.rs` | the connection to the pool manager, the job hook, the coinbase verification |
| `components/rust_core/examples/gbt_regtest.rs` | the PC prototype that mines on a regtest node |
| `tools/gbt/fill_mempool.py` | fills a regtest mempool for a maximally full block |
| `tools/gbt/proposal_proxy.py` | the proposal proxy: the miner's blocks checked by a mainnet node |
