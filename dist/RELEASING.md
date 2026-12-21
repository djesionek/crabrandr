# Releasing

Nothing has been published yet. Every step marked **owner** is the owner's; steps marked
**agent-done** are already in the repository for the version named in `Cargo.toml` and are
only listed so that the owner can re-check them.

## Before the first release

- **owner** — Publishing makes the source public. A crate on crates.io can be downloaded by
  anyone and cannot be deleted, only yanked, even while this repository is private.
- **owner** — The PKGBUILD downloads the tag from GitHub without credentials, so the
  repository must be public before anyone can build the package from the AUR.
- **owner** — Create a crates.io API token that may publish new crates, and add it as the
  repository secret `CARGO_REGISTRY_TOKEN`.
- **owner** — Set the repository variable `CRATES_IO_PUBLISH` to `true`. Without it the
  release workflow checks a tag and does a dry run, but publishes nothing.
- **owner** — The hardware acceptance issues (#25, #40, #52, #57, #63, #66) are open; decide
  whether 0.1 waits for them. `CHANGELOG.md` says they are open.

## Release checklist

Replace `0.1.0` with the version when you release another one.

1. **agent-done** — The version is `0.1.0` in `Cargo.toml` (`[workspace.package]` and
   `[workspace.dependencies]`), in `pkgver` of `dist/aur/PKGBUILD` (`pkgrel=1`), in
   `Cargo.lock` and in `dist/man/crabrandr.1`. For a later release:
   `cargo check --workspace && CRABRANDR_UPDATE_MAN=1 cargo test -p crabrandr --test man_pages`.
2. **agent-done** — `CHANGELOG.md` has a section for the version. Before tagging, change
   `unreleased` in its heading to the release date and commit that.
3. **agent-done** — The checks pass on the release commit:
   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   cargo deny check
   cargo publish --locked --workspace --dry-run
   dist/release/check-version.sh v0.1.0
   ```
   (`cargo publish --dry-run` wants a clean tree, so run it after the commit.)
4. **owner** — Merge the release pull request, then confirm CI is green on `master`:
   `gh run list --branch master --limit 3`.
5. **owner** — Tag that commit and push the tag. `.github/workflows/release.yml` checks it
   and, with `CRATES_IO_PUBLISH` set, publishes the five crates:
   ```sh
   git switch master && git pull --ff-only
   git tag -s v0.1.0 -m 'crabrandr 0.1.0'   # or -a without a signing key
   git push origin v0.1.0
   ```
6. **owner** — If publishing stops half way, publish the rest by hand with
   `cargo publish --locked -p <crate>`: a crate that is out already cannot be published
   again. The order is `crabrandr-core`, `crabrandr-i3`, `crabrandr-x11`, `crabrandr`,
   `crabrandr-gui`.
7. **owner** — Create the GitHub release from the tag, with the changelog section as notes:
   `gh release create v0.1.0 --title 'crabrandr 0.1.0' --notes-file <file>`.
8. **owner** — In a copy of `dist/aur/PKGBUILD` on an Arch machine: `updpkgsums`,
   `makepkg --cleanbuild`, `namcap PKGBUILD *.pkg.tar.zst`, then
   `makepkg --printsrcinfo > .SRCINFO`.
9. **owner** — Push `PKGBUILD` and `.SRCINFO` to the AUR repository `crabrandr` (needs an AUR
   account with an SSH key).
10. **owner** — Close issues #68 and #69, and change the "Status" paragraph of `README.md`
    from "not released yet".
