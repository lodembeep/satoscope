# M3 Rollups and clusters (phase 2)

Goal of the milestone: turn billions of rows into something a map can draw. Rollups summarise activity per time bucket, clusters group addresses that belong together.

All of it is derived data. You can delete these tables and rebuild them, so get them right, not perfect.

Order: settle #20 to #22, then #23, #24, #26, #28, #27, #29, #25, #30.

---

## #20 Decision: base bucket, one day or one block

**What depends on it.** The key of every rollup table, and the smallest step of the time slider.

| | One day | One block |
|---|---|---|
| Size | Small | Much bigger |
| Slider | Day steps | Block steps |
| Detail inside a day | Read it from `addr_out` | Already there |

**Suggestion:** one day. The raw tables already have block precision when someone zooms in.

**Settle at the same time**

- Block times can go backwards. Use `bucket = max(previous bucket, header_time / 86400)`, so a bucket never reopens once closed.
- Key order. The map asks "everything in this time window", so the key should start with the bucket: `(bucket, id)`.

**Done when** the choice and the reason are written in `docs/database-schema.md`.

---

## #21 Decision: edge attribution, proportional or with change detection

**The problem.** A tx has many inputs and many outputs, and nothing says who paid whom.

- **Proportional:** each input pays each output in proportion to its share. Simple, always adds up, never a guess.
- **Change detection:** guess which output is change and drop it. Cleaner picture, but wrong guesses are invisible.

**Suggestion:** proportional first. Change detection can come later as an extra view.

**Settle at the same time:** a tx with 1000 inputs and 1000 outputs makes a million edges. Inputs of one tx usually end up in one cluster, so computing edges between clusters instead of addresses removes most of that. Set a cap for the rest.

**Done when** the rule, the cap and what happens above it are written down.

---

## #22 Decision: CoinJoin filtering aggressiveness

**The problem.** Clustering assumes inputs spent together share an owner. CoinJoins break that on purpose.

The two mistakes are not equal:

- Skip a normal tx: two wallets of one owner stay separate. Minor, and another tx will often join them.
- Miss a CoinJoin: strangers get merged into one fake whale, forever.

**Suggestion:** be strict. Skip clustering when at least 5 outputs have the same value and there are at least that many inputs. Tune it on real samples.

**Done when** the rule is written as one sentence someone can code from.

---

## #23 Base-bucket rollups per address

**Why.** Balance and activity per address per day, without rereading its whole history.

**Record:** received, sent, tx count, closing balance (`u64`, `u64`, `u32`, `u64`, big endian like the rest).

**Steps**

