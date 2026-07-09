# felt-solver

A public, AGPL-3.0 postflop GTO solve HTTP service. This is the **only**
public repository in the Felt project — the AGPL-quarantine boundary. It
speaks to the rest of Felt exclusively over HTTP, per the mirrored API
contract in [`api/solver_api.yaml`](api/solver_api.yaml) (source of truth:
the private monorepo's `contracts/solver_api.yaml`). Nothing proprietary is
referenced here, and nothing here imports proprietary code.

## What this service is

An Axum/tokio HTTP wrapper around a vendored, patched fork of
[`b-inary/postflop-solver`](https://github.com/b-inary/postflop-solver) (see
[`vendor/postflop-solver/README.md`](vendor/postflop-solver/README.md) for
the fork's patch notes). Given a canonical poker "Spot" (position pair, stack
depth, board, action line), it either returns a cached `Solution` or enqueues
a real CFR (Counterfactual Regret Minimization) solve and returns a
`QueueStatus` to poll.

This service does not know anything about Felt's users, hands, or product
surfaces. It receives already-canonicalized inputs and returns solver output.
All state (position bucketing, range assignment beyond the v1 placeholder,
analysis, product features) lives in the private monorepo.

## AGPL-3.0 obligations

This program is licensed under the **GNU Affero General Public License v3.0
or later** (full text in [`LICENSE`](LICENSE)), inherited from
`postflop-solver`. In particular:

- If you modify this program and let others interact with it over a network
  (which is exactly what this service does), you must make the modified
  source available to those users under the same license (AGPL §13).
- This repository **is** that source availability: it is public, and its
  full history/modifications are here.
- Any deployment of this service (including Felt's own) must continue to
  point users at this repository (or an equivalent public fork) per AGPL §13.
- The private Felt monorepo talks to this service **only over HTTP**
  (per the mirrored contract) specifically so that AGPL's copyleft does not
  reach into proprietary code — network API boundaries are not "linking" for
  AGPL purposes the way embedding the library would be.

## Vendored solver library

- **Upstream**: [`b-inary/postflop-solver`](https://github.com/b-inary/postflop-solver), AGPL-3.0-or-later, development suspended October 2023.
- **Pinned commit**: [`9d1509fe5077d019825f833eed04b16d342dfda1`](https://github.com/b-inary/postflop-solver/commit/9d1509fe5077d019825f833eed04b16d342dfda1) (2023-10-01, "docs: update README" — the last commit before suspension).
- **Vendoring choice**: a full vendored fork subdirectory
  (`vendor/postflop-solver/`), not a Cargo git dependency with `rev = ...`.
  Chosen because the pin requires small source patches (below) to build on a
  current Rust toolchain — a git dependency would need those patches to live
  in a separate forked GitHub repo we'd have to maintain and keep in sync;
  vendoring keeps the patched source, its patch rationale, and this service
  in one auditable place, and matches how the AGPL "make source available"
  obligation is most directly satisfied (the modified source *is* checked in
  here). No floating branches: the vendored code is exactly upstream's pinned
  commit plus the three documented patches below.
- **Patches applied** (all behavior-preserving/additive; full detail in
  [`vendor/postflop-solver/README.md`](vendor/postflop-solver/README.md)):
  1. Dropped the `bincode` feature (on-disk persistence) entirely. v1 has no
     persistence requirement, and the floating `bincode 2.0.x` resolution no
     longer satisfies this crate's `Decode`/`Encode` trait bounds on a
     current toolchain.
  2. Wrapped three raw-pointer field accesses in explicit `&(...)` in
     `src/action_tree.rs`, per rustc's suggested fix for a now-deny-by-default
     lint. No behavior change.
  3. Added a public `PostFlopGame::current_pot()` accessor (`src/game/interpreter.rs`)
     returning the actual pot at the game's *current* node
     (`starting_pot + total_bet_amount().sum()`), as opposed to the existing
     `tree_config().starting_pot`, which is fixed at the tree's root and does
     not reflect any betting done while walking to a non-root node via
     `play`. Purely additive (new public method, no existing behavior
     changed); added because felt-solver's own bet/raise sizing labels
     (`solve.rs`) need the true node-relative pot, not the root pot, to
     report correct percent-of-pot bet/raise labels for non-empty `line`s.
  4. (Housekeeping, not required for the build to succeed) Removed the
     bincode-only `examples/file_io.rs` and applied `cargo fix` for 6
     `mismatched_lifetime_syntaxes` warnings. All upstream tests still pass.
- The vendored crate is intentionally **excluded** from this repo's Cargo
  workspace (see root `Cargo.toml`) so that `cargo clippy -D warnings` (our
  CI lint gate) only lints felt-solver's own code, not upstream's.

## Endpoints

Per [`api/solver_api.yaml`](api/solver_api.yaml):

- `POST /solve` — validate the `Spot`; 422 with `{"field": ..., "message": ...}`
  naming the offending field on failure. Cache hit → 200 `Solution`. Miss →
  enqueue for async solve, 202 `QueueStatus`.
- `GET /solution/{key}` — 200 `Solution` / 202 `QueueStatus` / 404 (key never
  requested).
- `GET /healthz` — liveness probe (200 OK). Not part of the mirrored
  contract; standard ops surface.

## Solve key

The solve key is the **sha256 hex digest of the canonical JSON serialization
of the Spot**: object keys sorted lexicographically (ASCII/byte order), no
insignificant whitespace, numbers/strings in `serde_json`'s default minimal
form. Concretely (see `crates/felt-solver/src/key.rs`):

1. Serialize the `Spot` to a `serde_json::Value`.
2. Recursively sort every object's keys.
3. Serialize with `serde_json::to_string` (which never inserts whitespace).
4. sha256-hex the resulting UTF-8 bytes.

This is independent of the wire JSON's field order (permuting field order in
the HTTP request body produces the same key), which is exercised in
`key.rs`'s test suite. **The private monorepo's canonicalization layer must
reproduce this exact recipe** to compute matching keys.

## tree_config_version=1 (ADR-003)

Per ADR-003 ("bounded tree v1 with an enforced memory budget"), superseding
an earlier, empirically-infeasible tree spec (108-212 GB/solve measured for a
4-bet-size-everywhere tree):

- **Bet sizes**: flop {33%, 66%, all-in}; turn {66%, all-in}; river {66%,
  all-in}.
- **Raises**: one size, 2.6x the previous bet (pot-relative-with-cap sizing
  is not natively supported by this bet-sizing grammar for `x`-suffixed
  sizes — see "Raise cap" note below).
- **Compression**: ON (16-bit storage), per ADR-003.
- **Target**: exploitability ≤ 0.3% of pot, capped at 1000 CFR iterations.
- **Memory budget**: `SOLVER_MEM_BUDGET_BYTES` (default 4 GiB), checked
  against `PostFlopGame::memory_usage()`'s *compressed* figure after tree
  construction. Over-budget spots are rejected with an explicit error naming
  the measured requirement — never an OOM, never a silent downgrade beyond
  the one documented fallback below.
- **Fallback** (ADR-003 step 4): if the full flop bet menu {33%, 66%,
  all-in} measures over budget, the service automatically retries with the
  33% flop bet dropped (flop menu becomes {66%, all-in}), and reports
  `used_fallback` internally (surfaced via the `tracing` log, not yet a
  contract field — see "Concerns" below). This fallback only applies to
  flop-rooted spots; turn/river-rooted spots have no flop bet to drop.
- **Street-rooted games**: spots whose `board` already includes turn/river
  cards (4 or 5 cards) are solved as turn-/river-rooted games directly (same
  placeholder root ranges — see below). These trees are dramatically smaller
  and faster (measured: ~0.02 GB compressed, ~1-1.5ms/CFR-iteration for a
  turn-rooted spot, vs. ~150-300ms/iteration for a full flop-rooted 3-street
  tree — see "Observed solve timings" below).
- **Raise cap note**: the brief/ADR call for "raise cap 3 per street." This
  library's `BetSizeOptions` grammar only supports an explicit numeric raise
  cap for the `Nc` (additive/constant) bet-size form (e.g. `"20c3r"`); the
  pot-relative-multiplier form we use (`"2.6x"`) has no raise-count-cap
  parameter. In practice, NLHE stack depth self-limits raise count long
  before 3 raises at 2.6x pot (each raise roughly triples the pot), so the
  tree naturally terminates via the effective-stack ceiling. We did not
  implement a synthetic raise-count cap on top of this (it would require
  either switching to the additive bet-size form, losing pot-relative sizing,
  or manually editing the built `ActionTree` post-construction) — flagged as
  a v1 approximation, not a contract issue (raise cap is an internal
  tree-shape detail, not part of `Solution`'s wire shape).

### v1 placeholder ranges

**Every** `position_pair` is solved with the same two hardcoded ranges
(`crates/felt-solver/src/ranges.rs`): a "BTN-open-range"-shaped range for the
aggressor (first position in the pair) and a "BB-defend-range"-shaped range
for the defender (second position), regardless of what the actual positions
are. This is an intentional, clearly-marked v1 approximation. Real per-pair
ranges arrive with `contracts/ranges/*.json` in Phase 2.

### Observed solve timings

Measured on the development machine (Apple Silicon, release build,
compression on), realistic-range flop-rooted solves at 100bb effective stack,
board `Kd7c2s`:

| Tree | Combos | mem (compressed) | build | notes |
|---|---|---|---|---|
| Full v1 menu (33/66/allin flop) | ~110 combos/side | 9.76 GB | ~96ms | **over 4 GB budget** |
| Fallback (66/allin flop only) | ~110 combos/side | 4.60 GB | ~51ms | **still over 4 GB budget** at 100bb |
| Fallback, 60bb stack | ~110 combos/side | 4.18 GB | ~48ms | over budget |
| Fallback, 40bb stack | ~110 combos/side | 2.59 GB | ~43ms | under budget |
| Fallback, 20bb stack | ~110 combos/side | 1.58 GB | ~50ms | under budget |
| Turn-rooted, realistic ranges | ~100+ combos/side | 0.02 GB | ~3.5ms | converges to target in ~1.3s (~1-1.5ms/iter) |
| River-rooted, tiny ranges | 2 combos/side | ~0.0001 GB | <1ms | ~16µs/iter |

Per-CFR-iteration cost for the **full flop-rooted 3-street tree** was
measured at ~220-300ms regardless of combo count (iteration cost is driven by
tree/chance-node structure, not range size) — a full 1000-iteration
flop-rooted solve can take several minutes. See "Concerns" below.

## Threading

`postflop-solver`'s CFR loop parallelizes internally via rayon (`for_each_child`
in the vendored `utility.rs`/`solver.rs`: sibling actions at a node fan out via
`into_par_iter().for_each(...)`, gated per-node by `enable_parallelization()`,
which is `true` until the river card is dealt). **This has always been true**
— the `rayon` feature is on by default for `postflop-solver`
(`vendor/postflop-solver/Cargo.toml`: `default = ["rayon"]`) and nothing in
this workspace ever disabled it, so every solve has run multithreaded against
rayon's default global pool (sized to all logical cores) since day one, not
just since `--threads`/`SOLVER_THREADS` were added. What was missing was
explicit, per-invocation *control* over that pool's size — `crates/felt-solver/src/threads.rs`
adds it:

- **Batch CLI** (`felt-solver batch --threads N`, master plan §4.2 Solve
  Library precompute): defaults to this machine's available parallelism
  (`std::thread::available_parallelism()` — physical core count on non-SMT
  hardware such as Apple Silicon). Batch runs are dedicated/unattended jobs
  on a build machine, so using every core by default is the right posture.
- **HTTP server** (`SOLVER_THREADS` env var, unset by default): unset
  preserves the server's historical, unconfigured behavior exactly (rayon's
  default global pool, all logical cores) — this is *not* automatically
  "conservative," it's "unchanged," per this feature's design brief. Set
  `SOLVER_THREADS=1` (or any smaller number) to actually constrain a small/
  shared serving box's per-solve fan-out; master plan §11 sizes the serving
  box modestly (a $6–15/mo VPS), where an unbounded 12+-thread fan-out per
  concurrent solve is a real resource-contention risk `DEFAULT_WORKERS = 2`
  concurrent solves does not otherwise guard against.

A scoped `rayon::ThreadPool` (built fresh per solve, `.install()`-ed only for
the CFR loop's duration) is used rather than `ThreadPoolBuilder::build_global()`,
because the global pool can only be configured once per process — the server
and batch code share one binary and must be able to pick independent (or no)
thread counts.

### Determinism under `--threads`/`SOLVER_THREADS`

CFR *iterations* are inherently sequential (each depends on the previous
iteration's regrets/strategy) — thread count only affects the fan-out
*within* one iteration's tree walk across sibling actions, not the number of
iterations run or their order.

Measured directly (turn-rooted spot, board `Kd7c2s9h`, 100bb, solved fresh at
`--threads` 1, 2, 4, and 12): **the output `Solution` was byte-identical
across all four thread counts** (same sha256 of the persisted solution JSON,
same `achieved_exploitability` to the full `f32` bit pattern). This is not a
coincidence of this one spot: the vendored solver's parallel step
(`solve_recursive`'s per-action fan-out in `solver.rs`) has each parallel
branch write to its own **disjoint** row of a shared buffer (locked only to
obtain the mutable slice, not for shared accumulation), and the subsequent
reduction across actions (`sliceop::sum_slices_f64_uninit`) iterates that
buffer in a fixed, action-index order via `chunks_exact` — never in
thread-completion order. So there is no floating-point-accumulation-order
sensitivity to thread count *in this code path*: rearranging which thread
computes which action's subtree does not change the order values are later
summed in.

**Practical implication for the §10.5 / master-plan-§10-item-5 posture**
("canonical spot set re-solved on solver-version bumps; strategy drift
beyond tolerance fails CI"): the regression-spot-set comparison's tolerance
band was never observed to be exercised by thread-count changes in this
investigation — re-solving the same spot at a different `--threads` value
produced identical output, not merely output-within-tolerance. This is
recorded as an empirical observation for the spots and thread counts tested,
not a proof for every spot/tree shape (in particular, untested here:
`custom-alloc`, which is off by default; the `river`-dealt subtree, where
`enable_parallelization()` returns `false` and no parallel fan-out happens at
all; and the bunching-effect code path (`bunching.rs`), which uses genuinely
concurrent `AtomicF32`/`AtomicF64` accumulation and is not part of this v1
solve path — node-locking itself is unaffected, it's a deterministic
strategy override, not a source of concurrent accumulation). If a future
spot or code path *does* show
run-to-run variance under different thread counts, the regression suite's
existing tolerance-band comparison (not byte-equality) is the correct
mechanism to absorb it — no CI change is needed to accommodate that
possibility, only awareness that "byte-identical" is an observed property of
today's code path, not a guaranteed invariant of multithreaded CFR in
general.

## Queue and cache

In-process tokio task workers (`SolveQueue`, default 2 workers — "queue
concurrency 1-2" per ADR-003) pull from a bounded `tokio::mpsc` channel.
Solutions and in-flight statuses live behind the `SolutionStore` trait
(`crates/felt-solver/src/cache.rs`), which has two implementations:

- `InMemorySolutionStore` — a `HashMap` behind a `tokio::sync::RwLock`.
  Loses all state on restart. Used whenever `SOLVER_DATA_DIR` is unset.
- `DiskSolutionStore` (`crates/felt-solver/src/persistence.rs`) — the same
  in-memory map, mirrored to disk. Used whenever `SOLVER_DATA_DIR` is set.
  See "Persistence" below.

`SolveQueue::enqueue` uses a non-blocking `try_send` against the bounded
channel; on failure (queue full or closed) it releases any `Pending(Queued)`
reservation it was holding for that key via
`SolutionStore::release_reservation`, so a retried request re-reserves and
re-enqueues instead of being wedged at `Pending(Queued)` forever with no
worker ever going to pick it up.

## Persistence

Set `SOLVER_DATA_DIR=/path/to/dir` (unset by default) to persist solved
results to disk behind the same `SolutionStore` trait seam, using
`DiskSolutionStore`:

```sh
SOLVER_DATA_DIR=./data cargo run
```

Layout under `SOLVER_DATA_DIR`:

```text
<data_dir>/
  solutions/<key>.json   one file per terminal (Done/Failed) entry,
                         content-addressed by the solve key (see key.rs)
  index.json             key -> {"status": "done"|"failed"}, a small summary
                         used for fast startup loading and for the batch
                         CLI's resumability check without re-reading every
                         solution file
```

- **Loaded at startup**: opening a `DiskSolutionStore` reads `index.json`
  plus every solution file it references into an in-memory map, which then
  serves all reads exactly like `InMemorySolutionStore` — no disk I/O is on
  the hot read path.
- **Written on solve completion**: every `SolutionStore::set` call persists
  content-addressed to `solutions/<key>.json` plus updates `index.json`
  (write-to-temp-file-then-rename, so a crash mid-write never leaves a
  half-written file behind). The `index.json` read-modify-write is
  serialized behind an internal lock, so two workers finishing solves at the
  same instant (`SolveQueue` runs `DEFAULT_WORKERS = 2` by default) can't
  race and silently drop one key's index entry.
- **`Pending` entries are never persisted.** A `Pending` reservation is
  inherently in-process/transient — no worker survives a restart to finish
  it, so writing it to disk would just resurrect a stale, unsolvable
  reservation on every future startup (a disk-level version of the wedge
  described above). This means a spot that was mid-solve when the process
  was killed is simply retried from scratch on the next run/request, never
  stuck.
- **Unset `SOLVER_DATA_DIR`** (default): current in-memory-only behavior,
  unchanged.

## Batch solve CLI

`felt-solver batch` is the Solve Library seeder (master plan §4.2): given a
JSON list of `Spot`s, it solves each within the memory budget and persists
results to a `SOLVER_DATA_DIR`-style disk store, so the same directory can
later back a running server (or be re-run to keep filling it in).

```sh
cargo run --release -- batch \
  --configs examples/batch_seed_srp_btnvbb_20bb.json \
  --data-dir ./data
# or, against a built binary:
felt-solver batch --configs <file> --data-dir <dir> [--mem-budget-bytes N]
```

- `--configs <file>`: a JSON array; each entry is a `Spot`'s fields
  (`variant`, `pot_type`, `position_pair`, `stack_bucket_bb`, `board`,
  `line`, `tree_config_version`) plus an optional `"label"` string used only
  for progress/log lines (not part of the solve key).
- `--data-dir <dir>`: where results are persisted — the same layout
  `DiskSolutionStore`/`SOLVER_DATA_DIR` uses (`solutions/<key>.json` +
  `index.json`).
- `--mem-budget-bytes <n>` (optional): defaults to `SOLVER_MEM_BUDGET_BYTES`
  if set, else the same 4 GiB default the server uses.
- `--threads <n>` (optional): size of the rayon pool each spot's CFR loop
  runs against; defaults to this machine's available parallelism (all
  cores). See "Threading" above.

**Resumable**: on every run, a config whose solve key is already present on
disk (`Done` or `Failed`) is skipped without re-solving — safe to Ctrl-C and
re-run, or run repeatedly as a cron job to keep growing the library.
Over-budget spots are the one exception: they are **not** persisted at all
(see "Budget posture" below), so they are retried, not skipped, on the next
run.

At the end of a run it prints a summary:

```text
batch complete: 20 total, 18 solved, 0 already-present (resumed), 2 skipped (over budget), 0 failed
wall time: 842.10s
exploitability_pct_pot over 18 newly-solved spot(s): min=0.0021 max=0.2980 mean=0.1104
```

The process exits non-zero if any spot hard-`Failed` (validation error,
unplayable line, internal solver error) — over-budget skips and successful
resumes do not affect the exit code.

### Budget posture (ADR-003)

Per ADR-003's "reject rather than silently downgrade further or OOM"
posture, a spot that measures over `--mem-budget-bytes` (after the one
documented flop-bet-menu fallback — see "tree_config_version=1" above) is
**skipped with a log line**, not treated as a permanent failure:

- It is **not** written to `solutions/<key>.json` or `index.json` — an
  over-budget verdict today may become solvable under a larger future
  budget, narrower real ranges (Phase 2), or a new `tree_config_version`, so
  it must not be permanently recorded as unsolvable.
- It **is** counted in the run summary's `skipped (over budget)` bucket and
  logged (`tracing::warn!`) with the measured vs. budget byte counts.
- It will be attempted again (not skipped as already-present) on every
  future run against the same `--data-dir`, until either the budget is
  raised or the spot becomes cheaper to solve.

### Example seed set

[`examples/batch_seed_srp_btnvbb_20bb.json`](examples/batch_seed_srp_btnvbb_20bb.json)
is a small, honest example seed set: 20 distinct flop-rooted boards, all SRP
BTNvBB at the **20bb** stack bucket — the one flop-rooted bucket that fits
comfortably under the 4 GB default budget with the v1 placeholder ranges
(see "Observed solve timings" above: ~1.58 GB measured at 20bb vs. 4.60+ GB
at 60bb/100bb/150bb). It exists to document the pattern, not to seed the
full library: generating the complete Solve Library (all 1,755 canonical
flop classes × every position pair × every stack bucket × pot type) is
Phase 2's full job, done from the private monorepo's canonicalization layer
feeding this same `--configs` shape at scale.

## Running locally

```sh
export PATH="$HOME/.cargo/bin:$PATH"   # if rustup-installed cargo isn't already on PATH
cd crates/felt-solver
cargo run
# or: SOLVER_MEM_BUDGET_BYTES=2147483648 PORT=9090 SOLVER_DATA_DIR=./data cargo run
```

Environment variables:
- `SOLVER_MEM_BUDGET_BYTES` (default `4294967296`, i.e. 4 GiB): compressed
  memory budget enforced after tree construction.
- `PORT` (default `8080`): HTTP listen port.
- `SOLVER_DATA_DIR` (default unset, i.e. in-memory only): directory for
  disk-backed persistence — see "Persistence" above.
- `SOLVER_THREADS` (default unset, i.e. rayon's default global pool/all
  logical cores — the server's historical, unconfigured behavior): size of
  the rayon pool each solve's CFR loop runs against. See "Threading" above
  for why unset is conservative-by-preservation, not conservative-by-value.
- `RUST_LOG` / standard `tracing-subscriber` env filter (default `info`).

```sh
curl -s localhost:8080/healthz
curl -s -X POST localhost:8080/solve -H 'content-type: application/json' -d '{
  "variant": "NLHE", "pot_type": "srp", "position_pair": "BTNvBB",
  "stack_bucket_bb": 100, "board": "Kd7c2s9h", "line": "", "tree_config_version": 1
}'
# -> 202 {"key": "...", "status": "queued"}
curl -s localhost:8080/solution/<key>
# -> 202 while solving, 200 with the Solution once done
```

## Tests

```sh
cargo fmt -p felt-solver -- --check
cargo clippy -p felt-solver --all-targets -- -D warnings
cargo test -p felt-solver
```

- **Unit tests** (`src/spot.rs`, `src/key.rs`): the full 422 validation
  matrix (bad `position_pair`, unknown stack bucket, malformed board, bad
  line grammar, unknown `tree_config_version`), and solve-key determinism
  (same Spot → same key; field-order-permuted JSON → same key).
- **Cache wedge fix** (`src/cache.rs`): reproduces the bounded-queue-full
  enqueue failure and confirms the reservation is released so a retry can
  re-reserve, plus that a subsequent enqueue against a healthy queue then
  succeeds.
- **Persistence** (`src/persistence.rs`): round-trips a `Done`/`Failed`
  entry through a simulated process restart (drop the store, `open()` a
  fresh one against the same directory), confirms `Pending` never survives
  a restart, checks the on-disk content-addressed file + index shape
  directly, and fires many concurrent `set` calls (matching `SolveQueue`'s
  multiple workers finishing solves around the same time) to confirm no
  key's `index.json` entry is lost to a write race.
- **Batch** (`src/batch.rs`): solves a small batch and checks persistence,
  confirms a second run against the same `--data-dir` skips (resumes)
  already-solved keys instead of re-solving, and confirms an over-budget
  spot is skipped-not-failed and left unpersisted. Uses turn/river-rooted
  tiny spots to stay fast, same rationale as the integration test below.
- **Integration test** (`tests/integration.rs`): spins up the real Axum
  server on an ephemeral port, POSTs a small **turn-rooted** spot (see below
  for why not flop-rooted), polls `/solution/{key}` to completion, and
  checks the `Solution` shape: per-combo strategy frequencies sum to ~1.0,
  actions/strategy/evs_bb all align, exploitability ≤ 0.3% pot. Also checks
  cache-hit behavior (second identical POST returns 200 immediately) and the
  404/422 paths.
- The workspace `[profile.test]` sets `opt-level = 3` (release-like codegen)
  for test builds only — `postflop-solver`'s CFR loop is numerically heavy
  and ~50-100x slower unoptimized, which would blow the "`cargo test` stays
  under ~2 minutes" budget even for a small spot. `cargo build`/`cargo run`
  dev-loop speed is unaffected.

### Why the integration test is turn-rooted, not flop-rooted

The brief's example test spot (`Kd7c2s` SRP BTNvBB 100bb, empty line) is
flop-rooted. Empirically (see "Observed solve timings"), a full flop-rooted
3-street tree costs ~220-300ms *per CFR iteration* independent of range size,
so a full-convergence solve (up to 1000 iterations) can take multiple
minutes — incompatible with the "keep `cargo test` under ~2 minutes"
requirement. ADR-003 itself distinguishes street-rooted games as
dramatically smaller/faster ("the remaining tree is small — MBs to low
hundreds of MBs"), which we confirmed: a turn-rooted spot with realistic
ranges converges to target exploitability in ~1.3s. The integration test
therefore uses a turn-rooted spot (`Kd7c2s9h`) to stay fast while still
exercising the full request/validate/enqueue/poll/solve/shape-check path
end-to-end. **The service itself fully supports flop-rooted solves** (that
code path is identical regardless of root street); it's just not exercised
by the automated test suite.

## CI

`.github/workflows/ci.yml` (Ubuntu runner): `cargo fmt --check`, `cargo
clippy -D warnings`, `cargo test`.

## Module layout

```
crates/felt-solver/src/
  main.rs         entrypoint + CLI: server (default) or `batch` subcommand
  lib.rs          module declarations + shared constants
  routes.rs       Axum handlers for /solve, /solution/{key}, /healthz
  spot.rs         Spot type + full contract validation (422 matrix)
  key.rs          canonical serialization + sha256 solve key
  solve.rs        tree_config_version=1 construction, memory budget, CFR
                  solve, line-walking, Solution shaping
  cache.rs        SolutionStore trait + in-memory impl, bounded solve queue
  persistence.rs  disk-backed SolutionStore (SOLVER_DATA_DIR)
  batch.rs        batch solve CLI logic (Solve Library seeder, §4.2)
  ranges.rs       v1 hardcoded placeholder ranges
  error.rs        shared HTTP error body shape
vendor/postflop-solver/   pinned + patched postflop-solver fork (own crate)
api/solver_api.yaml       mirrored OpenAPI contract
examples/                 example batch --configs files
```

## Concerns / open questions for the contract owner

These are implementation-detail approximations, not contract violations —
flagged for visibility, not blocking:

1. **`used_fallback` is not surfaced in `Solution`.** When the memory-budget
   fallback (drop the 33% flop bet) fires, the service logs it
   (`tracing::info!(used_fallback, ...)`) but the contract's `Solution`
   schema has no field for "which tree variant was actually solved." Callers
   currently can't distinguish a full-menu solve from a fallback solve except
   by inspecting `exploitability_pct_pot`/service logs. Flagging in case
   Phase 2 wants a `tree_variant` or similar field — not implemented here
   since the contract changes only via ADR.
2. **Raise cap 3 is not an explicit tree constraint** — see "Raise cap note"
   above. It's naturally satisfied by stack-depth economics at the bet sizes
   in play, but there's no hard assertion in code that caps it at exactly 3.
3. **100bb and 150bb flop-rooted solves with realistic ranges exceed the 4
   GB budget even after the ADR-003 fallback** (measured 4.60 GB and higher;
   see timing table). This is expected, correct behavior per ADR-003 (reject
   with an explicit error rather than silently downgrade further or OOM) —
   flagging because it means flop-rooted solves at the two largest stack
   buckets will commonly 422 in practice with the current placeholder
   ranges, until either real per-pair ranges (Phase 2, likely narrower than
   our wide placeholders) or a future `tree_config_version` changes the
   picture.
