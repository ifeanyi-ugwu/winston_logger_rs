# Contributing

## Setup

After cloning, activate the git hooks:

```sh
git config core.hooksPath .githooks
```

This enables the pre-push hook that enforces version hygiene (see below).

## Version convention

When you begin editing a crate, bump its version to `x.y.z-dev` in its `Cargo.toml` before your first commit. This signals that the crate has in-progress changes that have not been released.

```toml
version = "0.3.1-dev"
```

If `[workspace.dependencies]` in the root `Cargo.toml` lists the crate, give its `version` there the same value. `^0.3.0` does not match `0.3.1-dev`, so the workspace stops resolving otherwise.

The pre-push hook will block pushes to branches where a crate has source changes but its version is unchanged from `main`.

When the work is ready to ship, the publish workflow handles stripping the `-dev` suffix, tagging, and publishing to crates.io — you do not do this manually.

## Publishing

Releases are triggered via the [Publish workflow](.github/workflows/publish.yml) on GitHub Actions. Select the crate and version level. A `-dev` version takes `release`, or `rc` for a trial release. `patch`, `minor` and `major` are for a single crate on a released version.

## Changelog

Each crate has a `CHANGELOG.md` in the [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) format. A change a user of the crate can notice adds a line under `## [Unreleased]` in the same pull request. Start a breaking change with `**Breaking:**` and say what to do instead.

The publish workflow dates that section as the released version, so do not add version headings by hand. After a crate's first release, add its compare links by hand once.
