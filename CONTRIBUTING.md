# Contributing

Contributions are welcome. Keep changes focused and consistent with the
surrounding code and documentation.

## AI-assisted changes

AI tools may be used, but you must review every generated change yourself before
submitting. You are responsible for all changes in your contribution, including
their correctness, licensing, and behavior, whether or not AI tools were used.

## Build and checks

```sh
cargo build --release
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Hardware tests are ignored by default. See [AGENTS.md](AGENTS.md) for the
hardware-test commands and conventions.

## Pull requests

- Describe the change and the reason for it.
- Mention the hardware and distribution you tested with, if relevant.
- By contributing, you agree that your changes are licensed under
  MIT OR Apache-2.0.
