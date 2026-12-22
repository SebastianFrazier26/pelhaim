use std::fmt::Write as _;

use pelhaim_core::{
    LaunchSpec, MILESTONE_NAME_MAX, Plan, PlanStep, SignoffFlag, Tool, estimate_secs_from_hours,
    format_milestone, format_train_number,
};
use serde::Deserialize;

use crate::plan_file::{WireCheck, WireStep, WireTool, step_from_wire, step_to_wire};

const CLAUDE_MD_LINES: usize = 200;

/// The planner's `--json-schema` (F10): the plan file's wire shape, every field required.
pub const PLAN_SCHEMA: &str = r#"{"type":"object","properties":{"steps":{"type":"array","minItems":1,"items":{"type":"object","properties":{"id":{"type":"string","pattern":"^[a-z0-9-]+$"},"title":{"type":"string","minLength":1,"maxLength":32},"detail":{"type":"string"},"depends_on":{"type":"array","items":{"type":"string"}},"tool":{"type":"string","enum":["claude","codex"]},"estimate_hours":{"type":"number","exclusiveMinimum":0,"maximum":40},"design":{"type":"boolean"},"security":{"type":"boolean"},"signoff":{"type":"array","items":{"type":"string","enum":["decision","merge","prod","security"]}},"acceptance":{"type":"array","items":{"oneOf":[{"type":"object","properties":{"command":{"type":"array","minItems":1,"items":{"type":"string"}}},"required":["command"],"additionalProperties":false},{"type":"object","properties":{"manual":{"type":"string"}},"required":["manual"],"additionalProperties":false}]}}},"required":["id","title","detail","depends_on","tool","estimate_hours","design","security","signoff","acceptance"],"additionalProperties":false}}},"required":["steps"],"additionalProperties":false}"#;

/// Spec §8.5, verbatim.
const ROUTING_RULES: &str = r#"1. **Design and security decisions go to the owner as alerts.**
   - The plan schema requires every step to say whether it involves a design choice (architecture, library, approach, data model) or a security-relevant choice (auth, secrets, permissions, sandboxing, exposure). Those steps carry the `decision` or `security` sign-off flag (§7.9).
   - Plan validation rejects a plan where a step's text matches a design or security keyword list but the step lacks the flag. The owner can override per step. The keyword list is a backstop; the schema field is the main path.
   - During a run, a train that hits an unplanned design or security question must call `ask_user` (Direct) or ask its question (Launch). The train prompt says so. The answer arrives as an alert, never as a silent agent default.
   - Exception, per the owner's standing per-project rules (for example "keep working when blocked"): a train may park the question, continue independent work, and record an "agent default, not yet confirmed" decision. That still raises an alert; it just doesn't block. Which projects allow this is a per-project config flag, default off.
2. **Every decision is logged.**
   - Every answered `Question`, `Signoff`, `PlanReview` and `GitApproval` alert creates a `Decision` row automatically, with "Who" set to Owner.
   - Every parked agent default creates a row with "Who" = "agent default, not yet confirmed".
   - The markdown export stays on-click while two writers exist (§7.6). Unexported rows show as a count badge on the console strip.
3. **Nothing is pushed or merged without the owner.**
   - Push and PR creation only happen through a `GitApproval` alert. Merging to main never happens (§7.8).
   - The planner cannot produce a step whose action is "push", "merge" or "deploy to prod". Such a step must be flagged `merge` or `prod`, and pelhaim itself performs only the push or PR part, after approval.
4. **The plan comes first.** No train departs before the owner approves the plan (§5). Approval is itself logged as a decision."#;

