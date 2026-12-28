use pelhaim_core::PlanId;
use pelhaim_core::redact::{Kind, redact_review, redact_text};
use pelhaim_core::review::{DiffLine, Hunk, LineKind, ReviewFile};
use pelhaim_core::testkit::sample_review;
use proptest::prelude::*;

// Made-up keys that only match the shapes; none is, or was, a real credential.
const TAIL20: &str = "FAKEfake0123456789XX";
const GH36: &str = "FAKEfake0123456789FAKEfake0123456789";

fn masked(s: &str) -> String {
    redact_text(s).text.into_owned()
}

fn kept(s: &str) {
    let r = redact_text(s);
    assert!(r.hits.is_empty(), "{s:?} matched {:?}", r.hits);
    assert_eq!(r.text, s);
}

#[test]
fn anthropic_key_masked() {
    let s = format!("key sk-ant-api03-{TAIL20} end");
    assert_eq!(masked(&s), "key [redacted:anthropic] end");
}

#[test]
fn openai_key_masked() {
    let s = format!("\"sk-{TAIL20}\"");
    assert_eq!(masked(&s), "\"[redacted:openai]\"");
}

#[test]
fn openai_project_key_masked() {
    let s = format!("use sk-proj-{TAIL20}_x-y now");
    assert_eq!(masked(&s), "use [redacted:openai] now");
}

#[test]
fn github_tokens_masked() {
    for p in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        let s = format!("token {p}{GH36}.");
        assert_eq!(masked(&s), "token [redacted:github].", "{p}");
    }
    let s = format!("github_pat_{GH36}_{TAIL20}");
    assert_eq!(masked(&s), "[redacted:github]");
}

#[test]
fn aws_access_key_masked() {
    assert_eq!(
        masked("id=AKIAXXXXXXXXXXXXXXXX, other ASIA0000XXXX0000XXXX"),
        "id=[redacted:aws], other [redacted:aws]"
    );
}

#[test]
fn slack_token_masked() {
    assert_eq!(
        masked("xoxb-0000-FAKE-fake x xoxp-1234567890"),
        "[redacted:slack] x [redacted:slack]"
    );
}

#[test]
fn private_key_block_masked() {
    let s = "before\n-----BEGIN RSA PRIVATE KEY-----\nFAKEfake\nFAKE==\n-----END RSA PRIVATE KEY-----\nafter";
    assert_eq!(masked(s), "before\n[redacted:private-key]\nafter");
    let s = "-----BEGIN PRIVATE KEY-----\nFAKE\n-----END PRIVATE KEY-----";
    assert_eq!(masked(s), "[redacted:private-key]");
}

#[test]
fn private_key_block_without_end_masked_to_end() {
    let s = "x\n-----BEGIN OPENSSH PRIVATE KEY-----\nFAKEfake\nmore";
    assert_eq!(masked(s), "x\n[redacted:private-key]");
}

#[test]
fn env_secret_value_masked_key_kept() {
    assert_eq!(masked("API_KEY=not-a-real-value"), "API_KEY=[redacted:env]");
    assert_eq!(
        masked("  export GH_TOKEN=abc123\nDB_SECRET: hush\r\nPATH=/bin"),
        "  export GH_TOKEN=[redacted:env]\nDB_SECRET: [redacted:env]\r\nPATH=/bin"
    );
}

#[test]
fn env_password_case_blind() {
    assert_eq!(masked("db_Password=hunter2"), "db_Password=[redacted:env]");
    assert_eq!(masked("password: hunter2"), "password: [redacted:env]");
}

#[test]
fn env_secret_in_numbered_read_output_masked() {
    assert_eq!(
        masked("    11\tNAME=x\n    12\tAPI_KEY=fake-value\n"),
        "    11\tNAME=x\n    12\tAPI_KEY=[redacted:env]\n"
    );
}

#[test]
fn env_secret_quoted_masked() {
    assert_eq!(
        masked("API_KEY=\"fake value\""),
        "API_KEY=\"[redacted:env]\""
    );
    assert_eq!(masked("API_KEY='fake value'"), "API_KEY='[redacted:env]'");
    assert_eq!(
        masked("  \"API_KEY\": \"fake value\","),
        "  \"API_KEY\": \"[redacted:env]\","
    );
}

#[test]
fn short_sk_prefix_kept() {
    kept("sk-12345");
}

#[test]
fn sk_without_digit_kept() {
    kept("sk-this-is-a-long-kebab-name");
}

#[test]
fn akia_wrong_length_kept() {
    kept("AKIAXXXXXXXXXXXXXXX");
    kept("AKIAXXXXXXXXXXXXXXXXX");
    kept("AKIAXXXXXXXXXXXXXXXXx");
}

