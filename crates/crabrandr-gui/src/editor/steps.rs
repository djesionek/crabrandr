//! Undo, redo and reset (R-GUI-9).
//!
//! A step holds the settings of every output as they were before it, by their place in the
//! list of monitors. That holds only while the monitors, what they offer and what is on screen
//! stay as they were read: whatever changes one of them starts the steps anew
//! ([`Editor::start_anew`]), so that no step brings back an output or a mode that is gone.

use crabrandr_core::model::{MonitorId, OutputConfig};

use super::{Editor, Input};

/// What a step puts back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct State {
    /// One for each of the monitors.
    configs: Vec<OutputConfig>,
    /// The edits marked as kept across a change of the setup.
    carried: Vec<MonitorId>,
}

#[derive(Debug)]
struct Step {
    state: State,
    /// The output that was edited, which is selected again so that the change is seen.
    on: Option<usize>,
}

#[derive(Debug, Default)]
pub(super) struct Steps {
    past: Vec<Step>,
    future: Vec<Step>,
}

impl Editor {
    pub(super) fn state(&self) -> State {
        State {
            configs: self.monitors.iter().map(|m| m.config).collect(),
            carried: self.carried.clone(),
        }
    }

    /// Makes what was done since `before` one step; none if it changed no setting.
    pub(super) fn step(&mut self, before: State, on: Option<usize>) {
        if before.configs != self.state().configs {
            self.steps.past.push(Step { state: before, on });
            self.steps.future.clear();
        }
    }

    /// Forgets all steps and a drag under way.
    pub(super) fn start_anew(&mut self) {
        self.steps = Steps::default();
        self.drag = None;
        self.grabbed = None;
    }

    pub fn can_undo(&self) -> bool {
        !self.steps.past.is_empty() || self.drag.is_some_and(|drag| drag.started)
    }

    pub fn can_redo(&self) -> bool {
        !self.steps.future.is_empty()
    }

    /// Takes the last step back; a drag under way ends and is that step.
    pub fn undo(&mut self) {
        self.update(Input::Release);
        if let Some(step) = self.steps.past.pop() {
            let undone = self.put_back(step);
            self.steps.future.push(undone);
        }
    }

    /// Does the step taken back last again.
    pub fn redo(&mut self) {
        self.update(Input::Release);
        if let Some(step) = self.steps.future.pop() {
            let redone = self.put_back(step);
            self.steps.past.push(redone);
        }
    }

    /// Puts everything back to what the display showed when last read, as one step. Edits set
    /// aside for monitors not connected stay so.
    pub fn reset(&mut self) {
        self.update(Input::Release);
        let before = self.state();
        for (monitor, read) in self.monitors.iter_mut().zip(&self.read) {
            monitor.config = read.config;
        }
        self.carried.clear();
        self.step(before, None);
    }

    /// Shows the state of `step`; the step that leads back from there.
    fn put_back(&mut self, step: Step) -> Step {
        let back = Step {
            state: self.state(),
            on: step.on,
        };
        for (monitor, config) in self.monitors.iter_mut().zip(step.state.configs) {
            monitor.config = config;
        }
        self.carried = step.state.carried;
        self.selected = step.on.unwrap_or(self.selected);
        back
    }
}
