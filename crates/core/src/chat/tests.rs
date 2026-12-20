use super::*;

fn sent(text: &str) -> Item<'_> {
    Item::Sent {
        text,
        files: Vec::new(),
        attached: 0,
    }
}

fn shell<'a>(ordinal: usize, arguments: &'a str, result: Option<&'a ToolResult>) -> Item<'a> {
    Item::Call {
        ordinal,
        tool: "shell",
        arguments,
        result,
    }
}

fn asked<'a>(number: u64, prompt: &'a str, answer: &'a str) -> Turn<'a> {
    Turn {
        number,
        items: vec![sent(prompt), Item::Answer(answer)],
        ended: Some("completed"),
    }
}

#[test]
fn a_short_conversation_reads_whole() {
    let turns = [asked(1, "first", "one"), asked(2, "second", "two")];

    assert_eq!(
        overview(&turns, OVERVIEW),
        "[1] user: first\n[1] assistant: one\n\n[2] user: second\n[2] assistant: two"
    );
}

#[test]
fn a_long_message_keeps_its_ends_and_says_where_the_whole_is() {
    let prompt = format!("BEGIN{}END", "é".repeat(4000));
    let answer = format!("START{}ASKS", "x".repeat(4000));
    let turns = [asked(1, &prompt, &answer)];
    let text = overview(&turns, OVERVIEW);

    // The newest answer keeps the most, and more of its end than its start.
    assert!(text.starts_with("[1] user: BEGIN"), "{text}");
    assert!(text.contains("\n[… 3.9 KB cut: /chat/1 …]\n"), "{text}");
    assert!(text.contains("END\n[1] assistant: START"), "{text}");
    assert!(text.contains("\n[… 1.6 KB cut: /chat/1 …]\n"), "{text}");
    assert!(text.ends_with("ASKS"), "{text}");

    // A text only just over its cut is left whole: the mark saves nothing.
    let near = "y".repeat(2400 + SLACK);
    let turns = [asked(1, "p", &near)];
    assert!(overview(&turns, OVERVIEW).ends_with(&near));
}

#[test]
fn the_overview_stays_in_its_budget_and_the_oldest_turns_give_way_first() {
    let prompt = "p".repeat(1700);
    let answer = "a".repeat(3000);
    let turns: Vec<_> = (1..=20)
        .map(|number| asked(number, &prompt, &answer))
        .collect();

    // Every turn at its first cut is over the budget; the same turns fit a
    // budget with room for them, each at that cut.
    let roomy = overview(&turns, 100_000);
    assert!(roomy.len() > OVERVIEW, "{}", roomy.len());
    assert!(!roomy.contains("[2.9 KB: /chat/"), "{roomy}");

    let text = overview(&turns, OVERVIEW);
    assert!(text.len() <= OVERVIEW, "{}", text.len());

    // Every turn is there, the oldest answers by their size alone, and the
    // newest answer with its text.
    for number in 1..=20 {
        assert!(text.contains(&format!("[{number}] user: ")), "{number}");
    }
    assert!(text.contains("[1] assistant: [2.9 KB: /chat/1]"), "{text}");
    assert!(!text.contains("[20] assistant: ["), "{text}");

    let last = text.rsplit("[20] assistant: ").next().unwrap();
    assert!(last.len() > 2000, "{}", last.len());
}

#[test]
fn turns_that_fit_at_no_detail_are_named_and_left_out() {
    let prompt = "p".repeat(400);
    let turns: Vec<_> = (1..=200)
        .map(|number| asked(number, &prompt, "ok"))
        .collect();
    let text = overview(&turns, OVERVIEW);

    assert!(text.len() <= OVERVIEW, "{}", text.len());
    assert!(text.starts_with("[1] user: "), "{text}");
    assert!(text.ends_with("[200] assistant: ok"), "{text}");

    let gap = text.lines().find(|line| line.starts_with("[… turns 2 to "));
    let gap = gap.expect("a line names the turns left out");
    assert!(
        gap.ends_with(" are not shown: `/chat/N` gives each …]"),
        "{gap}"
    );

    // One turn larger than the budget is cut to it.
    let huge = "h".repeat(4 * OVERVIEW);
    let turns = [
        Turn {
            number: 1,
            items: (0..200).map(|_| sent(&huge)).collect(),
            ended: None,
        },
        asked(2, "p", "ok"),
    ];
    assert!(overview(&turns, OVERVIEW).len() <= OVERVIEW);
}

