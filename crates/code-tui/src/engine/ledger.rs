//! The approval ledger as the TUI shows it: rules of every level, the requests
//! that wait for the user, and revoking.
use super::{Engine, LedgerRequestView, LedgerRuleView, convert, err};
use std::path::PathBuf;

impl Engine {
    pub fn approval_ledger(&self) -> Vec<LedgerRuleView> {
        self.session
            .approval_ledger()
            .into_iter()
            .map(convert::ledger_rule)
            .collect()
    }
    pub fn approval_ledger_error(&self) -> Option<String> {
        self.session.approval_ledger_error()
    }
    /// Where project and global rules are kept, or why none can be kept from here.
    pub fn approval_ledger_files(&self) -> Result<(PathBuf, PathBuf), String> {
        match self.session.approval_ledger_read_only() {
            Some(why) => Err(why),
            None => Ok(self.session.approval_ledger_files()),
        }
    }
    pub fn revoke_rule(&self, id: &str) -> Result<(), String> {
        self.session.revoke_approval(id).map_err(err)
    }
    pub fn pending_ledger_requests(&self) -> Vec<LedgerRequestView> {
        self.session
            .pending_ledger_requests()
            .into_iter()
            .map(convert::ledger_request)
            .collect()
    }
    pub fn resolve_ledger_request(&self, id: &str, approve: bool) -> Result<(), String> {
        self.session
            .resolve_ledger_request(id, approve)
            .map_err(err)
    }
}
