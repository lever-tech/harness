//! Embed exactly the selected WASM bytes, with no runtime filesystem fallback.
use std::{fs, io, path::Path};

fn embed(named: &Path, asset: &Path, optional: bool) -> io::Result<()> {
    let bytes = match fs::read(named) {
        Ok(bytes) if bytes.is_empty() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty WASM artifact",
            ));
        }
        Ok(bytes) => bytes,
        Err(error) if optional && error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    fs::write(asset, bytes)
}

#[cfg(not(test))]
fn main() {
    use std::{env, path::PathBuf};
    let root =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("cargo manifest")).join("../..");
    println!("cargo:rerun-if-changed={}", root.join("web").display());
    println!("cargo:rerun-if-env-changed=LH_WASM");
    let selected = env::var_os("LH_WASM");
    let optional = selected.is_none();
    let named = selected
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                root.join(path)
            }
        })
        .unwrap_or_else(|| root.join("web/lh.wasm"));
    if named.exists() {
        println!("cargo:rerun-if-changed={}", named.display());
    }
    let asset = Path::new(&env::var_os("OUT_DIR").expect("cargo output")).join("lh.wasm");
    embed(&named, &asset, optional)
        .unwrap_or_else(|error| panic!("cannot embed {}: {error}", named.display()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absent_optional_local_artifact_keeps_native_development_available() {
        let root = lh_testkit::tempdir();
        let source = root.path().join("absent.wasm");
        let asset = root.path().join("embedded.wasm");
        embed(&source, &asset, true).unwrap();
        assert!(fs::read(asset).unwrap().is_empty());
    }

    #[test]
    fn an_explicit_missing_artifact_is_not_an_optional_browser() {
        let root = lh_testkit::tempdir();
        let source = root.path().join("absent.wasm");
        let asset = root.path().join("embedded.wasm");
        fs::write(&asset, b"previous asset").unwrap();
        let error = embed(&source, &asset, false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read(asset).unwrap(), b"previous asset");
    }

    #[test]
    fn an_empty_selected_artifact_is_never_published() {
        let root = lh_testkit::tempdir();
        let source = root.path().join("empty.wasm");
        let asset = root.path().join("embedded.wasm");
        fs::write(&source, []).unwrap();
        for optional in [false, true] {
            fs::write(&asset, b"previous asset").unwrap();
            let error = embed(&source, &asset, optional).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(fs::read(&asset).unwrap(), b"previous asset");
        }
    }

    #[test]
    fn embedding_preserves_the_exact_selected_bytes() {
        let root = lh_testkit::tempdir();
        let source = root.path().join("selected.wasm");
        let asset = root.path().join("embedded.wasm");
        let bytes = b"\0asm\x01\0\0\0";
        fs::write(&source, bytes).unwrap();
        for optional in [false, true] {
            embed(&source, &asset, optional).unwrap();
            assert_eq!(fs::read(&asset).unwrap(), bytes);
        }
    }

    #[test]
    fn optional_is_not_permission_to_ignore_other_read_errors() {
        let root = lh_testkit::tempdir();
        let asset = root.path().join("embedded.wasm");
        fs::write(&asset, b"previous asset").unwrap();
        assert!(embed(root.path(), &asset, true).is_err());
        assert_eq!(fs::read(asset).unwrap(), b"previous asset");
    }
}
