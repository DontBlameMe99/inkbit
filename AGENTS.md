# Inkbit

Noctalia plugin written in Rust with
[noctalia-rs](https://github.com/lumi673/noctalia-rs). The plugin logic lives in
`src/`. `inkbit/` is the directory Noctalia loads: generated entry stubs, the
shared bridge, `plugin.toml`, translations, assets, and the static helper.

`noctalia.toml` is the manifest source. `inkbit/plugin.toml` and `catalog.toml`
must match, so metadata and settings live in `noctalia.toml` and `catalog.toml`,
and `inkbit/` is regenerated rather than edited. The plugin has one bar widget
and no service, panel, launcher, or other entry.

`assets/thumbnail.webp` and `inkbit/thumbnail.webp` are not present yet. The
manifest check fails until `inkbit/thumbnail.webp` is a 960x540 WebP under
512 KiB, as the Noctalia validator requires. Once the image exists, put it at
`assets/thumbnail.webp`, register it with `.asset("thumbnail.webp", ...)` in
`src/lib.rs`, and regenerate `inkbit/`.

## Checks

CI runs these:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --release
python3 .github/scripts/check-catalog.py
cargo deny check
cargo run --release -- emit "$TMP/plugin" inkbit-helper
diff -r --exclude=inkbit-helper "$TMP/plugin" inkbit
```

`nix flake check` runs the build, clippy, test, and format checks in one go.

The lint, format, and dependency rules are copied from
`~/projects/project_templates/rust`. `src/` and `tests/` follow the strict
workspace lints, including checked arithmetic and no panics outside tests.
Format with stable rustfmt: the nightly-only keys in `.rustfmt.toml` are
ignored, and CI uses stable.

The plugin is GPL-3.0-or-later because the helper links noctalia-rs. Keep
`catalog.toml` and the workspace license in sync.

Regenerate the plugin directory after changing `noctalia.toml`, `src/`, the
translations, or the assets:

```sh
cargo run --release -- emit inkbit inkbit-helper
```

The committed `inkbit/inkbit-helper` is a static x86_64 build. The release
workflow rebuilds it. Do not edit anything under `inkbit/` by hand.

## Release

`workflow_dispatch` on `.github/workflows/release.yml` is the only release
path. It bumps `Cargo.toml` and `catalog.toml`, runs the checks, builds the
static musl helper, regenerates `inkbit/` from the bumped source, commits both,
tags, and publishes. `dry_run=true` stops before any push.

`inkbit/inkbit-helper` must always be the static build of the committed source.
The workflow replaces it, and CI fails when the committed file is dynamically
linked. The release also needs the `RELEASE_DEPLOY_KEY` secret.

Regenerating `inkbit/` with the host helper is fine for manifest or handler
changes, because `emit` only writes the manifest, stubs, bridge,
translations, and assets:

```sh
cargo run --release -- emit inkbit inkbit-helper
```

A version bump or a release also needs the static helper. Build the musl target
and copy that binary, as the workflow does:

```sh
python3 .github/scripts/bump-version.py patch
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C link-self-contained=yes" \
  cargo build --release --target x86_64-unknown-linux-musl
./target/x86_64-unknown-linux-musl/release/inkbit emit inkbit inkbit-helper
cp target/x86_64-unknown-linux-musl/release/inkbit inkbit/inkbit-helper
python3 .github/scripts/check-catalog.py
```

## API

`docs/noctalia-plugins.md` links the API pages and `noctalia.d.luau`. In Rust,
read the `noctalia_rs` crate (`Context`, `Op`, `ui`, `Setting`, `EntryConfig`)
instead of guessing at the host surface. The generated bridge is the only Luau
in the plugin directory, and `emit` owns it.

`src/emit.rs` removes the retired `surface_variant` and `outline` color roles
from the generated bridge because the plugin validator rejects them. Drop that
pruning once noctalia-rs stops emitting the roles.

## Python

PyYAML is not installed. Read `catalog.toml` and `inkbit/plugin.toml` with
`tomllib`. Do not parse YAML with Python.

## Pull requests with code changes

Any pull request that changes code must show the result. When the change is visible, embed two images in the PR description: a **Before** screenshot and an **After** screenshot. Label both images so reviewers know which is which.

CI treats every change to a source or workflow file as a code change and fails the PR when the description has fewer than two embedded images. Documentation-only PRs are exempt.
