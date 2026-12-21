use pelhaim_core::{QOption, Question, Signal};
use serde_json::{Map, Value};

/// A signal is one JSON object; anything longer is not one and is never parsed.
pub const SIGNAL_MAX_BYTES: usize = 64 * 1024;

/// The Codex `--output-schema` for a train's final message.
///
/// OpenAI strict structured outputs (S11) reject an `anyOf` root and any property missing
/// from `required`, so this is one object whose kind-specific fields are all nullable;
/// `parse_signal` reads `null` as absent.
pub const SIGNAL_SCHEMA: &str = r#"{
  "type": "object",
  "properties": {
    "pelhaim": { "type": "string", "enum": ["step_complete", "ask", "park", "request_push"] },
    "station": { "type": ["string", "null"] },
    "summary": { "type": ["string", "null"] },
    "notes": { "type": ["string", "null"] },
    "questions": {
      "type": ["array", "null"],
      "items": {
        "type": "object",
        "properties": {
          "header": { "type": "string" },
          "question": { "type": "string" },
          "multi_select": { "type": "boolean" },
          "options": {
            "type": "array",
            "items": {
              "type": "object",
              "properties": {
                "label": { "type": "string" },
                "description": { "type": "string" }
              },
              "required": ["label", "description"],
              "additionalProperties": false
            }
          }
        },
        "required": ["header", "question", "multi_select", "options"],
        "additionalProperties": false
      }
    },
    "question": { "type": ["string", "null"] },
    "default": { "type": ["string", "null"] },
    "why": { "type": ["string", "null"] },
    "reason": { "type": ["string", "null"] }
  },
  "required": ["pelhaim", "station", "summary", "notes", "questions", "question", "default", "why", "reason"],
  "additionalProperties": false
}"#;

/// Reads the completion signal from a turn's final assistant text.
///
/// Only the last non-empty line counts, outside any code fence, and only when it is
/// the whole line with no leading whitespace. A text that is exactly one JSON object
/// is accepted too (Codex `--output-schema`). Two or more signal-shaped lines anywhere,
/// fenced or not, make the message ambiguous and give `None` (F25).
pub fn parse_signal(final_text: &str) -> Option<Signal> {
    let whole = final_text.trim();
    if whole.contains('\n')
        && let Some(obj) = signal_shaped(whole)
    {
        return to_signal(&obj);
    }

    let mut fence: Option<(char, usize)> = None;
    let mut shaped = 0usize;
    let mut last: Option<Option<Map<String, Value>>> = None;
    for line in final_text.lines() {
        if update_fence(&mut fence, line) {
            last = Some(None);
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        let obj = signal_shaped(line.trim_end());
        if obj.is_some() {
            shaped += 1;
        }
        last = Some(if fence.is_some() { None } else { obj });
    }
    if shaped != 1 {
        return None;
    }
    to_signal(&last??)
}

/// Returns true when `line` opens or closes a fence (CommonMark: a run of three or more
/// backticks or tildes, closed by a run of the same character at least as long).
fn update_fence(fence: &mut Option<(char, usize)>, line: &str) -> bool {
    let t = line.trim_start();
    let Some(c) = t.chars().next().filter(|c| *c == '`' || *c == '~') else {
        return false;
    };
    let run = t.chars().take_while(|x| *x == c).count();
    if run < 3 {
        return false;
    }
    match *fence {
        None => {
            *fence = Some((c, run));
            true
        }
        Some((open, len)) if open == c && run >= len && t[run..].trim().is_empty() => {
            *fence = None;
            true
        }
        Some(_) => false,
    }
}

fn signal_shaped(s: &str) -> Option<Map<String, Value>> {
    if s.len() > SIGNAL_MAX_BYTES || !s.starts_with('{') || !s.ends_with('}') {
        return None;
    }
    let obj: Map<String, Value> = serde_json::from_str(s).ok()?;
    obj.get("pelhaim")?.is_string().then_some(obj)
}

fn to_signal(obj: &Map<String, Value>) -> Option<Signal> {
    let kind = obj.get("pelhaim")?.as_str()?;
    let fields: &[&str] = match kind {
        "step_complete" => &["station", "summary", "notes"],
        "ask" => &["questions"],
        "park" => &["question", "default", "why"],
        "request_push" => &["reason"],
        _ => return None,
    };
    if !only_fields(obj, fields) {
        return None;
    }
    match kind {
        "step_complete" => Some(Signal::StepComplete {
            station: non_empty(obj, "station")?,
            summary: string(obj, "summary")?,
            notes: optional_string(obj, "notes")?,
        }),
        "ask" => {
            let questions = present(obj, "questions")?
                .as_array()?
                .iter()
                .map(question)
                .collect::<Option<Vec<_>>>()?;
            (!questions.is_empty()).then_some(Signal::Ask { questions })
        }
        "request_push" => Some(Signal::RequestPush {
            reason: string(obj, "reason")?,
        }),
        _ => Some(Signal::Park {
            question: non_empty(obj, "question")?,
            default: string(obj, "default")?,
            why: string(obj, "why")?,
        }),
    }
}

fn question(v: &Value) -> Option<Question> {
    let obj = v.as_object()?;
    if !only_fields(obj, &["header", "question", "multi_select", "options"]) {
        return None;
    }
    let options = present(obj, "options")?
        .as_array()?
        .iter()
        .map(|o| {
            let o = o.as_object()?;
            only_fields(o, &["label", "description"]).then_some(())?;
            Some(QOption {
                label: string(o, "label")?,
                description: string(o, "description")?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Question {
        header: string(obj, "header")?,
        question: non_empty(obj, "question")?,
        multi_select: present(obj, "multi_select")?.as_bool()?,
        options,
    })
}

/// Signal lines are exact: any non-null key outside the kind's own fields rejects the line.
fn only_fields(obj: &Map<String, Value>, fields: &[&str]) -> bool {
    obj.iter()
        .all(|(k, v)| k == "pelhaim" || fields.contains(&k.as_str()) || v.is_null())
}

/// S11: a JSON `null` counts as absent.
fn present<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    obj.get(key).filter(|v| !v.is_null())
}

fn string(obj: &Map<String, Value>, key: &str) -> Option<String> {
    present(obj, key)?.as_str().map(str::to_owned)
}

fn non_empty(obj: &Map<String, Value>, key: &str) -> Option<String> {
    string(obj, key).filter(|s| !s.trim().is_empty())
}

/// `None` when the field has the wrong type; `Some(None)` when it is absent or null.
fn optional_string(obj: &Map<String, Value>, key: &str) -> Option<Option<String>> {
    match present(obj, key) {
        None => Some(None),
        Some(v) => v.as_str().map(|s| Some(s.to_owned())),
    }
}
