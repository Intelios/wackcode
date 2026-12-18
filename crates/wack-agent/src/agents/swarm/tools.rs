//! The board supplies each tool's identity. Only the coordinator can assign or finish,
//! and only the verifier can issue a verdict. No model-supplied sender is trusted.

use super::*;
use crate::{Loading, ToolContext, ToolOutput};
use async_trait::async_trait;
use serde_json::json;

struct BoardTool {
    name: &'static str,
    who: String,
    swarm: Swarm,
}

pub(super) fn for_member(swarm: &Swarm, who: &str) -> Vec<Arc<dyn Tool>> {
    let mut names = vec!["swarm_post", "swarm_read"];
    match who {
        LEAD => names.extend(["swarm_assign", "swarm_finish"]),
        REVIEW => names.push("swarm_verify"),
        _ => {}
    }
    names.into_iter().map(|name| Arc::new(BoardTool { name, who: who.into(), swarm: swarm.clone() }) as Arc<dyn Tool>).collect()
}

#[derive(Deserialize)]
struct Assignment {
    name: String,
    brief: String,
    #[serde(default)]
    files: Vec<String>,
}

fn assign(b: &mut Board, input: &Value) -> Result<String, String> {
    let mut workers: Vec<Assignment> = serde_json::from_value(input["workers"].clone()).map_err(|_| "Provide workers with name, brief and optional files.")?;
    if workers.is_empty() || workers.len() + b.members.len().max(2) > super::super::MAX_PER_MESSAGE as usize + 1 {
        return Err("Assign at least one worker. A swarm can have up to 15 workers plus its verifier.".into());
    }
    let mut names = std::collections::HashSet::new();
    for w in &mut workers {
        w.name = w.name.trim().trim_start_matches('@').to_string();
        if !crate::commands::valid_name(&w.name)
            || matches!(w.name.as_str(), "all" | SYSTEM | REVIEW | "user")
            || !names.insert(w.name.clone())
            || b.index(&w.name).is_some()
        {
            return Err(format!("Choose a unique lowercase worker name instead of '{}'.", w.name));
        }
        if w.brief.trim().is_empty() || w.brief.len() > 12000 || w.files.len() > 50 {
            return Err("Give each worker a concise brief and at most 50 files.".into());
        }
    }
    if b.members.len() == 1 {
        b.members.push(Member { name: REVIEW.into(), brief: "Independently check the combined results and tests".into(), ..Default::default() });
        if let Some(title) = input["title"].as_str().filter(|s| !s.trim().is_empty()) {
            b.title = title.chars().take(80).collect();
        }
    }
    for w in workers {
        let text = if w.files.is_empty() { w.brief.clone() } else { format!("{}\nOwns: {}", w.brief, w.files.join(", ")) };
        b.append(LEAD, vec![w.name.clone()], text);
        b.members.push(Member { name: w.name, brief: w.brief, files: w.files, ..Default::default() });
    }
    b.stalls = 0;
    b.passed = false;
    Ok(format!("Assigned. Verification will start automatically.\n{}", b.roster()))
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect()
}

