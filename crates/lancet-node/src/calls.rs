// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 持久调用记录账本：零重放、围栏、在途取消、重启恢复与回执到期。

use std::collections::HashMap;
use std::fs::{DirBuilder, File};
use std::io::{self, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use lattice_cxp::{
    CallId, CatalogDigest, EffectEntry, OutcomeKind, Receipt, ReceiptLookup, ReceiptOutcome,
    RejectCode, ToolError,
};
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::state::StateDir;
use lancet_node::dispatch::PreparedCall;

const RESTART_INTERNAL_ERROR_MESSAGE: &str = "节点在调用结算前重启，未保存执行结果";
const RESTART_INDETERMINATE_REASON: &str = "节点在调用结算前重启，可能已产生 effect";

const LEDGER_SHARD_COUNT: usize = 256;

fn call_id_digest(id: &CallId) -> sha2::digest::Output<Sha256> {
    Sha256::new()
        .chain_update((id.invocation_id.len() as u64).to_be_bytes())
        .chain_update(id.invocation_id.as_bytes())
        .chain_update(id.ordinal.to_be_bytes())
        .finalize()
}

fn call_record_file_name(id: &CallId) -> String {
    let hash = call_id_digest(id);
    format!("{hash:x}.json")
}

fn call_shard_index(id: &CallId) -> usize {
    const {
        assert!(LEDGER_SHARD_COUNT == 256);
    }
    usize::from(call_id_digest(id)[0])
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Operation {
    pub call_id: CallId,
    pub handle: String,
    pub method: String,
    pub catalog_digest: CatalogDigest,
}

/// 持久调用记录账本文件结构（`<state_dir>/calls/<call_hash>.json`）。
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "state")]
enum CallRecord {
    Fenced,
    Pending {
        #[serde(flatten)]
        operation: Operation,
        writes_possible: bool,
    },
    Settled {
        settled_at_ms: u64,
        receipt: Receipt,
    },
    Expired {
        outcome: OutcomeKind,
    },
}

impl Operation {
    pub fn into_receipt(self, outcome: ReceiptOutcome, effects: Vec<EffectEntry>) -> Receipt {
        Receipt {
            call_id: self.call_id,
            handle: self.handle,
            method: self.method,
            catalog_digest: self.catalog_digest,
            outcome,
            effects,
            truncated: false,
        }
    }
}

struct ActiveCancel {
    conn_id: u64,
    cancelled: Arc<AtomicBool>,
}

/// 受理通过后交给执行线程的调用上下文。
pub struct AdmittedCall {
    pub operation: Operation,
    pub prepared: PreparedCall,
    pub cancelled: Arc<AtomicBool>,
}

/// 节点持久调用记录账本；登记、围栏、查询与结算按 `CallId` 哈希分片加锁，取消状态由独立短生命周期映射锁维护。
pub struct Ledger {
    calls_dir: PathBuf,
    calls_dir_file: File,
    receipt_retention_ms: u64,
    shards: Box<[Mutex<HashMap<CallId, String>>; LEDGER_SHARD_COUNT]>,
    cancellations: Mutex<HashMap<CallId, ActiveCancel>>,
}

