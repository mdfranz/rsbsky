//! Moderation actions in the feed view: block / follow / keep / unfollow / undo.
//!
//! Port of `decide`, `undo`, `unfollowKey`, `applyAct` and the audit helpers from Go
//! `internal/tui/ui.go`. The remote half runs in the runtime ([`run_act`]); the local half
//! (state file, history, audit) runs in [`FeedApp::apply_act`], so the remote result and the
//! local save are modelled separately: when the remote action succeeds but saving fails the
//! result is kept as `pending`, further actions and quitting wait, and `r` retries *only*
//! the save.

use ratatui::style::Style;

use super::feed::{Effect, FeedApp, Mode, Now, ProfileSlot, TabId};
use crate::app::{create_for, delete_for, is_remote, viewer_uri};
use crate::bsky::{Client, Profile};
use crate::store::{self, AuditEvent, Entry, Snapshot};

/// What is needed to undo (or describe) one decision.
#[derive(Debug, Clone, PartialEq)]
pub struct UndoEntry {
    /// Tab the decision was made on.
    pub tab: TabId,
    /// List index (timeline or candidate queue) the decision was made on.
    pub idx: usize,
    pub profile: Profile,
    pub decision: String,
    /// The block/follow record this decision created.
    pub record: String,
    /// The decision recorded before this one.
    pub prev: Option<Entry>,
}

/// A remote action to perform.
#[derive(Debug, Clone, PartialEq)]
pub enum ActRequest {
    /// Record `entry.decision`; `lift` says the previous block/follow must be deleted first
    /// (`known` is its record, or empty to look it up).
    Decide {
        entry: UndoEntry,
        lift: bool,
        known: String,
    },
    Undo(UndoEntry),
    Unfollow(UndoEntry),
}

impl ActRequest {
    /// What kind of action this is, for telemetry: no identities.
    pub fn kind(&self) -> &'static str {
        match self {
            ActRequest::Decide { entry, .. } => match entry.decision.as_str() {
                store::BLOCKED => "block",
                store::FOLLOWED => "follow",
                store::KEPT => "keep",
                store::SKIPPED => "skip",
                _ => "decide",
            },
            ActRequest::Undo(_) => "undo",
            ActRequest::Unfollow(_) => "unfollow",
        }
    }
}

/// The outcome of a remote action, awaiting its local save.
#[derive(Debug, Clone, PartialEq)]
pub struct ActMsg {
    pub undo: UndoEntry,
    pub is_undo: bool,
    pub is_unfollow: bool,
    /// Block/follow record created by this action, if any.
    pub new_uri: String,
    /// An earlier block/follow record was deleted on the way.
    pub lifted: bool,
    pub err: Option<String>,
}

impl ActMsg {
    fn new(undo: UndoEntry) -> Self {
        ActMsg {
            undo,
            is_undo: false,
            is_unfollow: false,
            new_uri: String::new(),
            lifted: false,
            err: None,
        }
    }
}

