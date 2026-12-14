//! Comment writes shown before GitHub confirms them.
//!
//! Each one is an `Op` kept in `Ctx` and laid over the PR or issue as last
//! fetched, so the screen changes at once. A sent op stays until a load asked
//! for after it answers (that load has it for real); a failed comment stays,
//! marked, to be retried or dropped; a failed delete or resolve just goes,
//! which puts the old state back.

use super::Key;
use crate::gh::model::*;
use crate::gh::mutation::Mutation;

pub struct Op {
    pub id: u64,
    pub key: Key,
    pub pr_id: String,
    pub mutation: Mutation,
    pub state: State,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Sending,
    Failed,
    /// Done when the sequence number (`Ctx::next_seq`) was this.
    Sent(u64),
}

/// Prefix of the ids made up for comments and threads not on GitHub yet.
const LOCAL: &str = "local:";

/// The op behind a made-up comment or thread id.
pub fn local_id(id: &str) -> Option<u64> {
    id.strip_prefix(LOCAL)?.parse().ok()
}

/// Writes shown before they are confirmed.
pub fn shown(m: &Mutation) -> bool {
    matches!(
        m,
        Mutation::AddThread { .. }
            | Mutation::Reply { .. }
            | Mutation::Comment { .. }
            | Mutation::SetResolved { .. }
            | Mutation::DeleteComment { .. }
    )
}

/// Failed writes kept on screen to be retried: their text would be lost otherwise.
pub fn kept(m: &Mutation) -> bool {
    matches!(
        m,
        Mutation::AddThread { .. } | Mutation::Reply { .. } | Mutation::Comment { .. }
    )
}

/// The error line for a failed write, with how to try again.
pub fn failure(m: &Mutation, e: &anyhow::Error) -> String {
    match m {
        Mutation::AddThread { .. } | Mutation::Reply { .. } => {
            format!("comment not sent: {e} (on it: r to retry, D to drop)")
        }
        Mutation::Comment { .. } => format!("comment not sent: {e} (C to retry)"),
        Mutation::SetResolved { resolved: true, .. } => format!("resolving failed: {e}"),
        Mutation::SetResolved { .. } => format!("unresolving failed: {e}"),
        Mutation::DeleteComment { .. } => format!("deleting failed: {e}"),
        _ => format!("GitHub sync failed: {e}"),
    }
}

impl Op {
    fn sync(&self) -> Sync {
        match self.state {
            State::Sending => Sync::Sending,
            State::Failed => Sync::Failed,
            State::Sent(_) => Sync::Synced,
        }
    }

    fn author(viewer: &str) -> Option<Actor> {
        let login = if viewer.is_empty() { "you" } else { viewer };
        Some(Actor { login: login.into() })
    }

    fn thread_comment(&self, viewer: &str, body: &str) -> ThreadComment {
        ThreadComment {
            id: format!("{LOCAL}{}", self.id),
            author: Self::author(viewer),
            body: body.to_string(),
            created_at: self.created_at.clone(),
            // Both go to the viewer's pending review.
            state: "PENDING".into(),
            viewer_can_delete: true,
            sync: self.sync(),
        }
    }

    fn comment(&self, viewer: &str, body: &str) -> Comment {
        Comment {
            author: Self::author(viewer),
            body: body.to_string(),
            created_at: self.created_at.clone(),
            sync: self.sync(),
        }
    }
}

/// `d` as it will be once `ops` (in the order sent) are done.
pub fn apply_pr<'a>(d: &mut PrDetail, ops: impl Iterator<Item = &'a Op>, viewer: &str) {
    let threads = &mut d.review_threads.nodes;
    for op in ops {
        match &op.mutation {
            Mutation::AddThread {
                path, line, side, body, ..
            } => threads.push(Thread {
                id: format!("{LOCAL}{}", op.id),
                is_resolved: false,
                is_outdated: false,
                path: path.clone(),
                line: Some(*line),
                original_line: Some(*line),
                diff_side: side.to_string(),
                comments: Nodes {
                    nodes: vec![op.thread_comment(viewer, body)],
                },
            }),
            Mutation::Reply { thread_id, body } => {
                if let Some(t) = threads.iter_mut().find(|t| t.id == *thread_id) {
                    t.comments.nodes.push(op.thread_comment(viewer, body));
                }
            }
            Mutation::SetResolved { thread_id, resolved } => {
                if let Some(t) = threads.iter_mut().find(|t| t.id == *thread_id) {
                    t.is_resolved = *resolved;
                }
            }
            Mutation::DeleteComment { comment_id } => {
                for t in threads.iter_mut() {
                    t.comments.nodes.retain(|c| c.id != *comment_id);
                }
                // GitHub drops a thread with its last comment.
                threads.retain(|t| !t.comments.nodes.is_empty());
            }
            Mutation::Comment { body } => d.comments.nodes.push(op.comment(viewer, body)),
            _ => {}
        }
    }
}

