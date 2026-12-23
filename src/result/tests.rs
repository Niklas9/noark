use super::*;

#[test]
fn early_results_never_claim_backup_completion() {
    for (code, reason) in
        [(ExitCode::Config, Reason::SetupFailed), (ExitCode::SkippedLocked, Reason::SkippedLocked)]
    {
        let result = InvocationResult::early(code, reason);
        assert_eq!(result.code(), code);
        assert!(!result.backup_complete && !result.full_backup_complete && !result.local_result_saved);
        assert!(result.run_id.is_none());
        let parsed: InvocationResult = serde_json::from_slice(&serde_json::to_vec(&result).unwrap()).unwrap();
        assert_eq!(parsed.reasons, vec![reason]);
    }
}
