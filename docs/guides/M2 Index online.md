# M2 Index online (phase 1)

> How-to notes, not decisions. `CLAUDE.md`, `docs/database-schema.md` and the GitHub issues win over this file. `OP_RETURN` is never indexed, and no amounts or balances are ever stored.

Goal of the milestone: read every block from the network and fill the index tables, in a way that survives a crash and a reorg.

Order: #6 to #10 get blocks in. #11, #12 and #58 turn them into rows. #13 and #14 make it safe and fast. #17 and #18 prove it on mainnet. Reorgs (#15, #19) wait until after the first full sync.

---

## #6 Setup: the regtest fixture

**Why.** Everything after this is tested against one small chain that is identical on every machine. Nobody waits for a mainnet sync to write code.

**Idea.** Mine the chain once, dump the raw blocks to `fixtures/regtest.hex`, commit that file. Anyone can then load the same blocks into a throwaway regtest node, used by dev tests only, so hashes never change between machines. This node is never part of syncing.

**Steps**

1. For this dev fixture only, put Bitcoin Core (`bitcoind`, `bitcoin-cli`) in your PATH, and install `jq`.
2. Add `.regtest/` to `.gitignore`.
3. Create the two scripts below and `chmod +x` them.
4. Run `scripts/fixture-build.sh` once and commit `fixtures/regtest.hex` (about 65 KB, 118 blocks).
5. Run `scripts/regtest-up.sh` whenever a dev test needs the fixture.

`scripts/fixture-build.sh`

```bash
#!/usr/bin/env bash
# Mines the reference chain once and dumps it to fixtures/regtest.hex,
# one raw block per line, heights 1 to tip. Run it only to change the fixture.
set -euo pipefail
cd "$(dirname "$0")/.."

DIR=$(mktemp -d)
cli() { bitcoin-cli -regtest -datadir="$DIR" -rpcport=18543 "$@"; }
trap 'cli stop >/dev/null 2>&1 || true; sleep 2; rm -rf "$DIR"' EXIT

bitcoind -regtest -datadir="$DIR" -rpcport=18543 -listen=0 -fallbackfee=0.0001 -daemonwait >/dev/null
cli createwallet fixture >/dev/null

MINER=$(cli getnewaddress)
ALICE=$(cli getnewaddress)
BOB=$(cli getnewaddress)
mine() { cli generatetoaddress "$1" "$MINER" >/dev/null; }

mine 110

# Spend in the same block as its output: the second tx spends the first one.
A=$(cli sendtoaddress "$ALICE" 10)
VOUT=$(cli getrawtransaction "$A" 1 | jq ".vout[] | select(.scriptPubKey.address == \"$ALICE\") | .n")
RAW=$(cli createrawtransaction "[{\"txid\":\"$A\",\"vout\":$VOUT}]" "[{\"$BOB\":9.999}]")
cli sendrawtransaction "$(cli signrawtransactionwithwallet "$RAW" | jq -r .hex)" >/dev/null
mine 1

# One address paid twice in one tx: the change goes back to the paid address.
cli -named send outputs="{\"$ALICE\":5}" options="{\"change_address\":\"$ALICE\"}" >/dev/null
mine 1

# OP_RETURN output.
cli -named send outputs='{"data":"7361746f73636f7065"}' >/dev/null
mine 1

# Many inputs, one output.
cli sendall "[\"$BOB\"]" >/dev/null
mine 5

TIP=$(cli getblockcount)
mkdir -p fixtures
for h in $(seq 1 "$TIP"); do
  cli getblock "$(cli getblockhash "$h")" 0
done > fixtures/regtest.hex

echo "wrote $TIP blocks, tip $(cli getbestblockhash)"
```

`scripts/regtest-up.sh`

