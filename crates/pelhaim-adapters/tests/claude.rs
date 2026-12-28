use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use pelhaim_adapters::observe::{
    CLAUDE_TESTED, ClaudeFile, ClaudeFileParser, discover_claude, is_untested, parse_meta,
};
use pelhaim_adapters::{TailRead, Tailer};
use pelhaim_core::{
    Engine, EngineConfig, Event, Input, QOption, Question, RestoredState, SessionKey, TagParse,
    Tool, TrainState, Ts,
};

fn fixture_home() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude")
}

fn project_dir() -> PathBuf {
    fixture_home().join("projects/-Users-owner")
}

fn ts(s: &str) -> Ts {
    s.parse().unwrap()
}

fn fallback() -> Ts {
    ts("2026-11-23T00:00:00Z")
}

/// Reads through the real tailer, so a final line without its newline is never fed.
fn parse_file(
    path: &Path,
    key: SessionKey,
    parent: Option<SessionKey>,
) -> (Vec<Event>, ClaudeFileParser) {
    let mut parser = ClaudeFileParser::new(key, path.to_path_buf(), parent, fallback());
    let mut tailer = Tailer::new(path.to_path_buf());
    let mut events = Vec::new();
    loop {
        match tailer.read_new().unwrap() {
            TailRead::Lines(lines) if !lines.is_empty() => {
                for line in lines {
                    events.extend(parser.feed(&line));
                }
            }
            other => {
                assert!(matches!(other, TailRead::Lines(_)), "unexpected {other:?}");
                break;
            }
        }
    }
    (events, parser)
}

fn s1() -> Vec<Event> {
    parse_file(
        &project_dir().join("S1.jsonl"),
        SessionKey::claude("S1"),
        None,
    )
    .0
}

fn sub(agent: &str) -> Vec<Event> {
    parse_file(
        &project_dir().join(format!("S1/subagents/agent-{agent}.jsonl")),
        SessionKey::claude_sub("S1", agent),
        Some(SessionKey::claude("S1")),
    )
    .0
}

fn kind(e: &Event) -> String {
    format!("{e:?}")
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn kinds(events: &[Event]) -> Vec<String> {
    events.iter().map(kind).collect()
}

#[test]
fn s1_full_event_sequence() {
    let events = s1();
    assert_eq!(
        kinds(&events),
        [
            "SessionDiscovered",
            "SessionTag",
            "PromptStarted",
            "TitleChanged",
            "ToolOpened",
            "SpawnRequested",
            "ToolOpened",
            "SpawnRequested",
            "ToolClosed",
            "TranscriptTail",
            "TranscriptTail",
            "Activity",
            "ToolOpened",
            "QuestionAsked",
            "QuestionAnswered",
            "ToolClosed",
            "ToolClosed",
            "TranscriptTail",
            "TranscriptTail",
            "TurnEnded",
            "Activity",
            "Activity",
            "Activity",
            "PromptStarted",
        ]
    );
    let key = SessionKey::claude("S1");
    assert_eq!(
        events[0],
        Event::SessionDiscovered {
            key: key.clone(),
            tool: Tool::Claude,
            parent: None,
            path: project_dir().join("S1.jsonl"),
            cwd: Some("/Users/owner".into()),
            repo: None,
            version: Some("2.1.331".into()),
            started: ts("2026-11-23T14:23:00Z"),
        }
    );
    assert_eq!(
        events[1],
        Event::SessionTag {
            key: key.clone(),
            tag: TagParse::Tagged("dispatch".into()),
        }
    );
    assert_eq!(
        events[2],
        Event::PromptStarted {
            key: key.clone(),
            title: "Plan the week".into(),
            at: ts("2026-11-23T14:23:00Z"),
        }
    );
    assert_eq!(
        events[3],
        Event::TitleChanged {
            key: key.clone(),
            title: "Weekly plan — café".into(),
        }
    );
    assert_eq!(
        events[9],
        Event::TranscriptTail {
            key: key.clone(),
            line: "Judge is running.".into(),
        }
    );
    assert_eq!(
        events[19],
        Event::TurnEnded {
            key: key.clone(),
            final_text: Some("- [x] judge run\n- [ ] corpus review".into()),
            at: ts("2026-11-23T14:32:00Z"),
        }
    );
    // Review Focus 2: ANSI, NUL and CJK in a prompt.
    assert_eq!(
        events[23],
        Event::PromptStarted {
            key,
            title: "Now ship it to 漢字 users".into(),
            at: ts("2026-11-23T14:41:00Z"),
        }
    );
}

#[test]
fn agent_tool_use_yields_spawn_with_tag() {
    let events = s1();
    let spawns: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, Event::SpawnRequested { .. }))
        .cloned()
        .collect();
    assert_eq!(
        spawns,
        [
            Event::SpawnRequested {
                parent: SessionKey::claude("S1"),
                tool_use_id: "toolu_A1".into(),
                description: "Run the judge".into(),
                tag: TagParse::Tagged("ethica".into()),
                at: ts("2026-11-23T14:23:05Z"),
            },
            Event::SpawnRequested {
                parent: SessionKey::claude("S1"),
                tool_use_id: "toolu_A2".into(),
                description: "Review the corpus".into(),
                tag: TagParse::Absent,
                at: ts("2026-11-23T14:23:06Z"),
            },
        ]
    );
}

