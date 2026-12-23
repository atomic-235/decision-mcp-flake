{
  lib,
  stdenvNoCC,
  fetchurl,
}:

let
  data = builtins.fromJSON (builtins.readFile ./version.json);
  version = (lib.importTOML ./Cargo.toml).package.version;
  system = stdenvNoCC.hostPlatform.system;

  asset =
    {
      x86_64-linux = "decision-mcp-linux-x86_64";
    }
    .${system} or (throw "decision-mcp: unsupported system ${system}");
in
stdenvNoCC.mkDerivation {
  pname = "decision-mcp";
  inherit version;

  # Static musl binary with zero /nix/store references, so a plain fixed-output
  # fetch is enough.
  src = fetchurl {
    url = "https://github.com/atomic-235/decision-mcp-flake/releases/download/v${version}/${asset}";
    hash = data.assets.${system};
  };

  dontUnpack = true;

  installPhase = ''
    runHook preInstall
    install -Dm755 "$src" "$out/bin/decision-mcp"
    runHook postInstall
  '';

  meta = import ./meta.nix { inherit lib; };
}