pub fn train_prompt(spec: &LaunchSpec) -> String {
    let step = &spec.step;
    let mut p = String::new();
    let _ = writeln!(p, "pelhaim-project: {}", spec.project);
    let _ = writeln!(
        p,
        "{}",
        format_milestone(
            &step.title,
            step.estimate_hours.map(estimate_secs_from_hours)
        )
    );
    p.push('\n');
    // LaunchSpec carries the slug, not the display name; the slug is the project's name
    // everywhere a train sees it (its tag line, its branch).
    let _ = writeln!(
        p,
        "You are train {} working on one step of an approved plan for {}.",
        format_train_number(spec.train_number),
        spec.project
    );
    let _ = writeln!(p, "Goal: {}", spec.goal);
    let _ = writeln!(p, "Step {}: {}", step.id, step.title);
    let _ = writeln!(p, "{}", step.detail);
    p.push('\n');
    p.push_str("Rules:\n");
    p.push_str("- Work only inside this directory, on this branch. Commit your work here.\n");
    let _ = writeln!(
        p,
        "- Never push, never open or merge a pull request, never touch {}. pelhaim does that after the owner approves.",
        spec.base_branch
    );
    // Owner ruling 2026-12-21: the train is told the block exists and how to ask.
    match spec.tool {
        Tool::Claude => p.push_str(
            "- Pushing and opening pull requests yourself always fail here: git push goes to a \
             dead address and gh has no access. If the branch needs to be pushed before the \
             step ends, call the request_push tool with a one-line reason; the owner approves \
             or declines it in pelhaim and you are told the answer.\n",
        ),
        Tool::Codex => p.push_str(
            "- Pushing and opening pull requests yourself always fail here: git push goes to a \
             dead address and gh has no access. If the branch needs to be pushed before the \
             step ends, end your turn with the final message object with \
             \"pelhaim\":\"request_push\" and a one-line \"reason\"; the owner approves or \
             declines it in pelhaim and you are told the answer.\n",
        ),
    }
    p.push_str(
        "- If you hit a design choice (architecture, library, approach, data model) or a \
         security-relevant choice (auth, secrets, permissions, sandboxing, exposure) that this \
         step does not settle, ask the owner instead of picking a default.\n",
    );
    if spec.park_allowed {
        p.push_str(
            "- You may park such a question, continue with independent work, and record your \
             default with park_decision.\n",
        );
    }
    p.push_str("- Do not write pelhaim-milestone lines; this step is your milestone.\n");
    match spec.tool {
        Tool::Claude => {
            let _ = writeln!(
                p,
                "- When the step is done, call the step_complete tool with station_id \"{}\" and a one-paragraph summary, then end your turn.",
                step.id
            );
        }
        Tool::Codex => {
            let _ = writeln!(
                p,
                "- When the step is done, end with the final message object pelhaim asks for, with \"pelhaim\":\"step_complete\" and \"station\":\"{}\".",
                step.id
            );
        }
    }
    p.push_str(
        "- To ask the owner, end your turn with a last line that is exactly one JSON object: \
         {\"pelhaim\":\"ask\",\"questions\":[{\"header\":\"…\",\"question\":\"…\",\"multi_select\":false,\
         \"options\":[{\"label\":\"…\",\"description\":\"…\"}]}]}.\n",
    );
    if let Some(feedback) = &spec.feedback {
        p.push('\n');
        p.push_str("Feedback on the previous attempt:\n");
        p.push_str(feedback);
        p.push('\n');
    }
    p
}