pub fn apply_issue<'a>(d: &mut IssueDetail, ops: impl Iterator<Item = &'a Op>, viewer: &str) {
    for op in ops {
        if let Mutation::Comment { body } = &op.mutation {
            d.comments.nodes.push(op.comment(viewer, body));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(id: u64, state: State, mutation: Mutation) -> Op {
        Op {
            id,
            key: (0, 1),
            pr_id: "PR".into(),
            mutation,
            state,
            created_at: "2026-12-14T10:00:00Z".into(),
        }
    }

    fn pr() -> PrDetail {
        serde_json::from_str(
            r#"{
            "id": "PR", "number": 1, "title": "t", "body": "", "state": "OPEN", "isDraft": false,
            "createdAt": "2026-12-14T09:00:00Z", "baseRefName": "main", "headRefName": "h", "headRefOid": "0",
            "additions": 0, "deletions": 0, "changedFiles": 0, "mergeable": "MERGEABLE", "reviewDecision": null,
            "author": null, "assignees": { "nodes": [] }, "labels": { "nodes": [] },
            "reviewRequests": { "nodes": [] }, "commits": { "nodes": [] }, "comments": { "nodes": [] },
            "reviews": { "nodes": [] },
            "reviewThreads": { "nodes": [{
                "id": "T1", "isResolved": false, "isOutdated": false, "path": "a.rs", "line": 3,
                "originalLine": 3, "diffSide": "RIGHT",
                "comments": { "nodes": [{ "id": "C1", "author": null, "body": "hi",
                    "createdAt": "2026-12-14T09:00:00Z", "state": "SUBMITTED", "viewerCanDelete": true }] }
            }] },
            "repository": { "mergeCommitAllowed": true, "squashMergeAllowed": true, "rebaseMergeAllowed": true }
        }"#,
        )
        .unwrap()
    }

    #[test]
    fn comments_show_with_their_state() {
        let mut d = pr();
        let ops = [
            op(
                5,
                State::Sending,
                Mutation::AddThread {
                    path: "b.rs".into(),
                    line: 7,
                    side: "RIGHT",
                    start_line: None,
                    body: "new".into(),
                },
            ),
            op(
                6,
                State::Failed,
                Mutation::Reply {
                    thread_id: "T1".into(),
                    body: "re".into(),
                },
            ),
            op(7, State::Sent(8), Mutation::Comment { body: "top".into() }),
        ];
        apply_pr(&mut d, ops.iter(), "me");
        let threads = &d.review_threads.nodes;
        assert_eq!((threads.len(), threads[1].id.as_str()), (2, "local:5"));
        assert_eq!(local_id(&threads[1].comments.nodes[0].id), Some(5));
        assert_eq!(threads[1].comments.nodes[0].sync, Sync::Sending);
        assert_eq!(threads[0].comments.nodes[1].sync, Sync::Failed);
        assert_eq!(d.comments.nodes[0].sync, Sync::Synced);
        assert_eq!(d.comments.nodes[0].author.as_ref().unwrap().login, "me");
    }

    #[test]
    fn resolve_and_delete() {
        let mut d = pr();
        let resolve = op(
            1,
            State::Sending,
            Mutation::SetResolved {
                thread_id: "T1".into(),
                resolved: true,
            },
        );
        apply_pr(&mut d, [&resolve].into_iter(), "me");
        assert!(d.review_threads.nodes[0].is_resolved);
        let delete = op(
            2,
            State::Sending,
            Mutation::DeleteComment {
                comment_id: "C1".into(),
            },
        );
        apply_pr(&mut d, [&delete].into_iter(), "me");
        assert!(d.review_threads.nodes.is_empty());
    }
}
