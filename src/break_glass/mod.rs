//! Break-glass core types and CLI.

mod core;

pub mod backend;
pub mod cli;
mod custody_cli;
pub mod http;
pub mod server;
pub mod session;
pub(crate) mod trustee_key;

pub use backend::KernelVaultOps;
pub use cli::run;
pub use core::{
    approvals_commitment, check_text_field, count_valid_distinct_approvals,
    count_valid_distinct_policy_change_approvals, custody_terms_for, display_safe,
    recorded_approvals, schedule_mismatch, sign_approval, sign_policy_change_approval, sign_veto,
    verify_approval, verify_custody_terms, verify_policy_change_approval,
    verify_trustee_attribution, verify_veto, Approval, BreakGlass, BreakGlassOutcome,
    BreakGlassReceipt, BreakGlassToken, BreakGlassTokenFile, CustodyEpoch, CustodyTerms,
    OperatorContext, PolicyChangeProposal, QuorumPolicy, TrusteeEntry, TrusteeId, UnlockRequest,
    UnsealSchedule, Veto, VetoFile, CUSTODY_BUCKET_S, CUSTODY_EPOCH_VERSION, CUSTODY_TERMS_VERSION,
    DEFAULT_COOLING_OFF_S, MAX_COOLING_OFF_S, MAX_FIELD_LEN, REASON_CODES, VETO_FILE_FORMAT,
};
pub use http::{handle_break_glass, BreakGlassOps, HttpReply, PolicyBootstrap};
pub use server::{BreakGlassServer, BreakGlassServerConfig};
pub use session::{ApprovalRejection, BreakGlassSession, SessionStatus};