/// Performs the remote side of `req`. Never touches local state.
pub async fn run_act(c: &Client, req: ActRequest) -> ActMsg {
    match req {
        ActRequest::Decide {
            entry,
            lift,
            mut known,
        } => {
            let mut msg = ActMsg::new(entry.clone());
            let (did, decision) = (entry.profile.did.as_str(), entry.decision.as_str());
            if lift {
                // e.g. keep/skip on a blocked account lifts the block
                let prev = entry
                    .prev
                    .as_ref()
                    .map(|p| p.decision.as_str())
                    .unwrap_or_default();
                if known.is_empty() {
                    match c.get_profile(did).await {
                        Ok(fp) => known = viewer_uri(&fp, prev).to_string(),
                        Err(e) => {
                            msg.err = Some(e.to_string());
                            return msg;
                        }
                    }
                }
                if !known.is_empty() {
                    if let Err(e) = delete_for(c, prev, &known).await {
                        msg.err = Some(e.to_string());
                        return msg;
                    }
                    msg.lifted = true;
                }
            }
            if is_remote(decision) {
                match create_for(c, decision, did).await {
                    Ok(uri) => msg.new_uri = uri,
                    Err(e) => msg.err = Some(e.to_string()),
                }
            }
            msg
        }
        ActRequest::Undo(e) => {
            let mut msg = ActMsg {
                is_undo: true,
                ..ActMsg::new(e.clone())
            };
            if is_remote(&e.decision)
                && !e.record.is_empty()
                && let Err(err) = delete_for(c, &e.decision, &e.record).await
            {
                msg.err = Some(err.to_string());
            }
            if let Some(prev) = &e.prev
                && msg.err.is_none()
                && is_remote(&prev.decision)
                && prev.decision != e.decision
            {
                // restore what we lifted
                match create_for(c, &prev.decision, &e.profile.did).await {
                    Ok(uri) => msg.new_uri = uri,
                    Err(err) => msg.err = Some(err.to_string()),
                }
            }
            msg
        }
        ActRequest::Unfollow(mut e) => {
            if e.record.is_empty() {
                match c.get_profile(&e.profile.did).await {
                    Ok(p) => e.record = p.viewer.following,
                    Err(err) => {
                        return ActMsg {
                            is_unfollow: true,
                            err: Some(err.to_string()),
                            ..ActMsg::new(e)
                        };
                    }
                }
            }
            let mut msg = ActMsg {
                is_unfollow: true,
                ..ActMsg::new(e.clone())
            };
            if e.record.is_empty() {
                msg.err = Some(format!("you do not follow @{}", e.profile.handle));
            } else if let Err(err) = c.unfollow(&e.record).await {
                msg.err = Some(err.to_string());
            }
            msg
        }
    }
}

fn decision_action(decision: &str) -> &'static str {
    match decision {
        store::BLOCKED => "block",
        store::FOLLOWED => "follow",
        store::KEPT => "keep",
        store::SKIPPED => "skip",
        _ => "",
    }
}

/// The audit event for deleting the record behind an overridden decision.
fn lift_action(decision: &str) -> &'static str {
    if decision == store::FOLLOWED {
        "unfollow"
    } else {
        "unblock"
    }
}

impl FeedApp {
    /// The account being looked at: the author of the current post.
    fn acting_subject(&self) -> Option<Profile> {
        self.subject()
    }

    fn start_busy(&mut self) {
        self.busy = true;
        self.err = None;
    }

    /// `b`, `f` and `k`. Blocking someone you follow asks for a second press first.
    pub(super) fn decision_key(&mut self, key: char, confirm: &str, now: Now) -> Vec<Effect> {
        let Some(p) = self.acting_subject() else {
            return Vec::new();
        };
        match key {
            'k' => self.decide_key(p, store::KEPT, now),
            'f' => self.decide_key(p, store::FOLLOWED, now),
            _ => {
                if p.did == self.me_did {
                    self.set_status("that's you", now);
                    return Vec::new();
                }
                if !p.viewer.following.is_empty() && confirm != p.did {
                    self.confirm = p.did.clone();
                    self.set_sticky_status(format!(
                        "You follow @{}. Press b again to block them.",
                        p.handle
                    ));
                    return Vec::new();
                }
                self.decide_key(p, store::BLOCKED, now)
            }
        }
    }

    /// Applies `decision` to `p`, unless that is already recorded.
    pub(super) fn decide_key(&mut self, p: Profile, decision: &str, now: Now) -> Vec<Effect> {
        if self
            .state
            .entries
            .get(&p.did)
            .is_some_and(|e| e.decision == decision)
        {
            self.set_status(format!("@{} is already {decision}", p.handle), now);
            return Vec::new();
        }
        if decision == store::FOLLOWED && !p.viewer.following.is_empty() {
            self.set_status(format!("you already follow @{}", p.handle), now);
            return Vec::new();
        }
        self.decide(p, decision)
    }

