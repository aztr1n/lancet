// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 执行已受理的操作，持久结算后交回结果。
use crate::calls::{AdmittedCall, Ledger};
use lattice_cxp::{ExecuteOutcome, ReceiptOutcome, ReceiptSummary, Response};
use std::time::Instant;

pub fn run_admitted(admitted: AdmittedCall, deadline: Instant, ledger: &Ledger) -> Response {
    let AdmittedCall {
        operation,
        prepared,
        cancelled,
    } = admitted;
    let (outcome, effects) = prepared.execute(deadline, cancelled);
    settle_outcome(operation, outcome, effects, ledger)
}

fn settle_outcome(
    operation: crate::calls::Operation,
    outcome: ReceiptOutcome,
    effects: Vec<lattice_cxp::EffectEntry>,
    ledger: &Ledger,
) -> Response {
    let raw = operation.into_receipt(outcome, effects);
    let summary = ReceiptSummary::from_receipt(&raw);
    let receipt = ledger.settle(raw.truncate_to_frame());
    let outcome = match receipt.outcome {
        ReceiptOutcome::Succeeded { content } => ExecuteOutcome::Succeeded {
            content,
            receipt_summary: summary,
        },
        ReceiptOutcome::Failed { error } => ExecuteOutcome::Failed {
            error,
            receipt_summary: Some(summary),
        },
        ReceiptOutcome::Cancelled => ExecuteOutcome::Cancelled {
            receipt_summary: Some(summary),
        },
        ReceiptOutcome::Deadline => ExecuteOutcome::Deadline {
            receipt_summary: Some(summary),
        },
        ReceiptOutcome::Indeterminate { reason } => ExecuteOutcome::Indeterminate {
            reason,
            receipt_summary: Some(summary),
        },
    };
    Response::ExecuteResult { outcome }
}

#[test]
fn oversized_receipt_truncates_before_persistence_without_falsifying_summary() {
    use crate::calls::Operation;
    use lancet_node::{
        dispatch::{Dispatcher, HandleSlot},
        read_dir::HostDir,
        tools::embedded_artifacts,
    };
    use lattice_cxp::{
        CallId, CatalogDigest, Change, EffectEntry, EffectKind, Frame, MAX_OUTPUT_LIMIT,
        ReceiptLookup, Residue, write_frame,
    };
    use serde_json::json;

    let root = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let dir = HostDir::open("work", work.path()).unwrap();
    // SAFETY: 测试使用同一构建的产品组件。
    let dispatcher =
        unsafe { Dispatcher::new(embedded_artifacts(), vec![HandleSlot::WriteDir(dir)]) }.unwrap();
    let state = crate::state::open(&root.path().join("state")).unwrap();
    let digest = CatalogDigest::from_sha256_bytes([2; 32]);
    let ledger = Ledger::open(&state, 60_000).unwrap();
    let call_id = CallId {
        invocation_id: "01950000-0000-7000-8000-000000000001".into(),
        ordinal: 0,
    };
    let op = Operation {
        call_id: call_id.clone(),
        handle: "work".into(),
        method: "write".into(),
        catalog_digest: digest.clone(),
    };
    let admitted = ledger
        .admit_execute(1, op, &digest, |op| {
            dispatcher.prepare_call(
                &op.handle,
                &op.method,
                &json!({"path": "a", "content": "x"}),
                MAX_OUTPUT_LIMIT,
            )
        })
        .unwrap();

    // 构造 content 贴近上限且 effects 约 16.3 KiB（小于 16 KiB 摘要上限，但连同回执外层超过 8 MiB 单帧）。
    let changes: Vec<_> = (0..171)
        .map(|i| Change {
            target: format!("dir/file_{i:04}.txt"),
            action: "write".into(),
            diff: None,
            diff_truncated: false,
            residue: Residue::NotRetained,
        })
        .collect();
    let effects = vec![EffectEntry::new("work", EffectKind::Write, changes).unwrap()];
    let content = serde_json::Value::String("a".repeat(MAX_OUTPUT_LIMIT as usize - 2));
    let reply = settle_outcome(
        admitted.operation,
        ReceiptOutcome::Succeeded { content },
        effects,
        &ledger,
    );
    let Response::ExecuteResult {
        outcome: ExecuteOutcome::Succeeded {
            receipt_summary, ..
        },
    } = reply
    else {
        panic!("应返回成功结局");
    };
    assert!(!receipt_summary.is_truncated());
    assert_eq!(receipt_summary.effects()[0].changes().len(), 171);

    let lookup = ledger.query_receipt(&call_id);
    let ReceiptLookup::Settled { ref receipt } = lookup else {
        panic!("应已持久结算");
    };
    assert!(receipt.truncated);
    assert!(receipt.effects[0].changes().len() < 171);
    let mut wire = Vec::new();
    write_frame(
        &mut wire,
        &Frame {
            request_id: u64::MAX,
            message: Response::ReceiptResult { lookup },
        },
    )
    .expect("持久化的回执装得进单帧");
}
