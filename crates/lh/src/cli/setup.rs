//! Shared configuration, session preparation and error presentation.
use super::*;

pub(super) fn config_path(invocation: &Invocation<'_>) -> Result<PathBuf> {
    match invocation.get("config") {
        Some(path) => file::absolute(Path::new(path)),
        None => Ok(Paths::discover()?.config),
    }
}
/// A missing default config is a setup step, not a typo: say how to make one.
/// Another file that is missing keeps its own error.
pub(super) fn missing<T>(loaded: Result<T>, path: &Path, invocation: &Invocation<'_>) -> Result<T> {
    match loaded {
        Err(error)
            if error.name() == Error::FILE_NOT_FOUND
                && !invocation.has("config")
                && !path.exists() =>
        {
            let hint = format!(
                "lh: no config at {}; create one with: lh init\n",
                path.display()
            );
            output::text(&mut std::io::stderr(), &hint)?;
            Err(Error::new("MissingConfiguration"))
        }
        result => result,
    }
}
/// The error's name and the facts that locate it; with `LH_DEBUG` set, also
/// where in lh it was made.
pub(super) fn failure(error: Error) -> u8 {
    let debug = std::env::var_os("LH_DEBUG").is_some();
    let _ = writeln!(std::io::stderr(), "lh: {}", error.report(debug));
    if cancel::check(&cancel::CANCELLED).is_err() {
        return 130;
    }
    exit_code(error.name())
}
pub(super) fn exit_code(name: &str) -> u8 {
    Class::of(name).exit_code()
}
