# Reuse Nixpkgs' pinned Tauri source and complete vendored lockfile. This
# qualification spike replaces only the upstream example entry, not the UI.
{ pkgs }:
pkgs.rustPlatform.buildRustPackage {
  pname = "lh-attach";
  version = "0.0.0";
  inherit (pkgs.cargo-tauri) src cargoDeps;
  postPatch = ''
    substituteInPlace crates/tauri/Cargo.toml \
      --replace-fail '[dev-dependencies]' '[dev-dependencies]
    libc = "0.2"'
    cp ${./attach.rs} examples/helloworld/main.rs
    cp ${./tauri.conf.json} examples/helloworld/tauri.conf.json
    printf '<!doctype html><title>lh attach</title>' > examples/helloworld/index.html
  '';
  cargoBuildFlags = [ "-p" "tauri" "--example" "helloworld" ];
  cargoTestFlags = [ "-p" "tauri" "--example" "helloworld" ];
  doCheck = true;
  installPhase = ''
    mkdir -p "$out/Applications/lh attach.app/Contents/MacOS"
    cp target/${pkgs.stdenv.hostPlatform.rust.rustcTarget}/release/examples/helloworld \
      "$out/Applications/lh attach.app/Contents/MacOS/lh-attach"
    cat > "$out/Applications/lh attach.app/Contents/Info.plist" <<'PLIST'
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0"><dict>
    <key>CFBundleExecutable</key><string>lh-attach</string>
    <key>CFBundleIdentifier</key><string>dev.lever.lh.attach</string>
    <key>CFBundleName</key><string>lh attach</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleVersion</key><string>0.0.0</string>
    <key>NSHighResolutionCapable</key><true/>
    </dict></plist>
    PLIST
  '';
  meta.platforms = pkgs.lib.platforms.darwin;
}
