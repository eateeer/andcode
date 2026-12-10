> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Andcode

Andcode is a Rust-based Android development environment built on [Zed](https://github.com/zed-industries/zed).

### Building Andcode on macOS

Follow the [macOS build prerequisites](./docs/src/development/macos.md), then run `script/bundle-mac-dev` for a local Debug app. It builds `target/debug/bundle/Andcode.app` with the bundled Java and Kotlin language servers. Use `script/bundle-mac-dev --skip-build` to package an existing Debug binary. Language server archives are cached in `target/android-language-downloads` (or `ZEDROID_LANGUAGE_CACHE`), so subsequent builds do not download them again.

Use `script/bundle-mac -d` for the full development bundling workflow, or `script/bundle-mac` for a distribution build. Andcode keeps existing preferences in `~/.config/zedroid` and stores application data in `~/Library/Application Support/Andcode`.

### macOS releases

Each branch push compiles the macOS application. The nightly workflow checks `main` at 10:00 and `dev` at 22:00 Beijing time (02:00 and 14:00 UTC). A manual run builds the selected ref. Each new revision gets an Apple Silicon DMG and an Intel DMG in a prerelease tagged `nightly-<commit SHA>`. Both branches share one version sequence (`0.0.1`, `0.0.2`, and so on). Skipped and failed builds do not advance the version.

Pushing a `v*` tag in `eateeer/andcode` builds Apple Silicon and Intel DMGs and attaches both to a draft [GitHub release](https://github.com/eateeer/andcode/releases). Tags ending in `-pre` use the preview channel.

### Contributing

See [CONTRIBUTING.md](./CONTRIBUTING.md) and the [Andcode repository](https://github.com/eateeer/andcode).

### Licensing

Zed source code is licensed primarily under GPL-3.0-or-later, with Apache-2.0 components where marked.

License information for third party dependencies must be correctly provided for CI to pass.

We use [`cargo-about`](https://github.com/EmbarkStudios/cargo-about) to automatically comply with open source licenses. If CI is failing, check the following:

- Is it showing a `no license specified` error for a crate you've created? If so, add `publish = false` under `[package]` in your crate's Cargo.toml.
- Is the error `failed to satisfy license requirements` for a dependency? If so, first determine what license the project has and whether this system is sufficient to comply with this license's requirements. If you're unsure, ask a lawyer. Once you've verified that this system is acceptable add the license's SPDX identifier to the `accepted` array in `script/licenses/zed-licenses.toml`.
- Is `cargo-about` unable to find the license for a dependency? If so, add a clarification field at the end of `script/licenses/zed-licenses.toml`, as specified in the [cargo-about book](https://embarkstudios.github.io/cargo-about/cli/generate/config.html#crate-configuration).

## Upstream sponsorship

Zed is developed by **Zed Industries, Inc.**, a for-profit company.

If you’d like to financially support the project, you can do so via GitHub Sponsors.
Sponsorships go directly to Zed Industries and are used as general company revenue.
There are no perks or entitlements associated with sponsorship.