impl BoardTool {
    fn execute(&self, b: &mut Board, input: Value) -> Result<String, String> {
        if self.name == "swarm_read" {
            let limit = input["limit"].as_u64().unwrap_or(16).clamp(1, 50) as usize;
            let after = input["after"].as_u64().map(|n| n as usize).unwrap_or_else(|| b.posts.len().saturating_sub(limit));
            let start = after.min(b.posts.len());
            let posts = b.posts.iter().skip(start).take(limit).map(Post::line).collect::<Vec<_>>();
            let end = start + posts.len();
            let mut out = format!("{} · {} posts\n{}\n{}", b.title, b.posts.len(), b.roster(), posts.join("\n"));
            if end < b.posts.len() {
                out.push_str(&format!("\nShowing posts {}–{} of {}; pass after={} for more.", start + 1, end, b.posts.len(), end));
            }
            return Ok(out);
        }
        if b.phase != Phase::Live {
            return Err("This swarm has ended. Report the outcome to the user.".into());
        }
        match self.name {
            "swarm_assign" => assign(b, &input),
            "swarm_post" => {
                b.post(&self.who, &strings(&input["to"]), input["message"].as_str().unwrap_or_default())?;
                Ok(format!("Published #{}.", b.posts.len()))
            }
            "swarm_verify" => {
                if b.verdict_sent {
                    return Err("This review already has a verdict.".into());
                }
                if b.review_due || b.members[2..].iter().enumerate().any(|(j, m)| m.working || b.pending(j + 2)) {
                    return Err("Work changed during review. End this round so it can be reviewed again.".into());
                }
                let passed = input["passed"].as_bool().ok_or("Specify whether the work passed.")?;
                let evidence = input["evidence"].as_str().filter(|s| !s.trim().is_empty()).ok_or("Include checks and evidence.")?;
                let mut to = if passed || b.reviews >= MAX_REVIEWS { vec![] } else { strings(&input["to"]) };
                if to.is_empty() {
                    to.push(LEAD.into());
                }
                let label = if passed { "Verified" } else { "Changes requested" };
                let prefix = format!("{label}: ");
                let budget = MAX_POST_CHARS.saturating_sub(prefix.chars().count());
                let evidence = cap_report(evidence, budget, "[Evidence truncated.]");
                b.post(REVIEW, &to, &format!("{prefix}{evidence}"))?;
                b.verdict_sent = true;
                b.passed = passed;
                b.stalls = 0;
                if passed {
                    b.review_due = false;
                    if let Some(verifier) = b.members.get_mut(1) {
                        verifier.cursor = b.posts.len();
                    }
                }
                Ok("Verdict published.".into())
            }
            "swarm_finish" => {
                let complete = input["complete"].as_bool().ok_or("Specify complete.")?;
                let workers_busy = b.members.iter().enumerate().skip(2).any(|(i, m)| m.working || b.pending(i));
                let verifier_busy = b.members.get(1).is_some_and(|m| m.working);
                if workers_busy || verifier_busy {
                    return Err("Wait for outstanding work and verification.".into());
                }
                if complete && (!b.passed || b.review_due) {
                    return Err("A current passing swarm_verify verdict is required.".into());
                }
                b.close(
                    if complete { Phase::Verified } else { Phase::Incomplete },
                    if complete { "Verification passed." } else { "Swarm closed with unresolved work." },
                );
                let end = b.posts.len();
                for member in &mut b.members {
                    member.cursor = end;
                }
                Ok("Swarm closed. Give the user your final report or submit the plan.".into())
            }
            _ => unreachable!(),
        }
    }
}

#[async_trait]
impl Tool for BoardTool {
    fn spec(&self) -> ToolSpec {
        let string = json!({"type":"string"});
        let list = json!({"type":"array","items":string});
        let (desc, properties, required) = match self.name {
            "swarm_assign" => (
                "Assign independent public briefs in one batch. The verifier is automatic.",
                json!({"title":string,"workers":{"type":"array","items":{"type":"object","properties":{"name":string,"brief":string,"files":list},"required":["name","brief"],"additionalProperties":false}}}),
                vec!["workers"],
            ),
            "swarm_post" => {
                ("Publish to named members or all. Addressed members wake automatically.", json!({"to":list,"message":string}), vec!["to", "message"])
            }
            "swarm_read" => (
                "Read roster and recent posts, or posts after a post number.",
                json!({"after":{"type":"integer"},"limit":{"type":"integer"}}),
                vec![],
            ),
            "swarm_verify" => (
                "End review with checks and evidence. If failed, name workers in to for corrections.",
                json!({"passed":{"type":"boolean"},"evidence":string,"to":list}),
                vec!["passed", "evidence"],
            ),
            "swarm_finish" => (
                "Close before presenting the final answer. complete=true requires verification. Use false for unresolved work.",
                json!({"complete":{"type":"boolean"}}),
                vec!["complete"],
            ),
            _ => unreachable!(),
        };
        ToolSpec {
            name: self.name.into(),
            description: desc.into(),
            hint: desc.into(),
            loading: Loading::Always,
            parallel_safe: self.name == "swarm_read",
            guidelines: vec![],
            ends_run: self.name == "swarm_verify",
            together: false,
            input_schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
        }
    }