impl Ledger {
    /// 打开 `<state_dir>/calls` 并完成重启恢复：结算遗留的 `Pending`，迁移到期的 `Settled`。
    pub fn open(state_dir: &StateDir, receipt_retention_ms: u64) -> anyhow::Result<Self> {
        let calls_dir = state_dir.path().join("calls");
        let created = match DirBuilder::new().mode(0o700).create(&calls_dir) {
            Ok(()) => true,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => false,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("无法创建调用记录目录：{}", calls_dir.display()));
            }
        };
        if created {
            state_dir.sync()?;
        }

        let calls_dir_file = File::from(
            rustix::fs::open(
                &calls_dir,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .with_context(|| format!("无法打开调用记录目录：{}", calls_dir.display()))?,
        );

        recover_calls(&calls_dir, &calls_dir_file, receipt_retention_ms)?;

        let shards: Box<[Mutex<HashMap<CallId, String>>; LEDGER_SHARD_COUNT]> = (0
            ..LEDGER_SHARD_COUNT)
            .map(|_| Mutex::new(HashMap::new()))
            .collect::<Vec<_>>()
            .into_boxed_slice()
            .try_into()
            .expect("分片数量应与固定长度数组一致");

        Ok(Self {
            calls_dir,
            calls_dir_file,
            receipt_retention_ms,
            shards,
            cancellations: Mutex::new(HashMap::new()),
        })
    }

    /// 在调用对应的分片锁内依次查重、校验并登记，避免查询围栏插入其间。
    pub fn admit_execute(
        &self,
        conn_id: u64,
        operation: Operation,
        expected: &CatalogDigest,
        prepare: impl FnOnce(&Operation) -> Result<PreparedCall, String>,
    ) -> Result<AdmittedCall, (RejectCode, String)> {
        let shard_idx = call_shard_index(&operation.call_id);
        let file_name = call_record_file_name(&operation.call_id);
        let record_path = self.calls_dir.join(&file_name);

        let mut shard = self.lock_shard(shard_idx);
        let exists = record_path
            .try_exists()
            .with_context(|| format!("检查调用记录是否存在失败：{}", record_path.display()))
            .unwrap_or_else(|err| fatal_error(err));
        if exists {
            return Err((
                RejectCode::DuplicateInvocation,
                "调用已有记录，拒绝重复执行".into(),
            ));
        }
        if operation.catalog_digest != *expected {
            return Err((
                RejectCode::CatalogMismatch,
                format!(
                    "目录摘要不匹配，请求为 {}，节点为 {expected}",
                    operation.catalog_digest
                ),
            ));
        }
        let prepared =
            prepare(&operation).map_err(|message| (RejectCode::InvalidRequest, message))?;
        let pending = CallRecord::Pending {
            operation,
            writes_possible: prepared.writes_possible(),
        };
        write_record(&self.calls_dir, &self.calls_dir_file, &file_name, &pending)
            .unwrap_or_else(|e| fatal_error(e));
        let CallRecord::Pending { operation, .. } = pending else {
            unreachable!()
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        shard.insert(operation.call_id.clone(), file_name);
        // 仅在落盘后短暂获取取消映射叶子锁，避免磁盘 I/O 阻塞取消操作。
        {
            let mut cancellations = self.lock_cancellations();
            cancellations.insert(
                operation.call_id.clone(),
                ActiveCancel {
                    conn_id,
                    cancelled: Arc::clone(&cancelled),
                },
            );
        }
        Ok(AdmittedCall {
            operation,
            prepared,
            cancelled,
        })
    }

    /// 查询调用记录；未知 id 持久登记围栏后返回 `NeverExecuted`，到期回执迁移为 `Expired`。
    pub fn query_receipt(&self, call_id: &CallId) -> ReceiptLookup {
        let _shard = self.lock_shard(call_shard_index(call_id));
        let file_name = call_record_file_name(call_id);
        let path = self.calls_dir.join(&file_name);
        let record = read_record(&path).unwrap_or_else(|err| fatal_error(err));

        match record {
            None => {
                write_record(
                    &self.calls_dir,
                    &self.calls_dir_file,
                    &file_name,
                    &CallRecord::Fenced,
                )
                .unwrap_or_else(|err| fatal_error(err));
                ReceiptLookup::NeverExecuted
            }
            Some(CallRecord::Fenced) => ReceiptLookup::NeverExecuted,
            Some(CallRecord::Pending { .. }) => ReceiptLookup::Pending,
            Some(CallRecord::Settled {
                settled_at_ms,
                receipt,
            }) => {
                let now_ms = now_unix_ms();
                if is_expired(now_ms, settled_at_ms, self.receipt_retention_ms) {
                    let outcome = receipt.outcome_kind();
                    write_record(
                        &self.calls_dir,
                        &self.calls_dir_file,
                        &file_name,
                        &CallRecord::Expired { outcome },
                    )
                    .unwrap_or_else(|err| fatal_error(err));
                    ReceiptLookup::Expired { outcome }
                } else {
                    ReceiptLookup::Settled { receipt }
                }
            }
            Some(CallRecord::Expired { outcome }) => ReceiptLookup::Expired { outcome },
        }
    }

    /// 置位指定在途调用的取消标志；未知或已结束 id 不改动记录。
    pub fn cancel(&self, call_id: &CallId) {
        let cancellations = self.lock_cancellations();
        if let Some(entry) = cancellations.get(call_id) {
            entry.cancelled.store(true, Ordering::Release);
        }
    }

    /// 连接断开时置位该连接所有在途调用的取消标志。
    pub fn cancel_connection(&self, conn_id: u64) {
        let cancellations = self.lock_cancellations();
        for entry in cancellations.values() {
            if entry.conn_id == conn_id {
                entry.cancelled.store(true, Ordering::Release);
            }
        }
    }

    /// 从分片在途表与取消表移除调用，并持久写入 `Settled` 回执。
    pub fn settle(&self, receipt: Receipt) -> Receipt {
        let mut shard = self.lock_shard(call_shard_index(&receipt.call_id));
        let file_name = shard.remove(&receipt.call_id).expect("仅结算已登记的调用");
        // 在写盘前短暂获取并释放取消映射叶子锁，确保 write_record 不阻塞取消操作。
        {
            let mut cancellations = self.lock_cancellations();
            cancellations.remove(&receipt.call_id);
        }
        let record = CallRecord::Settled {
            settled_at_ms: now_unix_ms(),
            receipt,
        };
        write_record(&self.calls_dir, &self.calls_dir_file, &file_name, &record)
            .unwrap_or_else(|err| fatal_error(err));
        let CallRecord::Settled { receipt, .. } = record else {
            unreachable!()
        };
        receipt
    }

    fn lock_shard(&self, shard_idx: usize) -> MutexGuard<'_, HashMap<CallId, String>> {
        self.shards[shard_idx]
            .lock()
            .expect("调用记录账本分片锁不应中毒")
    }

    fn lock_cancellations(&self) -> MutexGuard<'_, HashMap<CallId, ActiveCancel>> {
        self.cancellations
            .lock()
            .expect("调用取消状态互斥锁不应中毒")
    }
}

