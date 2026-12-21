# Releasing

Nothing has been published yet. Every step here is the owner's.

## Before the first release

- **Publishing makes the source public.** A crate on crates.io can be downloaded by anyone
  and cannot be deleted, only yanked, even while this repository is private.
- The PKGBUILD downloads the tag from GitHub without credentials, so the repository must be
  public before anyone can build the package from the AUR.
- Create a crates.io API token that may publish new crates, and add it as the repository
  secret `CARGO_REGISTRY_TOKEN`.
- Set the repository variable `CRATES_IO_PUBLISH` to `true`. Without it the release
  workflow checks a tag and does a dry run, but publishes nothing.

## A release

1. Set the version in `Cargo.toml` (`[workspace.package]` and `[workspace.dependencies]`)
   and `pkgver` in `dist/aur/PKGBUILD` (with `pkgrel=1`). Run `cargo check` so that
   `Cargo.lock` follows, regenerate the man pages
   (`CRABRANDR_UPDATE_MAN=1 cargo test -p crabrandr --test man_pages`), and merge.
2. Tag that commit `v<version>` and push the tag. `.github/workflows/release.yml` checks it
   and publishes the five crates. If publishing stops half way, publish the rest by hand
   with `cargo publish -p <crate>`: a crate that is out already cannot be published again.
3. In a copy of `dist/aur/PKGBUILD` on an Arch machine: `updpkgsums`, `makepkg --cleanbuild`,
   `namcap PKGBUILD *.pkg.tar.zst`, then `makepkg --printsrcinfo > .SRCINFO`.
4. Push `PKGBUILD` and `.SRCINFO` to the AUR repository `crabrandr` (needs an AUR account
   with an SSH key).
