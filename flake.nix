{
  description = "QQMusic Lite desktop player";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";

  outputs =
    { nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      qqmusic-lite = pkgs.callPackage ./package.nix { };
    in
    {
      packages.${system} = {
        default = qqmusic-lite;
        inherit qqmusic-lite;
      };

      checks.${system}.qqmusic-lite = qqmusic-lite;
      devShells.${system}.default = import ./shell.nix { inherit pkgs qqmusic-lite; };
    };
}