fn recover_calls(
    calls_dir: &Path,
    calls_dir_file: &File,
    receipt_retention_ms: u64,
) -> anyhow::Result<()> {
    let entries = std::fs::read_dir(calls_dir)
        .with_context(|| format!("无法扫描调用记录目录：{}", calls_dir.display()))?;

    for entry in entries {
        let entry =
            entry.with_context(|| format!("读取调用记录目录项失败：{}", calls_dir.display()))?;
        let path = entry.path();
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !name_str.ends_with(".json") {
            continue;
        }

        let Some(record) = read_record(&path)? else {
            continue;
        };
        match record {
            CallRecord::Pending {
                operation,
                writes_possible,
            } => {
                let outcome = if writes_possible {
                    ReceiptOutcome::Indeterminate {
                        reason: RESTART_INDETERMINATE_REASON.to_owned(),
                    }
                } else {
                    ReceiptOutcome::Failed {
                        error: ToolError::new("InternalError", RESTART_INTERNAL_ERROR_MESSAGE),
                    }
                };
                let receipt = operation.into_receipt(outcome, Vec::new());
                let settled = CallRecord::Settled {
                    settled_at_ms: now_unix_ms(),
                    receipt,
                };
                write_record(calls_dir, calls_dir_file, name_str, &settled)?;
            }
            CallRecord::Settled {
                settled_at_ms,
                receipt,
            } => {
                if is_expired(now_unix_ms(), settled_at_ms, receipt_retention_ms) {
                    let expired = CallRecord::Expired {
                        outcome: receipt.outcome_kind(),
                    };
                    write_record(calls_dir, calls_dir_file, name_str, &expired)?;
                }
            }
            CallRecord::Fenced | CallRecord::Expired { .. } => {}
        }
    }

    Ok(())
}

fn read_record(path: &Path) -> anyhow::Result<Option<CallRecord>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let record = serde_json::from_slice(&bytes)
                .with_context(|| format!("解析调用记录失败：{}", path.display()))?;
            Ok(Some(record))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("读取调用记录失败：{}", path.display())),
    }
}

fn write_record(
    calls_dir: &Path,
    calls_dir_file: &File,
    file_name: &str,
    record: &CallRecord,
) -> anyhow::Result<()> {
    let path = calls_dir.join(file_name);
    let tmp_path = calls_dir.join(format!("{file_name}.tmp"));
    let bytes = serde_json::to_vec(record).context("序列化调用记录失败")?;
    {
        let mut tmp_file = File::create(&tmp_path)
            .with_context(|| format!("无法创建临时调用记录文件：{}", tmp_path.display()))?;
        tmp_file
            .write_all(&bytes)
            .with_context(|| format!("无法写入临时调用记录文件：{}", tmp_path.display()))?;
        tmp_file
            .sync_all()
            .with_context(|| format!("无法刷盘临时调用记录文件：{}", tmp_path.display()))?;
    }
    std::fs::rename(&tmp_path, &path)
        .with_context(|| format!("无法将 {} 重命名为 {}", tmp_path.display(), path.display()))?;
    calls_dir_file
        .sync_all()
        .with_context(|| format!("无法刷盘调用记录目录：{}", calls_dir.display()))?;
    Ok(())
}

