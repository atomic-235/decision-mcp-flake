{
  lib,
  pkgsStatic,
  jq,
}:

# Built by CI, not by consumers: the resulting binary is published as the
# release asset that package.nix fetches.
#
# pkgsStatic gives a fully static musl binary, so the asset has no /nix/store
# references and a plain fixed-output fetch can consume it.
let
  version = (lib.importTOML ./Cargo.toml).package.version;
in
pkgsStatic.rustPlatform.buildRustPackage {
  pname = "decision-mcp";
  inherit version;

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      ./tests
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;

  nativeCheckInputs = [ jq ];
  meta = import ./meta.nix { inherit lib; };
}
