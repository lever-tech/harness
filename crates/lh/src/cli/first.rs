//! The first run: a person at a terminal with no configuration chooses what
//! lh runs on, and the file is written once that can answer. Nobody else is
//! asked anything: a script is told what is missing.
use super::{Invocation, auth_dir, client, config_path, setup};
use lh_core::error::{Error, Result};
use lh_host::{
    auth,
    cancel::{self, Signals},
    executor::Variables,
    file,
};
use std::{
    io::{BufRead, Write},
    path::Path,
};

/// How many answers that name no choice are read before giving up.
const TRIES: usize = 5;
/// The longest answer read, in bytes.
const ANSWER_LIMIT: usize = 256;

/// One provider of the starter, as the menu shows it.
struct Choice {
    /// The profile of the starter that runs on it.
    profile: &'static str,
    label: &'static str,
    /// The provider's `api_key_command` in the starter.
    command: &'static str,
    /// Where a person gets a key; a login needs none.
    keys: Option<&'static str>,
}

const CHOICES: [Choice; 3] = [
    Choice {
        profile: "claude",
        label: "Anthropic",
        command: "printenv ANTHROPIC_API_KEY",
        keys: Some("https://console.anthropic.com/settings/keys"),
    },
    Choice {
        profile: "openrouter",
        label: "OpenRouter",
        command: "printenv OPENROUTER_API_KEY",
        keys: Some("https://openrouter.ai/keys"),
    },
    Choice {
        profile: "chatgpt",
        label: "ChatGPT",
        command: "lh auth token",
        keys: None,
    },
];

/// Asks what to run on and writes the configuration, when there is none and
/// this client would start the daemon that needs it. False when the person
/// has something to do first: nothing is written then.
pub(super) fn offer(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<bool> {
    if invocation.has("host") || invocation.has("config") {
        return Ok(true);
    }
    let path = config_path(invocation)?;
    if path.try_exists()? || setup::owned(&setup::state_dir(invocation)?) {
        return Ok(true);
    }

    let login = auth_dir(invocation)?;
    let variables = Variables::new(std::env::vars_os().collect());
    let unmet = CHOICES.map(|choice| auth::unmet(choice.command, &variables, &login));

    let Some(chosen) = ask(&unmet, &mut std::io::stdin().lock(), out)? else {
        return Err(setup::missing_config(&path));
    };
    let choice = &CHOICES[chosen];

    match (&unmet[chosen], choice.keys) {
        (Some(why), Some(keys)) => {
            writeln!(
                out,
                "\n{why}. Get a key at\n\n  {keys}\n\nset the variable in \
                 this shell, and run lh again. Nothing was written."
            )?;
            out.flush()?;

            return Ok(false);
        }
        (Some(_), None) => {
            let _signals = Signals::install()?;
            writeln!(out)?;
            auth::chatgpt::login(&client(invocation)?, &login, out, &cancel::CANCELLED)?;
        }
        (None, _) => {}
    }

    write(&path, choice.profile)?;
    writeln!(
        out,
        "Wrote {}. `lh config edit` changes it.",
        lh_host::error::home(&path)
    )?;
    out.flush()?;

    Ok(true)
}

/// The choice the person makes, or none at the end of input. An empty answer
/// takes the first provider that can answer now, if one can.
fn ask(
    unmet: &[Option<String>; CHOICES.len()],
    input: &mut impl BufRead,
    out: &mut dyn Write,
) -> Result<Option<usize>> {
    let ready = unmet.iter().position(Option::is_none);

    writeln!(out, "lh has no configuration yet. What should it run on?\n")?;
    for (index, (choice, unmet)) in CHOICES.iter().zip(unmet).enumerate() {
        let state = match (unmet, choice.keys) {
            (None, Some(_)) => "key found",
            (None, None) => "signed in",
            (Some(why), Some(_)) => why,
            (Some(_), None) => "sign in with a browser",
        };
        writeln!(out, "  {}  {:<12}{state}", index + 1, choice.label)?;
    }
    writeln!(out)?;

    for _ in 0..TRIES {
        match ready {
            Some(ready) => write!(out, "1-{} [{}]: ", CHOICES.len(), ready + 1)?,
            None => write!(out, "1-{}: ", CHOICES.len())?,
        }
        out.flush()?;

        let line = file::line(input, ANSWER_LIMIT)?;
        if line.is_empty() {
            writeln!(out)?;
            return Ok(None);
        }
        let answer = String::from_utf8_lossy(&line);
        let answer = answer.trim();

        if answer.is_empty() && ready.is_some() {
            return Ok(ready);
        }
        let named = answer.parse::<usize>().ok();
        if let Some(number) = named.filter(|number| (1..=CHOICES.len()).contains(number)) {
            return Ok(Some(number - 1));
        }
    }

    Ok(None)
}

/// The starter with `profile` as its default, as a new private file: one that
/// came to be there meanwhile is never replaced.
fn write(path: &Path, profile: &str) -> Result<()> {
    let directory = path.parent().ok_or(Error::new("ConfigPathUnavailable"))?;

    file::create_dir(directory)?;
    file::create_file(path, starter(profile).as_bytes())
}

fn starter(profile: &str) -> String {
    lh_config::layer::DEFAULT.replacen("\ndefault: claude\n", &format!("\ndefault: {profile}\n"), 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_host::config::Config;

    const LAST_READY: [Option<String>; 3] = [Some(String::new()), Some(String::new()), None];

    fn answered(unmet: &[Option<String>; 3], input: &str) -> Option<usize> {
        ask(unmet, &mut input.as_bytes(), &mut Vec::new()).unwrap()
    }

    #[test]
    fn an_answer_is_a_number_or_the_first_that_is_ready() {
        assert_eq!(answered(&LAST_READY, "2\n"), Some(1));
        assert_eq!(answered(&LAST_READY, "\n"), Some(2));
        assert_eq!(answered(&LAST_READY, "0\n4\nx\n 1 \n"), Some(0));
        assert_eq!(answered(&LAST_READY, ""), None);

        // With none ready an empty answer chooses nothing.
        let unmet = [(); 3].map(|()| Some("unset".to_owned()));
        assert_eq!(answered(&unmet, "\n3\n"), Some(2));
    }

    #[test]
    fn answers_that_name_nothing_are_bounded() {
        let wrong = "x\n".repeat(TRIES);
        assert_eq!(answered(&LAST_READY, &format!("{wrong}1\n")), None);

        let last = "x\n".repeat(TRIES - 1);
        assert_eq!(answered(&LAST_READY, &format!("{last}1\n")), Some(0));
    }

    #[test]
    fn every_choice_is_a_profile_of_the_starter_with_the_command_it_names() {
        let root = lh_testkit::tempdir();
        for choice in &CHOICES {
            let path = root.path().join(choice.profile).join("config.yaml");
            write(&path, choice.profile).unwrap();

            let cfg = Config::load(&path, None, None).unwrap();
            assert_eq!(cfg.name, choice.profile);
            assert_eq!(cfg.profile.api_key_command.as_deref(), Some(choice.command));

            assert!(write(&path, choice.profile).is_err(), "replaced a file");
        }
    }
}