```bash
#!/usr/bin/env bash
# Starts a regtest node and loads the reference chain into it.
set -euo pipefail
cd "$(dirname "$0")/.."

DIR="$PWD/.regtest"
cli() { bitcoin-cli -regtest -datadir="$DIR" "$@"; }

cli stop >/dev/null 2>&1 && sleep 2 || true
rm -rf "$DIR" && mkdir -p "$DIR"

bitcoind -regtest -datadir="$DIR" -listen=1 -bind=127.0.0.1 -daemonwait >/dev/null

while read -r block; do
  echo "$block" | cli -stdin submitblock >/dev/null
done < fixtures/regtest.hex

echo "height $(cli getblockcount), tip $(cli getbestblockhash), P2P on 127.0.0.1:18444"
```

**Mainnet peers.** Not needed before #17. There is no node of our own: the full sync reads from public peers taken from Bitcoin Core's DNS seeds (see `CLAUDE.md`). Plan a disk for our index.

**Traps**

- Running `fixture-build.sh` again makes a different chain (new keys, new times). Only do it on purpose.
- `regtest-up.sh` wipes `.regtest/` every time. That is the point.

**Done when** `scripts/regtest-up.sh` prints the same height and tip hash on two different machines.

---

## #7 BlockSource trait

**Why.** The ingest code should not care whether blocks come from a file or from the network. Tests use the file, production uses P2P, same code in between.

**Steps**

1. In `crates/ingest/Cargo.toml`: `bitcoin = "0.32"`, `thiserror = "2"`, `codec = { path = "../codec" }`.
2. Write the trait in `src/source.rs`.
3. Write `FixtureSource` in `src/fixture.rs`: read the file, decode each line, hand out blocks in order.
4. Write one function that takes any source and counts blocks and txs. Test it on the fixture.

```rust
pub trait BlockSource {
    type Error: std::error::Error + Send + Sync + 'static;

    /// Returns the next block in height order, or `None` at the tip.
    fn next_block(&mut self) -> Result<Option<(Height, Block)>, Self::Error>;
}

pub fn count<S: BlockSource>(source: &mut S) -> Result<(u32, usize), S::Error> {
    let mut txs = 0;
    let mut tip = 0;
    while let Some((height, block)) = source.next_block()? {
        tip = height.0;
        txs += block.txdata.len();
    }
    Ok((tip, txs))
}
```

Decoding a line: `bitcoin::consensus::encode::deserialize_hex::<Block>(line)`. Line 1 is height 1.

**Rust you learn**

- Associated type (`type Error`): each source has its own error, and the caller still knows which.
- Generics (`S: BlockSource`) are resolved at compile time. `dyn BlockSource` decides at runtime and forces one error type. Use generics here.
- `collect::<Result<Vec<_>, _>>()` stops at the first bad line.

**Traps**

- The genesis block is not in the fixture. Its output can't be spent, so ingest starts at height 1.
- Put the line number in the parse error, otherwise a bad fixture is painful to debug.

**Done when** `count` returns 118 blocks and 123 txs on the fixture, and a garbage line gives an error naming the line.

---

## #8 P2P handshake

**Why.** Before a node gives you anything, both sides swap `version` and `verack`. This issue builds the connection that #9, #10 and #16 reuse.

**Steps**

1. Open a `TcpStream`, set a read timeout (30 s).
2. `try_clone()` it: wrap one half in a `BufReader` for reading, keep the other for writing.
3. Write `send(NetworkMessage)` and `receive() -> NetworkMessage`.
4. In `receive`, check the magic, and answer `Ping` with `Pong` right there so no caller has to think about it.
5. Handshake: send `version`, then loop until you have seen both their `version` (reply `verack`) and their `verack`. Ignore anything else.

```rust
pub struct Connection {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    magic: Magic,
}

#[derive(Debug, thiserror::Error)]
pub enum P2pError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed message: {0}")]
    Decode(#[from] encode::Error),
    #[error("wrong network: expected magic {expected}, got {actual}")]
    BadMagic { expected: Magic, actual: Magic },
}

// send
let bytes = encode::serialize(&RawNetworkMessage::new(self.magic, message));
self.writer.write_all(&bytes)?;

// receive
let raw = RawNetworkMessage::consensus_decode(&mut self.reader)?;
```

**Traps**

