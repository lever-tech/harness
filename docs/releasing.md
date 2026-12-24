# Releasing

There is no CI. Whoever releases runs this, from a clean `main` that passes
`nix flake check`.

1. Set `version` in `Cargo.toml` and in `gui/Cargo.toml`, run
   `cargo update --workspace` in both, and commit. If the log's format changed since the last
   release, its converter and its test are already in (`AGENTS.md`).
2. Build the archives. Linux makes both of its own; a Mac makes the one for its
   processor.

   ```sh
   nix build .#release && ls result/
   ```

3. Try one: unpack it, then `./lh --version` and a first run in an empty home.

   ```sh
   HOME=$(mktemp -d) ./lh
   ```

4. Tag and publish. The archives' names are what `install.sh` asks for, and the
   checksums go with them.

   ```sh
   git tag v0.1.0 && git push origin v0.1.0
   gh release create v0.1.0 --draft --title 0.1.0 result/*
   ```

   On the Mac, `gh release upload v0.1.0 result/*`. Then take it out of draft:
   until then `install.sh` finds the release before.

5. Run `install.sh` on a machine that has never seen `lh`.