    /// Records `decision` for `p`. Blocking or following (and lifting an earlier block or
    /// follow when it is overridden) calls the API first; the state file is only touched in
    /// [`FeedApp::apply_act`].
    fn decide(&mut self, p: Profile, decision: &str) -> Vec<Effect> {
        let prev = self.state.entries.get(&p.did).cloned();
        let lift = prev
            .as_ref()
            .is_some_and(|e| is_remote(&e.decision) && e.decision != decision);
        let mut known = String::new();
        if lift {
            let prev_decision = prev
                .as_ref()
                .map(|e| e.decision.as_str())
                .unwrap_or_default();
            known = self.records.get(&p.did).cloned().unwrap_or_default();
            if known.is_empty()
                && let Some(ProfileSlot::Loaded(fp)) = self.profiles.get(&p.did)
            {
                known = viewer_uri(fp, prev_decision).to_string();
            }
        }
        let tab = self.active();
        let idx = if tab == TabId::Candidates {
            self.idx
        } else {
            self.cur
        };
        let entry = UndoEntry {
            tab,
            idx,
            profile: p,
            decision: decision.into(),
            record: String::new(),
            prev,
        };
        self.start_busy();
        vec![Effect::Act(Box::new(ActRequest::Decide {
            entry,
            lift,
            known,
        }))]
    }

    /// `u`: unfollow the current author after a second press.
    pub(super) fn unfollow_key(&mut self, confirm: &str) -> Vec<Effect> {
        let Some(p) = self.acting_subject() else {
            return Vec::new();
        };
        let want = format!("unfollow:{}", p.did);
        if confirm != want {
            self.confirm = want;
            self.set_sticky_status(format!("Unfollow @{}? Press u again to confirm.", p.handle));
            return Vec::new();
        }
        let mut record = p.viewer.following.clone();
        if record.is_empty() && self.state.decision(&p.did) == store::FOLLOWED {
            record = self.records.get(&p.did).cloned().unwrap_or_default();
        }
        let tab = self.active();
        let idx = if tab == TabId::Candidates {
            self.idx
        } else {
            self.cur
        };
        let entry = UndoEntry {
            tab,
            idx,
            profile: p,
            decision: store::FOLLOWED.into(),
            record,
            prev: None,
        };
        self.start_busy();
        self.clear_status();
        vec![Effect::Act(Box::new(ActRequest::Unfollow(entry)))]
    }

    /// `U`: reverts the latest decision made on the current tab.
    pub(super) fn undo_key(&mut self, now: Now) -> Vec<Effect> {
        let active = self.active();
        let Some(at) = self.history.iter().rposition(|h| h.tab == active) else {
            self.set_status("nothing to undo", now);
            return Vec::new();
        };
        let e = self.history.remove(at);
        self.start_busy();
        vec![Effect::Act(Box::new(ActRequest::Undo(e)))]
    }

    fn invalidate_profile(&mut self, did: &str) {
        self.profile_req_ids.remove(did);
        self.profile_at.remove(did);
        self.retry_profiles.remove(did);
        match self.profiles.get(did) {
            Some(ProfileSlot::Loading) => {
                self.profiles.remove(did);
            }
            Some(ProfileSlot::Loaded(_)) => {
                self.profile_stale.insert(did.to_string());
            }
            None => {}
        }
    }