- **Set `version.version = 70016`.** `VersionMessage::new` announces 70001. Core then sends an old `alert` message that rust-bitcoin can't parse, and you get "extra bytes after network message payload" with no hint why.
- If you use the wrong magic, Core just hangs up, so you see an EOF and not `BadMagic`. To test `BadMagic`, start a `TcpListener` in a thread and make it answer with mainnet magic.
- Tests that need the regtest fixture get `#[ignore]`, so CI stays green. Run them with `cargo test -- --ignored`.

**Rust you learn:** `std::net`, `Read` and `Write`, `?` with `#[from]`, `thiserror` in libraries, `anyhow` in binaries only.

**Done when** the handshake works against `regtest-up.sh`, and the fake peer test returns `BadMagic`.

---

## #9 Header sync

**Why.** Headers are tiny and give you the full list of block hashes. #10 needs that list to ask for blocks.

**Steps**

1. Start the list with the genesis hash, a peer never sends it.
2. Send `GetHeaders` with your tip hash as locator. You get up to 2000 headers.
3. Add their hashes to the list, repeat until the reply is empty.

The list stays in memory. The `blocks` row is written by #11, because it holds the block's first `addr_id`.

**Trap.** `to_string()` gives the reversed hash you see in explorers. The schema wants `hash.to_byte_array()`, the raw order.

**Done when** the list ends at the height the peer announced in its `version` message.

---

## #10 Pipelined block fetch

**Why.** Asking for one block, waiting, then asking for the next wastes a round trip each time. Keep several requests in flight instead. On the small test chain this was already about 3 times faster.

**Steps**

1. `P2pSource` holds the `Connection`, a queue of hashes to ask for, and a queue of hashes in flight.
2. On each `next_block`, top up: while fewer than N are in flight, pop a hash, add it to one `GetData`, push it to the in flight queue.
3. Read messages until a `Block` arrives. Check its hash equals the front of the queue. Pop and return it.
4. Implement `BlockSource` for it.
5. Log blocks per second and MB per second.

```rust
while self.in_flight.len() < self.window {
    let Some((height, hash)) = self.wanted.pop_front() else { break };
    batch.push(Inventory::WitnessBlock(hash));
    self.in_flight.push_back((height, hash));
}
if !batch.is_empty() {
    self.connection.send(NetworkMessage::GetData(batch))?;
}
```

**Traps**

- Ask for `WitnessBlock`, not `Block`, or you get blocks without witness data.
- Core stays silent when you ask for a block it doesn't have. The read timeout from #8 is what saves you.
- Don't send an empty `GetData`.
- Start with a window of 16. Full blocks are up to 4 MB each, so a huge window is just RAM.

**Done when** `count` from #7 gives the same result with `P2pSource` as with `FixtureSource`, and throughput is logged.

---

## #11 Output path: interning

**Why.** This creates the addresses. After it, you know every address and the block it first appeared in.

**Steps, per block:** append the `blocks` row, with the next free id as `first addr_id`.

**Steps, per output (skip `OP_RETURN`)**

1. Hash the scriptPubKey with SHA256, look it up in `addr_dict`.
2. Not there: take the next id, write it to `addr_dict`.
3. Add the id to this tx's output side, once.
4. Add `outpoint -> addr_id` to the UTXO map.

**Traps**

- Next id = number of `addr_dict` rows. No extra counter needed.
- A write txn sees its own writes, so an address seen twice in the same block is found the second time.
- `OP_RETURN` outputs are not addresses: no id, no row, no UTXO entry.
- No amounts anywhere, the UTXO map included.
- Two pairs of old coinbase txs on mainnet share a txid (blocks 91722/91880 and 91812/91842). The later one wins, like in Core.

**Rust you learn:** the `HashMap` entry API, borrowing vs cloning a script, writing several tables in one txn.

**Done when** the fixture gives the expected `blocks` rows and output addresses.

---

## #12 Input path and UTXO map

**Why.** This is the other half: it links each tx to the addresses its coins came from. It is also the part that decides how fast the full sync is.

**Steps, per tx**

1. For each input (skip coinbase), take the outpoint out of the UTXO map. Missing means a bug: return an error, never skip.
2. Add its address to this tx's input side, once.
3. Append the finished `links` row.
4. Add one `threads` row per address in the tx, even if it is on both sides.

