# nixos-update-flake

`nixos-update` replaces the shell helpers that lived in `nix/home/bash.nix`:
the nono proxy exports, the NixOS switch, the home-manager switch (which
commits and pushes the `shared` submodule and re-pins it) and the full update
that refreshes every flake input.

## Subcommands

| Command | What it does |
|---|---|
| `nixos-update proxy-env` | prints the four proxy `export` lines, for `eval` in a shell |
| `nixos-update switch` | `sudo nixos-rebuild switch`, with the proxy env preserved through sudo |
| `nixos-update switch-offline` | `sudo nixos-rebuild switch --offline` |
| `nixos-update boot` | `sudo nixos-rebuild boot`, with the proxy env preserved through sudo |
| `nixos-update hm-switch` | commits and pushes `shared`, re-pins it, switches home-manager |
| `nixos-update hm-switch-offline` | `home-manager switch --offline` |
| `nixos-update full-switch` | the system switch, then `hm-switch` |
| `nixos-update update` | updates every flake input, switches, diffs the system closure |

Paths are derived from `$HOME`: the dotfiles flake is
`$HOME/projects/personal/dotfiles/nix` and the shared submodule is
`$HOME/projects/personal/dotfiles/submodules/shared`.

`update` refreshes shared's own `flake.lock` before the dotfiles lock.
`hm-switch` re-locks shared's subtree from that lock, so without the refresh
every nested release flake (swls, tmux, lazygit, ...) would snap back to the
revision shared had pinned.

## Consumers

`package.nix` fetches the static release binary and its hash from
`version.json`; the overlay exposes it as `pkgs.nixos-update`.

```nix
nixos-update-flake = {
  url = "github:atomic-235/nixos-update-flake";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

## Release

`release.yml` runs on pushes that touch the crate or the packaging. It reads
the version from `Cargo.toml`, builds `.#static` (static musl, tests
included), uploads `nixos-update-linux-x86_64` to the `v<version>` release,
writes the asset hash into `version.json`, verifies that `.#default` can
consume the published asset, then commits `version.json` and `flake.lock` and
force-moves the `v<version>` and `latest` tags.