    /// Records the outcome of a finished remote action: all state writes happen here.
    pub fn apply_act(&mut self, msg: ActMsg, now: Now) -> Vec<Effect> {
        self.busy = false;
        let e = msg.undo.clone();
        let did = e.profile.did.clone();
        let mut effects = Vec::new();
        if let Some(err) = &msg.err {
            self.err = Some(err.clone());
            if msg.is_undo {
                self.history.push(e); // still undoable
            }
            if msg.lifted {
                self.records.remove(&did); // that record is gone; look it up afresh next time
                self.invalidate_profile(&did);
            }
            effects.push(self.audit_effect(self.audit_event(&msg)));
            self.cancel_quit(); // show the failure before allowing another quit
            effects.extend(self.flush_pending_if_ready(now));
            return effects;
        }
        let saved = if msg.is_unfollow {
            if self.state.decision(&did) == store::FOLLOWED {
                self.state.delete(&did)
            } else {
                Ok(())
            }
        } else if msg.is_undo {
            match &e.prev {
                Some(prev) => self.state.put(&did, prev.clone()),
                None => self.state.delete(&did),
            }
        } else {
            self.state.set(&did, &e.profile.handle, &e.decision)
        };
        if let Err(err) = saved {
            tracing::warn!(
                kind = if msg.is_undo {
                    "undo"
                } else if msg.is_unfollow {
                    "unfollow"
                } else {
                    "decision"
                },
                "remote action done but the local save failed; kept pending"
            );
            let text = format!("save decision: {err} (press r to retry saving)");
            self.pending = Some(msg.clone());
            self.quitting = false;
            self.err = Some(text.clone());
            self.set_sticky_status("action completed; decision has not been saved");
            let mut ev = self.audit_event(&msg);
            ev.ok = false;
            ev.error = text;
            ev.detail = "action completed; local persistence failed".into();
            effects.push(self.audit_effect(ev));
            return effects;
        }
        self.pending = None;
        let action_status = if msg.is_unfollow {
            self.records.remove(&did);
            self.history.retain(|h| h.profile.did != did);
            for p in self.list.iter_mut().filter(|p| p.did == did) {
                p.viewer.following.clear();
            }
            for it in self.items.iter_mut().filter(|it| it.author.did == did) {
                it.author.viewer.following.clear();
            }
            if let Some(ProfileSlot::Loaded(p)) = self.profiles.get_mut(&did) {
                p.viewer.following.clear();
            }
            format!("unfollowed @{}", e.profile.handle)
        } else if msg.is_undo {
            self.records.remove(&did);
            if !msg.new_uri.is_empty() {
                self.records.insert(did.clone(), msg.new_uri.clone());
                // Restoring a lifted block/follow creates a different record. The earlier
                // decision must undo that new record, not the deleted one.
                if let Some(prev) = &e.prev
                    && let Some(h) = self
                        .history
                        .iter_mut()
                        .rev()
                        .find(|h| h.profile.did == did && h.decision == prev.decision)
                {
                    h.record = msg.new_uri.clone();
                }
            }
            if e.tab == TabId::Candidates && self.active() == TabId::Candidates {
                self.idx = e.idx;
            }
            format!("undid {} for @{}", e.decision, e.profile.handle)
        } else {
            self.records.remove(&did);
            if is_remote(&e.decision) {
                self.records.insert(did.clone(), msg.new_uri.clone());
            }
            let mut done = e.clone();
            done.record = msg.new_uri.clone();
            self.history.push(done);
            if e.tab == TabId::Candidates && self.active() == TabId::Candidates {
                self.idx = e.idx + 1;
                self.scroll = 0;
            }
            format!("{} @{}", e.decision, e.profile.handle)
        };
        self.invalidate_profile(&did);
        self.err = None;
        for ev in self.audit_events(&msg) {
            effects.push(self.audit_effect(ev));
        }
        if self.quitting {
            self.set_status(action_status, now);
            effects.push(Effect::Quit);
            return effects;
        }
        effects.extend(self.flush_pending_if_ready(now));
        self.set_status(action_status, now);
        effects.extend(self.prefetch(now));
        effects
    }

    fn audit_effect(&self, ev: AuditEvent) -> Effect {
        Effect::Audit(Box::new(ev))
    }

