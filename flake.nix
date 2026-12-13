{
  description = "Lever Harness — Rust development environment";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/31ecbaca1bdefa45dffc409f0250bd8039ea0010";
  # The Android shell's Rust only: nixpkgs builds `rustc` for the host, and an
  # app for a phone needs the standard library for the phone's targets too.
  # Nothing else of the flake reads it.
  inputs.rust-overlay.url = "github:oxalica/rust-overlay";
  inputs.rust-overlay.inputs.nixpkgs.follows = "nixpkgs";

  outputs = { self, nixpkgs, rust-overlay, ... }:
    let
      systems = [ "aarch64-darwin" "x86_64-darwin" "aarch64-linux" "x86_64-linux" ];
      forAll = nixpkgs.lib.genAttrs systems;
      pkgsFor = system: nixpkgs.legacyPackages.${system};
      version =
        (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
      # Nix strips `.git`, so a build here is told the commit it fetched
      # instead: its sha, its date, and whether the tree has changes. Tags are
      # not in the source either, so all it can say of one is the describe git
      # would print at a commit no tag reaches: the version, the whole
      # history's count, the sha.
      gitDirty = self ? dirtyRev || self ? dirtyShortRev;
      gitRev =
        builtins.replaceStrings [ "-dirty" ] [ "" ]
          (self.shortRev or self.dirtyShortRev or "");
      gitCount = self.revCount or null;
      gitDescribe =
        if gitCount == null || gitRev == ""
        then ""
        else "v${version}-${toString gitCount}-g${gitRev}";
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
          inherit version;
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          inherit doCheck;
          # The source the version names, since the source carries no `.git`.
          # A tag is known only where the build says it is: `LH_RELEASE=1`
          # stamps the workspace's version alone.
          LH_GIT_DESCRIBE = gitDescribe;
          LH_GIT_REV = gitRev;
          # `lastModifiedDate` carries a time the version does not show.
          LH_GIT_DATE = builtins.substring 0 8 (self.lastModifiedDate or "");
          LH_GIT_DIRTY = if gitDirty then "1" else "";
          cargoBuildFlags = [ "-p" "lh" "--bin" "lh" ]
            ++ lib.optionals (!doCheck) [ "--features" "web" ];
          # Every workspace crate's tests, as `mk test` runs them.
          cargoTestFlags = [ "--workspace" ];
          nativeBuildInputs = [ pkgs.installShellFiles ] ++ lib.optionals (!doCheck) [ pkgs.lld ];
          preBuild = lib.optionalString (!doCheck) ''
            sh scripts/web-wasm "$PWD/target"
            export LH_WEB_WASM="$PWD/target/wasm32-unknown-unknown/release/lh_web.wasm"
          '';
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
          meta = {
            description = "Lever Harness — lean, fast, customizable agent harness";
            homepage = "https://github.com/lever-tech/harness";
            license = with lib.licenses; [ mit asl20 ];
            mainProgram = "lh";
          };
          __darwinAllowLocalNetworking = true;
        };

      # A lint pass. `buildRustPackage` already vendors the lockfile's crates
      # and points cargo at them, so the pass runs offline with the very
      # sources the build uses. Its buildPhase is the check, and it installs
      # nothing: the derivation itself is the result. `inputs` are the tools
      # the command needs beyond the builder's own cargo and rustc.
      lint = system: name: inputs: command:
        let pkgs = pkgsFor system; in
          pkgs.rustPlatform.buildRustPackage {
            pname = "lh-${name}-check";
            inherit version;
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = inputs;
            doCheck = false;
            buildPhase = command;
            installPhase = "touch $out";
          };
    in {
      devShells = forAll (system:
        let
          pkgs = pkgsFor system;
          inherit (pkgs) lib;
          # The platform libraries Tauri's `wry` draws through on Linux: the
          # app links them, and their `.pc` files are what its build scripts
          # ask `pkg-config` for. macOS draws through the system's `WKWebView`
          # and needs none of them. Nothing of the workspace's own graph does.
          gui = lib.optionals pkgs.stdenv.hostPlatform.isLinux (with pkgs; [
            webkitgtk_4_1 libsoup_3 gtk3 librsvg openssl
            glib cairo pango gdk-pixbuf atk
          ]);
        in {
          default = pkgs.mkShell {
            # Each worktree builds in its own `target/`, cargo's default, so
            # one worktree's tests never run another's `lh`. `lld` brings
            # `wasm-ld`, which `mk build-web` needs.
            packages = [
              pkgs.rustc pkgs.cargo pkgs.rustfmt pkgs.clippy pkgs.lld
              pkgs.gitMinimal pkgs.cacert pkgs.coreutils
            ];
          };

          # The desktop wrapper, which is no member of the workspace:
          # `nix develop .#desktop -c cargo build
          # --manifest-path desktop/src-tauri/Cargo.toml`. The libraries are
          # carried twice on purpose: once for `pkg-config` at build time, and
          # once on `LD_LIBRARY_PATH` so the binary the shell built starts from
          # the same shell.
          desktop = pkgs.mkShell {
            packages = [
              pkgs.rustc pkgs.cargo pkgs.rustfmt pkgs.clippy
            ] ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.pkg-config ] ++ gui;
            shellHook = lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
              export PKG_CONFIG_PATH="${lib.makeSearchPathOutput "dev" "lib/pkgconfig" gui}:''${PKG_CONFIG_PATH:-}"
              export LD_LIBRARY_PATH="${lib.makeLibraryPath gui}:''${LD_LIBRARY_PATH:-}"
            '';
          };
        } // lib.optionalAttrs (system == "x86_64-linux" || system == "aarch64-darwin") {
          # The same app for Android: `nix develop .#android`, then
          # `cargo tauri android build` in `desktop/` (`desktop/README.md`).
          # The SDK is Google's and unfree, and its licence is accepted here,
          # for this shell alone. The emulator and its image are what
          # `scripts/android-run` boots to see the app without a phone.
          android =
            let
              mobile = import nixpkgs {
                inherit system;
                overlays = [ rust-overlay.overlays.default ];
                config = { allowUnfree = true; android_sdk.accept_license = true; };
              };
              # The toolchain `rust-toolchain.toml` pins, with the phones'
              # targets beside the host's and the browser's.
              rust = mobile.rust-bin.stable."1.99.0".default.override {
                targets = [
                  "aarch64-linux-android" "armv7-linux-androideabi"
                  "i686-linux-android" "x86_64-linux-android"
                  "wasm32-unknown-unknown"
                ];
              };
              sdk = (mobile.androidenv.composeAndroidPackages {
                # The app compiles against 37, the Tauri library it links
                # against 36.
                platformVersions = [ "36" "37.0" ];
                # The Android Gradle plugin builds with its own default
                # (36.0.0), and `aapt2` is the newer one's: the store is no
                # place Gradle can install either into.
                buildToolsVersions = [ "36.0.0" "37.0.0" ];
                includeNDK = true;
                ndkVersions = [ "29.0.14206865" ];
                includeEmulator = true;
                includeSystemImages = true;
                systemImageTypes = [ "google_apis" ];
                abiVersions = [ "x86_64" ];
              }).androidsdk;
              home = "${sdk}/libexec/android-sdk";
            in
            mobile.mkShell {
              packages = [ rust mobile.cargo-tauri mobile.jdk17 mobile.lld sdk ];
              ANDROID_HOME = home;
              ANDROID_SDK_ROOT = home;
              NDK_HOME = "${home}/ndk/29.0.14206865";
              JAVA_HOME = mobile.jdk17.home;
              # Gradle's own `aapt2` is a glibc binary NixOS cannot start: the
              # SDK's, built for this system, stands in for it.
              GRADLE_OPTS = "-Dorg.gradle.project.android.aapt2FromMavenOverride=${home}/build-tools/37.0.0/aapt2";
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
          web = self.packages.${system}.default;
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
          clippy = lint system "clippy" [ pkgs.clippy ] "cargo clippy --offline --locked --workspace --all-targets -- -D warnings";
          # The portable crates must build for the browser target, as
          # `mk wasm-core` runs it. `cargo check` links nothing, so it needs
          # neither clippy nor rustfmt.
          wasm-core = lint system "wasm-core" [] "sh scripts/wasm-core";
          audit =
            let
              src = pkgs.lib.fileset.toSource {
                root = ./.;
                fileset = pkgs.lib.fileset.unions [
                  ./scripts/audit-sessions.py
                  ./scripts/test-audit-sessions.py
                ];
              };
            in
            pkgs.runCommand "lh-audit-check" {
              nativeBuildInputs = [ pkgs.python3 ];
            } ''
              python3 -B ${src}/scripts/test-audit-sessions.py
              touch $out
            '';
          web-js =
            let
              src = pkgs.lib.fileset.toSource {
                root = ./.;
                fileset = pkgs.lib.fileset.unions [
                  ./crates/web/site/link.mjs
                  ./crates/web/site/objects.mjs
                  ./crates/web/site/reveal.mjs
                  ./crates/web/site/transport.mjs
                  ./crates/web/tests/link.test.mjs
                  ./crates/web/tests/objects.test.mjs
                  ./crates/web/tests/reveal.test.mjs
                  ./crates/web/tests/transport.test.mjs
                ];
              };
            in
            pkgs.runCommand "lh-web-js-check" {
              nativeBuildInputs = [ pkgs.nodejs ];
            } ''
              node --test \
                ${src}/crates/web/tests/link.test.mjs \
                ${src}/crates/web/tests/objects.test.mjs \
                ${src}/crates/web/tests/reveal.test.mjs \
                ${src}/crates/web/tests/transport.test.mjs
              touch $out
            '';
        });
    };
}
