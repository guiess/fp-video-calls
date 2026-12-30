//! Correlate Paste submission/failure without blocking revoke/stop processing.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const MAX_PENDING_INPUT: usize = 64;
const PASTE_RESULT_LIMIT: Duration = Duration::from_secs(2);

pub enum InputStep {
    Control(String),
    Copy(bool),
    Paste(crate::clipboard::PasteRequest),
}

#[derive(Default)]
pub struct InputOrder {
    pending: Option<(u64, Instant)>,
    queued: VecDeque<InputStep>,
}

impl InputOrder {
    pub fn accept(
        &mut self,
        step: InputStep,
        now: Instant,
    ) -> Result<Option<InputStep>, &'static str> {
        if self.pending.is_none() && self.queued.is_empty() {
            self.begin(&step, now);
            return Ok(Some(step));
        }
        if self.queued.len() >= MAX_PENDING_INPUT {
            return Err("Remote input queue busy; input was not sent");
        }
        self.queued.push_back(step);
        Ok(None)
    }
    fn begin(&mut self, step: &InputStep, now: Instant) {
        if let InputStep::Paste(request) = step {
            self.pending = Some((request.admission.id, now + PASTE_RESULT_LIMIT));
        }
    }
    pub fn has_ready(&self) -> bool {
        self.pending.is_none() && !self.queued.is_empty()
    }
    pub fn take_next(&mut self, now: Instant) -> Option<InputStep> {
        if self.pending.is_some() {
            return None;
        }
        let step = self.queued.pop_front()?;
        self.begin(&step, now);
        Some(step)
    }
    pub fn complete(&mut self, id: u64) -> bool {
        if !self.pending.is_some_and(|(pending, _)| pending == id) {
            return false;
        }
        self.pending = None;
        true
    }
    pub fn expire(&mut self, now: Instant) -> bool {
        if !self.pending.is_some_and(|(_, deadline)| now >= deadline) {
            return false;
        }
        self.pending = None;
        true
    }
    pub fn revoke(&mut self) {
        self.pending = None;
        self.queued.clear();
    }
}