    fn source(&self, tab: TabId) -> &'static str {
        match (tab, self.mode) {
            (TabId::Following, _) => "tui:following",
            (TabId::Candidates, Mode::Review) => "tui:review",
            (TabId::Candidates, Mode::Feed | Mode::Posts) => "tui:reposts",
        }
    }

    /// Who reposted the account into your timeline, when that is how it got here.
    fn via(&self, e: &UndoEntry) -> String {
        if e.tab == TabId::Candidates {
            return self
                .ctxs
                .as_ref()
                .and_then(|m| m.get(&e.profile.did))
                .map(|rc| rc.by.join(", "))
                .unwrap_or_default();
        }
        match self.items.get(e.idx) {
            Some(it) if it.author.did == e.profile.did => it.by.clone(),
            _ => String::new(),
        }
    }

    /// The base audit event for `msg`, whether it succeeded or failed.
    fn audit_event(&self, msg: &ActMsg) -> AuditEvent {
        let e = &msg.undo;
        let detailed = matches!(
            self.profiles.get(&e.profile.did),
            Some(ProfileSlot::Loaded(_))
        );
        let mut ev = AuditEvent {
            action: decision_action(&e.decision).into(),
            did: e.profile.did.clone(),
            handle: e.profile.handle.clone(),
            source: self.source(e.tab).into(),
            via: self.via(e),
            snapshot: Some(Snapshot::of(&e.profile, detailed)),
            ok: msg.err.is_none(),
            record: msg.new_uri.clone(),
            prev: e
                .prev
                .as_ref()
                .map(|p| p.decision.clone())
                .unwrap_or_default(),
            ..Default::default()
        };
        if let Some(err) = &msg.err {
            ev.error = err.clone();
        }
        if msg.is_undo {
            ev.action = "undo".into();
            ev.detail = format!("undid {}", e.decision);
            if is_remote(&e.decision) {
                ev.record = e.record.clone(); // the block/follow record that was removed
            }
            ev.prev = e.decision.clone();
        }
        if msg.is_unfollow {
            ev.action = "unfollow".into();
            ev.record = e.record.clone();
        }
        ev
    }

    /// What a successful action did. Overriding a block or follow with another decision
    /// deletes that record, which gets its own unblock/unfollow event.
    fn audit_events(&self, msg: &ActMsg) -> Vec<AuditEvent> {
        let e = &msg.undo;
        let main = self.audit_event(msg);
        if let Some(prev) = &e.prev
            && !msg.is_undo
            && !msg.is_unfollow
            && msg.lifted
            && is_remote(&prev.decision)
            && prev.decision != e.decision
        {
            let mut lift = main.clone();
            lift.action = lift_action(&prev.decision).into();
            lift.detail = format!("lifted by {}", e.decision);
            lift.record.clear();
            return vec![lift, main];
        }
        vec![main]
    }

    /// Decision tag shown beside a post's author (blocked / followed / kept).
    pub fn decision_tag(
        &self,
        did: &str,
        th: &super::theme::Theme,
    ) -> Option<(&'static str, Style)> {
        match self.state.decision(did) {
            store::BLOCKED => Some(("blocked", th.err_style())),
            store::FOLLOWED => Some(("followed", th.ok_style())),
            store::KEPT => Some(("kept", th.ok_style())),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::store::State;
    use crate::tui::theme::Theme;

    fn test_app() -> (tempfile::TempDir, FeedApp) {
        let dir = tempfile::tempdir().unwrap();
        let state = State::new(dir.path().join("state.json"));
        let app = FeedApp::new(
            Theme::named("dark", true, true),
            Duration::from_secs(30),
            "did:me",
            "me.test",
            state,
        );
        (dir, app)
    }

    fn override_msg(prev: &str, decision: &str, lifted: bool, err: Option<&str>) -> ActMsg {
        ActMsg {
            undo: UndoEntry {
                tab: TabId::Following,
                idx: 0,
                profile: Profile {
                    did: "did:them".into(),
                    handle: "them.test".into(),
                    ..Default::default()
                },
                decision: decision.into(),
                record: String::new(),
                prev: Some(Entry::now("them.test", prev)),
            },
            is_undo: false,
            is_unfollow: false,
            new_uri: String::new(),
            lifted,
            err: err.map(str::to_string),
        }
    }

    fn audit_events_from(eff: &[Effect]) -> Vec<&AuditEvent> {
        eff.iter()
            .filter_map(|e| match e {
                Effect::Audit(ev) => Some(ev.as_ref()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn state_only_override_skips_lift_audit_for_blocked_and_followed() {
        for prev in [store::BLOCKED, store::FOLLOWED] {
            let (_dir, mut app) = test_app();
            app.state
                .entries
                .insert("did:them".into(), Entry::now("them.test", prev));

            let eff = app.apply_act(override_msg(prev, store::KEPT, false, None), Now::current());

            assert_eq!(app.state.decision("did:them"), store::KEPT);
            let evs = audit_events_from(&eff);
            assert_eq!(evs.len(), 1, "expected only the keep event for prev={prev}");
            assert_eq!(evs[0].action, "keep");
            assert!(evs[0].ok);
            assert_eq!(evs[0].prev, prev);
        }
    }

    #[test]
    fn lifted_override_emits_lift_audit_before_decision() {
        for (prev, want_lift) in [(store::BLOCKED, "unblock"), (store::FOLLOWED, "unfollow")] {
            let (_dir, mut app) = test_app();
            app.state
                .entries
                .insert("did:them".into(), Entry::now("them.test", prev));

            let eff = app.apply_act(override_msg(prev, store::KEPT, true, None), Now::current());

            assert_eq!(app.state.decision("did:them"), store::KEPT);
            let evs = audit_events_from(&eff);
            assert_eq!(
                evs.iter().map(|e| e.action.as_str()).collect::<Vec<_>>(),
                vec![want_lift, "keep"]
            );
            assert_eq!(evs[0].detail, "lifted by kept");
            assert!(evs[0].record.is_empty());
            assert_eq!(evs[1].prev, prev);
        }
    }

    #[test]
    fn failed_lookup_on_override_preserves_state_and_audits_failure() {
        let (_dir, mut app) = test_app();
        app.state
            .entries
            .insert("did:them".into(), Entry::now("them.test", store::BLOCKED));

        let eff = app.apply_act(
            override_msg(
                store::BLOCKED,
                store::KEPT,
                false,
                Some("app.bsky.actor.getProfile: boom"),
            ),
            Now::current(),
        );

        assert_eq!(app.state.decision("did:them"), store::BLOCKED);
        assert!(app.history.is_empty());
        assert_eq!(app.err.as_deref(), Some("app.bsky.actor.getProfile: boom"));
        let evs = audit_events_from(&eff);
        assert_eq!(evs.len(), 1);
        assert!(!evs[0].ok);
        assert_eq!(evs[0].action, "keep");
        assert!(evs[0].error.contains("getProfile"));
        assert_eq!(evs[0].prev, store::BLOCKED);
    }

    #[test]
    fn held_posts_flush_after_apply_act_without_clobbering_status() {
        use crate::bsky::FeedItem;
        let now = Now::current();
        let make_new_post = |rkey: &str| FeedItem {
            uri: format!("at://did:new/app.bsky.feed.post/{rkey}"),
            author: Profile {
                did: "did:new".into(),
                handle: "new.test".into(),
                ..Default::default()
            },
            ..Default::default()
        };

        // Success preserves decision / unfollow / undo status.
        for (mut msg, want_status) in [
            (
                override_msg(store::KEPT, store::BLOCKED, false, None),
                "blocked @them.test",
            ),
            (
                ActMsg {
                    is_unfollow: true,
                    ..override_msg(store::FOLLOWED, store::FOLLOWED, false, None)
                },
                "unfollowed @them.test",
            ),
            (
                ActMsg {
                    is_undo: true,
                    ..override_msg(store::KEPT, store::BLOCKED, false, None)
                },
                "undid blocked for @them.test",
            ),
        ] {
            let (_dir, mut app) = test_app();
            app.new_posts.push(make_new_post("n1"));
            app.busy = true;
            msg.new_uri = "at://did:me/app.bsky.graph.block/1".into();
            app.apply_act(msg, now);
            assert!(app.new_posts.is_empty(), "expected flush for {want_status}");
            assert_eq!(app.items.len(), 1);
            assert_eq!(app.status, want_status);
        }

        // Error also flushes held posts while keeping the error.
        let (_dir, mut app) = test_app();
        app.new_posts.push(make_new_post("n_err"));
        app.busy = true;
        app.apply_act(
            override_msg(store::KEPT, store::BLOCKED, false, Some("api boom")),
            now,
        );
        assert!(app.new_posts.is_empty());
        assert_eq!(app.items.len(), 1);
        assert_eq!(app.err.as_deref(), Some("api boom"));
    }
}