1. During ingest you know every amount: outputs carry it, spent coins have it in the UTXO map (#11).
2. Collect the current bucket in a `BTreeMap<AddrId, Rollup>`.
3. When the bucket changes, write it out and start a new one.
4. Keep a small summary per address: first seen, last active, current balance. It gives you the opening balance of the next bucket, and the map needs it later.

**Traps**

- An address used in three inputs of one tx counts as one tx. Collect the ids of a tx in a set first.
- `BTreeMap` writes in sorted order, which LMDB likes. `HashMap` order is random.
- Use `checked_add` and `checked_sub`. A negative balance is always a bug, so make it loud.
- A reorg can touch an open bucket. Simplest: only write buckets older than the undo window.

**Done when** the rollups match a slow brute force recompute on the fixture.

---

## #24 Coarser levels: week, month, year

**Why.** Zoomed out over 15 years, nobody needs days.

**Steps**

1. One function `merge(iter of rollups) -> rollup`: sum received, sent and tx count, take the **last** closing balance.
2. One enum `Level { Day, Week, Month, Year }` with a method that maps a day to its bucket.
3. Build each level from the one below. Weeks don't fit in months, so build months from days.

**Traps**

- Months and years need a real calendar (the `time` or `jiff` crate), not 30 and 365.
- Adding up closing balances is the classic mistake.

**Rust you learn:** `Iterator`, `fold`, writing the logic once for all levels.

**Done when** for every address, each level's totals equal the sum of its days.

---

## #25 Edge aggregation

**Why.** These are the lines on the map: who sent how much to whom, per bucket.

**Steps**

1. For one tx: total each source's input value, total each target's output value.
2. Share of source `s` in output `o`: `o * s / total_in`, computed in `u128`.
3. Rounding loses a few sats. Give the leftovers to the largest source, so each output adds up exactly.
4. Add up per (source, target, bucket) and write.

**Traps**

- `u64 * u64` overflows here. Go through `u128`, then `u64::try_from`.
- No floats. They won't add up, and results will differ between machines.
- Shares add up to the outputs, not the inputs. The difference is the fee.
- Coinbase has no source. Use a reserved id for "newly mined".
- Run it after clustering if #21 chose cluster edges.

**Done when** on every fixture tx, the edges into an output add up to exactly its value.

---

## #26 Miner tagging

**Why.** Miners are where coins enter the map. They get their own colour.

**Steps**

1. Add a flags byte to the address summary from #23, with a `MINER` bit.
2. Set it when an address receives a coinbase output with value above 0.
3. A cluster is a miner if any of its addresses is.

**Trap.** Modern coinbase txs have a zero value `OP_RETURN` output. Don't tag that one.

**Done when** every address paid by a coinbase in the fixture is tagged, and nothing else is.

---

## #27 Union-find clustering

**Why.** One owner has many addresses. Grouping the ones that spend together shows real whales instead of dust.

**The structure.** A `Vec<u32>` where `parent[id]` points to another member of the group. The root points to itself.

- `find(id)`: follow parents to the root, shortening the path on the way.
- `union(a, b)`: find both roots, point one at the other.

**Steps**

1. Write `find` and `union` alone, with tests, no Bitcoin in sight.
2. For each tx in `tx_edges` that #28 doesn't reject, union all its input addresses.
3. At the end write `addr_id -> cluster_id`, and the reverse table `(cluster_id, addr_id)` so #31 can list members.

**Traps**

- Always make the **smaller** id the root. Then the cluster id is the smallest address in it, and the result never depends on processing order.
- Write `find` as a loop. Recursion will blow the stack.
- `u32` holds 4.2 billion ids. At 1.5 billion addresses that is 6 GB of RAM, with `u64` it's 12.
- New blocks can merge two clusters, so cluster ids can change. Recluster as a batch job, not per block.

**Rust you learn:** building a linked structure with indices in a `Vec`, where pointers would fight the borrow checker.

**Done when** the fixture clusters match sets you worked out by hand.

---

## #28 CoinJoin detector

**Why.** Protects #27 from merging strangers. See #22 for the rule.

**Steps**

1. A pure function: `fn is_likely_coinjoin(inputs: usize, output_values: &[u64]) -> bool`. No DB, no IO.
2. Count how often each output value appears, apply the rule.
3. A table of test cases: name, inputs, outputs, expected answer. Loop over it in one test.

**Samples to include:** a plain payment, a payment with change, an exchange batch payout, a consolidation, and real CoinJoins of a few types (Wasabi, Whirlpool, JoinMarket).

**Traps**

- `tx_edges` has no values, so run this during ingest and store one bit per tx, or rerun it from the blocks.
- Exchange payouts can have equal outputs, but usually few inputs. That's why the rule looks at both.

**Done when** all samples are classified correctly, and the count of skipped txs is logged.

---

## #29 Cluster rollups

**Why.** The zoomed out map shows clusters, so they need the same numbers as addresses.

**Steps**

1. Make the code from #23 and #24 generic over the id: a small trait implemented by `AddrId` and `ClusterId`.
2. Feed it cluster ids instead of address ids. Same code, second table.

**Traps**

- Don't just add up the members' rollups. A tx between two addresses of one cluster would count twice, and the transfer isn't real income. Net it out per tx.
- Keep `ClusterId` a separate type from `AddrId`, so mixing them up doesn't compile.

**Rust you learn:** traits as generic bounds, newtypes that stop real bugs.

**Done when** one implementation serves both, and the sum of all balances is the same at address and cluster level.

---

## #30 Determinism and profiling

**Why.** If two runs give different results, you can't trust or debug anything. And now is the time to find the slow part.

**Steps**

1. Build all derived tables twice, hash every row in key order, compare.
2. `cargo install flamegraph`, then `cargo flamegraph --release` on the rollup pass.
3. Find the widest box, fix that one thing, measure again.

**Traps**

- Different hashes? Look for a `HashMap` being iterated first. Its order changes on every run.
- Set `debug = true` in the release profile, or the flamegraph has no function names.

**Done when** the hashes are identical, and before and after flamegraphs are on the PR.