fn closes(events: &[Event]) -> Vec<(String, bool)> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::ToolClosed {
                call_id,
                launched_only,
                ..
            } => Some((call_id.clone(), *launched_only)),
            _ => None,
        })
        .collect()
}

#[test]
fn background_agent_launch_closes_launched_only() {
    assert_eq!(
        closes(&s1()),
        [
            ("toolu_A2".to_string(), true),
            ("toolu_Q1".to_string(), false),
            ("toolu_A1".to_string(), false),
        ]
    );
}

fn feed_all(parser: &mut ClaudeFileParser, lines: &[&str]) -> Vec<Event> {
    lines
        .iter()
        .flat_map(|l| parser.feed(l.as_bytes()))
        .collect()
}

#[test]
fn run_in_background_input_closes_launched_only() {
    let mut p = ClaudeFileParser::new(
        SessionKey::claude("B"),
        PathBuf::from("B.jsonl"),
        None,
        fallback(),
    );
    let events = feed_all(
        &mut p,
        &[
            r#"{"type":"assistant","timestamp":"2026-11-23T10:00:00Z","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"t1","name":"Task","input":{"description":"d","prompt":"p","run_in_background":true}}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-11-23T10:00:01Z","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"x","run_in_background":true}}]}}"#,
            r#"{"type":"user","timestamp":"2026-11-23T10:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"queued"}]}}"#,
            r#"{"type":"user","timestamp":"2026-11-23T10:00:03Z","message":{"content":[{"type":"tool_result","tool_use_id":"t2","content":"Async agent launched"}]}}"#,
        ],
    );
    // Only Agent/Task calls can be launch acknowledgements.
    assert_eq!(
        closes(&events),
        [("t1".to_string(), true), ("t2".to_string(), false)]
    );
}

#[test]
fn ask_user_question_open_and_close() {
    let events = s1();
    let asked = events
        .iter()
        .find(|e| matches!(e, Event::QuestionAsked { .. }))
        .unwrap();
    assert_eq!(
        *asked,
        Event::QuestionAsked {
            key: SessionKey::claude("S1"),
            call_id: "toolu_Q1".into(),
            questions: vec![Question {
                header: "Stage C1".into(),
                question: "Proceed to C1?".into(),
                multi_select: false,
                options: vec![
                    QOption {
                        label: "Proceed".into(),
                        description: "run rehearsal".into(),
                    },
                    QOption {
                        label: "Hold".into(),
                        description: "wait".into(),
                    },
                ],
            }],
            at: ts("2026-11-23T14:30:00Z"),
        }
    );
    let answered = events
        .iter()
        .find(|e| matches!(e, Event::QuestionAnswered { .. }))
        .unwrap();
    assert_eq!(
        *answered,
        Event::QuestionAnswered {
            key: SessionKey::claude("S1"),
            call_id: "toolu_Q1".into(),
            answer: "Proceed".into(),
            at: ts("2026-11-23T14:31:00Z"),
        }
    );
}

#[test]
fn string_tool_result_answers_question() {
    let mut p = ClaudeFileParser::new(
        SessionKey::claude("Q"),
        PathBuf::from("Q.jsonl"),
        None,
        fallback(),
    );
    let events = feed_all(
        &mut p,
        &[
            r#"{"type":"assistant","timestamp":"2026-11-23T10:00:00Z","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"q","name":"AskUserQuestion","input":{"questions":[{"question":"Go?","header":"H","multiSelect":true,"options":[]}]}}]}}"#,
            r#"{"type":"user","timestamp":"2026-11-23T10:00:05Z","message":{"content":[{"type":"tool_result","tool_use_id":"q","content":"Yes"}]}}"#,
        ],
    );
    assert!(events.contains(&Event::QuestionAnswered {
        key: SessionKey::claude("Q"),
        call_id: "q".into(),
        answer: "Yes".into(),
        at: ts("2026-11-23T10:00:05Z"),
    }));
}

fn answer_from(result: &str) -> String {
    let mut p = ClaudeFileParser::new(
        SessionKey::claude("Q"),
        PathBuf::from("Q.jsonl"),
        None,
        fallback(),
    );
    let events = feed_all(
        &mut p,
        &[
            r#"{"type":"assistant","timestamp":"2026-11-23T10:00:00Z","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"q","name":"AskUserQuestion","input":{"questions":[{"question":"Pick a colour?","header":"Colour","multiSelect":false,"options":[]},{"question":"Pick a size?","header":"Size","multiSelect":false,"options":[]}]}}]}}"#,
            result,
        ],
    );
    events
        .into_iter()
        .find_map(|e| match e {
            Event::QuestionAnswered { answer, .. } => Some(answer),
            _ => None,
        })
        .expect("answered")
}