fn now_unix_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

const fn is_expired(now_ms: u64, settled_at_ms: u64, receipt_retention_ms: u64) -> bool {
    now_ms.saturating_sub(settled_at_ms) >= receipt_retention_ms
}

/// 遇到无法继续安全服务的致命错误时输出中文原因并终止进程，待重启后由恢复流程结算。
pub fn fatal_error(err: anyhow::Error) -> ! {
    eprintln!("错误：{err:#}");
    std::process::exit(1);
}

#[test]
fn restart_settles_from_operation_effects() {
    use lancet_node::{
        dispatch::{Dispatcher, HandleSlot},
        read_dir::HostDir,
        tools::embedded_artifacts,
    };
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let dir = HostDir::open("work", work.path()).unwrap();
    // SAFETY: 测试使用同一构建的产品组件。
    let dispatcher =
        unsafe { Dispatcher::new(embedded_artifacts(), vec![HandleSlot::WriteDir(dir)]) }.unwrap();
    let state = crate::state::open(root.path()).unwrap();
    let digest = CatalogDigest::from_sha256_bytes([1; 32]);
    let ledger = Ledger::open(&state, 60_000).unwrap();
    let id = |ordinal| CallId {
        invocation_id: "group".into(),
        ordinal,
    };
    for (ordinal, method, args) in [
        (0, "read", json!({"path":"a","missing_ok":null})),
        (1, "write", json!({"path":"a","content":"x"})),
    ] {
        let op = Operation {
            call_id: id(ordinal),
            handle: "work".into(),
            method: method.into(),
            catalog_digest: digest.clone(),
        };
        ledger
            .admit_execute(1, op, &digest, |op| {
                dispatcher.prepare_call(&op.handle, &op.method, &args, 100)
            })
            .unwrap();
        assert_eq!(ledger.query_receipt(&id(ordinal)), ReceiptLookup::Pending);
    }
    drop(ledger);
    let recovered = Ledger::open(&state, 60_000).unwrap();
    let outcome = |ordinal| match recovered.query_receipt(&id(ordinal)) {
        ReceiptLookup::Settled { receipt } => receipt.outcome,
        other => panic!("重启后应已结算，实际为 {other:?}"),
    };
    assert!(matches!(outcome(0),ReceiptOutcome::Failed{error} if error.code=="InternalError"));
    assert!(matches!(outcome(1), ReceiptOutcome::Indeterminate { .. }));
}

#[cfg(test)]
mod concurrency_tests {
    use super::*;
    use lancet_node::{
        dispatch::{Dispatcher, HandleSlot},
        read_dir::HostDir,
        tools::embedded_artifacts,
    };
    use lattice_cxp::MAX_OUTPUT_LIMIT;
    use serde_json::json;
    use std::sync::Barrier;
    use std::time::{Duration, Instant};

    fn test_dispatcher(work: &Path) -> Dispatcher {
        let dir = HostDir::open("work", work).unwrap();
        // SAFETY: 测试使用同一构建的产品组件。
        unsafe { Dispatcher::new(embedded_artifacts(), vec![HandleSlot::WriteDir(dir)]) }.unwrap()
    }

    fn p95_us(samples: &mut [Duration]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        samples.sort_unstable();
        let idx = ((samples.len() as f64) * 0.95).ceil() as usize;
        let idx = idx.saturating_sub(1).min(samples.len() - 1);
        samples[idx].as_secs_f64() * 1_000_000.0
    }

