{
  description = "Lever Harness — Rust development environment";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/31ecbaca1bdefa45dffc409f0250bd8039ea0010";

  outputs = { self, nixpkgs, ... }:
    let
      systems = [ "aarch64-darwin" "x86_64-darwin" "aarch64-linux" "x86_64-linux" ];
      forAll = nixpkgs.lib.genAttrs systems;
      pkgsFor = system: nixpkgs.legacyPackages.${system};
      # One optimized browser artifact shared by distribution and ABI tests.
      # A clean source archive contains no ignored web/lh.wasm; native packages
      # select this artifact explicitly.
      wasm = system:
        let pkgs = pkgsFor system; in
          pkgs.rustPlatform.buildRustPackage {
            pname = "lh-wasm";
            version = "0.0.0";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ pkgs.lld.out pkgs.binaryen ];
            doCheck = false;
            buildPhase = ''
              runHook preBuild
              sh scripts/build-wasm
              runHook postBuild
            '';
            installPhase = ''
              runHook preInstall
              install -Dm444 "''${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/wasm/lh_wasm.optimized.wasm" "$out/share/lh/lh.wasm"
              runHook postInstall
            '';
          };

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
          cargoBuildFlags = [ "-p" "lh" "--bin" "lh" ];
          LH_WASM = "${wasm system}/share/lh/lh.wasm";
          # Every workspace crate's tests, as `mk test` runs them.
          cargoTestFlags = [ "--workspace" ];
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
            # Each worktree builds in its own `target/`, cargo's default, so
            # one worktree's tests never run another's `lh`.
            packages = [
              pkgs.rustc pkgs.cargo pkgs.rustfmt pkgs.clippy pkgs.gitMinimal
              pkgs.cacert pkgs.nodejs pkgs.lld.out pkgs.coreutils pkgs.binaryen
            ];
          };
        } // pkgs.lib.optionalAttrs (system != "x86_64-darwin") {
          browser = pkgs.mkShell {
            inputsFrom = [ self.devShells.${system}.default ];
            LH_BROWSER = "${pkgs.playwright-driver.components.chromium-headless-shell}"
              + (if pkgs.stdenv.hostPlatform.isDarwin
                then "/chrome-headless-shell-mac-arm64/chrome-headless-shell"
                else if system == "aarch64-linux"
                then "/chrome-headless-shell-linux-arm64/chrome-headless-shell"
                else "/chrome-headless-shell-linux64/chrome-headless-shell");
          };
        });

      # `nix build` and `nix profile install` take the binary; `nix run` runs
      # it.
      packages = forAll (system: {
        default = lh system false;
      } // (pkgsFor system).lib.optionalAttrs (pkgsFor system).stdenv.hostPlatform.isDarwin {
        desktop-attach = import ./desktop/attach.nix { pkgs = pkgsFor system; };
      });

      # Checks are derivations: content-hashed and cached in the store.
      # `nix flake check` runs them all: the one command CI needs.
      checks = forAll (system:
        let pkgs = pkgsFor system; in {
          tests = lh system true;
          # `mk test-client-js`: the page's tests that need no WebAssembly.
          client = pkgs.runCommand "lh-client-check" {
            nativeBuildInputs = [ pkgs.nodejs ];
          } ''
            export HOME="$TMPDIR"
            node --test ${./.}/web/app.test.mjs ${./.}/web/page.test.mjs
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
          clippy = lint system "clippy" [] "cargo clippy --offline --locked --workspace --all-targets -- -D warnings";
          # The portable crates must build for the browser target, as
          # `mk wasm-core` runs it.
          wasm-core = lint system "wasm-core" [] "cargo check --offline --locked -p lh-core -p lh-yaml -p lh-config -p lh-engine -p lh-front --target wasm32-unknown-unknown";
          # The page's guard, after its own fixtures, as `mk lint`.
          lint = pkgs.runCommand "lh-lint-check" {
            nativeBuildInputs = [ pkgs.nodejs ];
          } ''
            cd ${./.}
            node scripts/web-lint.mjs --self-test
            node scripts/web-lint.mjs web
            touch $out
          '';
          # Exercise the same immutable artifact embedded by the package,
          # rather than independently rebuilding/optimizing it for each check.
          wasm-test = pkgs.runCommand "lh-wasm-test" {
            nativeBuildInputs = [ pkgs.nodejs ];
          } ''
            export HOME="$TMPDIR"
            LH_WASM="${wasm system}/share/lh/lh.wasm" \
              node --test ${./.}/web/lh.test.mjs ${./.}/web/app.test.mjs
            touch $out
          '';
        });
    };
}
