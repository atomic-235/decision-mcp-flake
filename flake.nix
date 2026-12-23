{
  description = "decision-mcp, built static and published as a release binary";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs, ... }:
    let
      # Only x86_64-linux assets are published (GitHub runners are x86_64).
      systems = [ "x86_64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        rec {
          default = pkgs.callPackage ./package.nix { };
          static = pkgs.callPackage ./static.nix { };
          decision-mcp = default;
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              cargo
              clippy
              jq
              rust-analyzer
              rustc
              rustfmt
              typescript
            ];
          };
        }
      );

      overlays.default = final: _prev: {
        decision-mcp = final.callPackage ./package.nix { };
      };
    };
}