#[test]
fn a_turn_without_an_answer_says_how_far_it_got() {
    let done = ToolResult::exited(0);
    let running = Turn {
        number: 3,
        items: vec![
            sent("build it"),
            shell(7, r#"{"command":"make"}"#, Some(&done)),
            sent("and test it"),
            shell(8, r#"{"command":"make test"}"#, None),
        ],
        ended: None,
    };
    let failed = Turn {
        number: 4,
        items: vec![Item::Sent {
            text: "look",
            files: vec!["shot.png"],
            attached: 2048,
        }],
        ended: Some("failed"),
    };

    assert_eq!(
        overview(&[running, failed], OVERVIEW),
        "[3] user: build it\n[3] user (while working): and test it\n[3] 1 call so far\n\n\
         [4] user: look (files: shot.png; 2.0 KB of attached text)\n\
         [4] failed after 0 calls, no answer"
    );
}

#[test]
fn a_turn_whole_has_its_messages_and_a_line_for_each_call() {
    let mut slow = ToolResult::exited(1);
    slow.elapsed_ms = Some(42_000);
    slow.output_bytes = 3000;
    let quick = ToolResult::exited(0);
    let long = format!(r#"{{"command":"cd /w && echo {}"}}"#, "z".repeat(400));
    let whole = Turn {
        number: 2,
        items: vec![
            sent("  fix the build  "),
            Item::Thought("never shown"),
            Item::Said("looking at it"),
            shell(
                4,
                r#"{"command":"cd /w && make","read":["a","skill/x.md"]}"#,
                Some(&slow),
            ),
            shell(5, &long, Some(&quick)),
            shell(6, r#"{"load":"/log"}"#, None),
            Item::Call {
                ordinal: 7,
                tool: "mcp",
                arguments: r#"{"server":"jira","tool":"search"}"#,
                result: Some(&quick),
            },
            Item::Told("child `a` ended"),
            Item::Refreshed,
            Item::Answer("fixed"),
        ],
        ended: Some("completed"),
    };
    let text = turn(&whole);
    let lines: Vec<_> = text.lines().collect();

    assert_eq!(
        lines[..4],
        [
            "[2] user:",
            "fix the build",
            "assistant: looking at it",
            "   4  read a,skill/x.md | cd /w && make  → exit 1, 42s, 2.9 KB"
        ]
    );
    // The directory the call before changed to is not said again, and a
    // command is cut to the width of its line.
    assert!(lines[4].starts_with("   5  … echo zzz"), "{}", lines[4]);
    assert!(lines[4].ends_with("z…  → exit 0, 0 B"), "{}", lines[4]);
    assert!(lines[4].len() < WIDE + 40, "{}", lines[4].len());
    assert_eq!(
        lines[5..],
        [
            "   6  read /log  → no result",
            "   7  mcp jira search  → exit 0, 0 B",
            "harness: child `a` ended",
            "— context refreshed —",
            "[2] assistant:",
            "fixed"
        ]
    );
    assert!(!text.contains("never shown"));

    let cancelled = Turn {
        number: 9,
        items: vec![sent("stop")],
        ended: Some("cancelled"),
    };
    assert_eq!(turn(&cancelled), "[9] user:\nstop\n[9] cancelled\n");
}

#[test]
fn the_work_a_refresh_shows_is_the_last_of_it_and_bounded() {
    let done = ToolResult::exited(0);
    let command = format!(r#"{{"command":"echo {}"}}"#, "c".repeat(500));
    let thought = format!("{}the end of the thought", "t".repeat(2000));
    let remark = "r".repeat(1000);

    let mut items = vec![Item::Thought("an early thought")];
    items.extend((0..40).map(|ordinal| shell(ordinal, &command, Some(&done))));
    items.push(Item::Said(&remark));
    items.push(Item::Thought(&thought));

    let text = after(5, &items).unwrap();
    let lines: Vec<_> = text.lines().collect();

    assert_eq!(
        lines[0],
        "Work for the message above before the refresh: 40 calls, the last 29 below \
         (`read` of `/chat/5` lists them all, `read` of a call's number gives its output)."
    );
    // The last lines of work, each within its width.
    assert_eq!(lines.len(), 1 + WORK + 3);
    assert!(lines[1].starts_with("  11  echo ccc"), "{}", lines[1]);
    assert!(
        lines[1..=WORK]
            .iter()
            .all(|line| line.len() <= 3 * LINE + 20)
    );
    assert!(
        lines[WORK].starts_with("      said: rrr"),
        "{}",
        lines[WORK]
    );
    assert!(lines[WORK].ends_with("r…"), "{}", lines[WORK]);

    // The reasoning it ended on, its end.
    assert_eq!(lines[WORK + 1], "Last reasoning recorded:");
    assert!(
        lines[WORK + 2].len() <= THOUGHT,
        "{}",
        lines[WORK + 2].len()
    );
    assert!(lines[WORK + 2].ends_with("the end of the thought"));
    assert!(!text.contains("an early thought"));
    assert!(lines[WORK + 3].starts_with("The task continues from here. "));

    // No work, no note: the message says what is asked.
    assert_eq!(after(5, &[]), None);
    assert_eq!(after(5, &[Item::Thought("idle")]), None);
}

#[test]
fn what_a_refresh_writes_says_what_it_is_and_where_the_rest_is() {
    let turns = [asked(1, "first", "one")];

    assert_eq!(
        before(&[]),
        "Context was refreshed while this task was in progress: the earlier messages are no \
         longer in view, and the workspace is as the work left it."
    );
    assert_eq!(
        before(&turns),
        "Context was refreshed while this task was in progress: the earlier messages are no \
         longer in view, and the workspace is as the work left it. The conversation before \
         the message below, replies shortened (`read` of `/chat/N` gives turn N whole):\n\n\
         [1] user: first\n[1] assistant: one"
    );
    assert_eq!(
        settled(&[]),
        "Context was refreshed: the earlier messages are no longer in view, and the \
         workspace is as the work left it."
    );
    assert_eq!(
        settled(&turns),
        "Context was refreshed: the earlier messages are no longer in view, and the \
         workspace is as the work left it. The conversation so far, replies shortened \
         (`read` of `/chat/N` gives turn N whole):\n\n\
         [1] user: first\n[1] assistant: one\n\n\
         The records say what was so when they were written: check the workspace before \
         relying on one."
    );
}

/// What the notes say reads the rest is a parameter the shell has: a
/// parameter that gets another name takes these texts along.
#[test]
fn the_notes_name_a_parameter_of_the_shell() {
    let mode = crate::argv::InputMode::Arg;
    let shell =
        crate::conversation::shell_schema("shell", "", 60.into(), 86_400.into(), &[], "", mode);
    let done = ToolResult::exited(0);
    let work = [shell_call(&done)];

    for text in [WHOLE.to_owned(), after(1, &work).unwrap()] {
        let named = text.split('`').nth(1).unwrap();

        assert!(
            shell["parameters"]["properties"].get(named).is_some(),
            "{named}"
        );
    }

    let read = shell["parameters"]["properties"]["read"]["description"]
        .as_str()
        .unwrap();
    assert!(
        read.contains("`/chat`") && read.contains("`/chat/N`"),
        "{read}"
    );
}

fn shell_call(result: &ToolResult) -> Item<'_> {
    shell(0, r#"{"command":"true"}"#, Some(result))
}