    #[test]
    #[ignore = "多线程性能基准测试，按需使用 --ignored --nocapture 运行"]
    fn benchmark_ledger_concurrency_and_cancel_latency() {
        let digest = CatalogDigest::from_sha256_bytes([7; 32]);
        let args = json!({"path": "a", "missing_ok": true});

        println!("\n=== 账本多线程吞吐与 p95 延迟基准（1 / 4 / 8 / 16 线程）===");
        for threads in [1usize, 4, 8, 16] {
            let root = tempfile::tempdir().unwrap();
            let work = tempfile::tempdir().unwrap();
            let dispatcher = Arc::new(test_dispatcher(work.path()));
            let state = crate::state::open(root.path()).unwrap();
            let ledger = Arc::new(Ledger::open(&state, 60_000).unwrap());

            let ops_per_thread = 16usize;
            let barrier = Arc::new(Barrier::new(threads));
            let start_barrier = Arc::clone(&barrier);

            let mut handles = Vec::with_capacity(threads);
            for tid in 0..threads {
                let ledger = Arc::clone(&ledger);
                let dispatcher = Arc::clone(&dispatcher);
                let digest = digest.clone();
                let args = args.clone();
                let barrier = Arc::clone(&start_barrier);
                handles.push(std::thread::spawn(move || {
                    let mut admit_lat = Vec::with_capacity(ops_per_thread);
                    let mut query_lat = Vec::with_capacity(ops_per_thread);
                    let mut cancel_lat = Vec::with_capacity(ops_per_thread);
                    let mut settle_lat = Vec::with_capacity(ops_per_thread);

                    barrier.wait();
                    let t_start = Instant::now();
                    for i in 0..ops_per_thread {
                        let call_id = CallId {
                            invocation_id: format!("bench-t{threads}-w{tid}-{i}"),
                            ordinal: i as u32,
                        };
                        let op = Operation {
                            call_id: call_id.clone(),
                            handle: "work".into(),
                            method: "read".into(),
                            catalog_digest: digest.clone(),
                        };

                        let t0 = Instant::now();
                        let admitted = ledger
                            .admit_execute((tid + 1) as u64, op, &digest, |op| {
                                dispatcher.prepare_call(&op.handle, &op.method, &args, 1024)
                            })
                            .unwrap();
                        admit_lat.push(t0.elapsed());

                        let t1 = Instant::now();
                        let lookup = ledger.query_receipt(&call_id);
                        query_lat.push(t1.elapsed());
                        assert_eq!(lookup, ReceiptLookup::Pending);

                        let t2 = Instant::now();
                        ledger.cancel(&call_id);
                        cancel_lat.push(t2.elapsed());

                        let receipt = admitted.operation.into_receipt(
                            ReceiptOutcome::Succeeded {
                                content: serde_json::Value::Null,
                            },
                            Vec::new(),
                        );
                        let t3 = Instant::now();
                        ledger.settle(receipt);
                        settle_lat.push(t3.elapsed());
                    }
                    (
                        t_start.elapsed(),
                        admit_lat,
                        query_lat,
                        cancel_lat,
                        settle_lat,
                    )
                }));
            }

            let mut max_elapsed = Duration::ZERO;
            let mut all_admit = Vec::new();
            let mut all_query = Vec::new();
            let mut all_cancel = Vec::new();
            let mut all_settle = Vec::new();
            for h in handles {
                let (elapsed, a, q, c, s) = h.join().unwrap();
                max_elapsed = max_elapsed.max(elapsed);
                all_admit.extend(a);
                all_query.extend(q);
                all_cancel.extend(c);
                all_settle.extend(s);
            }

            let total_cycles = threads * ops_per_thread;
            let throughput = (total_cycles as f64) / max_elapsed.as_secs_f64();
            println!(
                "threads={threads:2} | cycles={total_cycles:3} | wall={:7.2} ms | throughput={:7.1} calls/s | p95(us): admit={:7.1}, query={:7.1}, cancel={:7.1}, settle={:7.1}",
                max_elapsed.as_secs_f64() * 1000.0,
                throughput,
                p95_us(&mut all_admit),
                p95_us(&mut all_query),
                p95_us(&mut all_cancel),
                p95_us(&mut all_settle),
            );
        }

        // 测试 8 MiB 回执写入期间的 cancel 与 cancel_connection 延迟。
        println!("\n=== 8 MiB write_record 并发期间 cancel / cancel_connection 延迟 ===");
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let dispatcher = Arc::new(test_dispatcher(work.path()));
        let state = crate::state::open(root.path()).unwrap();
        let ledger = Arc::new(Ledger::open(&state, 60_000).unwrap());
        let target_id = CallId {
            invocation_id: "cancel-target".into(),
            ordinal: 0,
        };
        let target_op = Operation {
            call_id: target_id.clone(),
            handle: "work".into(),
            method: "read".into(),
            catalog_digest: digest.clone(),
        };
        let _target_admitted = ledger
            .admit_execute(999, target_op, &digest, |op| {
                dispatcher.prepare_call(&op.handle, &op.method, &args, 1024)
            })
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let started = Arc::new(Barrier::new(3));
        let big_payload = serde_json::Value::String("x".repeat(MAX_OUTPUT_LIMIT as usize - 1024));
        let mut writers = Vec::new();
        for wid in 0..2usize {
            let ledger = Arc::clone(&ledger);
            let dispatcher = Arc::clone(&dispatcher);
            let digest = digest.clone();
            let args = args.clone();
            let stop = Arc::clone(&stop);
            let started = Arc::clone(&started);
            let big_payload = big_payload.clone();
            writers.push(std::thread::spawn(move || {
                let mut seq = 0u32;
                let mut signalled = false;
                while !stop.load(Ordering::Relaxed) {
                    let cid = CallId {
                        invocation_id: format!("heavy-writer-{wid}"),
                        ordinal: seq,
                    };
                    seq += 1;
                    let op = Operation {
                        call_id: cid,
                        handle: "work".into(),
                        method: "read".into(),
                        catalog_digest: digest.clone(),
                    };
                    let admitted = ledger
                        .admit_execute((wid + 1) as u64, op, &digest, |op| {
                            dispatcher.prepare_call(&op.handle, &op.method, &args, 1024)
                        })
                        .unwrap();
                    if !signalled {
                        started.wait();
                        signalled = true;
                    }
                    let receipt = admitted.operation.into_receipt(
                        ReceiptOutcome::Succeeded {
                            content: big_payload.clone(),
                        },
                        Vec::new(),
                    );
                    ledger.settle(receipt);
                }
            }));
        }

        started.wait();
        // 稍微等待后台线程进入 8 MiB write_record 阶段。
        std::thread::sleep(Duration::from_millis(20));

        let mut cancel_samples = Vec::with_capacity(50);
        let mut cancel_conn_samples = Vec::with_capacity(50);
        for _ in 0..50 {
            let t0 = Instant::now();
            ledger.cancel(&target_id);
            cancel_samples.push(t0.elapsed());

            let t1 = Instant::now();
            ledger.cancel_connection(999);
            cancel_conn_samples.push(t1.elapsed());
            std::thread::sleep(Duration::from_millis(2));
        }

        stop.store(true, Ordering::Relaxed);
        for w in writers {
            w.join().unwrap();
        }

        let cancel_max = cancel_samples.iter().copied().max().unwrap_or_default();
        let conn_max = cancel_conn_samples
            .iter()
            .copied()
            .max()
            .unwrap_or_default();
        println!(
            "8 MiB write_record 并发期间 | cancel p95={:7.1} us, max={:7.1} us | cancel_connection p95={:7.1} us, max={:7.1} us",
            p95_us(&mut cancel_samples),
            cancel_max.as_secs_f64() * 1_000_000.0,
            p95_us(&mut cancel_conn_samples),
            conn_max.as_secs_f64() * 1_000_000.0,
        );
    }

