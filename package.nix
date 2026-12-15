{
  lib,
  stdenvNoCC,
  fetchurl,
}:

let
  data = builtins.fromJSON (builtins.readFile ./version.json);
  system = stdenvNoCC.hostPlatform.system;

  asset =
    {
      x86_64-linux = "nixos-update-linux-x86_64";
    }
    .${system} or (throw "nixos-update: unsupported system ${system}");
in
stdenvNoCC.mkDerivation {
  pname = "nixos-update";
  version = data.version;

  # Static musl binary with zero /nix/store references, so a plain fixed-output
  # fetch is enough. The tool runs git, nix, sudo, nixos-rebuild, home-manager
  # and ai-commit from the caller's PATH, exactly as the shell helpers did.
  src = fetchurl {
    url = "https://github.com/atomic-235/nixos-update-flake/releases/download/v${data.version}/${asset}";
    hash = data.assets.${system};
  };

  dontUnpack = true;

  installPhase = ''
    runHook preInstall
    install -Dm755 "$src" "$out/bin/nixos-update"
    runHook postInstall
  '';

  meta = with lib; {
    description = "NixOS and home-manager update and switch helpers (static release binary)";
    homepage = "https://github.com/atomic-235/nixos-update-flake";
    license = licenses.mit;
    platforms = [ "x86_64-linux" ];
    mainProgram = "nixos-update";
  };
}