pub fn planner_prompt(
    project: &str,
    goal: &str,
    claude_md: Option<&str>,
    open_decisions: &[String],
    revise: Option<(&Plan, &str)>,
) -> String {
    let mut p = String::new();
    p.push_str("pelhaim-project: dispatch\n\n");
    let _ = writeln!(
        p,
        "You are pelhaim's planner for the project {project}. Plan the goal below as steps for \
         coding agents. Do not change any file: you only write the plan."
    );
    let _ = writeln!(p, "\nGoal: {goal}\n");
    p.push_str(
        "Each step is one agent's work in its own git worktree, on a branch stacked on the \
         branches of the steps it depends on. Steps with no dependency between them run in \
         parallel.\n\n",
    );
    p.push_str(
        "Return the plan as the JSON object the schema asks for. Every field is required:\n",
    );
    let _ = writeln!(
        p,
        "- id: short, lowercase letters, digits and -, unique in the plan.\n\
         - title: at most {MILESTONE_NAME_MAX} characters, one line; it becomes the station name.\n\
         - detail: what the agent must do, and how it knows it is done.\n\
         - depends_on: the ids of the steps that must finish first; at least one step has none.\n\
         - tool: \"claude\" or \"codex\".\n\
         - estimate_hours: an honest estimate of the agent's own working time, more than 0 and \
         at most 40; pelhaim learns from how long steps really take.\n\
         - design: true if the step involves a design choice (architecture, library, approach, \
         data model).\n\
         - security: true if the step involves a security-relevant choice (auth, secrets, \
         permissions, sandboxing, exposure).\n\
         - signoff: the sign-off flags the step needs, from \"decision\", \"merge\", \"prod\", \
         \"security\".\n\
         - acceptance: the checks that prove the step done: {{\"command\": [argv…]}} for a command \
         run in the worktree, or {{\"manual\": \"…\"}} for something the owner checks."
    );
    p.push_str("\nRouting rules (the owner's, enforced by pelhaim):\n\n");
    p.push_str(ROUTING_RULES);
    p.push_str("\n\n");
    match claude_md {
        Some(md) => {
            p.push_str("The project's CLAUDE.md (first 200 lines):\n\n");
            for line in md.lines().take(CLAUDE_MD_LINES) {
                p.push_str(line);
                p.push('\n');
            }
        }
        None => p.push_str("The project has no CLAUDE.md.\n"),
    }
    p.push('\n');
    if open_decisions.is_empty() {
        p.push_str("The project has no open decisions in DECISION-LOG.md.\n");
    } else {
        p.push_str("Open decisions in DECISION-LOG.md (do not settle these yourself):\n");
        for d in open_decisions {
            let _ = writeln!(p, "- {d}");
        }
    }
    if let Some((draft, feedback)) = revise {
        p.push_str("\nRevise this draft plan:\n");
        let steps: Vec<WireStep> = draft
            .steps
            .iter()
            .filter_map(|s| step_to_wire(s).ok())
            .collect();
        let _ = writeln!(
            p,
            "{}",
            serde_json::to_string(&serde_json::json!({ "steps": steps })).unwrap_or_default()
        );
        p.push_str("Owner feedback:\n");
        p.push_str(feedback);
        p.push('\n');
    }
    p
}

/// The planner's own wire shape: `plan_file::WireStep` with no defaults, so a step the
/// model left a field out of is refused instead of silently filled in.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlannerOutput {
    steps: Vec<PlannerStep>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlannerStep {
    id: String,
    title: String,
    detail: String,
    depends_on: Vec<String>,
    tool: WireTool,
    estimate_hours: f64,
    design: bool,
    security: bool,
    signoff: Vec<SignoffFlag>,
    acceptance: Vec<WireCheck>,
}