    fn call_id_on_different_shard(prefix: &str, avoid_shard: usize) -> CallId {
        for ordinal in 0u32..10_000 {
            let candidate = CallId {
                invocation_id: prefix.into(),
                ordinal,
            };
            if call_shard_index(&candidate) != avoid_shard {
                return candidate;
            }
        }
        panic!("应能找到映射到不同分片的 CallId");
    }

    #[test]
    fn unrelated_cancel_and_query_do_not_block_during_admit_execute() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let dispatcher = Arc::new(test_dispatcher(work.path()));
        let state = crate::state::open(root.path()).unwrap();
        let ledger = Arc::new(Ledger::open(&state, 60_000).unwrap());
        let digest = CatalogDigest::from_sha256_bytes([3; 32]);
        let args = json!({"path": "a", "missing_ok": true});

        let active_call = CallId {
            invocation_id: "active-cancel".into(),
            ordinal: 0,
        };
        let active_admitted = ledger
            .admit_execute(
                10,
                Operation {
                    call_id: active_call.clone(),
                    handle: "work".into(),
                    method: "read".into(),
                    catalog_digest: digest.clone(),
                },
                &digest,
                |op| dispatcher.prepare_call(&op.handle, &op.method, &args, 1024),
            )
            .unwrap();

        let conn_call = CallId {
            invocation_id: "active-conn-cancel".into(),
            ordinal: 0,
        };
        let conn_admitted = ledger
            .admit_execute(
                20,
                Operation {
                    call_id: conn_call,
                    handle: "work".into(),
                    method: "read".into(),
                    catalog_digest: digest.clone(),
                },
                &digest,
                |op| dispatcher.prepare_call(&op.handle, &op.method, &args, 1024),
            )
            .unwrap();