// Synthetic records in the shape Claude Code writes: a harness sentence
// around `"Q"="A"` pairs, plus a structured `toolUseResult.answers`.
#[test]
fn question_answer_prefers_structured_answers_in_question_order() {
    let line = r#"{"type":"user","timestamp":"2026-11-23T10:00:05Z","message":{"content":[{"type":"tool_result","tool_use_id":"q","content":"Your questions have been answered: \"Pick a colour?\"=\"Teal\", \"Pick a size?\"=\"Large\". You can now continue with these answers in mind."}]},"toolUseResult":{"questions":[{"question":"Pick a colour?","header":"Colour","multiSelect":false,"options":[]},{"question":"Pick a size?","header":"Size","multiSelect":false,"options":[]}],"answers":{"Pick a size?":"Large","Pick a colour?":"Teal"},"annotations":{}}}"#;
    assert_eq!(answer_from(line), "Teal, Large");
}

#[test]
fn question_answer_falls_back_to_parsing_the_harness_sentence() {
    let your = r#"{"type":"user","timestamp":"2026-11-23T10:00:05Z","message":{"content":[{"type":"tool_result","tool_use_id":"q","content":"Your questions have been answered: \"Pick a colour?\"=\"Teal\", \"Pick a size?\"=\"Large, please\". You can now continue with these answers in mind."}]}}"#;
    assert_eq!(answer_from(your), "Teal, Large, please");
    let user = r#"{"type":"user","timestamp":"2026-11-23T10:00:05Z","message":{"content":[{"type":"tool_result","tool_use_id":"q","content":[{"type":"text","text":"The user answered: \"Pick a colour?\"=\"Teal\". Read the answers carefully — they may request clarification, changes, or that you not proceed — and follow what they actually say."}]}]}}"#;
    assert_eq!(answer_from(user), "Teal");
}

#[test]
fn end_turn_only_on_stop_reason() {
    let events = s1();
    let ends: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, Event::TurnEnded { .. }))
        .collect();
    assert_eq!(
        ends.len(),
        1,
        "the stop_reason tool_use text record must not end the turn"
    );
    assert_eq!(ends[0].at(), Some(ts("2026-11-23T14:32:00Z")));

    let mut p = ClaudeFileParser::new(
        SessionKey::claude("E"),
        PathBuf::from("E.jsonl"),
        None,
        fallback(),
    );
    let events = feed_all(
        &mut p,
        &[
            r#"{"type":"assistant","timestamp":"2026-11-23T10:00:00Z","message":{"stop_reason":"stop_sequence","content":[{"type":"thinking","thinking":"x"}]}}"#,
        ],
    );
    assert_eq!(
        events.last(),
        Some(&Event::TurnEnded {
            key: SessionKey::claude("E"),
            final_text: None,
            at: ts("2026-11-23T10:00:00Z"),
        })
    );
}

#[test]
fn subagent_first_user_is_tag_only() {
    let a2 = sub("a2");
    assert_eq!(
        kinds(&a2),
        ["SessionDiscovered", "SessionTag", "Activity", "ToolOpened"]
    );
    assert_eq!(
        a2[0],
        Event::SessionDiscovered {
            key: SessionKey::claude_sub("S1", "a2"),
            tool: Tool::Claude,
            parent: Some(SessionKey::claude("S1")),
            path: project_dir().join("S1/subagents/agent-a2.jsonl"),
            cwd: Some("/Users/owner/Developer".into()),
            repo: None,
            version: Some("2.1.331".into()),
            started: ts("2026-11-23T14:23:08Z"),
        }
    );
    assert_eq!(
        a2[1],
        Event::SessionTag {
            key: SessionKey::claude_sub("S1", "a2"),
            tag: TagParse::Absent,
        }
    );

    let a1 = sub("a1");
    assert!(!a1.iter().any(|e| matches!(e, Event::PromptStarted { .. })));
    assert_eq!(
        a1[1],
        Event::SessionTag {
            key: SessionKey::claude_sub("S1", "a1"),
            tag: TagParse::Tagged("ethica".into()),
        }
    );
}

#[test]
fn meta_links_and_finishes() {
    let child = SessionKey::claude_sub("S1", "a1");
    let parent = SessionKey::claude("S1");
    let (_, parser) = parse_file(
        &project_dir().join("S1/subagents/agent-a1.jsonl"),
        child.clone(),
        Some(parent.clone()),
    );
    let at = parser.last_at().unwrap();
    assert_eq!(at, ts("2026-11-23T14:31:20Z"));
    let json = fs::read(project_dir().join("S1/subagents/agent-a1.meta.json")).unwrap();
    assert_eq!(
        parse_meta(&child, &parent, &json, at),
        [
            Event::SubagentLinked {
                child: child.clone(),
                parent: parent.clone(),
                tool_use_id: Some("toolu_A1".into()),
                description: Some("Run the judge".into()),
            },
            Event::SubagentFinished { key: child, at },
        ]
    );

    let child2 = SessionKey::claude_sub("S1", "a2");
    let json = fs::read(project_dir().join("S1/subagents/agent-a2.meta.json")).unwrap();
    assert_eq!(
        parse_meta(&child2, &parent, &json, at),
        [Event::SubagentLinked {
            child: child2.clone(),
            parent: parent.clone(),
            tool_use_id: Some("toolu_A2".into()),
            description: Some("Review the corpus".into()),
        }]
    );
    assert!(parse_meta(&child2, &parent, b"{not json", at).is_empty());
    assert!(parse_meta(&child2, &parent, b"[1]", at).is_empty());
}