#[test]
fn identifier_containing_sk_kept() {
    kept(&format!("task-sk-{TAIL20}"));
    kept(&format!("mask_sk-{TAIL20}"));
    kept(&format!("XAKIA{}", "X".repeat(16)));
}

#[test]
fn env_key_without_suffix_kept() {
    kept("PATH=/usr/bin:/bin");
    kept("KEY=value");
    kept("MONKEY=banana");
}

#[test]
fn env_reference_kept() {
    kept("API_KEY=${API_KEY}");
    kept("API_KEY=");
    kept("API_KEY=\"\"");
}

#[test]
fn public_key_block_kept() {
    kept("-----BEGIN PUBLIC KEY-----\nFAKE\n-----END PUBLIC KEY-----");
}

#[test]
fn markdown_mentioning_patterns_kept() {
    kept("Anthropic keys look like `sk-ant-…`, GitHub ones `ghp_…`, AWS `AKIA…`.");
}

#[test]
fn redaction_is_idempotent() {
    let s = format!(
        "API_KEY=sk-{TAIL20}\nAKIA{}\n-----BEGIN PRIVATE KEY-----\nFAKE\n-----END PRIVATE KEY-----\nTOKEN_SECRET='x'",
        "X".repeat(16)
    );
    let once = masked(&s);
    let twice = redact_text(&once);
    assert!(twice.hits.is_empty(), "{:?}", twice.hits);
    assert_eq!(twice.text, once);
}

#[test]
fn non_ascii_text_untouched() {
    kept("héllo wörld — 日本語 sk-ünïcode ✓");
    assert_eq!(
        masked(&format!("日本 sk-{TAIL20} ✓")),
        "日本 [redacted:openai] ✓"
    );
}

#[test]
fn hits_counted_by_kind() {
    let s = format!("sk-{TAIL20} sk-{TAIL20} AKIA{}\nAPI_KEY=x", "X".repeat(16));
    let r = redact_text(&s);
    assert_eq!(r.hits.get(&Kind::OpenAi), Some(&2));
    assert_eq!(r.hits.get(&Kind::Aws), Some(&1));
    assert_eq!(r.hits.get(&Kind::EnvSecret), Some(&1));
    assert_eq!(r.total(), 4);
}

fn line(kind: LineKind, text: &str) -> DiffLine {
    DiffLine {
        kind,
        text: text.into(),
    }
}

fn key_file(lines: Vec<DiffLine>) -> ReviewFile {
    ReviewFile {
        path: ".env".into(),
        old_path: None,
        added: lines.len() as u32,
        removed: 0,
        binary: false,
        hunks: vec![Hunk {
            header: "@@ -0,0 +1,5 @@".into(),
            old_start: 0,
            new_start: 1,
            lines,
        }],
    }
}

#[test]
fn redact_review_masks_diff_and_notes() {
    let mut r = sample_review(PlanId(1), "a", 1);
    r.notes = Some(format!("used sk-{TAIL20}"));
    r.summary = "OPENAI_API_KEY=whatever".into();
    r.commits[0].subject = format!("add AKIA{}", "X".repeat(16));
    r.checks.push(pelhaim_core::CheckResult {
        argv: vec!["make".into()],
        passed: true,
        exit: Some(0),
        timed_out: false,
        output_tail: "GH_TOKEN=xyz".into(),
    });
    r.files
        .push(key_file(vec![line(LineKind::Add, "SLACK_TOKEN=abc")]));
    let n = redact_review(&mut r);
    assert_eq!(n, 5);
    assert_eq!(r.notes.as_deref(), Some("used [redacted:openai]"));
    assert_eq!(r.summary, "OPENAI_API_KEY=[redacted:env]");
    assert_eq!(r.commits[0].subject, "add [redacted:aws]");
    assert_eq!(
        r.checks.last().unwrap().output_tail,
        "GH_TOKEN=[redacted:env]"
    );
    assert_eq!(
        r.files.last().unwrap().hunks[0].lines[0].text,
        "SLACK_TOKEN=[redacted:env]"
    );
    assert_eq!(redact_review(&mut r), 0);
}

