session xerj-rc108-trace-1789: 9 lines, 4 tool calls, 4 hub answers, 4 with an evidence receipt

[1] mcp__xerj__xerj_def  call toolu_1789_01  (line 3)
    question: CALIBRATION_BINS
    corpus:   ax @ 8ad1b5cd9619, answered from local node
    evidence: engine/crates/xerj-common/src/calibration.rs:57  [const]  verified
    receipt:  sha256 80f9b902bf20 digest ok
              ABSTAIN (question-specific coverage not assessed; no in-domain calibration assessment)
              cites engine/crates/xerj-common/src/calibration.rs:57-57 @ 8ad1b5cd9619 bytes 3285..3324  verified

[2] mcp__xerj__xerj_search  call toolu_1789_02  (line 5)
    question: IsotonicCalibration fit PAVA
    corpus:   ax @ 8ad1b5cd9619, answered from local node
    evidence: engine/crates/xerj-common/src/calibration.rs:167  [struct]  verified
              engine/crates/xerj-common/src/calibration.rs:179  [function]  verified
    receipt:  sha256 c2bb7213981b digest ok
              ABSTAIN (question-specific coverage not assessed; no in-domain calibration assessment)
              cites engine/crates/xerj-common/src/calibration.rs:167-167 @ 8ad1b5cd9619 bytes 7844..7876  verified
              cites engine/crates/xerj-common/src/calibration.rs:179-179 @ 8ad1b5cd9619 bytes 8306..8353  verified

[3] mcp__xerj__xerj_hub_def  call toolu_1789_03  (line 7)
    question: PinnedCitation
    corpus:   xerj @ 8ad1b5cd9619 (2026-12-13), Apache-2.0, answered from local pack
    evidence: engine/crates/xerj-common/src/hub_evidence.rs:64  [struct]  verified
    receipt:  sha256 74ba0754004a digest ok
              ABSTAIN (question-specific coverage not assessed; no in-domain calibration assessment)
              cites engine/crates/xerj-common/src/hub_evidence.rs:64-64 @ 8ad1b5cd9619 bytes 1849..1876  verified

[4] Bash  call toolu_1789_04  (line 9)
    question: xerj search --json "default_prefix EXIT_VERIFY_FAILED"
    corpus:   ax @ 8ad1b5cd9619, answered from local node
    evidence: engine/crates/xerj-server/src/ask_folder.rs:211  [function]  verified
              engine/crates/xerj-hub/src/trace.rs:49  [const]  verified
    receipt:  sha256 727c8415279d digest ok
              ABSTAIN (question-specific coverage not assessed; no in-domain calibration assessment)
              cites engine/crates/xerj-server/src/ask_folder.rs:211-211 @ 8ad1b5cd9619 bytes 8980..9026  verified
              cites engine/crates/xerj-hub/src/trace.rs:49-49 @ 8ad1b5cd9619 bytes 2401..2439  verified

4 answers, 4 receipts, nothing failed verification