#[test]
fn invalid_lines_skipped_not_fatal() {
    let (events, parser) = parse_file(
        &project_dir().join("S3.jsonl"),
        SessionKey::claude("S3"),
        None,
    );
    assert_eq!(parser.skipped(), 1);
    assert_eq!(
        kinds(&events),
        [
            "SessionDiscovered",
            "FormatUntested",
            "SessionTag",
            "PromptStarted",
            "ToolOpened",
            "Failed",
        ]
    );

    let mut p = ClaudeFileParser::new(
        SessionKey::claude("N"),
        PathBuf::from("N.jsonl"),
        None,
        fallback(),
    );
    for bad in ["[1,2]", "\"str\"", "42", "null", "{", "\u{fffd}"] {
        assert!(p.feed(bad.as_bytes()).is_empty());
    }
    assert!(p.feed(&[0xff, 0xfe]).is_empty());
    assert_eq!(p.skipped(), 7);
}

#[test]
fn record_without_timestamp_uses_previous() {
    let (events, _) = parse_file(
        &project_dir().join("S3.jsonl"),
        SessionKey::claude("S3"),
        None,
    );
    let opened = events
        .iter()
        .find(|e| matches!(e, Event::ToolOpened { .. }))
        .unwrap();
    assert_eq!(
        *opened,
        Event::ToolOpened {
            key: SessionKey::claude("S3"),
            call_id: "toolu_R1".into(),
            name: "Read".into(),
            at: ts("2026-11-23T10:00:00Z"),
        }
    );
}

#[test]
fn records_before_first_timestamp_are_buffered_until_discovered() {
    let key = SessionKey::claude("F");
    let mut p = ClaudeFileParser::new(key.clone(), PathBuf::from("F.jsonl"), None, fallback());
    assert!(p.last_at().is_none());
    let early = feed_all(
        &mut p,
        &[
            r#"{"type":"ai-title","aiTitle":"Early"}"#,
            r#"{"type":"user","cwd":"/w","version":"2.1.331","message":{"content":"pelhaim-project: cabn\nFirst"}}"#,
        ],
    );
    assert!(
        early.is_empty(),
        "nothing reaches the engine before SessionDiscovered"
    );
    let events = p.feed(br#"{"type":"queue-operation","timestamp":"2026-11-23T10:00:00Z"}"#);
    assert_eq!(
        events,
        [
            Event::SessionDiscovered {
                key: key.clone(),
                tool: Tool::Claude,
                parent: None,
                path: PathBuf::from("F.jsonl"),
                cwd: Some("/w".into()),
                repo: None,
                version: Some("2.1.331".into()),
                started: ts("2026-11-23T10:00:00Z"),
            },
            Event::TitleChanged {
                key: key.clone(),
                title: "Early".into(),
            },
            Event::SessionTag {
                key: key.clone(),
                tag: TagParse::Tagged("cabn".into()),
            },
            Event::PromptStarted {
                key: key.clone(),
                title: "First".into(),
                at: fallback(),
            },
            Event::Activity {
                key,
                at: ts("2026-11-23T10:00:00Z"),
            },
        ]
    );
    assert_eq!(p.last_at(), Some(ts("2026-11-23T10:00:00Z")));
}

#[test]
fn cwd_learned_after_discovery_rediscovers() {
    let (events, _) = parse_file(
        &project_dir().join("S2.jsonl"),
        SessionKey::claude("S2"),
        None,
    );
    let key = SessionKey::claude("S2");
    let discovered = |cwd: Option<&str>, version: Option<&str>| Event::SessionDiscovered {
        key: key.clone(),
        tool: Tool::Claude,
        parent: None,
        path: project_dir().join("S2.jsonl"),
        cwd: cwd.map(Into::into),
        repo: None,
        version: version.map(Into::into),
        started: ts("2026-11-23T09:00:00Z"),
    };
    assert_eq!(events[0], discovered(None, None));
    assert_eq!(
        events[2],
        discovered(Some("/Users/owner/Developer"), Some("2.1.331"))
    );
    assert_eq!(
        kinds(&events),
        [
            "SessionDiscovered",
            "Activity",
            "SessionDiscovered",
            "SessionTag",
            "PromptStarted",
            "TranscriptTail",
            "TurnEnded",
        ]
    );
    assert_eq!(
        events[3],
        Event::SessionTag {
            key,
            tag: TagParse::Absent,
        }
    );
}

#[test]
fn transcript_tail_sanitizes_and_truncates() {
    let mut p = ClaudeFileParser::new(
        SessionKey::claude("T"),
        PathBuf::from("T.jsonl"),
        None,
        fallback(),
    );
    let long = "é".repeat(200);
    let line = format!(
        r#"{{"type":"assistant","timestamp":"2026-11-23T10:00:00Z","message":{{"stop_reason":"tool_use","content":[{{"type":"text","text":"a\u001b[1mb\u0007c\n\n  \n{long}"}}]}}}}"#
    );
    let tails: Vec<String> = p
        .feed(line.as_bytes())
        .into_iter()
        .filter_map(|e| match e {
            Event::TranscriptTail { line, .. } => Some(line),
            _ => None,
        })
        .collect();
    assert_eq!(tails.len(), 2);
    assert_eq!(tails[0], "a b c");
    assert_eq!(tails[1].chars().count(), 120);
    assert!(tails[1].ends_with('…'));
}

#[test]
fn untested_version_flagged() {
    assert!(is_untested("9.9.9", CLAUDE_TESTED));
    assert!(!is_untested("2.1.331", CLAUDE_TESTED));
    assert!(is_untested("garbage", CLAUDE_TESTED));
    assert!(!is_untested("2.1.330", CLAUDE_TESTED));
    assert!(!is_untested("2.1", CLAUDE_TESTED));
    assert!(!is_untested("2.1.332", CLAUDE_TESTED));
    assert!(is_untested("2.1.332.1", CLAUDE_TESTED));
    assert!(is_untested("2.10.0", CLAUDE_TESTED));
    assert!(is_untested("2.1.331-beta", CLAUDE_TESTED));
    assert!(is_untested("", CLAUDE_TESTED));
    assert!(!is_untested("1.0.0", &["0.9.0", "1.0.0"]));
    assert!(is_untested("1.0.0", &[]));
}

#[test]
fn api_error_subtype_fails_train() {
    let (events, _) = parse_file(
        &project_dir().join("S3.jsonl"),
        SessionKey::claude("S3"),
        None,
    );
    assert_eq!(
        events.last(),
        Some(&Event::Failed {
            key: SessionKey::claude("S3"),
            reason: "api_error".into(),
            at: ts("2026-11-23T10:00:30Z"),
        })
    );
    assert_eq!(
        events[1],
        Event::FormatUntested {
            key: SessionKey::claude("S3"),
            version: "9.9.9".into(),
        }
    );
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), &dest).unwrap();
        }
    }
}