#[test]
fn private_key_across_hunk_lines_masked() {
    let mut r = sample_review(PlanId(1), "a", 1);
    r.files.push(key_file(vec![
        line(LineKind::Ctx, "keep"),
        line(LineKind::Add, "-----BEGIN EC PRIVATE KEY-----"),
        line(LineKind::Add, "FAKEfakeFAKE"),
        line(LineKind::Add, "-----END EC PRIVATE KEY-----"),
        line(LineKind::Ctx, "tail"),
    ]));
    assert_eq!(redact_review(&mut r), 1);
    let lines = &r.files.last().unwrap().hunks[0].lines;
    let texts: Vec<_> = lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(texts, ["keep", "[redacted:private-key]", "", "", "tail"]);
    let kinds: Vec<_> = lines.iter().map(|l| l.kind).collect();
    assert_eq!(
        kinds,
        [
            LineKind::Ctx,
            LineKind::Add,
            LineKind::Add,
            LineKind::Add,
            LineKind::Ctx
        ]
    );
}

#[test]
fn review_brief_counts_unchanged_by_masking() {
    let mut r = sample_review(PlanId(1), "a", 1);
    r.files.push(key_file(vec![
        line(LineKind::Add, "-----BEGIN PRIVATE KEY-----"),
        line(LineKind::Add, "FAKE"),
        line(LineKind::Add, "FAKE"),
    ]));
    let before = r.brief();
    let lens: Vec<_> = r
        .files
        .iter()
        .flat_map(|f| f.hunks.iter().map(|h| h.lines.len()))
        .collect();
    redact_review(&mut r);
    assert_eq!(r.brief(), before);
    let after: Vec<_> = r
        .files
        .iter()
        .flat_map(|f| f.hunks.iter().map(|h| h.lines.len()))
        .collect();
    assert_eq!(after, lens);
    let last = &r.files.last().unwrap().hunks[0].lines;
    assert_eq!(last[0].text, "[redacted:private-key]");
    assert!(last[1].text.is_empty() && last[2].text.is_empty());
}

proptest! {
    #[test]
    fn redact_never_panics_and_never_grows_without_hits(s in "\\PC{0,200}", t in "[ -~\n\t]{0,200}") {
        for input in [s.as_str(), t.as_str()] {
            let r = redact_text(input);
            if r.hits.is_empty() {
                prop_assert_eq!(r.text.as_ref(), input);
            }
            let again = redact_text(&r.text);
            prop_assert!(again.hits.is_empty() || again.text.len() <= r.text.len());
        }
    }
}

// Review fix 2026-12-28: assignments in the middle of a line. Values are obviously fake.

#[test]
fn env_secret_after_shell_separator_masked() {
    assert_eq!(
        masked("cd /w && export DB_PASSWORD=fake-not-real; make"),
        "cd /w && export DB_PASSWORD=[redacted:env]; make"
    );
    assert_eq!(
        masked("true || GH_TOKEN=fakefake gh api x | API_KEY=nope cat"),
        "true || GH_TOKEN=[redacted:env] gh api x | API_KEY=[redacted:env] cat"
    );
    assert_eq!(
        masked("docker run -e AWS_SECRET=fake-value img"),
        "docker run -e AWS_SECRET=[redacted:env] img"
    );
}

/// A Codex `function_call.arguments` string, as the writer sees it once the record is
/// parsed: JSON text holding the command.
#[test]
fn env_secret_in_codex_arguments_masked() {
    let args =
        r#"{"command":["bash","-lc","export DB_PASSWORD=fake-not-real && psql"],"workdir":"/w"}"#;
    assert_eq!(
        masked(args),
        r#"{"command":["bash","-lc","export DB_PASSWORD=[redacted:env] && psql"],"workdir":"/w"}"#
    );
}

#[test]
fn json_secret_pair_on_one_line_masked() {
    assert_eq!(
        masked(r#"{"OPENAI_API_KEY": "fake-not-real", "model": "x"}"#),
        r#"{"OPENAI_API_KEY": "[redacted:env]", "model": "x"}"#
    );
    assert_eq!(
        masked(r#"{"name":"a","db_password":"fake"}"#),
        r#"{"name":"a","db_password":"[redacted:env]"}"#
    );
}

#[test]
fn mid_line_lookalikes_kept() {
    kept("let api_key = load_key();");
    kept("if API_KEY == expected { go() }");
    kept("use crate::API_KEY::new;");
    kept(r#"{"api_key": null, "token_count": 3}"#);
    kept("echo PATH=/bin && MONKEY=banana run");
    kept("run API_KEY=${API_KEY} now");
    kept(&format!("see task-sk-{TAIL20} here"));
}

#[test]
fn mid_line_masking_is_idempotent() {
    for s in [
        "cd /w && export DB_PASSWORD=fake-not-real; make",
        r#"{"OPENAI_API_KEY": "fake-not-real"}"#,
        r#"{"command":["bash","-lc","export DB_PASSWORD=fake && psql"]}"#,
    ] {
        let once = masked(s);
        assert_eq!(masked(&once), once, "{s}");
        assert!(redact_text(&once).hits.is_empty());
    }
}
