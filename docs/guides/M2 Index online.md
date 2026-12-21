# M2 Index online (phase 1)

> How-to notes, not decisions. `CLAUDE.md`, `docs/database-schema.md` and the GitHub issues win over this file. `OP_RETURN` is never indexed, and no amounts or balances are ever stored.

Goal of the milestone: read every block from your own node and fill the index tables, in a way that survives a crash and a reorg.

Order: #6 to #10 get blocks in. #11 and #12 turn them into rows. #13 to #16 make it safe, fast and live. #17 to #19 prove it. #58 then moves the index to schema v3. Everything before it uses the v2 tables (`docs/database-schema-v2.md`).

---

## #6 Setup: archival node and regtest fixture

**Why.** Everything after this is tested against one small chain that is identical on every machine. Nobody waits for a mainnet sync to write code.

**Idea.** Mine the chain once, dump the raw blocks to `fixtures/regtest.hex`, commit that file. Anyone can then load the same blocks into a fresh node, so hashes never change between machines.

**Steps**

1. Put Bitcoin Core (`bitcoind`, `bitcoin-cli`) in your PATH, and install `jq`.
2. Add `.regtest/` to `.gitignore`.
3. Create the two scripts below and `chmod +x` them.
4. Run `scripts/fixture-build.sh` once and commit `fixtures/regtest.hex` (about 65 KB, 118 blocks).
5. Run `scripts/regtest-up.sh` whenever you need the node.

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

**Mainnet node.** Not needed before #17. Start its sync early though: non-pruned, on a disk with at least 1 TB free, plus separate room for our index.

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
- Tests that need the node get `#[ignore]`, so CI stays green. Run them with `cargo test -- --ignored`.

**Rust you learn:** `std::net`, `Read` and `Write`, `?` with `#[from]`, `thiserror` in libraries, `anyhow` in binaries only.

**Done when** the handshake works against `regtest-up.sh`, and the fake peer test returns `BadMagic`.

---

## #9 Header sync into blocks DB

**Why.** Headers are tiny and give you the full list of block hashes. #10 needs that list to ask for blocks.

**Steps**

1. In `index`, add a struct that opens the `blocks` table.
2. Write the genesis row at height 0 yourself (`genesis_block(network)`), the node never sends it.
3. Send `GetHeaders` with locator `[your tip hash, genesis hash]`. You get up to 2000 headers.
4. Check each header's `prev_blockhash` is the hash before it. If not, return an error.
5. Write one batch per transaction, commit, repeat until the reply is empty.

```rust
pub struct Databases<'e> {
    pub blocks: Database<'e, Bytes, Bytes>,
}

impl<'e> Databases<'e> {
    pub fn open(env: &'e Env) -> heed::Result<Self> {
        let wtxn = env.write_txn()?;
        let blocks = env
            .create_databases_and_commit(wtxn, |opener, wtxn| {
                opener
                    .create_database::<Bytes, Bytes>(wtxn, Some("blocks"))
                    .map(CommitOrAbort::<_, ()>::Commit)
            })?
            .unwrap_commit();
        Ok(Self { blocks })
    }
}
```

**Traps**

- In heed 0.23 a `Database` borrows the `Env`, so you can't keep both in the same struct. Keep `Env` outside and pass `&env`.
- Store `hash.to_byte_array()`. That is the raw order the schema wants. `to_string()` is the reversed one you see in explorers.
- `blocks` will now be ahead of the rest of the index. The last row of `blocks` is **not** "last indexed height". #13 stores that separately.
- Dropping a write txn without `commit()` throws the writes away. Write a test for it, it's a good way to trust LMDB.

**Done when** every row matches `bitcoin-cli getblockhash <height>` on regtest, and running it twice changes nothing.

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

## #11 Output path: interning and addr_out

**Why.** This creates the addresses and their "birth" rows. After it, you can already list everything an address ever received.

**Steps, per output (skip `OP_RETURN`)**