/// F25: checked-in mtimes are checkout times, so the test sets its own.
fn home_with_mtimes(now: SystemTime, ages: &[(&str, u64)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    copy_tree(&fixture_home(), dir.path());
    let proj = dir.path().join("projects/-Users-owner");
    for (rel, age) in ages {
        let f = fs::File::options()
            .write(true)
            .open(proj.join(rel))
            .unwrap();
        f.set_modified(now - Duration::from_secs(*age)).unwrap();
    }
    dir
}

fn summary(files: &[ClaudeFile]) -> Vec<(String, Option<String>, bool)> {
    files
        .iter()
        .map(|f| {
            (
                f.key.0.clone(),
                f.parent.as_ref().map(|p| p.0.clone()),
                f.meta.is_some(),
            )
        })
        .collect()
}

#[test]
fn discovery_finds_mains_then_subagents_within_window() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let home = home_with_mtimes(
        now,
        &[
            ("S1.jsonl", 300),
            ("S2.jsonl", 100),
            ("S3.jsonl", 3 * 86_400),
            ("S4.jsonl", 3 * 86_400),
            ("S4/subagents/agent-b1.jsonl", 3 * 86_400),
            ("S1/subagents/agent-a1.jsonl", 200),
            ("S1/subagents/agent-a2.jsonl", 250),
        ],
    );
    let files = discover_claude(home.path(), Duration::from_secs(48 * 3600), now);
    assert_eq!(
        summary(&files),
        [
            ("claude:S1".to_string(), None, false),
            ("claude:S2".to_string(), None, false),
            (
                "claude:S1/a2".to_string(),
                Some("claude:S1".to_string()),
                true
            ),
            (
                "claude:S1/a1".to_string(),
                Some("claude:S1".to_string()),
                true
            ),
        ]
    );
    let proj = home.path().join("projects/-Users-owner");
    assert_eq!(files[0].path, proj.join("S1.jsonl"));
    assert_eq!(files[3].path, proj.join("S1/subagents/agent-a1.jsonl"));
    assert_eq!(
        files[3].meta,
        Some(proj.join("S1/subagents/agent-a1.meta.json"))
    );
}

#[test]
fn discovery_keeps_quiet_parent_of_active_subagent() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let day = 86_400;
    let home = home_with_mtimes(
        now,
        &[
            ("S1.jsonl", 5 * day),
            ("S2.jsonl", 5 * day),
            ("S3.jsonl", 5 * day),
            ("S4.jsonl", 5 * day),
            ("S4/subagents/agent-b1.jsonl", 5 * day),
            ("S1/subagents/agent-a1.jsonl", 10),
            ("S1/subagents/agent-a2.jsonl", 5 * day),
        ],
    );
    fs::remove_file(
        home.path()
            .join("projects/-Users-owner/S1/subagents/agent-a1.meta.json"),
    )
    .unwrap();
    let files = discover_claude(home.path(), Duration::from_secs(2 * day), now);
    assert_eq!(
        summary(&files),
        [
            ("claude:S1".to_string(), None, false),
            (
                "claude:S1/a1".to_string(),
                Some("claude:S1".to_string()),
                false
            ),
        ]
    );
}

#[test]
fn discovery_of_missing_home_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        discover_claude(
            &dir.path().join("nope"),
            Duration::from_secs(60),
            SystemTime::now()
        )
        .is_empty()
    );
}

fn s4() -> Vec<Event> {
    parse_file(
        &project_dir().join("S4.jsonl"),
        SessionKey::claude("S4"),
        None,
    )
    .0
}

