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
            let after = input["after"].as_u64().unwrap_or_else(|| b.posts.len().saturating_sub(8) as u64);
            let posts = b.posts.iter().skip(after as usize).take(8).map(Post::line).collect::<Vec<_>>();
            return Ok(format!("{} · {} posts\n{}\n{}", b.title, b.posts.len(), b.roster(), posts.join("\n")));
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
                if b.review_due || b.pending(1) || b.members[2..].iter().enumerate().any(|(j, m)| m.working || b.pending(j + 2)) {
                    return Err("Work changed during review. End this round so it can be reviewed again.".into());
                }
                let passed = input["passed"].as_bool().ok_or("Specify whether the work passed.")?;
                let evidence = input["evidence"].as_str().filter(|s| !s.trim().is_empty()).ok_or("Include checks and evidence.")?;
                let mut to = if passed || b.reviews >= MAX_REVIEWS { vec![] } else { strings(&input["to"]) };
                if to.is_empty() {
                    to.push(LEAD.into());
                }
                let label = if passed { "Verified" } else { "Changes requested" };
                b.post(REVIEW, &to, &format!("{label}: {evidence}"))?;
                b.verdict_sent = true;
                b.passed = passed;
                b.stalls = 0;
                Ok("Verdict published.".into())
            }
            "swarm_finish" => {
                let complete = input["complete"].as_bool().ok_or("Specify complete.")?;
                if b.members.iter().enumerate().skip(1).any(|(i, m)| m.working || b.pending(i)) {
                    return Err("Wait for outstanding work and verification.".into());
                }
                if complete && (!b.passed || b.review_due || b.pending(0)) {
                    return Err("A current passing swarm_verify verdict is required.".into());
                }
                b.close(
                    if complete { Phase::Verified } else { Phase::Incomplete },
                    if complete { "Verification passed." } else { "Swarm closed with unresolved work." },
                );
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
            "swarm_read" => ("Read roster and latest eight posts, or eight after a post number.", json!({"after":{"type":"integer"}}), vec![]),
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
}
