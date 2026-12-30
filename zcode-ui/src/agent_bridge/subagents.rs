use serde_json::{Value, json};
use zcode_runtime::subagent_runner::{SubagentEvent, SubagentResult, SubagentStatus};

use super::{
    AgentBridge, BridgeInner, OutboundAgentEvent, SessionProjection, alloc_row_id,
    ensure_active_turn, now_ms, truncate_str, upsert_row_in_vec,
};

fn status_label(status: SubagentStatus) -> &'static str {
    match status {
        SubagentStatus::Completed => "success",
        SubagentStatus::Cancelled => "cancelled",
        SubagentStatus::Failed | SubagentStatus::TimedOut => "failed",
        SubagentStatus::Pending | SubagentStatus::Running => "running",
    }
}

fn make_subagent_row(
    row_id: u64,
    turn_id: &str,
    subagent_id: &str,
    subagent_type: &str,
    status: &str,
    summary_text: &str,
    started_at: u64,
    ended_at: Option<u64>,
    seq: u64,
) -> Value {
    let mut obj = json!({
        "rowId": row_id,
        "turnId": turn_id,
        "entityId": format!("ent-subagent-{subagent_id}-{row_id}"),
        "productTurnId": turn_id,
        "createdAt": started_at,
        "createdAtSeq": seq,
        "kind": "subagent",
        "subagentType": subagent_type,
        "status": status,
        "summaryText": summary_text,
        "startedAt": started_at
    });
    if let Some(ended) = ended_at {
        obj["endedAt"] = json!(ended);
    }
    obj
}

fn format_finished_summary(result: &SubagentResult) -> String {
    let role = if result.role.trim().is_empty() {
        result.profile_name.as_str()
    } else {
        result.role.as_str()
    };
    let total_tokens = result.input_tokens.saturating_add(result.output_tokens);
    let mut header = format!(
        "{role} · {} steps · {}ms",
        result.steps_used, result.duration_ms
    );
    if total_tokens > 0 {
        header.push_str(&format!(" · {total_tokens} tok"));
    }
    if let Some(err) = result.error.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let short_err = truncate_str(err, 180);
        return format!("{header} — {short_err}");
    }
    let output = result.output.trim();
    if output.is_empty() {
        header
    } else {
        let first_line = output.lines().next().unwrap_or(output).trim();
        let snippet = truncate_str(first_line, 200);
        format!("{header} — {snippet}")
    }
}

pub(super) fn apply_event(
    bridge: &AgentBridge,
    guard: &mut BridgeInner,
    event: SubagentEvent,
    ws_default: &str,
    default_tuple: &(String, String, String),
    outbound: &mut Vec<OutboundAgentEvent>,
) {
    match event {
        SubagentEvent::Started {
            id,
            role,
            profile_name,
            parent_run_id,
            task_id,
        } => {
            if task_id == 0 {
                return;
            }
            let sid = bridge.session_id_for_task_locked(guard, task_id, ws_default, default_tuple);
            let Some(proj) = guard.sessions.get_mut(&sid) else {
                return;
            };
            let now = now_ms();
            proj.last_activity_at = now;
            let from_seq = proj.seq;
            let mut deltas = ensure_active_turn(proj, parent_run_id, now);
            let next_seq = proj.seq + 1;
            let row_id = alloc_row_id(proj);
            let label = if role.trim().is_empty() {
                profile_name.clone()
            } else {
                role
            };
            let summary = format!("{label} — running...");
            if let Some(turn) = proj.active_turn.as_mut() {
                turn.subagent_rows.insert(id.clone(), (row_id, now));
                let row = make_subagent_row(
                    row_id,
                    &turn.turn_id,
                    &id,
                    &profile_name,
                    "running",
                    &summary,
                    now,
                    None,
                    next_seq,
                );
                proj.rows.push(row.clone());
                deltas.push(json!({ "op": "row.appended", "row": row }));
            }
            proj.seq = next_seq;
            let to_seq = proj.seq;
            outbound.extend(
                bridge.collect_conv_delta_frames_locked(guard, &sid, from_seq, to_seq, deltas),
            );
        }
        SubagentEvent::Finished {
            parent_run_id,
            task_id,
            result,
        } => {
            if task_id == 0 {
                return;
            }
            let sid = bridge.session_id_for_task_locked(guard, task_id, ws_default, default_tuple);
            let Some(proj) = guard.sessions.get_mut(&sid) else {
                return;
            };
            let now = now_ms();
            proj.last_activity_at = now;
            let from_seq = proj.seq;
            let mut deltas = ensure_active_turn(proj, parent_run_id, now);
            let next_seq = proj.seq + 1;

            let existing = proj
                .active_turn
                .as_ref()
                .and_then(|t| t.subagent_rows.get(&result.id).copied());
            let (row_id, started_at, is_new) = match existing {
                Some((rid, ts)) => (rid, ts, false),
                None => (alloc_row_id(proj), now.saturating_sub(result.duration_ms), true),
            };
            let status = status_label(result.status);
            let summary = format_finished_summary(&result);
            if let Some(turn) = proj.active_turn.as_mut() {
                let row = make_subagent_row(
                    row_id,
                    &turn.turn_id,
                    &result.id,
                    &result.profile_name,
                    status,
                    &summary,
                    started_at,
                    Some(now),
                    next_seq,
                );
                if is_new {
                    proj.rows.push(row.clone());
                    deltas.push(json!({ "op": "row.appended", "row": row }));
                } else {
                    upsert_row_in_vec(&mut proj.rows, row_id, row.clone());
                    deltas.push(json!({ "op": "row.upserted", "row": row }));
                }
            }
            proj.seq = next_seq;
            let to_seq = proj.seq;
            outbound.extend(
                bridge.collect_conv_delta_frames_locked(guard, &sid, from_seq, to_seq, deltas),
            );
        }
    }
}

