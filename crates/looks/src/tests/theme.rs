//! A file's `theme` is read as written: a look per role, nothing derived.
use super::files;
use crate::theme::theme;
use lh_config::{layer::DEFAULT, schema};
use lh_core::error::Result;
use lh_front::{
    line::Style,
    theme::{Color, Look, Theme},
};

fn read(body: &str) -> Result<Theme> {
    theme(&files(&[("/home/config.yaml", body)])?)
}

fn fg(color: Color) -> Look {
    Look {
        fg: Some(color),
        ..Look::default()
    }
}

#[test]
fn the_roles_a_file_may_name_are_the_roles_the_client_draws() {
    let named: Vec<_> = schema::THEME.iter().map(|field| field.name).collect();
    let drawn: Vec<_> = Style::ROLES.iter().map(|(_, name)| *name).collect();

    assert_eq!(named, drawn);
}

#[test]
fn a_file_with_no_theme_looks_as_the_terminal_does() {
    assert_eq!(read("profiles: {}\n").unwrap(), Theme::default());
    assert_eq!(read("theme: {}\n").unwrap(), Theme::default());
}

#[test]
fn the_default_file_states_every_role() {
    let tree = files(&[("/home/config.yaml", DEFAULT)]).unwrap();
    let stated = theme(&tree).unwrap();
    let own = Theme::default();

    let text = stated.stated(Style::Text);
    assert_eq!(text.fg, Some(Color::Rgb(0xd5, 0xd1, 0xc8)));
    assert_eq!(text.bg, Some(Color::Rgb(0x15, 0x16, 0x1b)));

    // The two emphases are attributes alone in both; every other role has
    // a color of the file's own.
    for (style, name) in Style::ROLES {
        let same = stated.stated(style) == own.stated(style);
        let attribute = matches!(style, Style::Strong | Style::Emphasis);

        assert_eq!(same, attribute, "{name}");
    }
}

#[test]
fn a_look_is_a_color_or_a_record_and_replaces_the_role_whole() {
    let body = "theme:
  muted: bright-black
  code: 6
  link: '#8fb4e0'
  fault: ec8573
  heading: red
  prompt: {fg: default, bg: 236, italic: true}
";
    let stated = read(body).unwrap();

    assert_eq!(stated.stated(Style::Muted), fg(Color::Index(8)));
    assert_eq!(stated.stated(Style::Code), fg(Color::Index(6)));
    assert_eq!(stated.stated(Style::Link), fg(Color::Rgb(0x8f, 0xb4, 0xe0)));
    assert_eq!(
        stated.stated(Style::Fault),
        fg(Color::Rgb(0xec, 0x85, 0x73))
    );

    // Nothing of the look a role had stays: no bold, no underline, no reverse.
    assert_eq!(stated.stated(Style::Heading), fg(Color::Index(1)));
    assert_eq!(
        stated.stated(Style::Prompt),
        Look {
            fg: Some(Color::Default),
            bg: Some(Color::Index(236)),
            italic: true,
            ..Look::default()
        }
    );

    // A role the file leaves out is the terminal's own.
    assert_eq!(
        stated.stated(Style::Ask),
        Theme::default().stated(Style::Ask)
    );
}

#[test]
fn a_theme_may_be_a_name_or_another_file() {
    let named = "themes: {night: {code: green}}\ntheme: themes/night\n";
    assert_eq!(
        read(named).unwrap().stated(Style::Code),
        fg(Color::Index(2))
    );

    // A file your dotfiles generate is a namespace of themes.
    let night = ("/home/themes.yaml", "night: {code: green}\n");
    let root = "themes: {include: themes.yaml}\ntheme: themes/night\n";
    let tree = files(&[("/home/config.yaml", root), night]).unwrap();
    assert_eq!(
        theme(&tree).unwrap().stated(Style::Code),
        fg(Color::Index(2))
    );

    // The file itself is no theme, and saying nothing would show none.
    let root = "\ntheme: {include: themes.yaml}\n";
    let tree = files(&[("/home/config.yaml", root), night]).unwrap();
    let error = theme(&tree).err().unwrap();
    assert_eq!(error.name(), "InvalidInclude");
    let report = error.report(false);
    assert!(
        report.contains("line: 2") && report.contains("`theme: KEY/ENTRY`"),
        "{report}"
    );
}

#[test]
fn what_is_no_role_look_or_color_is_refused_at_its_line() {
    for (body, line, reason) in [
        ("theme:\n  accent: red\n", 2, "unknown field `accent`"),
        (
            "theme:\n  code:\n    color: red\n",
            3,
            "allowed fields: fg, bg",
        ),
        ("theme:\n  text: {}\n  code: teal\n", 3, Color::FORMS),
        ("theme:\n  code: {fg: '#fff'}\n", 2, Color::FORMS),
        ("theme:\n  code: 256\n", 2, Color::FORMS),
        ("theme:\n  code: [red]\n", 2, ""),
        ("theme:\n  code: {bold: 1}\n", 2, ""),
        ("theme: themes/none\n", 1, ""),
    ] {
        let error = read(body).err().unwrap();
        let report = error.report(false);

        assert!(
            report.contains(&format!("line: {line}")) && report.contains(reason),
            "{body}: {report}"
        );
    }
}
