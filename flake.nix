{
  description = "Native agent harness — Rust development environment";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/c043004d1c6985732bcc1cbc5a9c9aecbbb4e0f0";

  outputs = { nixpkgs, ... }:
    let
      systems = [ "aarch64-darwin" "x86_64-darwin" "aarch64-linux" "x86_64-linux" ];
      forAll = nixpkgs.lib.genAttrs systems;
      pkgsFor = system: nixpkgs.legacyPackages.${system};
    in {
      devShells = forAll (system:
        let pkgs = pkgsFor system; in {
          default = pkgs.mkShell {
            packages = [
              pkgs.rustc pkgs.cargo pkgs.rustfmt pkgs.clippy pkgs.gitMinimal
              pkgs.pkg-config pkgs.openssl.dev pkgs.openssl.out pkgs.cacert
            ];
          };
        });

      # The build artifact, built hermetically with vendored-by-lockfile deps.
      packages = forAll (system:
        let pkgs = pkgsFor system; in {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "harness";
            version = "0.0.0";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            doCheck = false; # integration tests need openssl; not wired here yet
          };
        });

      # Checks are derivations: content-hashed and cached in the store.
      checks = forAll (system:
        let pkgs = pkgsFor system; in {
          fmt = pkgs.runCommand "harness-fmt-check" {
            nativeBuildInputs = [ pkgs.cargo pkgs.rustfmt ];
          } ''
            cp -r ${./.} source
            chmod -R u+w source
            cd source
            cargo fmt --all -- --check
            touch $out
          '';
        });

      # Task-runner style entry points: `nix run .#fmt`.
      apps = forAll (system:
        let pkgs = pkgsFor system; in {
          fmt = {
            type = "app";
            program = "${pkgs.writeShellApplication {
              name = "fmt";
              runtimeInputs = [ pkgs.cargo pkgs.rustfmt ];
              text = "cargo fmt --all -- --check";
            }}/bin/fmt";
          };
        });
    };
}
