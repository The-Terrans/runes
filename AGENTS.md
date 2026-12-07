# AGENTS.md

## Always clean up builds

After any task that builds, tests, or runs the project (`cargo build`, `cargo test`,
`cargo run`, `cargo check`, `cargo clippy`, etc.), clean up before finishing:

1. Run `cargo clean` to remove `target/`.
2. Delete any other temporary artifacts you created (scratch files, logs, test output).
3. Stop any background processes you started (e.g. `scripts/mock_provider.py`).
4. Confirm with `git status` that only intended changes remain.

Do this even if the build or tests failed.
