{
  lib,
  pkgs,
  ...
}:

# Built by CI, not by consumers: the resulting binary is published as the
# release asset that package.nix fetches.
#
# pkgsStatic gives a fully static musl binary. glibc static-pie is not usable
# here: with `cargo --target <host triple>` the target-specific rustflags also
# apply to build scripts and proc-macros, which cannot be linked static-pie.
let
  data = builtins.fromJSON (builtins.readFile ./version.json);
in
pkgs.pkgsStatic.rustPlatform.buildRustPackage {
  pname = "nixos-update";
  version = data.version;

  src = lib.cleanSourceWith {
    src = ./.;
    filter = path: _: baseNameOf path != "target";
  };
  cargoLock.lockFile = ./Cargo.lock;

  # The tests stub every external command and need nothing but /bin/sh.
  doCheck = true;

  meta = with lib; {
    description = "NixOS and home-manager update and switch helpers";
    homepage = "https://github.com/atomic-235/nixos-update-flake";
    license = licenses.mit;
    platforms = [ "x86_64-linux" ];
    mainProgram = "nixos-update";
  };
}
