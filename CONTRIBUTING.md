# Contributing

## Runtime Baseline

Ironloom develops on stable Rust with Cargo. Install the Rust toolchain described by `rust-toolchain.toml`, plus Node.js/npm for VitePress docs, `cargo-deny`, `cargo-audit`, Docker, and Helm for full local validation.

Rust follows the supported `1.96` release line in both `rust-toolchain.toml` and the Docker builder, allowing patch updates rather than freezing one compiler patch. Run `rustup update 1.96` and record `rustc --version` when validating a candidate. Weekly Dependabot updates cover Cargo, runtime base images, documentation packages and GitHub Actions; keep hosted workflows disabled until explicitly restored. Review related compiler, image and library changes together, run the existing applicable gates, and commit the tested lockfiles. Update the Rust release line and Docker builder together when moving to a newer supported compiler. Exact SDK revisions and their scoped policy exceptions remain unchanged until their replacement graph is reviewed; neither an update proposal nor compilation alone qualifies a backend.

Use [`PLATFORM.md`](./PLATFORM.md) as the authoritative foundation-scope document for required crates, workflows, delivery surfaces, and acceptance criteria.

Use GNU/Linux with Rust on Debian for development and full-workspace validation. Alpine remains the production container target and needs its own packaging and target-specific checks; a GNU test pass does not qualify Alpine execution. Do not patch the pinned SDK or disable features to make an Alpine development build pass. macOS compilation and command execution require their own applicable checks; none of these checks authorizes model initialization or inference.

## Workflow Contract

1. Create a focused branch with a single lifecycle goal unless the maintainer asks for direct main-branch work.
2. Keep changes inside crate boundaries.
3. Update tests, docs, schemas, Docker, Helm, and release-facing metadata in the same change when behavior or public contracts move.
4. Treat GitHub as the source of truth for specs, implementation pull requests, reviews, approvals, and merge history.
5. Fail closed when operator identity, current assignment authority, or required approval is missing.
6. Keep pull request titles in conventional commit format and free of registered tool names.

## Validation

Run the canonical local gates before publishing changes:

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo deny check
cargo audit
npm run docs:build
helm lint deploy/helm/ironloom
helm template ironloom deploy/helm/ironloom
```

## Review and Release

- Pull request bodies must use `.github/pull_request_template.md` and populate every section.
- Do not hide significant behavior changes behind formatting-only commits.
- Keep release surfaces aligned across GHCR Docker, GHCR Helm, GitHub Releases, and the GitHub Pages docs landing page.

## Security

Do not file public issues for vulnerabilities. Follow [`SECURITY.md`](SECURITY.md).