**UTXO map on disk**

- Its own LMDB env, key = txid + vout (36 B), value = addr_id (4 B).
- A `HashMap` in front as a write-back cache. New coins stay in RAM and only reach the disk when the cache is flushed. Most young coins are spent before that and never touch the disk, which is the whole win.

**Traps**

- Process outputs of a tx before the next tx's inputs, so a spend in the same block just works.
- `threads` rows land all over the tree. Sort the batch by key before writing it.
- Removing a coin that is on disk needs a "deleted" marker in the cache until the next flush.

**Rust you learn:** caches, `Option::take`, who owns an evicted value, two envs side by side.

**Done when** the fixture gives the expected `links` and `threads` rows, and the cache hit rate is logged.

---

## #13 Checkpointed commits and resume

**Why.** A full sync takes a long time. A crash or Ctrl+C must cost you minutes, not days.

**Steps**

1. Commit every N blocks (start with 1000 early on, less for big blocks; counting txs is better than counting blocks).
2. The last `blocks` row is the last indexed height, because it is written in the same txn as the rest of the block.
3. On start, continue from the block after it.
4. Ctrl+C: the `ctrlc` crate sets an `AtomicBool`. The loop checks it between blocks, commits and exits.

**The big trap: two envs can't commit together.** Index and UTXO map are separate, so a crash can land between the two commits. Rule:

- Always commit the index first, then the UTXO map. The UTXO map stores its own height.
- On start, if the UTXO map is behind, replay the missing blocks into the UTXO map only. The ids already exist in `addr_dict`, so the result is exact.

**Also**

- Compare databases by walking their rows, not by comparing the `.mdb` files. Page layout differs even when the content is identical.
- Test the crash for real: a child process and `kill -9`, not a clean exit.

**Rust you learn:** `Drop`, `AtomicBool` with `Ordering`, signal handling.

**Done when** killing it at random points and restarting gives the same rows as one uninterrupted run.

---

## #14 Parallel parse, ordered writer

**Why.** LMDB allows one writer, but hashing txids and scripts can use every core.

**Steps**

1. Split the work in two: `prepare(block)` is pure CPU (txids, script hashes), `apply(prepared)` touches the DB.
2. Three stages with bounded `crossbeam-channel` queues between them: fetch, prepare, write.
3. In the prepare stage, take a batch of blocks and use `par_iter().map(prepare).collect::<Vec<_>>()`. Rayon keeps the order, so you don't need to sort anything.
4. Measure before and after, in `--release`.

**Traps**

- Use bounded channels. Unbounded ones will fill your RAM when the writer is slower, and it will be.
- A write txn can't move between threads. Keep the writer on one thread from start to end.
- If a thread fails, the others must stop. Dropping the channel ends is the clean way: `send` and `recv` then return an error.

**Rust you learn:** threads, channels, rayon, what `Send` and `Sync` really mean.

**Done when** the rows are identical to the single threaded run, and it is faster on a sample of real mainnet blocks.

---

## #15 Reorg undo records and rollback

Not needed for the first full sync. Do it after #17.

**Why.** Sometimes the last block or two get replaced. The index must take them back cleanly.

**Steps to roll back one block**

1. For each `links` row of the block, delete the `threads` row of every address in it.
2. Delete the block's `links` rows and its `blocks` row.
3. Remove the coins it created from the UTXO map, then put back the coins it spent that were created before it.

**What to keep in the undo record.** Only what the index lacks: the outpoints the block created, and the outpoint and `addr_id` of each coin it spent. Keep the last 100 or so blocks, delete older records.

**Detecting a reorg.** The new header's `prev_blockhash` is not our tip hash. Walk back until the hashes match: that is the fork point. Roll back to it, then ingest the new branch.

**Traps**

- Leave interned ids alone. An address from a rolled back block keeps its id, ids are never reused.
- A coin created and spent inside the block must not come back.
- **Settle first:** an address first seen in a rolled back block keeps its id, but `first addr_id` only finds the right block when ids follow chain order. After a reorg, those few ids point at the wrong first-seen block.
- Roll back index first, UTXO map second, and make it restartable like #13.