        let blocking_id = CallId {
            invocation_id: "blocking-admit".into(),
            ordinal: 0,
        };
        let query_id =
            call_id_on_different_shard("unrelated-query", call_shard_index(&blocking_id));

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let ledger_bg = Arc::clone(&ledger);
        let dispatcher_bg = Arc::clone(&dispatcher);
        let digest_bg = digest.clone();
        let args_bg = args.clone();
        let blocking_op = Operation {
            call_id: blocking_id.clone(),
            handle: "work".into(),
            method: "read".into(),
            catalog_digest: digest.clone(),
        };
        let handle = std::thread::spawn(move || {
            ledger_bg
                .admit_execute(30, blocking_op, &digest_bg, |op| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    dispatcher_bg.prepare_call(&op.handle, &op.method, &args_bg, 1024)
                })
                .unwrap()
        });

        // 等待后台线程持有 blocking_id 分片锁并停留在 prepare 内。
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("后台 admit_execute 应进入 prepare");

        ledger.cancel(&active_call);
        assert!(
            active_admitted.cancelled.load(Ordering::Acquire),
            "其他调用处于 admit_execute 时，无关 cancel 应立即置位取消标志"
        );

        ledger.cancel_connection(20);
        assert!(
            conn_admitted.cancelled.load(Ordering::Acquire),
            "其他调用处于 admit_execute 时，无关 cancel_connection 应立即置位取消标志"
        );

        assert_eq!(
            ledger.query_receipt(&query_id),
            ReceiptLookup::NeverExecuted,
            "其他调用处于 admit_execute 时，不同分片的 query_receipt 应无阻塞完成"
        );

        release_tx.send(()).unwrap();
        let admitted = handle.join().unwrap();
        assert_eq!(admitted.operation.call_id, blocking_id);
        assert_eq!(ledger.query_receipt(&blocking_id), ReceiptLookup::Pending);
    }

    #[test]
    fn unrelated_cancel_and_query_do_not_block_during_heavy_settle() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let dispatcher = Arc::new(test_dispatcher(work.path()));
        let state = crate::state::open(root.path()).unwrap();
        let ledger = Arc::new(Ledger::open(&state, 60_000).unwrap());
        let digest = CatalogDigest::from_sha256_bytes([4; 32]);
        let args = json!({"path": "a", "missing_ok": true});

        let cancel_target = CallId {
            invocation_id: "settle-cancel-target".into(),
            ordinal: 0,
        };
        let cancel_admitted = ledger
            .admit_execute(
                100,
                Operation {
                    call_id: cancel_target.clone(),
                    handle: "work".into(),
                    method: "read".into(),
                    catalog_digest: digest.clone(),
                },
                &digest,
                |op| dispatcher.prepare_call(&op.handle, &op.method, &args, 1024),
            )
            .unwrap();

        let conn_target = CallId {
            invocation_id: "settle-conn-target".into(),
            ordinal: 0,
        };
        let conn_admitted = ledger
            .admit_execute(
                200,
                Operation {
                    call_id: conn_target,
                    handle: "work".into(),
                    method: "read".into(),
                    catalog_digest: digest.clone(),
                },
                &digest,
                |op| dispatcher.prepare_call(&op.handle, &op.method, &args, 1024),
            )
            .unwrap();

        let heavy_id = CallId {
            invocation_id: "heavy-settle".into(),
            ordinal: 0,
        };
        let query_id =
            call_id_on_different_shard("unrelated-settle-query", call_shard_index(&heavy_id));
        let heavy_admitted = ledger
            .admit_execute(
                300,
                Operation {
                    call_id: heavy_id.clone(),
                    handle: "work".into(),
                    method: "read".into(),
                    catalog_digest: digest.clone(),
                },
                &digest,
                |op| dispatcher.prepare_call(&op.handle, &op.method, &args, 1024),
            )
            .unwrap();

        let big_receipt = heavy_admitted.operation.into_receipt(
            ReceiptOutcome::Succeeded {
                content: serde_json::Value::String("a".repeat(MAX_OUTPUT_LIMIT as usize - 1024)),
            },
            Vec::new(),
        );
        let start_barrier = Arc::new(Barrier::new(2));
        let ledger_bg = Arc::clone(&ledger);
        let barrier_bg = Arc::clone(&start_barrier);
        let settle_handle = std::thread::spawn(move || {
            barrier_bg.wait();
            ledger_bg.settle(big_receipt)
        });

        start_barrier.wait();
        let t_cancel = Instant::now();
        ledger.cancel(&cancel_target);
        let cancel_elapsed = t_cancel.elapsed();

        let t_conn = Instant::now();
        ledger.cancel_connection(200);
        let conn_elapsed = t_conn.elapsed();

        assert!(
            cancel_admitted.cancelled.load(Ordering::Acquire),
            "8 MiB settle 并发期间 cancel 应生效"
        );
        assert!(
            conn_admitted.cancelled.load(Ordering::Acquire),
            "8 MiB settle 并发期间 cancel_connection 应生效"
        );
        assert!(
            cancel_elapsed < Duration::from_millis(10),
            "cancel 不应被 8 MiB settle 阻塞，实际耗时 {cancel_elapsed:?}"
        );
        assert!(
            conn_elapsed < Duration::from_millis(10),
            "cancel_connection 不应被 8 MiB settle 阻塞，实际耗时 {conn_elapsed:?}"
        );

        assert_eq!(
            ledger.query_receipt(&query_id),
            ReceiptLookup::NeverExecuted,
            "8 MiB settle 并发期间，不同分片的 query_receipt 应无阻塞完成"
        );

        let settled = settle_handle.join().unwrap();
        assert_eq!(settled.call_id, heavy_id);
        assert!(matches!(
            ledger.query_receipt(&heavy_id),
            ReceiptLookup::Settled { .. }
        ));
    }

    #[test]
    fn concurrent_admit_and_query_same_call_id_preserves_zero_replay_and_fencing() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let dispatcher = Arc::new(test_dispatcher(work.path()));
        let state = crate::state::open(root.path()).unwrap();
        let ledger = Arc::new(Ledger::open(&state, 60_000).unwrap());
        let digest = CatalogDigest::from_sha256_bytes([5; 32]);
        let args = json!({"path": "a", "missing_ok": true});

        for round in 0..24u32 {
            let call_id = CallId {
                invocation_id: "race-same-call".into(),
                ordinal: round,
            };
            let barrier = Arc::new(Barrier::new(3));

            let spawn_admit = |conn_id: u64| {
                let ledger = Arc::clone(&ledger);
                let dispatcher = Arc::clone(&dispatcher);
                let digest = digest.clone();
                let args = args.clone();
                let barrier = Arc::clone(&barrier);
                let op = Operation {
                    call_id: call_id.clone(),
                    handle: "work".into(),
                    method: "read".into(),
                    catalog_digest: digest.clone(),
                };
                std::thread::spawn(move || {
                    barrier.wait();
                    ledger.admit_execute(conn_id, op, &digest, |op| {
                        dispatcher.prepare_call(&op.handle, &op.method, &args, 1024)
                    })
                })
            };

            let h1 = spawn_admit(1);
            let h2 = spawn_admit(2);
            let ledger_q = Arc::clone(&ledger);
            let call_id_q = call_id.clone();
            let barrier_q = Arc::clone(&barrier);
            let hq = std::thread::spawn(move || {
                barrier_q.wait();
                ledger_q.query_receipt(&call_id_q)
            });

            let r1 = h1.join().unwrap();
            let r2 = h2.join().unwrap();
            let lookup = hq.join().unwrap();

            let mut admitted_list = Vec::new();
            for res in [r1, r2] {
                match res {
                    Ok(admitted) => admitted_list.push(admitted),
                    Err((code, _)) => {
                        assert_eq!(
                            code,
                            RejectCode::DuplicateInvocation,
                            "并发竞争失败的 admit_execute 只能返回 DuplicateInvocation"
                        );
                    }
                }
            }

            assert!(
                admitted_list.len() <= 1,
                "同一 CallId 最多只能受理一次，实际受理 {} 次",
                admitted_list.len()
            );

            if let Some(admitted) = admitted_list.pop() {
                assert_eq!(
                    lookup,
                    ReceiptLookup::Pending,
                    "admit_execute 胜出后，同 CallId 的 query_receipt 必须观察到 Pending"
                );
                let receipt = admitted.operation.into_receipt(
                    ReceiptOutcome::Succeeded {
                        content: serde_json::Value::Null,
                    },
                    Vec::new(),
                );
                ledger.settle(receipt);
                assert!(matches!(
                    ledger.query_receipt(&call_id),
                    ReceiptLookup::Settled { .. }
                ));
            } else {
                assert_eq!(
                    lookup,
                    ReceiptLookup::NeverExecuted,
                    "两次 admit_execute 均被拒绝时，必须是 query_receipt 先行写入围栏并返回 NeverExecuted"
                );
                assert_eq!(
                    ledger.query_receipt(&call_id),
                    ReceiptLookup::NeverExecuted,
                    "围栏写入后再次查询仍应返回 NeverExecuted"
                );
            }
        }
    }
}
