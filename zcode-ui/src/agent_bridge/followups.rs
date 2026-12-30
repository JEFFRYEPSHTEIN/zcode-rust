use super::*;
use zcode_core::{
    Failure, Workspace,
    state::{Followup, FollowupQueue},
};

pub(super) fn view(w: &Workspace, tid: u64) -> Value {
    let queue = w.followups.get(&tid);
    let hold = queue.and_then(|q| q.hold.as_deref());
    let items: Vec<_> = queue
        .into_iter()
        .flat_map(|q| q.items.iter())
        .enumerate()
        .map(|(index, item)| {
            let mut wire = item.wire.clone();
            wire["order"]["queuePosition"] = json!(index);
            if let Some(lock) = &item.editor {
                wire["editLock"] = lock.clone();
            }
            wire
        })
        .collect();
    let mut value = json!({"autoDrain":hold.is_none(),"items":items});
    if let Some(reason) = hold {
        value["pauseReason"] = json!(reason);
    }
    value
}

fn locate(q: &FollowupQueue, id: &Value) -> Result<usize, Failure> {
    q.items
        .iter()
        .position(|i| i.wire["queueItemId"] == *id)
        .ok_or(Failure::Missing)
}

fn update(q: &mut FollowupQueue, op: &str, data: &Value, client: &str) -> Result<(), Failure> {
    if op == "setAutoDrain" {
        q.hold = if data["autoDrain"] == true {
            None
        } else {
            Some("manual".into())
        };
        return Ok(());
    }
    let index = locate(q, &data["queueItemId"])?;
    let target = &mut q.items[index];
    let owner = target
        .editor
        .as_ref()
        .is_some_and(|l| l["editorId"] == data["editorId"] && l["clientId"] == client);
    if target.editor.is_some() && op != "releaseQueueItemEdit" && !(owner && op == "editQueueItem")
    {
        return Err(Failure::Invalid);
    }
    match op {
        "deleteQueueItem" => {
            q.items.remove(index);
        }
        "reorderQueueItem" => {
            let next = q.items.remove(index);
            let dest = if data["beforeQueueItemId"].is_null() {
                q.items.len()
            } else {
                locate(q, &data["beforeQueueItemId"])?
            };
            q.items.insert(dest, next);
        }
        "lockQueueItemEdit" => {
            let id = data["editorId"]
                .as_str()
                .filter(|v| !v.is_empty())
                .ok_or(Failure::Invalid)?;
            target.editor = Some(json!({"editorId":id,"clientId":client}));
        }
        "releaseQueueItemEdit" => target.editor = None,
        "editQueueItem" => {
            if data.get("editorId").is_some() && !owner {
                return Err(Failure::Invalid);
            }
            let text = data["newText"].as_str().ok_or(Failure::Invalid)?.trim();
            target.input.text = text.into();
            target.wire["text"] = json!(text);
            target.editor = None;
            for k in [
                "attachments",
                "conversationQuotes",
                "mode",
                "modelSelection",
                "planEnabled",
            ] {
                if let Some(v) = data.get(k) {
                    target.wire[k] = v.clone();
                }
            }
            let fallback = (
                target.input.provider.clone(),
                target.input.model.clone(),
                "medium".to_owned(),
            );
            if let Some(sel) = data.get("modelSelection") {
                let (provider, model, _, effort) = extract_selection(Some(sel), &fallback);
                target.input.provider = provider;
                target.input.model = model;
                target.input.effort = effort;
            }
            target.input.mode = extract_mode(&target.wire).2;
            target.validate()?;
        }
        _ => return Err(Failure::Invalid),
    }
    Ok(())
}