**Rust you learn:** modelling undo steps as an enum, and making `match` force you to handle each one.

**Done when** undo then redo of the last K blocks gives the same rows as before.

---

## #16 Tip follow on tokio

**Why.** After the big sync, new blocks should show up on their own. This is the first async code in the project, and it's a small one.

**Steps**

1. Catch up with the existing blocking code.
2. Open an async connection with `tokio::net::TcpStream`. Read 24 bytes of header, then the payload length it announces, then decode the whole buffer with rust-bitcoin.
3. Core announces a block with an `inv` message. On each one: sync headers, fetch, ingest.
4. LMDB writes block the thread, so run them in `tokio::task::spawn_blocking`.
5. Use `tokio::select!` to wait on messages and on Ctrl+C at once.

**Traps**

- Never treat the `inv` as "this is the next block". Just use it as a wake up, then ask for headers. That handles missed blocks and reorgs for free.
- Reconnect when the connection drops, then catch up again.
- `read_exact` inside `select!` can lose bytes when the other branch wins. Read in its own task and send messages over an `mpsc` channel.
- To test, mine with `bitcoin-cli -regtest -datadir=.regtest generatetodescriptor 1 "raw(51)"`.

**Rust you learn:** `async`/`await`, the runtime, `spawn_blocking`, why blocking in async is bad.

**Done when** a new regtest block is in the index within a second.

---

## #17 Test: full sync from genesis

**Why.** Regtest proves the logic. Only mainnet proves the speed, the disk and the weird old txs.

**Steps**

1. Put the index on an SSD. The peers are the public ones from the DNS seeds.
2. First run to height 10,000 (the last height argument of `index_chain`, see `README.md`). Extrapolate nothing from it except that it works.
3. Then the full run. Log per 10,000 blocks: time, blocks/s, cache hit rate, index size.
4. Check: the last `blocks` height equals the peers' tip, and 20 random txs match an explorer (positions, addresses on each side).

**Traps**

- Early blocks are nearly empty, so early speed means nothing.
- Never leave a read txn open during the sync. LMDB can't reuse old pages while one is open and the file balloons.

**Done when** it reaches the tip with the checks green. Post the numbers in the issue.

---

## #18 Test: kill mid-sync resumes cleanly

**Why.** #13 on regtest is a toy. Here the batches are big and the crash lands in ugly places.

**Steps**

1. Script: start the ingester, wait a random time, `kill -9`, restart. Twenty times.
2. Include kills during a commit and during a UTXO cache flush (log when they start so you can aim).
3. At a fixed height, hash all rows of every table and compare with a clean run.

**Done when** twenty kills later the hashes match the clean run.

---

## #19 Test: simulated reorg

**Why.** Proves #15 and #16 together, on the regtest fixture changing its mind (a dev test, not a sync).

**Steps**

1. Start from the fixture with the tip follower running.
2. Force a reorg. This replaces the last 3 blocks with 5 new ones:

```bash
cli() { bitcoin-cli -regtest -datadir=.regtest "$@"; }
TIP=$(cli getblockcount)
cli invalidateblock "$(cli getblockhash $((TIP - 2)))"
cli generatetodescriptor 5 "raw(52)"
```

3. Wait for the index to reach the new tip.
4. Compare its rows with a fresh index built from the fixture's current chain.

**Trap.** Addresses that only existed in the replaced blocks still have ids, so ids can differ from the fresh index. Compare by script, not by id.

**Done when** both match, for a reorg of 1 block and of 3.

---

## #58 Migrate the index to schema v3

**Why.** v3 is the index we keep: which addresses exist, when each first appeared, and which addresses each tx links. Nothing else.

Spec: `docs/database-schema.md`. Done before #13, so that checkpointing and rollback are only written once.

**Done when** the fixture gives the expected `links`, `threads` and `blocks` rows, the v2 tables are gone, the layout version is 3, and LMDB stats from a mainnet sample are in the issue.
