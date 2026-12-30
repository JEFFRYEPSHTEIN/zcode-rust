use serde_json::json;
use zcode_llm::{ToolCall, ToolDefinition};

pub(super) const SCOPE: &str = "Work only on the current request or approved phase. Treat earlier tasks as context, not unfinished work. \
Identify the requested outcomes before acting. After each result, ask what specific requirement is still unmet. \
Use the smallest relevant check that provides enough evidence. Do not repeat successful checks unless something changed or the user asked for repeated checks. \
Once all requested outcomes are supported by evidence, stop immediately and give a concise final answer in the user's language. \
Do not add optional improvements, unrelated cleanup, extra tests or unsolicited follow-up work. \
If blocked after reasonable attempts, report what remains and the exact blocker. Never claim unverified success.";

pub(super) const NAME: &str = "finish_task";

pub(super) fn definition() -> ToolDefinition {
    ToolDefinition {
        name: NAME.into(),
        description: "End this request or current approved phase now. Call alone, only after all requested actions and necessary checks have succeeded. No further commands will run. A normal final reply without tools also ends the turn.".into(),
        parameters: json!({"type":"object","properties":{"summary":{"type":"string","description":"Brief final answer in the user's language with the result and relevant verification. No secrets."}},"required":["summary"],"additionalProperties":false}),
    }
}

// A completion cannot attest to results from parallel calls that have not run yet.
pub(super) fn take_summary(calls: &mut Vec<ToolCall>) -> Result<Option<String>, ()> {
    let Some(i) = calls.iter().position(|call| call.name == NAME) else {
        return Ok(None);
    };
    if i > 0 {
        calls.truncate(i);
        return Ok(None);
    }
    #[derive(serde::Deserialize)]
    struct Finish {
        summary: String,
    }
    let finish: Finish = serde_json::from_str(&calls[0].arguments).map_err(|_| ())?;
    let summary = finish.summary.trim();
    if summary.is_empty() {
        return Err(());
    }
    calls.clear();
    Ok(Some(summary.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn call(name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: name.into(),
            name: name.into(),
            arguments: args.into(),
        }
    }
    #[test]
    fn only_a_structured_signal_can_finish() {
        let read = call("read_file", r#"{"path":"finish_task done"}"#);
        let mut calls = vec![read.clone()];
        assert_eq!(take_summary(&mut calls), Ok(None));
        assert_eq!(calls.len(), 1);
        for bad in ["{", "{}", r#"{"summary":" "}"#] {
            assert!(take_summary(&mut vec![call(NAME, bad), read.clone()]).is_err());
        }
    }
    #[test]
    fn prior_actions_require_observed_results() {
        let mut calls = vec![
            call("read_file", "{}"),
            call(NAME, r#"{"summary":"ok"}"#),
            call("write_file", "{}"),
        ];
        assert_eq!(take_summary(&mut calls), Ok(None));
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
    }
}
