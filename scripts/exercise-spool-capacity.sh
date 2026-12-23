#!/bin/sh
# Deterministic local exercise; does not fill a filesystem or contact a bucket.
set -eu
cd "$(dirname "$0")/.."
cargo test --lib runtime_growth_stops_at_the_queue_budget_and_preserves_existing_backlog
cargo test --lib encrypted_tiers_and_replay_preserve_ciphertext_and_original_recipients
cargo test --lib disk::tests
cargo test --lib sources::control::tests
cargo test --lib sources::process::tests
cargo test --lib bounded_copy_steps_stop_on_disk_loss_and_cleanup_before_completion
cargo test --lib cancelled_copy_reaps_writer_then_runs_post_hook_and_removes_scratch