fn prompt_titles(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::PromptStarted { title, .. } => Some(title.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn harness_injected_user_records_are_not_prompts() {
    let events = s4();
    assert_eq!(
        prompt_titles(&events),
        ["Ship the release", "Publish the notes"]
    );
    // d3..d10: task notifications (string and text-block), a peer message,
    // bash input/stdout/stderr, local-command output and a slash command.
    let injected = [
        "2026-11-24T08:05:00Z",
        "2026-11-24T08:05:01Z",
        "2026-11-24T08:06:00Z",
        "2026-11-24T08:07:00Z",
        "2026-11-24T08:07:01Z",
        "2026-11-24T08:07:02Z",
        "2026-11-24T08:08:00Z",
        "2026-11-24T08:08:01Z",
    ];
    for t in injected {
        let at = ts(t);
        let parent = SessionKey::claude("S4");
        let here: Vec<_> = events
            .iter()
            .filter(|e| e.at() == Some(at) && e.session() == Some(&parent))
            .collect();
        assert_eq!(
            here,
            [&Event::Activity {
                key: SessionKey::claude("S4"),
                at,
            }],
            "record at {t} must count as activity only"
        );
    }
}

#[test]
fn non_human_origin_is_not_a_prompt() {
    for origin in [
        r#"{"kind":"task-notification"}"#,
        r#"{"kind":"peer","from":"x"}"#,
        r#"{"kind":"auto-continuation"}"#,
        r#"{"kind":7}"#,
    ] {
        let mut p = ClaudeFileParser::new(
            SessionKey::claude("O"),
            PathBuf::from("O.jsonl"),
            None,
            fallback(),
        );
        let line = format!(
            r#"{{"type":"user","timestamp":"2026-11-24T08:00:00Z","origin":{origin},"message":{{"content":"plain words"}}}}"#
        );
        let events = p.feed(line.as_bytes());
        assert_eq!(
            kinds(&events),
            ["SessionDiscovered", "Activity"],
            "origin {origin}"
        );
    }
}

struct S4Run {
    engine: Engine,
    parser: ClaudeFileParser,
    lines: std::vec::IntoIter<String>,
    parent: SessionKey,
    child: SessionKey,
    child_last_at: Ts,
}

impl S4Run {
    /// Parent up to its first task notification, the whole child transcript,
    /// and the child's meta as it reads while the child still runs.
    fn start() -> S4Run {
        let parent = SessionKey::claude("S4");
        let child = SessionKey::claude_sub("S4", "b1");
        let path = project_dir().join("S4.jsonl");
        let mut parser = ClaudeFileParser::new(parent.clone(), path.clone(), None, fallback());
        let mut lines: Vec<String> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let mut engine = Engine::new(EngineConfig::default(), RestoredState::default());
        while let Some(line) = lines.pop() {
            if line.contains("<task-notification>") {
                lines.push(line);
                break;
            }
            for e in parser.feed(line.as_bytes()) {
                engine.apply(Input::Event(e));
            }
        }
        lines.reverse();
        let (child_events, child_parser) = parse_file(
            &project_dir().join("S4/subagents/agent-b1.jsonl"),
            child.clone(),
            Some(parent.clone()),
        );
        let child_last_at = child_parser.last_at().unwrap();
        let mut run = S4Run {
            engine,
            parser,
            lines: lines.into_iter(),
            parent,
            child,
            child_last_at,
        };
        run.apply(child_events);
        let running = String::from_utf8(run.meta())
            .unwrap()
            .replace(r#""finished":true"#, r#""finished":false"#);
        let linked = parse_meta(&run.child, &run.parent, running.as_bytes(), child_last_at);
        run.apply(linked);
        run
    }

    fn meta(&self) -> Vec<u8> {
        fs::read(project_dir().join("S4/subagents/agent-b1.meta.json")).unwrap()
    }

    fn apply(&mut self, events: Vec<Event>) {
        for e in events {
            self.engine.apply(Input::Event(e));
        }
    }

    fn finish_meta(&mut self) {
        let events = parse_meta(&self.child, &self.parent, &self.meta(), self.child_last_at);
        assert!(events.contains(&Event::SubagentFinished {
            key: self.child.clone(),
            at: self.child_last_at,
        }));
        self.apply(events);
    }

    /// Feeds the next parent line and returns what the parser emitted.
    fn next_parent_line(&mut self) -> Vec<Event> {
        let line = self.lines.next().unwrap();
        let events = self.parser.feed(line.as_bytes());
        self.apply(events.clone());
        events
    }

    fn state(&self, key: &SessionKey) -> TrainState {
        self.train(key).state
    }

    fn train(&self, key: &SessionKey) -> pelhaim_core::Train {
        let snap = self.engine.snapshot();
        snap.trains
            .values()
            .find(|t| t.session == *key)
            .unwrap()
            .clone()
    }
}

#[test]
fn meta_finished_is_the_done_signal_for_a_background_child() {
    let mut run = S4Run::start();
    // Review Focus 1: the parent's own turn ended, but its child still runs.
    assert_ne!(run.state(&run.child), TrainState::Done);
    assert_eq!(run.state(&run.parent), TrainState::Working);

    run.finish_meta();
    assert_eq!(run.state(&run.child), TrainState::Done);
    assert_eq!(run.state(&run.parent), TrainState::Idle);
    assert_eq!(run.engine.dropped_events(), 0);
}

#[test]
fn notification_after_meta_finished_does_not_double_finish() {
    let mut run = S4Run::start();
    run.finish_meta();
    let child_before = run.train(&run.child);
    let emitted = run.next_parent_line();
    assert!(
        emitted.contains(&Event::SubagentFinished {
            key: run.child.clone(),
            at: ts("2026-11-24T08:05:00Z"),
        }),
        "the parser cannot see meta, so it still emits the fallback"
    );
    assert_eq!(run.train(&run.child), child_before);
    assert_eq!(run.state(&run.parent), TrainState::Idle);
}

#[test]
fn task_notification_finishes_child_when_meta_never_does() {
    let mut run = S4Run::start();
    assert_eq!(run.state(&run.parent), TrainState::Working);
    run.next_parent_line();
    assert_eq!(run.state(&run.child), TrainState::Done);
    assert_eq!(run.state(&run.parent), TrainState::Idle);
    // d4 names b1 again: the parser emits the fallback only once.
    let again = run.next_parent_line();
    assert!(
        !again
            .iter()
            .any(|e| matches!(e, Event::SubagentFinished { .. }))
    );
}

#[test]
fn background_completion_adds_no_station() {
    let mut run = S4Run::start();
    run.finish_meta();
    while run.lines.len() > 0 {
        run.next_parent_line();
    }
    assert_eq!(run.engine.dropped_events(), 0);
    let snap = run.engine.snapshot();
    let track = snap
        .tracks
        .values()
        .find(|t| t.session == run.parent)
        .unwrap();
    let titles: Vec<_> = track
        .stations
        .iter()
        .map(|id| snap.stations[id].title.clone())
        .collect();
    assert!(
        titles.is_empty(),
        "prompts and task notifications make no stations: {titles:?}"
    );

    let finishes: Vec<_> = s4()
        .into_iter()
        .filter(|e| matches!(e, Event::SubagentFinished { .. }))
        .collect();
    assert_eq!(
        finishes,
        [Event::SubagentFinished {
            key: SessionKey::claude_sub("S4", "b1"),
            at: ts("2026-11-24T08:05:00Z"),
        }]
    );
}

#[test]
fn notification_for_unknown_task_id_is_ignored() {
    let key = SessionKey::claude("U");
    let mut p = ClaudeFileParser::new(key.clone(), PathBuf::from("U.jsonl"), None, fallback());
    let notify = |id: &str, t: &str| {
        format!(
            r#"{{"type":"user","timestamp":"{t}","origin":{{"kind":"task-notification"}},"message":{{"content":"<task-notification>\n<task-id>{id}</task-id>\n<status>completed</status>\n</task-notification>"}}}}"#
        )
    };
    let shell = p.feed(notify("bshell1", "2026-11-24T08:00:00Z").as_bytes());
    assert_eq!(kinds(&shell), ["SessionDiscovered", "Activity"]);

    // A launch whose agent id is only in the ack text (no toolUseResult).
    feed_all(
        &mut p,
        &[
            r#"{"type":"assistant","timestamp":"2026-11-24T08:00:01Z","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"t9","name":"Agent","input":{"description":"d","prompt":"p"}}]}}"#,
            r#"{"type":"user","timestamp":"2026-11-24T08:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"t9","content":[{"type":"text","text":"Async agent launched successfully.\nagentId: a9 (use it to continue)"}]}]}}"#,
        ],
    );
    let other = p.feed(notify("zz", "2026-11-24T08:00:03Z").as_bytes());
    assert_eq!(kinds(&other), ["Activity"]);
    let known = p.feed(notify("a9", "2026-11-24T08:00:04Z").as_bytes());
    assert!(known.contains(&Event::SubagentFinished {
        key: SessionKey::claude_sub("U", "a9"),
        at: ts("2026-11-24T08:00:04Z"),
    }));
}

/// Cold start: discovery reads mains first, so the parent's whole catch-up,
/// notifications included, reaches the engine before the child exists.
fn cold_start(with_meta: bool) -> (Engine, SessionKey, SessionKey) {
    let parent = SessionKey::claude("S4");
    let child = SessionKey::claude_sub("S4", "b1");
    let path = project_dir().join("S4.jsonl");
    let mut parser = ClaudeFileParser::new(parent.clone(), path.clone(), None, fallback());
    let mut engine = Engine::new(EngineConfig::default(), RestoredState::default());
    let text = fs::read_to_string(&path).unwrap();
    // Everything up to the owner's next prompt, which would rightly make the parent Working.
    for line in text
        .lines()
        .take_while(|l| !l.contains("Publish the notes"))
    {
        for e in parser.feed(line.as_bytes()) {
            engine.apply(Input::Event(e));
        }
    }
    let (child_events, child_parser) = parse_file(
        &project_dir().join("S4/subagents/agent-b1.jsonl"),
        child.clone(),
        Some(parent.clone()),
    );
    for e in child_events {
        engine.apply(Input::Event(e));
    }
    if with_meta {
        let running = fs::read_to_string(project_dir().join("S4/subagents/agent-b1.meta.json"))
            .unwrap()
            .replace(r#""finished":true"#, r#""finished":false"#);
        for e in parse_meta(
            &child,
            &parent,
            running.as_bytes(),
            child_parser.last_at().unwrap(),
        ) {
            engine.apply(Input::Event(e));
        }
    }
    engine.apply(Input::Event(Event::CatchUpDone { tool: Tool::Claude }));
    (engine, parent, child)
}

fn state_of(engine: &Engine, key: &SessionKey) -> TrainState {
    let snap = engine.snapshot();
    snap.trains
        .values()
        .find(|t| t.session == *key)
        .unwrap()
        .state
        .clone()
}

#[test]
fn cold_start_notification_before_child_discovery_still_finishes_child() {
    for with_meta in [true, false] {
        let (engine, parent, child) = cold_start(with_meta);
        assert_eq!(
            state_of(&engine, &child),
            TrainState::Done,
            "with_meta={with_meta}"
        );
        assert_eq!(
            state_of(&engine, &parent),
            TrainState::Idle,
            "with_meta={with_meta}"
        );
        assert_eq!(engine.dropped_events(), 0, "with_meta={with_meta}");
    }
}

fn marks(events: &[Event]) -> Vec<(String, Option<u32>)> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Milestone {
                name,
                estimate_secs,
                ..
            } => Some((name.clone(), *estimate_secs)),
            _ => None,
        })
        .collect()
}

#[test]
fn milestones_from_assistant_text_and_prompts_only() {
    let mut p = ClaudeFileParser::new(
        SessionKey::claude("M"),
        PathBuf::from("M.jsonl"),
        None,
        fallback(),
    );
    let events = feed_all(
        &mut p,
        &[
            r#"{"type":"user","timestamp":"2026-11-24T10:00:00Z","message":{"content":"pelhaim-project: ethica\npelhaim-milestone: plan ~10m\nGo"}}"#,
            r#"{"type":"assistant","timestamp":"2026-11-24T10:01:00Z","message":{"stop_reason":"tool_use","content":[{"type":"text","text":"Plan done.\npelhaim-milestone: parser ~1h30m\n```\npelhaim-milestone: fenced\n```"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"echo 'pelhaim-milestone: in a tool input'"}}]}}"#,
            r#"{"type":"user","timestamp":"2026-11-24T10:02:00Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"pelhaim-milestone: in a tool result"}]}}"#,
            r#"{"type":"user","timestamp":"2026-11-24T10:03:00Z","isMeta":true,"message":{"content":"pelhaim-milestone: injected"}}"#,
            r#"{"type":"assistant","timestamp":"2026-11-24T10:04:00Z","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"pelhaim-milestone: done"}]}}"#,
        ],
    );
    assert_eq!(
        marks(&events),
        [
            ("plan".to_string(), Some(600)),
            ("parser".to_string(), Some(5400)),
            ("done".to_string(), None),
        ]
    );
    // The marker comes before the turn end that carries it.
    let kinds = kinds(&events);
    let last_mark = kinds.iter().rposition(|k| k == "Milestone").unwrap();
    assert!(kinds[last_mark..].contains(&"TurnEnded".to_string()));
}

#[test]
fn subagent_prompt_milestone_is_read() {
    let mut p = ClaudeFileParser::new(
        SessionKey::claude_sub("M", "a1"),
        PathBuf::from("agent-a1.jsonl"),
        Some(SessionKey::claude("M")),
        fallback(),
    );
    let events = feed_all(
        &mut p,
        &[
            r#"{"type":"user","timestamp":"2026-11-24T10:00:00Z","message":{"content":"pelhaim-project: ethica\npelhaim-milestone: judge ~20m"}}"#,
        ],
    );
    assert_eq!(marks(&events), [("judge".to_string(), Some(1200))]);
}

/// Synthetic, in the layout of Claude Code 2.1.358's `TodoWriteInput` (`content`, `status`,
/// `activeForm`).
#[test]
fn claude_todowrite_emits_checklist() {
    let key = SessionKey::claude("T1");
    let mut p = ClaudeFileParser::new(key.clone(), PathBuf::from("T1.jsonl"), None, fallback());
    let line = r#"{"type":"assistant","uuid":"a1","sessionId":"T1","timestamp":"2026-12-28T10:00:00.000Z","version":"2.1.358","message":{"role":"assistant","content":[{"type":"tool_use","id":"tu1","name":"TodoWrite","input":{"todos":[{"content":"Read the plan","status":"completed","activeForm":"Reading the plan"},{"content":"Write the parser","status":"in_progress","activeForm":"Writing the parser"},{"content":"Run the gate","status":"pending","activeForm":"Running the gate"},{"content":"","status":"pending","activeForm":""}]}}]}}"#;
    let events = p.feed(line.as_bytes());
    let items = events
        .iter()
        .find_map(|e| match e {
            Event::Checklist { key: k, items, at } if k == &key => {
                assert_eq!(*at, ts("2026-12-28T10:00:00Z"));
                Some(items.clone())
            }
            _ => None,
        })
        .expect("a checklist event");
    use pelhaim_core::conversation::ChecklistState::{Active, Done, Pending};
    let got: Vec<_> = items.iter().map(|i| (i.text.as_str(), i.state)).collect();
    assert_eq!(
        got,
        vec![
            ("Read the plan", Done),
            ("Write the parser", Active),
            ("Run the gate", Pending)
        ]
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ToolOpened { name, .. } if name == "TodoWrite"))
    );
}