    async fn run(&self, input: Value, _: &ToolContext<'_>) -> Result<ToolOutput, String> {
        self.swarm.update(|b| self.execute(b, input)).map(ToolOutput::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board() -> Board {
        let mut b = Board::default();
        b.members.push(Member { name: LEAD.into(), ..Default::default() });
        assign(&mut b, &json!({"workers":[{"name":"one","brief":"First"},{"name":"two","brief":"Second"}]})).unwrap();
        b
    }

    #[test]
    fn public_posts_are_ordered_and_each_mention_is_consumed_once() {
        let mut b = board();
        assert_eq!(b.drain(2), "#1 @coordinator → @one: First");
        assert_eq!(b.drain(3), "#2 @coordinator → @two: Second");
        b.post("one", &["@all".into(), "two".into()], "Ready").unwrap();
        assert!(!b.pending(2));
        for index in [0, 1, 3] {
            assert!(b.pending(index));
            assert_eq!(b.drain(index).matches("Ready").count(), 1);
            assert!(b.drain(index).is_empty());
        }
        assert!(b.post("one", &["@unknown".into()], "Lost").is_err());
        assert_eq!(b.posts.len(), 3);
    }

    #[test]
    fn failed_assignment_is_atomic_and_reserved_names_cannot_impersonate_members() {
        let mut b = board();
        for name in [LEAD, REVIEW, "user", "system", "all", "one", "@one", "new"] {
            assert!(assign(&mut b, &json!({"workers":[{"name":"new","brief":"New"},{"name":name,"brief":"Test"}]})).is_err());
        }
        assert_eq!(b.members.len(), 4);
        assert_eq!(b.posts.len(), 2);
    }

    #[test]
    fn a_late_worker_message_invalidates_an_earlier_verdict() {
        let mut b = board();
        b.drain(2);
        b.drain(3);
        let swarm = Swarm::new(b);
        let tool = |name, who: &str| BoardTool { name, who: who.into(), swarm: swarm.clone() };
        let mut b = swarm.board.lock().unwrap();
        tool("swarm_verify", REVIEW).execute(&mut b, json!({"passed":true,"evidence":"Tests passed"})).unwrap();
        b.drain(0);
        b.post("user", &["one".into()], "One more check").unwrap();
        assert!(!b.passed);
        assert!(b.drain(2).contains("@user"));
        assert!(tool("swarm_finish", LEAD).execute(&mut b, json!({"complete":true})).is_err());
    }

    #[test]
    fn parallel_public_posts_are_lossless() {
        let swarm = Swarm::new(board());
        std::thread::scope(|scope| {
            for n in 0..12 {
                let swarm = swarm.clone();
                scope.spawn(move || swarm.update(|b| b.post("two", &["one".into()], &format!("Report {n}"))).unwrap());
            }
        });
        let mut b = swarm.snapshot();
        assert_eq!(b.drain(2).matches("Report").count(), 12);
        assert!(b.posts.iter().enumerate().all(|(i, post)| post.number == i + 1));
    }

    #[test]
    fn long_posts_are_accepted_up_to_the_subagent_report_limit() {
        let mut b = board();
        let long = "x".repeat(12_000);
        b.post("one", &["two".into()], &long).unwrap();
        assert_eq!(b.posts.last().unwrap().text, long);
        let at_limit = "y".repeat(MAX_POST_CHARS);
        b.post("one", &["two".into()], &at_limit).unwrap();
        assert_eq!(b.posts.last().unwrap().text.chars().count(), MAX_POST_CHARS);
        let over = "z".repeat(MAX_POST_CHARS + 1);
        assert!(b.post("one", &["two".into()], &over).is_err());
    }

    #[test]
    fn cap_report_marks_only_reports_past_the_limit() {
        let long = "a".repeat(12_000);
        assert_eq!(cap_report(&long, MAX_POST_CHARS, "[cut]"), long);
        let over = "b".repeat(MAX_POST_CHARS + 500);
        let capped = cap_report(&over, MAX_POST_CHARS, "[cut]");
        assert_eq!(capped.chars().count(), MAX_POST_CHARS);
        assert!(capped.ends_with("\n\n[cut]"));
    }

    #[test]
    fn swarm_read_pages_with_a_limit_and_a_footer() {
        let mut b = board();
        for i in 0..20 {
            b.post("one", &["two".into()], &format!("board-post-{i}")).unwrap();
        }
        let swarm = Swarm::new(b);
        let tool = BoardTool { name: "swarm_read", who: "coordinator".into(), swarm: swarm.clone() };
        let mut b = swarm.board.lock().unwrap();
        let latest = tool.execute(&mut b, json!({})).unwrap();
        assert!(latest.contains("board-post-19"));
        assert!(!latest.contains("board-post-3\n"));
        let page = tool.execute(&mut b, json!({"after": 2, "limit": 5})).unwrap();
        assert!(page.contains("board-post-0"));
        assert!(page.contains("board-post-4"));
        assert!(!page.contains("board-post-5"));
        assert!(page.contains("Showing posts 3–7 of 22; pass after=7 for more."), "{page}");
        let one = tool.execute(&mut b, json!({"after": 20, "limit": 0})).unwrap();
        assert!(one.contains("Showing posts 21–21 of 22; pass after=21 for more."), "{one}");
    }

    #[test]
    fn passing_verdict_is_not_invalidated_by_chatter_or_blocks_finish() {
        let swarm = Swarm::new(board());
        let tool = |name, who: &str| BoardTool { name, who: who.into(), swarm: swarm.clone() };
        let mut b = swarm.board.lock().unwrap();
        b.drain(2);
        b.drain(3);
        tool("swarm_verify", REVIEW).execute(&mut b, json!({"passed": true, "evidence": "Tests pass"})).unwrap();
        assert!(b.passed && !b.review_due && !b.pending(1));
        b.post("user", &[REVIEW.into()], "Thanks @verifier").unwrap();
        b.post("one", &[LEAD.into()], "All done @coordinator").unwrap();
        assert!(b.passed && !b.review_due);
        assert!(b.pending(1) && b.pending(0));
        assert!(tool("swarm_finish", LEAD).execute(&mut b, json!({"complete": true})).is_ok());
        assert_eq!(b.phase, Phase::Verified);
    }

    #[test]
    fn addressing_all_after_passing_is_refused_and_worker_follow_up_reopens_verification() {
        let swarm = Swarm::new(board());
        let tool = |name, who: &str| BoardTool { name, who: who.into(), swarm: swarm.clone() };
        let mut b = swarm.board.lock().unwrap();
        b.drain(2);
        b.drain(3);
        tool("swarm_verify", REVIEW).execute(&mut b, json!({"passed": true, "evidence": "Tests pass"})).unwrap();
        let err = b.post(LEAD, &["all".into()], "Thanks everyone").unwrap_err();
        assert!(err.contains("Verification already passed"), "{err}");
        assert!(b.passed && !b.review_due);
        tool("swarm_post", LEAD).execute(&mut b, json!({"to": ["one"], "message": "One more fix please"})).unwrap();
        assert!(!b.passed && b.review_due);
        assert!(tool("swarm_finish", LEAD).execute(&mut b, json!({"complete": true})).is_err());
    }

    #[test]
    fn verifier_pinged_during_review_can_still_pass_and_drains_its_cursor() {
        let swarm = Swarm::new(board());
        let tool = |name, who: &str| BoardTool { name, who: who.into(), swarm: swarm.clone() };
        let mut b = swarm.board.lock().unwrap();
        b.drain(2);
        b.drain(3);
        b.members[1].cursor = b.posts.len();
        b.review_due = false;
        b.post(LEAD, &[REVIEW.into()], "Please also check the title request.").unwrap();
        assert!(b.pending(1));
        tool("swarm_verify", REVIEW).execute(&mut b, json!({"passed": true, "evidence": "Checked all callers"})).unwrap();
        assert!(b.passed && !b.review_due);
        assert!(!b.pending(1));
        assert_eq!(b.members[1].cursor, b.posts.len());
    }

    #[test]
    fn long_verifier_evidence_stays_intact_and_caps_to_the_post_limit() {
        let evidence = "e".repeat(40_000);
        let swarm = Swarm::new(board());
        let tool = |name, who: &str| BoardTool { name, who: who.into(), swarm: swarm.clone() };
        let mut b = swarm.board.lock().unwrap();
        b.drain(2);
        b.drain(3);
        tool("swarm_verify", REVIEW).execute(&mut b, json!({"passed": true, "evidence": evidence})).unwrap();
        assert_eq!(b.posts.last().unwrap().text, format!("Verified: {evidence}"));

        let too_long = "e".repeat(MAX_POST_CHARS + 1_000);
        let swarm = Swarm::new(board());
        let tool = |name, who: &str| BoardTool { name, who: who.into(), swarm: swarm.clone() };
        let mut b = swarm.board.lock().unwrap();
        b.drain(2);
        b.drain(3);
        tool("swarm_verify", REVIEW).execute(&mut b, json!({"passed": true, "evidence": too_long})).unwrap();
        let text = &b.posts.last().unwrap().text;
        assert_eq!(text.chars().count(), MAX_POST_CHARS);
        assert!(text.starts_with("Verified: "));
        assert!(text.ends_with("[Evidence truncated.]"));
    }
}
