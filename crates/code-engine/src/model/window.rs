//! How much context a model has: what a provider stated beats the configuration.
use super::Model;

impl Model {
    pub fn context_window(&self) -> Option<u64> {
        self.config.context_window
    }
    /// The ceiling this process learned from a provider rejection, if any.
    pub fn learned_ceiling(&self) -> Option<u64> {
        self.ceiling
    }
    /// Sets the learned ceiling: the smallest stated wins here too, so a
    /// later larger (or earlier) statement never raises it in this model copy.
    pub fn learn_ceiling(&mut self, limit: u64) {
        if limit > 1 {
            self.ceiling = Some(self.ceiling.map_or(limit, |known| known.min(limit)));
        }
    }
    /// The effective window: a provider-stated rejection ceiling is the
    /// observed maximum and beats the configured window, which beats nothing.
    pub fn effective_window(&self) -> Option<u64> {
        self.ceiling.or(self.config.context_window)
    }
    /// `used` input tokens plus the output reservation reach the effective
    /// window (learned ceiling first, then the configured window).
    pub fn budget_full(&self, used: u64) -> bool {
        self.effective_window()
            .is_some_and(|w| used.saturating_add(self.output_reservation()) >= w)
    }
}