pub(super) fn list_session_subagents_response(proj: Option<&SessionProjection>) -> Value {
    let revision = proj.map(|p| p.revision).unwrap_or(0);
    json!({
        "revision": revision,
        "childSessionIds": [],
        "running": [],
        "ended": {
            "total": 0,
            "items": []
        }
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use zcode_runtime::StreamEvent;
    use zcode_runtime::subagent_runner::{SubagentEvent, SubagentResult, SubagentStatus};

    #[test]
    fn subagent_started_and_finished_emit_valid_v4_subagent_rows() {
        let (_dir, bridge) = super::super::tests::test_bridge();
        let mut rx = bridge.subscribe_outbound();

        let (ack, _) = bridge
            .dispatch(
                "sendConversationCommandV4",
                &json!([{
                    "envelope": {
                        "commandId": "cmd-sub-1",
                        "clientId": "web-1",
                        "sessionId": null,
                        "type": "createSession",
                        "payload": {
                            "firstInput": {
                                "text": "Inspect codebase with subagent",
                                "modelSelection": {
                                    "providerId": "new-provider",
                                    "modelId": "deepseek-v4.1-flash-1214",
                                    "options": { "reasoningLevel": "high" }
                                }
                            }
                        }
                    }
                }]),
            )
            .expect("createSession");
        let sid = ack["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();
        let task_id: u64 = sid.parse().expect("numeric task id");

        let _ = bridge
            .dispatch("subscribeConversationV4", &json!([{ "sessionId": sid }]))
            .expect("subscribe");

        bridge.on_runtime_event(StreamEvent::Subagent {
            run_id: 7,
            task_id,
            event: SubagentEvent::Started {
                id: "sub-a".into(),
                role: "Codebase Explorer".into(),
                profile_name: "Explore".into(),
                parent_run_id: 7,
                task_id,
            },
        });
        bridge.on_runtime_event(StreamEvent::Subagent {
            run_id: 7,
            task_id,
            event: SubagentEvent::Finished {
                parent_run_id: 7,
                task_id,
                result: SubagentResult {
                    id: "sub-a".into(),
                    role: "Codebase Explorer".into(),
                    profile_name: "Explore".into(),
                    status: SubagentStatus::Completed,
                    output: "Found 3 handlers in src/web.rs".into(),
                    error: None,
                    steps_used: 2,
                    duration_ms: 145,
                    input_tokens: 300,
                    output_tokens: 90,
                },
            },
        });

        let mut ops = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let Some(deltas) = ev.payload["frame"]["payload"]["deltas"].as_array() {
                for d in deltas {
                    if d["row"]["kind"] == "subagent" {
                        ops.push(d.clone());
                    }
                }
            }
        }
        assert_eq!(
            ops.len(),
            2,
            "expected started+finished subagent deltas: {ops:?}"
        );
        assert_eq!(ops[0]["op"], "row.appended");
        assert_eq!(ops[0]["row"]["status"], "running");
        assert_eq!(ops[0]["row"]["subagentType"], "Explore");
        assert_eq!(ops[1]["op"], "row.upserted");
        assert_eq!(ops[1]["row"]["status"], "success");
        assert!(ops[1]["row"]["endedAt"].is_u64());
        let summary = ops[1]["row"]["summaryText"].as_str().unwrap_or("");
        assert!(summary.contains("2 steps"));
        assert!(summary.contains("390 tok"));
        assert!(summary.contains("Found 3 handlers"));

        let (listed, _) = bridge
            .dispatch("listSessionSubagents", &json!([{ "sessionId": sid }]))
            .expect("listSessionSubagents");
        assert!(listed["ended"]["items"].is_array());
        assert_eq!(listed["ended"]["total"], 0);
    }
}