1. Hash the scriptPubKey with SHA256, look it up in `addr_dict`.
2. Not there: take the next id, write `addr_dict` and `addr_rev`.
3. Write the `addr_out` row: coinbase flag set, `spent_at: None`.
4. Push the `addr_id` to this tx's `tx_edges` outputs, in vout order.
5. Add `outpoint -> (addr_id, height, tx_index)` to the UTXO map (a plain `HashMap` for now, #12 makes it real).

Also write the `tx` row (`txid -> height, tx_index`) once per tx.

**Traps**

- Next id = last key in `addr_rev` + 1, or 0 if empty. No extra counter needed.
- A write txn sees its own writes, so an address seen twice in the same block is found the second time.
- `OP_RETURN` outputs are not addresses: no id, no `addr_out` row, no `tx_edges` entry, no UTXO entry. So position in the `tx_edges` list is **not** the vout. The vout is in the `addr_out` key.
- No amounts anywhere, the UTXO map included.
- Two pairs of old coinbase txs on mainnet share a txid (blocks 91722/91880 and 91812/91842). The later one wins, like in Core.

**Rust you learn:** the `HashMap` entry API, borrowing vs cloning a script, writing several tables in one txn.

**Done when** the fixture gives the expected `addr_out` rows, `tx_edges` outputs, and the address paid twice in one tx has two rows with one id.

---

## #12 Input path and UTXO map

**Why.** This is the other half: it marks coins as spent and links each tx to where its coins came from. It is also the part that decides how fast the full sync is.

**Steps, per input (skip coinbase)**

1. Take the previous outpoint out of the UTXO map. Missing means a bug: return an error, never skip.
2. Set `spent_at` on that coin's `addr_out` row.
3. Push `(addr_id, prev_height, prev_tx_index, prev_vout)` to this tx's `tx_edges` inputs.
4. Write the finished `tx_edges` row.

**UTXO map on disk**

- Its own LMDB env, key = txid + vout (36 B), value = addr_id, height, tx_index (16 B).
- A `HashMap` in front as a write-back cache. New coins stay in RAM and only reach the disk when the cache is flushed. Most young coins are spent before that and never touch the disk, which is the whole win.

**Traps**

- Process outputs of a tx before the next tx's inputs, so a spend in the same block just works. The fixture has one.
- Spends hit old rows all over the tree. Collect the batch's `addr_out` writes in a `BTreeMap` and write them in key order.
- You don't need to read the old row to rewrite it: coinbase is simply `tx_index == 0`.
- Removing a coin that is on disk needs a "deleted" marker in the cache until the next flush.

**Rust you learn:** caches, `Option::take`, who owns an evicted value, two envs side by side.

**Done when** the fixture gives the expected `spent_at` values and `tx_edges` inputs, and the cache hit rate is logged.

---

## #13 Checkpointed commits and resume

**Why.** A full sync takes a long time. A crash or Ctrl+C must cost you minutes, not days.

**Steps**

1. Commit every N blocks (start with 1000 early on, less for big blocks; counting txs is better than counting blocks).
2. In the same txn as the rows, write `indexed_height` in the `metadata` table.
3. On start, continue from `indexed_height + 1`.
4. Ctrl+C: the `ctrlc` crate sets an `AtomicBool`. The loop checks it between blocks, commits and exits.

**The big trap: two envs can't commit together.** Index and UTXO map are separate, so a crash can land between the two commits. Rule:

- Always commit the index first, then the UTXO map. Each stores its own height.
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

**Why.** Sometimes the last block or two get replaced. The index must take them back cleanly.

**Steps to roll back one block**

1. Walk its `tx_edges` rows, last tx first.
2. For each input: set `spent_at` back to `None`, put the coin back in the UTXO map.
3. For each output: delete the `addr_out` row, remove the coin from the UTXO map. Get the vouts from the `addr_out` keys, `tx_edges` doesn't have them.
4. Delete the `tx`, `tx_edges` and `blocks` rows, lower `indexed_height`.

**What to keep in the undo record.** `tx_edges` already has almost everything. It lacks the block's own txids, and for each spent coin its txid. Store just that, for the last 100 or so blocks, and delete older records.

**Detecting a reorg.** The new header's `prev_blockhash` is not our tip hash. Walk back until the hashes match: that is the fork point. Roll back to it, then ingest the new branch.

**Traps**

- Leave interned ids alone. An address from a rolled back block keeps its id, ids are never reused.
- Last tx first matters, because of spends inside the same block.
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

1. Wait for the mainnet node to finish syncing. Run the ingester on the same machine, index on an SSD.
2. First run to height 200,000. Extrapolate nothing from it except that it works.
3. Then the full run. Log per 10,000 blocks: time, blocks/s, cache hit rate, index size.
4. Check: `indexed_height` equals the node's tip, and 20 random txs match the node (positions, addresses, spent or not).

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

**Why.** Proves #15 and #16 together, on a real node changing its mind.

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
4. Compare its rows with a fresh index built from the node's current chain.

**Trap.** Addresses that only existed in the replaced blocks still have ids, so ids can differ from the fresh index. Compare by script, not by id.

**Done when** both match, for a reorg of 1 block and of 3.

---

## #58 Migrate the index to schema v3

**Why.** v3 is the index we keep: which addresses exist, when each first appeared, and which addresses each tx links. Nothing else.

Spec: `docs/database-schema.md`. The steps are in the issue. Do it last, once the v2 pipeline works end to end.

**Done when** the fixture gives the expected `links`, `threads` and `blocks` rows, the v2 tables are gone, and `docs/database-schema-v2.md` is deleted.
