//! M3b: review captures for planned stations, and the worktree-removal gate they hold.

use crate::ids::{PlanId, StationId, TrainId};
use crate::model::StationStatus;
use crate::orch::Job;
use crate::review::{Captured, ReviewBrief, ReviewKey, StationReview};

use super::{Effect, Engine};

/// Per step: the newest capture job asked for, the newest replied to (applied or not), and
/// the newest applied. `saved` is a review row loaded from the store at startup.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) struct CaptureState {
    issued: u64,
    replied: u64,
    applied: u64,
    saved: bool,
}

impl CaptureState {
    /// Review Focus 1: a worktree is removed only once its newest capture has replied; a
    /// saved review counts as one only until another capture is asked for (restore sets
    /// `issued = replied` to its seq). A capture that never replies keeps the worktree.
    pub(super) fn gate_open(&self) -> bool {
        self.replied >= self.issued && (self.issued > 0 || self.saved)
    }
}

impl Engine {
    /// Every Checking, AwaitingSignoff and Done runs a full capture: checks, notes and the
    /// sign-off state change without a new commit, so there is no "same head" skip.
    pub(super) fn request_capture(&mut self, plan: PlanId, step: &str) {
        if self.restoring {
            return;
        }
        let project = self.plans[&plan].plan.project.clone();
        let st = self.step_mut(plan, step);
        let (Some(station), Some(worktree), Some(base)) = (
            st.station,
            st.worktree.clone(),
            st.req.as_ref().map(|r| r.base.clone()),
        ) else {
            return;
        };
        st.capture.issued += 1;
        let (capture_seq, attempt) = (st.capture.issued, st.attempts);
        self.effects.push(Effect::Job(Job::CaptureReview {
            station,
            plan,
            step: step.to_string(),
            project,
            worktree,
            base,
            attempt,
            capture_seq,
        }));
    }

    fn step_by_station(&self, station: StationId) -> Option<(PlanId, String)> {
        self.plans.iter().find_map(|(id, ps)| {
            ps.steps
                .iter()
                .find(|(_, st)| st.station == Some(station))
                .map(|(step, _)| (*id, step.clone()))
        })
    }

    pub(super) fn plan_step_of_train(&self, train: TrainId) -> Option<(PlanId, String)> {
        self.plans.iter().find_map(|(id, ps)| {
            ps.steps
                .iter()
                .find(|(_, st)| st.train == Some(train))
                .map(|(step, _)| (*id, step.clone()))
        })
    }

    pub(super) fn review_captured(
        &mut self,
        station: StationId,
        attempt: u32,
        seq: u64,
        captured: Captured,
    ) -> bool {
        let Some((plan, step)) = self.step_by_station(station) else {
            return false;
        };
        let st = self.step_mut(plan, &step);
        st.capture.replied = st.capture.replied.max(seq);
        if st.attempts != attempt || seq <= st.capture.applied {
            return true;
        }
        st.capture.applied = seq;
        let closed_status = matches!(
            st.status,
            StationStatus::AwaitingSignoff | StationStatus::Done
        );
        let (summary, notes) = st.completion.as_ref().map_or((String::new(), None), |c| {
            (c.summary.clone(), c.notes.clone())
        });
        let checks = if closed_status {
            st.checks.clone()
        } else {
            Vec::new()
        };
        let base = st.req.as_ref().map(|r| r.base.clone()).unwrap_or_default();
        let Some(s) = self.stations.get_mut(&station) else {
            return true;
        };
        let review = StationReview {
            key: ReviewKey::Planned { plan, step },
            head: captured.head,
            base,
            summary,
            notes,
            started: s.started,
            closed: s.closed,
            estimate_secs: s.estimate_secs,
            files: captured.files,
            commits: captured.commits,
            checks,
            truncated: captured.truncated,
            approximate: false,
            uncommitted: captured.uncommitted,
            capture_seq: seq,
            max_diff: Some(captured.max_diff),
        };
        s.review = Some(review.brief());
        s.review_seq = seq;
        self.effects.push(Effect::SaveReview(Box::new(review)));
        true
    }

    pub(super) fn review_capture_failed(&mut self, station: StationId, seq: u64) -> bool {
        let Some((plan, step)) = self.step_by_station(station) else {
            return false;
        };
        let st = self.step_mut(plan, &step);
        st.capture.replied = st.capture.replied.max(seq);
        true
    }

    /// After a restart: a saved review shows at once and opens the removal gate; a closed
    /// step with a worktree and no saved review is captured again before its worktree goes.
    pub(super) fn restore_reviews(&mut self, briefs: Vec<(PlanId, String, ReviewBrief, u64)>) {
        for (plan, step, brief, seq) in briefs {
            let Some(st) = self
                .plans
                .get_mut(&plan)
                .and_then(|p| p.steps.get_mut(&step))
            else {
                continue;
            };
            st.capture = CaptureState {
                issued: seq,
                replied: seq,
                applied: seq,
                saved: true,
            };
            if let Some(s) = st.station.and_then(|sid| self.stations.get_mut(&sid)) {
                s.review = Some(brief);
                s.review_seq = seq;
            }
        }
        let recapture: Vec<(PlanId, String)> = self
            .plans
            .iter()
            .flat_map(|(id, ps)| {
                ps.steps.iter().filter_map(move |(step, st)| {
                    let closed = matches!(
                        st.status,
                        StationStatus::Done | StationStatus::AwaitingSignoff
                    );
                    (closed && st.worktree.is_some() && !st.capture.saved)
                        .then(|| (*id, step.clone()))
                })
            })
            .collect();
        for (plan, step) in recapture {
            self.request_capture(plan, &step);
        }
    }
}
