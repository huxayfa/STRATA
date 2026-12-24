# STRATA — Cache Design and Writeback

## 1. Placement and correctness boundary

`BlockCache<D: BlockDevice>` (`src/cache.rs`) sits between `Fs` and the device.
It is a whole-block (4096-byte) cache of fixed capacity `cache_blocks` with
one of three replacement policies: **LRU** (default), **FIFO**, **CLOCK**
(second chance).

The key correctness rule is **dirty blocks are data blocks only**:

- Metadata mutations during a transaction go into the transaction-private
  overlay (`src/meta.rs`), not the cache.
- After the checkpoint, the overlay is installed into the cache as **clean**
  entries (`install_clean`), replacing any stale cached copy.
- File data writes go through `BlockCache::write_block`, marking the block
  dirty. Evicting a dirty block writes it back to its home LBA (no flush).
- `flush_dirty(tag)` writes all dirty blocks in ascending LBA order and then
  calls `device.flush(tag)` (used by `Fs::sync()` and `Fs::unmount()`).
  Before a transaction's commit barrier, `Fs` flushes dirty data via the same
  path with `FlushTag::Data`.

Consequently, **cache capacity, eviction order and writeback timing cannot
affect crash consistency**: data is always made durable before the metadata
transaction that references it commits; metadata durability comes from the
journal. This separation is intentional and is asserted by the crash matrix
with varied cache capacities.

## 2. Data structures and complexity

- `slots: Vec<Slot>` pre-allocated to capacity; `index: HashMap<u64, usize>`.
- **LRU**: doubly-linked list (`head`/`tail` indices). Hit moves slot to tail;
  eviction pops head. O(1) average per access.
- **FIFO**: same list, but hits do not move the slot. O(1).
- **CLOCK**: circular `ring` + `hand`; each slot has a `ref_bit` set on hit or
  insertion; the hand grants a second chance (clears bit) before evicting.
  O(1) amortized.
- Lookups use `HashMap` + raw slot indices, no `unsafe`.

## 3. Instrumentation (`CacheStats`)

| Counter | Meaning |
|---------|---------|
| `hits`, `misses` | read hits / device reads (write-allocate of an absent block counts as a miss) |
| `hit_rate` | `hits / (hits + misses)` |
| `evictions`, `dirty_evictions` | total evictions / evictions of dirty data blocks |
| `writes` | `write_block` calls (dirty or clean) |
| `flush_calls`, `blocks_written_by_flush` | `flush_dirty` calls and dirty blocks written by them |
| `blocks_written_by_eviction` | writebacks triggered by capacity pressure |
| `invalidations` | explicit `invalidate` calls |
| `dirty_high_water` | peak simultaneously dirty blocks |

Read/write amplification is computed from these plus `DeviceCounters`
(`reads`, `writes`, `bytes_read`, `bytes_written`, `flushes_by_tag`).

## 4. Measured behavior

See [`benchmarks.md`](benchmarks.md) and
[`../experiments/results/bench-cache-compare.json`](../experiments/results/bench-cache-compare.json).
The `cache-compare` experiment runs `read_rand_4k` (1024 iterations, 32-block
cache, 1024-block prepared file) for each policy × cold/warm:

| Policy | Warm | Hit rate | Misses | Evictions | p50 (µs) | p99 (µs) |
|--------|------|---------:|-------:|----------:|---------:|---------:|
| LRU | no | 0.8633 | 978 | 914 | 26.0 | 43.3 |
| LRU | yes | 0.8636 | 976 | 976 | 35.1 | 84.8 |
| FIFO | no | 0.8552 | 1036 | 972 | 18.5 | 32.1 |
| FIFO | yes | 0.8553 | 1035 | 1035 | 18.6 | 32.3 |
| CLOCK | no | 0.8630 | 980 | 916 | 22.3 | 38.6 |
| CLOCK | yes | 0.8639 | 974 | 974 | 15.9 | 63.3 |

Interpretation (honest): with a 32-block cache and uniformly random reads over
1024 blocks, most cache hits come from repeated metadata blocks (inode table)
rather than file data, so policy differences in hit rate are small (~0.85–0.86)
and latency ordering varies with host scheduling noise. The warm preparation
preloads only 32 of the 1024 data blocks, so it produces little benefit here;
with a cache ≥ working set, warm reads hit ~100%. The main measurable effect
of cache policies in this implementation is on dirty data writeback frequency
(`blocks_written_by_eviction`) in write-heavy workloads, not on uniform random
read hit rate. Raw per-run samples and environment metadata are in
`experiments/results/`.

## 5. Limitations

- Whole-block granularity: small random writes read-modify-write a 4096-byte
  block (write amplification).
- No read-ahead, no write coalescing across transactions beyond dirty-block
  ordering, no per-file eviction priority, no pinned blocks.
- One cache shared by data and clean metadata; `invalidate_cache()` drops all
  cached blocks (used by benchmarks for a cold-cache baseline).
