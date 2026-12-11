//! A path as a person reads it: the home directory they know it from, as `~`.

use std::path::Path;

/// The path as a row shows it: `~` where it is the home directory `home`
/// names, `~/…` where it lies under it, and otherwise the path whole. Only
/// whole components count, so `/home/userX` is nothing of `/home/user`.
pub fn shown(path: &Path, home: Option<&Path>) -> String {
    let Some(rest) = home.and_then(|home| path.strip_prefix(home).ok()) else {
        return path.display().to_string();
    };
    if rest.as_os_str().is_empty() {
        return "~".into();
    }

    format!("~/{}", rest.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_under_the_home_reads_from_the_tilde_and_no_other_does() {
        let home = Path::new("/home/user");

        assert_eq!(shown(Path::new("/home/user"), Some(home)), "~");
        assert_eq!(shown(Path::new("/home/user/work"), Some(home)), "~/work");
        assert_eq!(shown(Path::new("/home/user/a/b"), Some(home)), "~/a/b");
        assert_eq!(shown(Path::new("/srv"), Some(home)), "/srv");
        assert_eq!(shown(Path::new("/"), Some(home)), "/");

        // Only whole components are the home: a directory that shares its
        // letters is another one.
        assert_eq!(shown(Path::new("/home/userX"), Some(home)), "/home/userX");
        assert_eq!(
            shown(Path::new("/home/userX/a"), Some(home)),
            "/home/userX/a"
        );

        // A host that names no home keeps every path whole.
        assert_eq!(shown(Path::new("/home/user/a"), None), "/home/user/a");
    }
}