pub fn steps_from_planner(json: &serde_json::Value) -> Result<Vec<PlanStep>, String> {
    let out = PlannerOutput::deserialize(json).map_err(|e| e.to_string())?;
    Ok(out
        .steps
        .into_iter()
        .map(|s| {
            step_from_wire(WireStep {
                id: s.id,
                title: s.title,
                detail: s.detail,
                depends_on: s.depends_on,
                tool: s.tool,
                model: None,
                estimate_hours: s.estimate_hours,
                design: s.design,
                security: s.security,
                signoff: s.signoff,
                keyword_override: false,
                skip: false,
                acceptance: s.acceptance,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pelhaim_core::{
        Check, Milestone, PlanId, PlanStatus, StationId, TrainId, parse_milestones,
    };
    use serde_json::json;
    use std::path::PathBuf;

    fn step() -> PlanStep {
        PlanStep {
            id: "schema".into(),
            title: "Migrate the schema".into(),
            detail: "Add the stations table.".into(),
            depends_on: Vec::new(),
            tool: Tool::Claude,
            model: None,
            estimate_hours: Some(2.0),
            design: false,
            security: false,
            signoff: Vec::new(),
            acceptance: Vec::new(),
            keyword_override: false,
            skip: false,
        }
    }

    fn spec() -> LaunchSpec {
        LaunchSpec {
            train: TrainId(3),
            station: StationId(9),
            tool: Tool::Claude,
            project: "proj".into(),
            step: step(),
            goal: "Ship the board".into(),
            base_branch: "trunk".into(),
            worktree: PathBuf::from("/tmp/wt"),
            train_number: 42,
            resume: None,
            park_allowed: false,
            feedback: None,
        }
    }

    #[test]
    fn train_prompt_first_two_lines() {
        let p = train_prompt(&spec());
        let lines: Vec<&str> = p.lines().collect();
        assert_eq!(lines[0], "pelhaim-project: proj");
        assert_eq!(lines[1], "pelhaim-milestone: Migrate the schema ~2h");
        assert_eq!(
            parse_milestones(lines[1]),
            [Milestone {
                name: "Migrate the schema".into(),
                estimate_secs: Some(7200)
            }]
        );
        assert_eq!(lines[2], "");
        assert!(p.contains("You are train 042 working on one step of an approved plan for proj."));
        assert!(p.contains(
            "Goal: Ship the board\nStep schema: Migrate the schema\nAdd the stations table.\n"
        ));
        assert!(p.contains("never touch trunk."));
        assert!(p.contains(
            "call the step_complete tool with station_id \"schema\" and a one-paragraph summary"
        ));
        assert!(!p.contains("Feedback on the previous attempt"));

        let mut codex = spec();
        codex.tool = Tool::Codex;
        codex.feedback = Some("cargo test failed: 2 tests".into());
        let p = train_prompt(&codex);
        assert!(p.contains("\"pelhaim\":\"step_complete\" and \"station\":\"schema\""));
        assert!(!p.contains("step_complete tool"));
        assert!(p.ends_with("Feedback on the previous attempt:\ncargo test failed: 2 tests\n"));
    }

    #[test]
    fn train_prompt_without_estimate_has_no_tilde() {
        let mut s = spec();
        s.step.estimate_hours = None;
        let p = train_prompt(&s);
        let second = p.lines().nth(1).unwrap();
        assert_eq!(second, "pelhaim-milestone: Migrate the schema");
        assert!(!second.contains('~'));
    }

    #[test]
    fn train_prompt_park_line_only_when_allowed() {
        let park = "You may park such a question, continue with independent work, \
                    and record your default with park_decision.";
        assert!(!train_prompt(&spec()).contains(park));
        let mut s = spec();
        s.park_allowed = true;
        assert!(train_prompt(&s).contains(park));
    }

    #[test]
    fn planner_prompt_is_dispatch_tagged_and_has_rules() {
        let md: String = (1..=250).map(|i| format!("md line {i}\n")).collect();
        let decisions = vec!["Pick the queue library".to_string()];
        let p = planner_prompt("proj", "Add stations", Some(&md), &decisions, None);
        assert_eq!(p.lines().next(), Some("pelhaim-project: dispatch"));
        assert!(p.contains("Add stations"));
        assert!(p.contains("estimate_hours"));
        assert!(p.contains("at most 32 characters"));
        for rule in [
            "1. **Design and security decisions go to the owner as alerts.**",
            "2. **Every decision is logged.**",
            "3. **Nothing is pushed or merged without the owner.**",
            "4. **The plan comes first.**",
        ] {
            assert!(p.contains(rule), "missing {rule}");
        }
        for field in [
            "id",
            "title",
            "detail",
            "depends_on",
            "tool",
            "estimate_hours",
            "design",
            "security",
            "signoff",
            "acceptance",
        ] {
            assert!(
                p.contains(&format!("- {field}:")),
                "field {field} not explained"
            );
        }
        assert!(p.contains("md line 200\n"));
        assert!(!p.contains("md line 201"));
        assert!(p.contains("- Pick the queue library"));
        assert!(!p.contains("Revise this draft"));

        let draft = Plan {
            id: PlanId(4),
            project: "proj".into(),
            goal: "Add stations".into(),
            steps: vec![step()],
            status: PlanStatus::Draft,
            revision: 2,
        };
        let p = planner_prompt(
            "proj",
            "Add stations",
            None,
            &[],
            Some((&draft, "Split it")),
        );
        assert_eq!(p.lines().next(), Some("pelhaim-project: dispatch"));
        assert!(p.contains("Revise this draft"));
        assert!(p.contains("\"id\":\"schema\""));
        assert!(p.contains("Owner feedback:\nSplit it"));
        assert!(p.contains("no CLAUDE.md"));
    }

    fn wire(extra: serde_json::Value) -> serde_json::Value {
        let mut s = json!({
            "id": "a", "title": "Do a", "detail": "d", "depends_on": [], "tool": "claude",
            "estimate_hours": 1.5, "design": false, "security": false, "signoff": [],
            "acceptance": [{"command": ["cargo", "test"]}, {"manual": "Look at it"}]
        });
        for (k, v) in extra.as_object().unwrap() {
            s[k] = v.clone();
        }
        s
    }

    #[test]
    fn steps_from_planner_requires_fields() {
        let ok = steps_from_planner(&json!({"steps": [wire(json!({}))]})).unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].estimate_hours, Some(1.5));
        assert_eq!(
            ok[0].acceptance,
            [
                Check::Command {
                    argv: vec!["cargo".into(), "test".into()]
                },
                Check::Manual {
                    text: "Look at it".into()
                }
            ]
        );
        let codex =
            steps_from_planner(&json!({"steps": [wire(json!({"tool": "codex"}))]})).unwrap();
        assert_eq!(codex[0].tool, Tool::Codex);

        for missing in [
            "security",
            "estimate_hours",
            "acceptance",
            "signoff",
            "design",
        ] {
            let mut s = wire(json!({}));
            s.as_object_mut().unwrap().remove(missing);
            let err = steps_from_planner(&json!({"steps": [s]})).unwrap_err();
            assert!(err.contains(missing), "{missing}: {err}");
        }
        assert!(steps_from_planner(&json!({"steps": [wire(json!({"tool": "gpt"}))]})).is_err());
        assert!(steps_from_planner(&json!({"plan": []})).is_err());
        assert!(steps_from_planner(&json!("steps")).is_err());
    }

    #[test]
    fn plan_schema_requires_every_field() {
        let schema: serde_json::Value = serde_json::from_str(PLAN_SCHEMA).unwrap();
        let item = &schema["properties"]["steps"]["items"];
        let mut required: Vec<&str> = item["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        required.sort_unstable();
        assert_eq!(
            required,
            [
                "acceptance",
                "depends_on",
                "design",
                "detail",
                "estimate_hours",
                "id",
                "security",
                "signoff",
                "title",
                "tool"
            ]
        );
        assert_eq!(schema["required"], json!(["steps"]));
    }

    #[test]
    fn train_prompts_say_pushing_fails_and_name_the_way_to_ask() {
        for (tool, way) in [
            (Tool::Claude, "call the request_push tool"),
            (Tool::Codex, "\"pelhaim\":\"request_push\""),
        ] {
            let p = train_prompt(&LaunchSpec { tool, ..spec() });
            assert!(
                p.contains("Pushing and opening pull requests yourself always fail"),
                "{p}"
            );
            assert!(p.contains(way), "{tool:?}: {p}");
        }
    }
}
