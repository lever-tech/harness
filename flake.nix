{
  description = "Lever Harness — Rust development environment";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/31ecbaca1bdefa45dffc409f0250bd8039ea0010";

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
        let
          pkgs = pkgsFor system;
          inherit (pkgs) lib;
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = "lh";
          version = "0.0.0";
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          inherit doCheck;
          nativeBuildInputs = [ pkgs.installShellFiles ];
          # The page `man lh` reads is the one the binary prints, captured
          # while the build has it, so nothing in the tree is a second copy of
          # it. A build that cannot run its own binary, a cross build, installs
          # no page rather than a stale one.
          postInstall = lib.optionalString
            (pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform)
            ''
              $out/bin/lh --man > lh.1
              test -s lh.1
              installManPage lh.1
            '';
          meta.mainProgram = "lh";
          __darwinAllowLocalNetworking = true;
        };

      # A lint pass. `buildRustPackage` already vendors the lockfile's crates
      # and points cargo at them, so the pass runs offline with the very
      # sources the build uses. Its buildPhase is the check, and it installs
      # nothing: the derivation itself is the result.
      lint = system: name: extraInputs: command:
        let pkgs = pkgsFor system; in
          pkgs.rustPlatform.buildRustPackage {
            pname = "lh-${name}-check";
            version = "0.0.0";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ pkgs.rustfmt pkgs.clippy ] ++ extraInputs;
            doCheck = false;
            buildPhase = command;
            installPhase = "touch $out";
          };
    in {
      devShells = forAll (system:
        let pkgs = pkgsFor system; in {
          default = pkgs.mkShell {
            packages = [
              pkgs.rustc pkgs.cargo pkgs.rustfmt pkgs.clippy pkgs.gitMinimal
              pkgs.cacert pkgs.nodejs
            ];
            # One build directory for the repository, shared by all of its
            # worktrees: a cold build is paid once, not once per worktree.
            shellHook = ''
              if [ -z "''${CARGO_TARGET_DIR:-}" ]; then
                common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)
                if [ -n "$common" ]; then
                  CARGO_TARGET_DIR="''${XDG_CACHE_HOME:-$HOME/.cache}/lh/target/$(basename "$(dirname "$common")")"
                  export CARGO_TARGET_DIR
                fi
              fi
            '';
          };
        });

      # `nix build` and `nix profile install` take the binary; `nix run` runs
      # it.
      packages = forAll (system: {
        default = lh system false;
      });

      # Checks are derivations: content-hashed and cached in the store.
      # `nix flake check` runs them all: the one command CI needs.
      checks = forAll (system:
        let pkgs = pkgsFor system; in {
          tests = lh system true;
          client = pkgs.runCommand "lh-client-check" {
            nativeBuildInputs = [ pkgs.nodejs ];
          } ''
            export HOME="$TMPDIR"
            node --test ${./.}/web/render.test.mjs ${./.}/web/app.test.mjs ${./.}/web/page.test.mjs
            touch $out
          '';
          # `fmt` needs no dependencies, so it stays a plain command with
          # nothing to resolve; `clippy` compiles every target and so uses the
          # same offline, lockfile-pinned vendoring the build does.
          fmt = pkgs.runCommand "lh-fmt-check" {
            nativeBuildInputs = [ pkgs.cargo pkgs.rustfmt ];
          } ''
            cp -r ${./.} source
            chmod -R u+w source
            cd source
            cargo fmt --all -- --check
            touch $out
          '';
          clippy = lint system "clippy" [] "cargo clippy --offline --locked --all-targets -- -D warnings";
          # The portable fold must build for the browser target and stay free
          # of host calls. This is deliberately outside the fast `mk check`
          # window; it is the permanent wasm fence.
          wasm-core = lint system "wasm-core" [ pkgs.nodejs ] ''
            cargo check --offline --locked -p lh-core --target wasm32-unknown-unknown
            node scripts/core-lint.mjs crates/lh-core/src
          '';
          # The browser bundle and its Node tests, built hermetically.
          wasm-test = (pkgsFor system).rustPlatform.buildRustPackage {
            pname = "lh-wasm-test";
            version = "0.0.0";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ (pkgsFor system).nodejs (pkgsFor system).lld.out ];
            doCheck = false;
            buildPhase = ''
              export HOME="$TMPDIR"
              cargo build --offline --locked -p lh-wasm --target wasm32-unknown-unknown --profile wasm
              LH_WASM="$PWD/target/wasm32-unknown-unknown/wasm/lh_wasm.wasm" \
                node --test web/lh.test.mjs web/app.test.mjs web/render.test.mjs
            '';
            installPhase = "touch $out";
          };
          wasm-size = (pkgsFor system).rustPlatform.buildRustPackage {
            pname = "lh-wasm-size";
            version = "0.0.0";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ (pkgsFor system).nodejs (pkgsFor system).lld.out ];
            doCheck = false;
            buildPhase = ''
              export HOME="$TMPDIR"
              cargo build --offline --locked -p lh-wasm --target wasm32-unknown-unknown --profile wasm
              node scripts/wasm-size.mjs target/wasm32-unknown-unknown/wasm/lh_wasm.wasm
            '';
            installPhase = "touch $out";
          };
        });
    };
}