impl AgentBridge {
    pub(super) fn handle_followup(
        &self,
        sid: &str,
        cmd: &str,
        client: &str,
        op: &str,
        data: &Value,
        ws: &str,
        defaults: &(String, String, String),
    ) -> Result<Option<(Value, Vec<OutboundAgentEvent>)>, String> {
        let mut bridge = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (Some(sid.to_string()), cmd.to_string());
        if let Some(ack) = bridge.command_acks.get(&key) {
            return Ok(Some((ack.clone(), vec![])));
        }
        self.ensure_session_loaded_locked(&mut bridge, sid, ws, defaults);
        let proj = bridge.sessions.get_mut(sid).ok_or("session missing")?;
        let send = matches!(op, "sendText" | "sendGoalCommand");
        let Some(tid) = proj.task_id else {
            return Ok(None);
        };
        let mut store = self.store.lock().map_err(|_| "store lock")?;
        let snap = store.snapshot();
        let existing = snap.followups.get(&tid);
        let input_id = format!("in-{cmd}");
        if send
            && (existing.is_some_and(|q| q.items.iter().any(|i| i.wire["sourceCommandId"] == cmd))
                || snap
                    .runs
                    .iter()
                    .any(|r| r.task_id == tid && r.progress.source_command.as_deref() == Some(cmd)))
        {
            return Ok(Some((
                json!({"commandId":cmd,"status":"accepted","revisionAtDecision":proj.revision,"result":{"type":"inputAccepted","delivery":"queue","inputId":input_id}}),
                vec![],
            )));
        }
        if send
            && existing.is_none()
            && snap.active_run_for_task(tid).is_none()
            && proj.phase != "running"
        {
            return Ok(None);
        }
        let from = proj.seq;
        let result=store.update_with(|w|{
            if send{
                let task=w.task(tid).filter(|t|!t.archived).ok_or(Failure::Missing)?;
                let text=data["text"].as_str().ok_or(Failure::Invalid)?.trim();
                let fallback=(proj.provider_id.clone(),proj.model_id.clone(),proj.thought.clone());
                let (provider,model,_,effort)=extract_selection(data.get("modelSelection"),&fallback);
                let input=Submission{id:tid,project:task.project.clone(),provider,model,effort,mode:extract_mode(data).2,text:text.to_owned(),file:String::new(),references:String::new()};
                let mut wire=json!({"queueItemId":input_id,"sourceCommandId":cmd,"clientId":client,"kind":op,"text":text,"attachments":[],"delivery":{"requested":"queue","admitted":"queue"},"dispatch":{"state":"queued"},"order":{"admissionSeq":from+1},"steer":{"state":"notRequested"},"admittedAt":now_ms()});
                for k in ["attachments","conversationQuotes","mode","modelSelection","planEnabled"]{
                    if let Some(v)=data.get(k).filter(|v|!v.is_null()){wire[k]=v.clone();}
                }
                let item=Followup{wire,input,editor:None};
                item.validate()?;
                let hold=if w.active_run_for_task(tid).is_none(){
                    match w.latest_run_for_task(tid).map(|r|r.status) {
                        Some(RunStatus::Cancelled)=>Some("stopped".to_string()),
                        Some(RunStatus::Failed)=>Some("error".to_string()),
                        _=>None,
                    }
                }else{None};
                w.followups.entry(tid).or_insert_with(||FollowupQueue{hold,..Default::default()}).items.push(item);
            }else{
                let q=w.followups.get_mut(&tid).ok_or(Failure::Missing)?;
                update(q,op,data,client)?;
                if q.items.is_empty(){w.followups.remove(&tid);}
            }
            Ok(view(w,tid))
        });
        drop(store);
        let Ok(queue) = result else {
            return Ok(Some((
                json!({"commandId":cmd,"status":"rejected","reasonCode":"guard.queueItemUnavailable","message":"Не удалось обновить очередь. Проверьте сообщение.","revisionAtDecision":proj.revision}),
                vec![],
            )));
        };
        proj.queue = queue;
        proj.seq += 1;
        proj.revision += 1;
        let mut ack =
            json!({"commandId":cmd,"status":"accepted","revisionAtDecision":proj.revision});
        if send {
            ack["result"] = json!({"type":"inputAccepted","delivery":"queue","inputId":input_id});
        }
        let delta =
            json!({"op":"state.updated","patch":{"queue":proj.queue,"revision":proj.revision}});
        let frames =
            self.collect_conv_delta_frames_locked(&mut bridge, sid, from, from + 1, vec![delta]);
        if bridge.command_acks.len() > 512 {
            bridge.command_acks.clear();
        }
        bridge.command_acks.insert(key, ack.clone());
        drop(bridge);
        if let Some(rt) = &self.runtime {
            rt.wake_worker();
        }
        Ok(Some((ack, frames)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deferred_prompts_do_not_overwrite_active_turn() {
        let (_dir, bridge) = super::super::tests::test_bridge();
        let send =
            |id: &str, op: &str, data: Value| {
                let (ack,_)=bridge.dispatch("sendConversationCommandV4",&json!([{"envelope":{
                "sessionId":"1","commandId":id,"clientId":"desk","type":op,"payload":data
            }}])).unwrap();
                assert_eq!(ack["status"], "accepted", "{ack}");
                ack
            };
        send(
            "first",
            "createSession",
            json!({"firstInput":{"text":"original"}}),
        );
        let next = || {
            bridge
                .store
                .lock()
                .unwrap()
                .update_with(|w| w.start_next_run())
                .unwrap()
        };
        let first = next().unwrap();
        let second = send("two", "sendText", json!({"text":"second"}));
        assert_eq!(second["result"]["delivery"], "queue");
        send("two", "sendText", json!({"text":"second"}));
        send("three", "sendText", json!({"text":"third"}));
        send("four", "sendText", json!({"text":"remove"}));
        send("del", "deleteQueueItem", json!({"queueItemId":"in-four"}));
        let snap = bridge.store.lock().unwrap().snapshot();
        assert_eq!(snap.task(1).unwrap().messages.len(), 1);
        assert!(next().is_none());
        let reload: Workspace =
            serde_json::from_slice(&serde_json::to_vec(&*snap).unwrap()).unwrap();
        assert_eq!(view(&reload, 1)["items"].as_array().unwrap().len(), 2);
        send(
            "lock",
            "lockQueueItemEdit",
            json!({"editorId":"e","queueItemId":"in-two"}),
        );
        bridge
            .store
            .lock()
            .unwrap()
            .update_with(|w| w.finish_run(first.id, true, None))
            .unwrap();
        assert!(next().is_none());
        send(
            "edit",
            "editQueueItem",
            json!({"editorId":"e","queueItemId":"in-two","newText":"edited second"}),
        );
        let second = next().unwrap();
        assert_eq!(
            bridge
                .store
                .lock()
                .unwrap()
                .snapshot()
                .task(1)
                .unwrap()
                .messages[second.message_index]
                .text,
            "edited second"
        );
        bridge
            .store
            .lock()
            .unwrap()
            .update_with(|w| w.cancel_run(second.id))
            .unwrap();
        assert!(next().is_none());
        send("resume", "setAutoDrain", json!({"autoDrain":true}));
        assert_eq!(
            next().unwrap().progress.source_command.as_deref(),
            Some("three")
        );
        assert!(next().is_none());
    }
}
