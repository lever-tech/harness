{
  description = "Lever Harness — Rust development environment";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/c043004d1c6985732bcc1cbc5a9c9aecbbb4e0f0";

  outputs = { nixpkgs, ... }:
    let
      systems = [ "aarch64-darwin" "x86_64-darwin" "aarch64-linux" "x86_64-linux" ];
      forAll = nixpkgs.lib.genAttrs systems;
      pkgsFor = system: nixpkgs.legacyPackages.${system};
      # The build artifact, built hermetically with vendored-by-lockfile deps.
      # `meta.mainProgram` is what `nix run` execs. Tests are off unless a
      # build asks for them: they spawn the binary and bind loopback, which
      # the sandbox allows.
      lh = system: doCheck:
        (pkgsFor system).rustPlatform.buildRustPackage {
          pname = "lh";
          version = "0.0.0";
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          inherit doCheck;
          meta.mainProgram = "lh";
          __darwinAllowLocalNetworking = true;
        };
    in {
      devShells = forAll (system:
        let pkgs = pkgsFor system; in {
          default = pkgs.mkShell {
            packages = [
              pkgs.rustc pkgs.cargo pkgs.rustfmt pkgs.clippy pkgs.gitMinimal
              pkgs.cacert
            ];
          };
        });

      # `nix build` and `nix profile install` take the binary, `nix run` runs
      # it, and `nix build .#tests` runs the suite as part of the build.
      packages = forAll (system: {
        default = lh system false;
        tests = lh system true;
      });

      # Checks are derivations: content-hashed and cached in the store.
      checks = forAll (system:
        let pkgs = pkgsFor system; in {
          tests = lh system true;
          fmt = pkgs.runCommand "lh-fmt-check" {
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
