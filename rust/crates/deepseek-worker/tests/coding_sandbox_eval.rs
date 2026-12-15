//! CI-gated Native Offline Eval Suite for Durable Coding Agent, OS Sandbox Security,
//! and Computer-Use Plane (ADR-0051 / Open Issues #86–#93).

use deepseek_worker::coding_agent::eval::{default_corpus_dir, run_eval_suites};

#[tokio::test]
async fn native_coding_sandbox_and_computer_use_eval_gates_pass_strictly() {
    let corpus_dir = default_corpus_dir();
    assert!(
        corpus_dir.is_dir(),
        "expected eval corpus directory at {}",
        corpus_dir.display()
    );
    let report = run_eval_suites(&corpus_dir, "all")
        .await
        .expect("eval suite runner must succeed");
    assert_eq!(
        report.suites.len(),
        3,
        "expected coding, sandbox, and computer_use suites"
    );
    assert!(
        report.total_cases >= 35,
        "expected >= 35 offline eval cases, got {}",
        report.total_cases
    );
    for outcome in &report.outcomes {
        assert!(
            outcome.passed,
            "eval case {} ({}/{}) failed: {}",
            outcome.id, outcome.suite, outcome.kind, outcome.detail
        );
    }
    assert!(
        report.all_gates_passed,
        "all strict eval gates must pass: {:?}",
        report.suites
    );
}
