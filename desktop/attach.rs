// Attach-only qualification spike. No runtime child, plugins or IPC commands.
use std::{
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
};

fn entry(path: &std::path::Path) -> Result<tauri::Url, &'static str> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "Cannot read private startup file")?;
    let metadata = file.metadata().map_err(|_| "Cannot inspect startup file")?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err("Startup file must be a private regular file");
    }
    let mut text = String::new();
    file.take(16 * 1024 + 1)
        .read_to_string(&mut text)
        .map_err(|_| "Cannot read startup file")?;
    if text.len() > 16 * 1024 {
        return Err("Startup file exceeds 16 KiB");
    }
    let literal = text
        .split_once("const entry = ")
        .ok_or("Startup file has no entry")?
        .1;
    let encoded = serde_json::Deserializer::from_str(literal)
        .into_iter::<String>()
        .next()
        .ok_or("Startup file has no entry")?
        .map_err(|_| "Startup entry is invalid")?;
    let url = tauri::Url::parse(&encoded).map_err(|_| "Startup URL is invalid")?;
    let fragment = url.fragment().unwrap_or_default();
    let secret = fragment.strip_prefix("cap=").unwrap_or_default();
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "http"
        || !host.starts_with("lh-")
        || !host.ends_with(".localhost")
        || host.len() != 53
        || !host[3..43].bytes().all(|byte| byte.is_ascii_hexdigit())
        || url.port().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || secret.len() != 43
        || !secret
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err("Expected a private lh loopback startup URL");
    }
    Ok(url)
}

fn main() {
    let mut arguments = std::env::args_os().skip(1);
    let Some(path) = arguments.next() else {
        eprintln!("usage: lh-attach PRIVATE-STARTUP-FILE");
        std::process::exit(2);
    };
    if arguments.next().is_some() {
        eprintln!("Expected one private startup file path, not a URL or token");
        std::process::exit(2);
    }
    let url = match entry(std::path::Path::new(&path)) {
        Ok(url) => url,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    let origin = url.origin();
    let result = tauri::Builder::default()
        .setup(move |app| {
            tauri::WebviewWindowBuilder::new(app, "attach", tauri::WebviewUrl::External(url))
                .title("lh")
                .inner_size(1000.0, 760.0)
                .on_navigation(move |target| target.origin() == origin)
                .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
                .build()?;
            Ok(())
        })
        .run(tauri::generate_context!(
            "../../examples/helloworld/tauri.conf.json"
        ));
    if result.is_err() {
        // Framework errors may contain the navigated URL. Never print them.
        eprintln!("Could not start the attach WebView");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn private_entry_bounds_and_policy() {
        let directory = std::env::var_os("TMPDIR").expect("Nix test directory");
        let path = std::path::PathBuf::from(directory).join("lh-attach-input");
        let write = |text: &str| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)
                .unwrap();
            file.write_all(text.as_bytes()).unwrap();
        };
        let host = format!("lh-{}.localhost:1234", "a".repeat(40));
        let valid = format!("const entry = \"http://{host}/#cap={}\";", "b".repeat(43));
        write(&valid);
        assert!(entry(&path).is_ok());
        write(&format!("{valid}{}", " ".repeat(16 * 1024 - valid.len())));
        assert!(entry(&path).is_ok());
        for invalid in [
            valid.replace("http:", "https:"),
            valid.replace(&host, "127.0.0.1:1234"),
            valid.replace("/#cap=", "/?cap="),
            valid.replace("/#cap=", "/s/other/#cap="),
            valid.replace(&host, &format!("user@{host}")),
            valid.replace(&"b".repeat(43), &"b".repeat(44)),
            "x".repeat(16 * 1024 + 1),
        ] {
            write(&invalid);
            assert!(entry(&path).is_err());
        }
        write(&valid);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(entry(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        let target = path.with_extension("target");
        std::fs::write(&target, valid).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(entry(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_file(target).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: name is a live NUL-terminated pathname; mkfifo retains no pointer.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(
            entry(&path).is_err(),
            "FIFO must fail without waiting for a writer"
        );
        std::fs::remove_file(path).unwrap();
    }
}
