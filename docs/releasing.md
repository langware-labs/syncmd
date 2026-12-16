---
id: 26ef7646-e6a9-4e50-afce-6166f7f88e66
---
# Releasing syncmd

`syncmd` ships in three user-facing forms from one release tag:

* Cargo: `cargo install syncmd`

* PyPI: `pip install syncmd`

* npm: `npm install -g @langware/syncmd`

## What the release workflow publishes

Tagging `vX.Y.Z` runs `.github/workflows/release.yml`, which:

1. builds precompiled CLI archives for:

   * `x86_64-unknown-linux-gnu`

   * `aarch64-unknown-linux-gnu`

   * `x86_64-apple-darwin`

   * `aarch64-apple-darwin`

   * `x86_64-pc-windows-msvc`
2. attaches those archives to the matching GitHub Release
3. publishes `syncmd-core` then `syncmd` to crates.io
4. builds and uploads Python wheels for CPython 3.9-3.13
5. publishes the npm wrapper package in `npm/syncmd`

The npm package downloads the matching release asset on install, so GitHub Release assets must
exist before `npm publish`.

## Required secrets

* `CARGO_REGISTRY_TOKEN`

* `PYPI_API_TOKEN`

* `NPM_TOKEN` — see [npm](#npm_token)

## npm

Published as `@langware/syncmd` (npm org `langware`, owner `eran_langware`); npm refuses the
bare name `syncmd` as too close to `syncso`. The installed command is still `syncmd`.

### NPM_TOKEN

The account uses a passkey, which `npm publish` cannot use, so CI publishes with a granular
access token. On npmjs.com: *Access Tokens → Generate New Token → Granular Access Token*,
name `syncmd-release`, tick *Bypass two-factor authentication*, *Read and write (publish and
stage)* on *All packages*. Then save it unechoed:
`pbpaste | gh secret set NPM_TOKEN -R langware-labs/syncmd`.

Write tokens last 7 days by default (90 max): regenerate before each release. npm will revoke
2FA-bypass tokens in January 2027; move to npm trusted publishing (OIDC) before then.

### After publishing

A new version shows as *Validating* until npm's automated review finishes (minutes); until
then it cannot be installed. Check: `npm view @langware/syncmd@<version> version --prefer-online`.

A failed `publish-npm` job alone can be retried with `gh run rerun <run-id> --failed`; it
rebuilds the tagged commit, so a package fix needs a new version tag.

## Preflight

Run this before tagging:

```bash
./scripts/release-check.sh
```

It verifies:

* version alignment across Cargo, PyPI, and npm

* `cargo check` for the CLI and Python binding crates

* npm wrapper script syntax

* `npm pack --dry-run` for the published npm package

## Versioning notes

* Keep `Cargo.toml` workspace version, `crates/syncmd-py/pyproject.toml`, and
  `npm/syncmd/package.json` aligned.

* Create the Git tag as `v<version>`.
