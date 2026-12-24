{
  description = "Lever Harness — Rust development environment";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/31ecbaca1bdefa45dffc409f0250bd8039ea0010";

  outputs = { self, nixpkgs, ... }:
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
      lh = system: doCheck: lhWith { inherit system doCheck; pkgs = pkgsFor system; };

      # `pkgs` is what it is built for and `system` what builds it; `release`
      # stamps the workspace's version as the tag's.
      lhWith = { system, pkgs, doCheck, release ? false }:
        let inherit (pkgs) lib; in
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
          LH_RELEASE = lib.optionalString release "1";
          cargoBuildFlags = [ "-p" "lh" "--bin" "lh" ]
            ++ lib.optionals (!doCheck) [ "--features" "web" ];
          # Every workspace crate's tests.
          cargoTestFlags = [ "--workspace" ];
          nativeBuildInputs = [ pkgs.buildPackages.installShellFiles pkgs.buildPackages.lld ];
          CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld";
          CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld";
          LH_WEB_DIR = lib.optionalString (!doCheck) "${page system}";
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
            nativeBuildInputs = [ pkgs.lld ] ++ inputs;
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld";
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld";
            doCheck = false;
            buildPhase = command;
            installPhase = "touch $out";
          };

      # What the graphical client is built from, so that a change elsewhere
      # leaves its slow builds standing.
      guiSource = lib: lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./crates ./gui ];
      };
      guiLock = {
        lockFile = ./gui/Cargo.lock;
        # Rune is on no registry: its revision is in the lockfile.
        allowBuiltinFetchGit = true;
      };

      # The page `lh serve` hands out: the graphical client, for a browser.
      page = system:
        let pkgs = pkgsFor system; in
        pkgs.rustPlatform.buildRustPackage {
          pname = "lh-page";
          inherit version;
          src = guiSource pkgs.lib;
          cargoRoot = "gui";
          cargoLock = guiLock;
          nativeBuildInputs = [ pkgs.lld pkgs.wasm-bindgen-cli_0_2_129 pkgs.binaryen ];
          doCheck = false;
          buildPhase = "sh gui/build-page \"$out\"";
          dontInstall = true;
          dontFixup = true;
        };

      # The targets one machine makes archives for: Linux makes both of its own,
      # and a Mac the one it is. Linked statically, one Linux binary runs on
      # every distribution.
      releases = system:
        let pkgs = pkgsFor system; in
        if pkgs.stdenv.hostPlatform.isLinux then {
          linux-x86_64 = pkgs.pkgsCross.musl64.pkgsStatic;
          linux-aarch64 = pkgs.pkgsCross.aarch64-multiplatform-musl.pkgsStatic;
        } else {
          "macos-${pkgs.stdenv.hostPlatform.parsed.cpu.name}" = pkgs.pkgsStatic;
        };

      # The licences of everything in a release's binary, which those licences
      # ask to go with it: each crate's own, the page's, and the C library's.
      notices = system:
        let
          pkgs = pkgsFor system;
          vendored = pkgs.rustPlatform.importCargoLock;
          lock = builtins.fromTOML (builtins.readFile ./gui/Cargo.lock);
          rune = pkgs.lib.findFirst (crate: crate.name == "rune") null lock.package;
          runeRev = pkgs.lib.last (pkgs.lib.splitString "#" rune.source);
          runeSource = builtins.fetchGit {
            url = "https://github.com/anomalyco/rune";
            rev = runeRev;
            allRefs = true;
          };
        in
        pkgs.runCommand "lh-notices" { } ''
          say() { printf '\n=== %s ===\n\n' "$1"; cat "$2"; }
          {
            echo "lh carries the work of others, under these licences."
            for crate in ${vendored { lockFile = ./Cargo.lock; }}/*/ ${vendored guiLock}/*/; do
              name=$(basename "$crate")
              case " $seen " in *" $name "*) continue ;; esac
              seen="$seen $name"
              # Rune's crates name their licence, and its text is the project's.
              case "$name" in rune-*|procwatch-*) continue ;; esac
              found=
              for file in "$crate"/*; do
                case $(basename "$file" | tr a-z A-Z) in
                  LICENSE*|LICENCE*|COPYING*|NOTICE*|UNLICENSE*|COPYRIGHT*)
                    test -f "$file" || continue
                    say "$name: $(basename "$file")" "$file"
                    found=1
                    ;;
                esac
              done
              test -n "$found" || { echo "$name has no licence file" >&2; exit 1; }
            done
            say "Rune" ${runeSource}/LICENSE
            say "Rune: third parties" ${runeSource}/THIRD_PARTY_NOTICES.md
            say "Rune: highlighting" ${runeSource}/crates/rune-highlights/vendor/LICENSE.md
            say "Inter" ${./gui/page/fonts/LICENSE-Inter.txt}
            say "JetBrains Mono" ${./gui/page/fonts/LICENSE-JetBrainsMono.txt}
            say "The English dictionary" ${./crates/spell/dictionary/LICENSE-en_US.txt}
            tar -xzOf ${pkgs.musl.src} --wildcards '*/COPYRIGHT' > musl
            say "musl" musl
          } > $out
        '';

      # What a release publishes: an archive for each target and its checksum,
      # by the names `install.sh` asks for.
      release = system:
        let
          pkgs = pkgsFor system;
          inherit (pkgs) lib;
          archive = target: targetPkgs: ''
            name=lh-${version}-${target}
            mkdir -p $name
            install -m755 ${lhWith { inherit system; pkgs = targetPkgs; doCheck = false; release = true; }}/bin/lh $name/lh
            cp lh.1 $name/lh.1
            cp ${./LICENSE-MIT} $name/LICENSE-MIT
            cp ${./LICENSE-APACHE} $name/LICENSE-APACHE
            cp ${notices system} $name/NOTICES
            chmod -R u+w $name
            tar --sort=name --mtime=@1 --owner=0 --group=0 --numeric-owner -cf - $name |
              gzip -9n > $out/$name.tar.gz
            (cd $out && sha256sum $name.tar.gz > $name.tar.gz.sha256)
          '';
        in
        pkgs.runCommand "lh-release-${version}" { } ''
          mkdir -p $out
          ${lh system false}/bin/lh --man > lh.1
          ${lib.concatStrings (lib.mapAttrsToList archive (releases system))}
        '';

      # What the native client opens by name when it starts on Linux, and links
      # to nothing of: macOS has all of it in the system.
      drawing = pkgs: pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (with pkgs; [
        fontconfig freetype libxkbcommon vulkan-loader wayland
        libx11 libxcb
      ]);

      # The native client: `nix run .#desktop`. It carries the `lh` of the same
      # commit beside it, since the two speak one version of the protocol.
      desktop = system:
        let
          pkgs = pkgsFor system;
          inherit (pkgs) lib;
          drawn = drawing pkgs;
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = "lh-desktop";
          inherit version;
          src = guiSource lib;
          cargoRoot = "gui";
          buildAndTestSubdir = "gui";
          cargoLock = guiLock;
          nativeBuildInputs = [ pkgs.copyDesktopItems pkgs.makeWrapper pkgs.lld ];
          CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld";
          CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld";
          # The entry a launcher shows, named as the app names itself to the
          # notification server, which finds the icon by it.
          desktopItems = [
            (pkgs.makeDesktopItem {
              name = "tech.lever.harness";
              desktopName = "Lever Harness";
              exec = "lh-desktop";
              icon = "tech.lever.harness";
              categories = [ "Development" ];
            })
          ];
          postInstall = ''
            install -Dm644 gui/icons/icon.png \
              $out/share/icons/hicolor/512x512/apps/tech.lever.harness.png
            wrapProgram $out/bin/lh-desktop \
              --set-default LH_BIN ${lh system false}/bin/lh ${lib.optionalString (drawn != [ ])
                "--prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath drawn}"}
          '';
          meta = {
            description = "Lever Harness — the native client";
            homepage = "https://github.com/lever-tech/harness";
            license = with lib.licenses; [ mit asl20 ];
            mainProgram = "lh-desktop";
          };
        };
    in {
      devShells = forAll (system:
        let
          pkgs = pkgsFor system;
          inherit (pkgs) lib;
          drawn = drawing pkgs;
        in {
          default = pkgs.mkShell {
            # Each worktree builds in its own `target/`, cargo's default, so
            # one worktree's tests never run another's `lh`. `lld` brings
            # `wasm-ld` and fast Linux linking, and `sccache` shares compiled
            # third-party dependencies across worktrees.
            packages = [
              pkgs.rustc pkgs.cargo pkgs.rustfmt pkgs.clippy pkgs.lld
              pkgs.sccache pkgs.gitMinimal pkgs.cacert pkgs.coreutils
            ];
            RUSTC_WRAPPER = "${pkgs.sccache}/bin/sccache";
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld";
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld";
          };

          # Fastest local dev iteration shell: same pinned `rustc`, with
          # parallel rustc frontend (`-Z threads=4`), `debug = 0`, `lld`, and
          # `sccache`. Use `nix develop .#fast`.
          fast = pkgs.mkShell {
            packages = [
              pkgs.rustc pkgs.cargo pkgs.rustfmt pkgs.clippy pkgs.lld
              pkgs.sccache pkgs.gitMinimal pkgs.cacert pkgs.coreutils
            ];
            RUSTC_WRAPPER = "${pkgs.sccache}/bin/sccache";
            RUSTC_BOOTSTRAP = "1";
            CARGO_PROFILE_DEV_DEBUG = "0";
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld -Z threads=4";
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld -Z threads=4";
            CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS = "-Z threads=4";
            CARGO_TARGET_X86_64_APPLE_DARWIN_RUSTFLAGS = "-Z threads=4";
          };

          # The graphical client, which is no member of the workspace:
          # `nix develop .#desktop -c cargo build --manifest-path
          # gui/Cargo.toml`, and `gui/build-page DIR` for its page. What it opens at run time is on
          # `LD_LIBRARY_PATH`, so the binary the shell built starts from it.
          desktop = pkgs.mkShell {
            packages = [
              pkgs.rustc pkgs.cargo pkgs.rustfmt pkgs.clippy pkgs.lld
              pkgs.wasm-bindgen-cli_0_2_129 pkgs.binaryen
            ];
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld";
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld";
            shellHook = lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
              export LD_LIBRARY_PATH="${lib.makeLibraryPath drawn}:''${LD_LIBRARY_PATH:-}"
            '';
          };
        });

      # `nix build` and `nix profile install` take the binary; `nix run` runs
      # it.
      packages = forAll (system: {
        default = lh system false;
        desktop = desktop system;
        page = page system;
        # The archives a release publishes: `docs/releasing.md`.
        release = release system;
      });

      # Checks are derivations: content-hashed and cached in the store.
      # `nix flake check` runs them all: the gate a change passes
      # before it lands on `main`.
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
          # The portable crates must build for the browser target. `cargo check`
          # links nothing, so it needs neither clippy nor rustfmt.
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
          orchestration =
            let
              src = pkgs.lib.fileset.toSource {
                root = ./.;
                fileset = ./examples/orchestration;
              };
            in
            pkgs.runCommand "lh-orchestration-check" {
              nativeBuildInputs = [ pkgs.python3 ];
            } ''
              cd ${src}/examples/orchestration
              timeout 60s python3 -B -m unittest discover -s . -p 'test_*.py'
              touch $out
            '';
          # The graphical client is its own Cargo workspace: its lints and its
          # tests, on a window of no screen.
          gui = pkgs.rustPlatform.buildRustPackage {
            pname = "lh-gui-check";
            inherit version;
            src = guiSource pkgs.lib;
            cargoRoot = "gui";
            cargoLock = guiLock;
            nativeBuildInputs = [ pkgs.lld pkgs.clippy pkgs.rustfmt ];
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld";
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=lld";
            doCheck = false;
            buildPhase = ''
              cd gui
              cargo fmt -- --check
              cargo clippy --offline --locked --all-targets -- -D warnings
              cargo test --offline --locked
            '';
            installPhase = "touch $out";
          };
        });
    };
}
