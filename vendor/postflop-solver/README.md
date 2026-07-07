# postflop-solver

> [!NOTE]
> **This is felt-solver's vendored fork** of `b-inary/postflop-solver`,
> pinned to upstream commit `9d1509fe5077d019825f833eed04b16d342dfda1`
> (2023-10-01, the last commit before development was suspended). Three
> small, behavior-preserving/additive patches were applied on top so it
> builds on a current Rust toolchain and exposes what felt-solver needs; see
> the top-level felt-solver README's "Vendored solver library" section for
> the full rationale. In short:
>
> 1. **Dropped the `bincode` feature entirely** (removed from `Cargo.toml`,
>    plus the now-dead `#[cfg(feature = "bincode")]` code paths and the
>    bincode-only `file.rs` module / `game/serialization.rs` / `file_io.rs`
>    example). felt-solver v1 has no on-disk persistence requirement, and the
>    floating `bincode 2.0.x` resolution no longer satisfies this crate's
>    trait bounds (`Decode`/`Encode` gained a `Context` type parameter
>    upstream never adopted). No solving/strategy behavior changed.
> 2. **Wrapped three raw-pointer field accesses in explicit `&(...)`**
>    (`src/action_tree.rs`, `current_node`/`current_node_skip_chance`) per
>    rustc's suggested fix for `unsafe_op_in_unsafe_fn`-adjacent lints that
>    are now deny-by-default. No behavior change (`MutexLike::lock()`
>    performs no actual locking; the borrow's lifetime is not tied to the
>    temporary guard).
> 3. **Added a public `PostFlopGame::current_pot()` method**
>    (`src/game/interpreter.rs`), returning `starting_pot` plus both
>    players' total committed chips (`total_bet_amount()`) at the *current*
>    node - i.e. the actual pot the acting player is facing, as opposed to
>    the existing `tree_config().starting_pot`, which is fixed at the tree's
>    root. Purely additive (new public method; no existing method's
>    behavior changed). Needed because felt-solver's `bNN` line-token
>    resolution and bet/raise action labels must be sized against the real
>    pot at the node a `Spot`'s `line` walks to, not the root pot.
>
> Also removed: `examples/file_io.rs` (bincode-only) and 6 harmless
> `mismatched_lifetime_syntaxes` lint warnings (`cargo fix`'d, not upstream
> behavior). All 40 upstream tests (37 unit + kuhn + leduc + leduc_compressed)
> and 13 doc-tests still pass unmodified (re-verified after patch 3).

> [!IMPORTANT]
> **As of October 2023, I have started developing a poker solver as a business and have decided to suspend development of this open-source project. See [this issue] for more information.**

[this issue]: https://github.com/b-inary/postflop-solver/issues/46

---

An open-source postflop solver library written in Rust

Documentation: https://b-inary.github.io/postflop_solver/postflop_solver/

**Related repositories**
- Web app (WASM Postflop): https://github.com/b-inary/wasm-postflop
- Desktop app (Desktop Postflop): https://github.com/b-inary/desktop-postflop

**Note:**
The primary purpose of this library is to serve as a backend engine for the GUI applications ([WASM Postflop] and [Desktop Postflop]).
The direct use of this library by the users/developers is not a critical purpose by design.
Therefore, breaking changes are often made without version changes.
See [CHANGES.md](CHANGES.md) for details about breaking changes.

[WASM Postflop]: https://github.com/b-inary/wasm-postflop
[Desktop Postflop]: https://github.com/b-inary/desktop-postflop

## Usage

- `Cargo.toml`

```toml
[dependencies]
postflop-solver = { git = "https://github.com/b-inary/postflop-solver" }
```

- Examples

You can find examples in the [examples](examples) directory.

If you have cloned this repository, you can run the example with the following command:

```sh
$ cargo run --release --example basic
```

## Implementation details

- **Algorithm**: The solver uses the state-of-the-art [Discounted CFR] algorithm.
  Currently, the value of γ is set to 3.0 instead of the 2.0 recommended in the original paper.
  Also, the solver resets the cumulative strategy when the number of iterations is a power of 4.
- **Performance**: The solver engine is highly optimized for performance with maintainable code.
  The engine supports multithreading by default, and it takes full advantage of unsafe Rust in hot spots.
  The developer reviews the assembly output from the compiler and ensures that SIMD instructions are used as much as possible.
  Combined with the algorithm described above, the performance surpasses paid solvers such as PioSOLVER and GTO+.
- **Isomorphism**: The solver does not perform any abstraction.
  However, isomorphic chances (turn and river deals) are combined into one.
  For example, if the flop is monotone, the three non-dealt suits are isomorphic, allowing us to skip the calculation for two of the three suits.
- **Precision**: 32-bit floating-point numbers are used in most places.
  When calculating summations, temporary values use 64-bit floating-point numbers.
  There is also a compression option where each game node stores the values by 16-bit integers with a single 32-bit floating-point scaling factor.
- **Bunching effect**: At the time of writing, this is the only implementation that can handle the bunching effect.
  It supports up to four folded players (6-max game).
  The implementation correctly counts the number of card combinations and does not rely on heuristics such as manipulating the probability distribution of the deck.
  Note, however, that enabling the bunching effect increases the time complexity of the evaluation at the terminal nodes and slows down the computation significantly.

[Discounted CFR]: https://arxiv.org/abs/1809.04040

## Crate features

> **felt-solver fork note:** the upstream `bincode` feature (on-disk
> persistence) was removed in this fork; see the note at the top of this
> file. The bullet below is struck through for historical accuracy against
> upstream's own docs.

- ~~`bincode`: Uses [bincode] crate (2.0.0-rc.3) to serialize and deserialize the `PostFlopGame` struct. This feature is required to save and load the game tree. Enabled by default.~~ (removed in this fork)
- `custom-alloc`: Uses custom memory allocator in solving process (only available in nightly Rust).
  It significantly reduces the number of calls of the default allocator, so it is recommended to use this feature when the default allocator is not so efficient.
  Note that this feature assumes that, at most, only one instance of `PostFlopGame` is available when solving in a program.
  Disabled by default.
- `rayon`: Uses [rayon] crate for parallelization.
  Enabled by default.
- `zstd`: Uses [zstd] crate to compress and decompress the game tree.
  This feature is required to save and load the game tree with compression.
  Disabled by default.

[bincode]: https://github.com/bincode-org/bincode
[rayon]: https://github.com/rayon-rs/rayon
[zstd]: https://github.com/gyscos/zstd-rs

## License

Copyright (C) 2022 Wataru Inariba

This program is free software: you can redistribute it and/or modify it under the terms of the GNU Affero General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version.

This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU Affero General Public License for more details.

You should have received a copy of the GNU Affero General Public License along with this program.  If not, see <https://www.gnu.org/licenses/>.
