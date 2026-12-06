# roxmltree (modified)

This directory is roxmltree 0.21.2 by Yevhenii Reizner (crates.io, upstream commit
`b04f75f6a0d17c6248de3eb1b1013bf1bbac44ae`), licensed under MIT OR Apache-2.0
(`LICENSE-MIT`, `LICENSE-APACHE`). It is renamed to the package `xberg-roxmltree` and keeps the
library name `roxmltree`, so only xberg's own XML trees use it.

Modified files: `src/lib.rs`, `src/parse.rs` (each carries a modification notice).

What changed, and why: the parser no longer sizes its node and attribute arrays from the count of
`<` and `=` bytes in the input before any limit applies. Every growth of the tree's arrays, its
owned strings and the parser's own stacks and text buffers is charged to the calling document's
holding allowance (`xberg-document-budget`) before it is allocated, and returned when the tree is
dropped. A growth the allowance cannot hold fails with `Error::HoldingLimitReached`; an
allocation the allocator refuses fails with `Error::AllocationFailed`. With no allowance open
nothing is counted and the parse produces the same tree as upstream.

Unchanged upstream sources: `src/tokenizer.rs`, `src/tokenizer_tests.rs`, `README.md`.
SHA-256 of the upstream files this copy started from:

- `src/lib.rs` `df0ada65398011e4fdb8790e8466fd3fbd64508d9ac9ad0b22ceb501c007016a`
- `src/parse.rs` `0f9b0c4fddec2d72347747d947ac25d641fdbfb8ce5e048cd69a67116eee3568`
- `src/tokenizer.rs` `5ebac91a6ae3e3b37eb7abc31b218cf089202901512bb3c62700f56cd2fda785`
- `src/tokenizer_tests.rs` `db2910eb80cd7e48e35d1d6e29af8f7d3ec2240bf40025544e20d832adbd6e0a`
