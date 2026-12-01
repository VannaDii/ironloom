# Contributing

Run the Rust and documentation validation gates before publishing changes.

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo deny check
cargo audit
npm run docs:build
```

Public contracts live near their owning crates and are represented by committed schema files under `crates/*/schemas`.

Generate schema files from the Rust contract types after public contract changes:

```sh
cargo run -p ironloom-schemas
```

Verify committed schema files have no drift:

```sh
cargo run -p ironloom-schemas -- --check
```

## Documentation Development

Run the VitePress development server with:

```sh
npm run docs:dev
```

Build the static site with:

```sh
npm run docs:build
```

When functionality changes affect a documented surface, update the English source docs and every localized docs tree in the same change.

## Packaged Metal metadata helper

macOS builds compile `metal.swift` with the target Swift compiler and macOS SDK, matching Cargo/rustc architecture and deployment target. Missing target tools fail the build. Exact compiled bytes are embedded, then storage atomically publishes and verifies them under the existing private state root. Changed bytes, symlinks and unsafe permissions fail closed; no operator manifest or path selection is needed. Linux builds do not invoke Swift.

The existing `embedded-mistral` feature enables the pinned SDK Metal compile feature on macOS only. The adapter supports explicit CPU placement and explicitly selected Metal devices on compiled macOS builds, without automatic backend selection or CPU fallback. Building and extracting the helper performs no device observation, model initialization or inference, and provides no hardware qualification.

The SDK Metal feature also requires the Xcode Metal Toolchain compiler component; the Swift metadata helper alone does not require that component. A missing Metal compiler is a build failure, not permission to disable shader compilation or fall back to CPU.
