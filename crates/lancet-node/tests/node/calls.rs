// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use super::*;

#[test]
fn admission_priority_and_call_identity() {
    let ws = Workspace::new();
    let node = ws.start("", "");
    let (mut stream, digest) = connect_ready(&node);
    let stale = CatalogDigest::from_sha256_bytes([0; 32]);
    let call = id("group/一");
    let invalid =
        |digest: &CatalogDigest| request(call.clone(), digest, "work", "read", json!({"path":"a"}));
    for (request_id, req, expected) in [
        (3, invalid(&stale), RejectCode::CatalogMismatch),
        (4, invalid(&digest), RejectCode::InvalidRequest),
        (
            5,
            request(
                call.clone(),
                &digest,
                "work",
                "run",
                json!({"argv":["true"],"cwd":null,"check":null}),
            ),
            RejectCode::InvalidRequest,
        ),
    ] {
        assert!(
            matches!(send_request(&mut stream,request_id,req).message,Response::Rejected{code,..} if code==expected)
        );
    }
    let read = |call, remaining_ms| {
        request_with_timeout(
            call,
            &digest,
            "work",
            "read",
            json!({"path":"a","missing_ok":true}),
            remaining_ms,
        )
    };
    let mut too_large = read(call.clone(), DEFAULT_TIMEOUT_MS);
    if let Request::Execute { output_limit, .. } = &mut too_large {
        *output_limit = MAX_OUTPUT_LIMIT + 1;
    }
    assert!(matches!(
        send_request(&mut stream, 7, too_large).message,
        Response::Rejected {
            code: RejectCode::InvalidRequest,
            ..
        }
    ));
    assert!(matches!(
        run_exec(&mut stream, 8, read(call.clone(), DEFAULT_TIMEOUT_MS)),
        ExecuteOutcome::Succeeded {
            content: Value::Null,
            ..
        }
    ));
    assert!(matches!(
        send_request(&mut stream, 9, invalid(&stale)).message,
        Response::Rejected {
            code: RejectCode::DuplicateInvocation,
            ..
        }
    ));
    let ReceiptLookup::Settled { receipt } = query_receipt(&mut stream, 10, "group/一") else {
        panic!("应已结算")
    };
    assert_eq!(receipt.call_id, call);
    assert_eq!(receipt.catalog_digest, digest);
    assert_eq!(
        (receipt.handle.as_str(), receipt.method.as_str()),
        ("work", "read")
    );
    let next = read(CallId { ordinal: 1, ..call }, 0);
    assert!(matches!(
        run_exec(&mut stream, 11, next),
        ExecuteOutcome::Deadline { .. }
    ));
}

#[test]
fn fences_and_expired_receipts_survive_restart() {
    let ws = Workspace::new();
    let start = || ws.start("receipt_retention_ms=0", "");
    let node = start();
    let (mut stream, digest) = connect_ready(&node);
    assert_eq!(
        query_receipt(&mut stream, 3, "fence"),
        ReceiptLookup::NeverExecuted
    );
    let req = request(
        id("done"),
        &digest,
        "work",
        "read",
        json!({"path":"a","missing_ok":false}),
    );
    assert!(matches!(
        run_exec(&mut stream, 4, req),
        ExecuteOutcome::Failed { .. }
    ));
    drop(node);
    let node = start();
    let (mut stream, _) = connect_ready(&node);
    assert_eq!(
        query_receipt(&mut stream, 3, "done"),
        ReceiptLookup::Expired {
            outcome: OutcomeKind::Failed
        }
    );
    for (i, name) in ["fence", "done"].into_iter().enumerate() {
        let req = request(id(name), &digest, "work", "read", json!({}));
        assert!(matches!(
            send_request(&mut stream, 4 + i as u64, req).message,
            Response::Rejected {
                code: RejectCode::DuplicateInvocation,
                ..
            }
        ));
    }
}

#[test]
fn read_tools_respect_directory_and_encoding_boundaries() {
    let ws = Workspace::new();
    let work = &ws.work;
    std::fs::write(work.join("a"), "第一行\nhello").unwrap();
    std::fs::write(work.join("binary"), [255]).unwrap();
    std::fs::write(work.join("nul.bin"), b"hello\0world").unwrap();
    std::fs::create_dir_all(work.join(".git")).unwrap();
    std::fs::write(work.join(".git/index"), [b'D', b'I', b'R', b'C', 0, 255]).unwrap();
    std::fs::write(work.join(".git/config"), "hello\n").unwrap();
    std::fs::write(work.join(".gitignore"), "hello\n").unwrap();
    std::fs::create_dir_all(work.join("crates/sub/.git")).unwrap();
    std::fs::write(work.join("crates/sub/.git/index"), [0, 255]).unwrap();
    std::fs::write(work.join("crates/sub/.git/config"), "hello\n").unwrap();
    std::fs::write(
        work.join("crates/sub/test-key.der"),
        [0x30, 0x82, 0x01, 0xff],
    )
    .unwrap();
    std::fs::write(work.join("crates/sub/lib.rs"), "pub fn hello() {}\n").unwrap();
    std::os::unix::fs::symlink("a", work.join("link")).unwrap();
    std::os::unix::fs::symlink("../node.toml", work.join("escape")).unwrap();
    let node = ws.start("", "");
    let (mut stream, digest) = connect_ready(&node);
    for (i, (method, args, expected)) in [
        (
            "read",
            json!({"path":"link","missing_ok":null}),
            Some(json!("第一行\nhello")),
        ),
        (
            "list",
            json!({"path":"absent","missing_ok":true}),
            Some(Value::Null),
        ),
        (
            "search",
            json!({"pattern":"hello","glob":null}),
            Some(json!([
                {"path":".gitignore","line_no":1,"text":"hello"},
                {"path":"a","line_no":2,"text":"hello"},
                {"path":"crates/sub/lib.rs","line_no":1,"text":"pub fn hello() {}"},
                {"path":"link","line_no":2,"text":"hello"}
            ])),
        ),
        (
            "search",
            json!({"pattern":"hello","glob":"crates/**"}),
            Some(json!([
                {"path":"crates/sub/lib.rs","line_no":1,"text":"pub fn hello() {}"}
            ])),
        ),
        (
            "search",
            json!({"pattern":"hello","glob":"binary"}),
            Some(json!([])),
        ),
        (
            "search",
            json!({"pattern":"hello","glob":".git/**"}),
            Some(json!([
                {"path":".git/config","line_no":1,"text":"hello"}
            ])),
        ),
        ("read", json!({"path":"escape","missing_ok":true}), None),
        ("read", json!({"path":"binary","missing_ok":true}), None),
        ("search", json!({"pattern":"[","glob":null}), None),
    ]
    .into_iter()
    .enumerate()
    {
        let req = request(id(&i.to_string()), &digest, "work", method, args);
        let result = run_exec(&mut stream, i as u64 + 3, req);
        match expected {
            Some(value) => {
                assert!(
                    matches!(&result, ExecuteOutcome::Succeeded { content, .. } if content == &value),
                    "用例 {i}（{method}）期望成功并匹配 {value}，实际：{result:?}"
                )
            }
            None => assert!(
                matches!(&result, ExecuteOutcome::Failed { error, .. } if error.code == "ToolError"),
                "用例 {i}（{method}）期望 ToolError，实际：{result:?}"
            ),
        }
    }
}

#[test]
fn search_skips_large_nul_sparse_files_and_read_reports_absolute_utf8_offset() {
    let ws = Workspace::new();
    let work = &ws.work;
    std::fs::write(work.join("a.txt"), "hello\n").unwrap();
    std::fs::write(work.join("nul.txt"), b"hello\0world").unwrap();
    let mut offset_bytes = vec![b'a'; 9000];
    offset_bytes.push(0xff);
    std::fs::write(work.join("offset.bin"), &offset_bytes).unwrap();

    let node = ws.start("", "");
    let (mut stream, digest) = connect_ready(&node);
    let mut req_id = 3u64;

    // 127 / 128 / 129 MiB 全零稀疏文件须在宿主分块读取期间遇 NUL 提前跳过，不影响 a.txt 命中。
    let sparse_path = work.join("b.bin");
    for mib in [127u64, 128, 129] {
        let file = std::fs::File::create(&sparse_path).unwrap();
        file.set_len(mib * 1024 * 1024).unwrap();
        drop(file);

        let req = request(
            id(&format!("search-{mib}")),
            &digest,
            "work",
            "search",
            json!({"pattern":"hello","glob":null}),
        );
        let result = run_exec(&mut stream, req_id, req);
        req_id += 1;
        assert!(
            matches!(
                &result,
                ExecuteOutcome::Succeeded { content, .. }
                    if content == &json!([{"path":"a.txt","line_no":1,"text":"hello"}])
            ),
            "{mib} MiB 全零稀疏文件存在时 search 应只命中 a.txt，实际：{result:?}"
        );
    }

    // 保留 fs.read 对含 NUL 的 129 MiB 合法 UTF-8 文件的大小上限报错。
    let read_huge = request(
        id("read-129"),
        &digest,
        "work",
        "read",
        json!({"path":"b.bin","missing_ok":null}),
    );
    let read_huge_res = run_exec(&mut stream, req_id, read_huge);
    req_id += 1;
    assert!(
        matches!(
            &read_huge_res,
            ExecuteOutcome::Failed { error, .. }
                if error.code == "ToolError" && error.message.contains("超过单次读取上限")
        ),
        "fs.read 读取 129 MiB 全零文件应报超限，实际：{read_huge_res:?}"
    );

    // 保留 fs.read / fs.edit 对含 NUL 的合法 UTF-8 文件的原有行为。
    let read_nul = request(
        id("read-nul"),
        &digest,
        "work",
        "read",
        json!({"path":"nul.txt","missing_ok":null}),
    );
    let read_nul_res = run_exec(&mut stream, req_id, read_nul);
    req_id += 1;
    assert!(
        matches!(
            &read_nul_res,
            ExecuteOutcome::Succeeded { content, .. } if content == &json!("hello\0world")
        ),
        "fs.read 应照常读取含 NUL 的合法 UTF-8 文件，实际：{read_nul_res:?}"
    );

    let edit_nul = request(
        id("edit-nul"),
        &digest,
        "work",
        "edit",
        json!({"path":"nul.txt","old":"hello","new":"hi","all":null}),
    );
    let edit_nul_res = run_exec(&mut stream, req_id, edit_nul);
    req_id += 1;
    assert!(
        matches!(
            &edit_nul_res,
            ExecuteOutcome::Succeeded {
                content: Value::Null,
                ..
            }
        ),
        "fs.edit 应照常编辑含 NUL 的合法 UTF-8 文件，实际：{edit_nul_res:?}"
    );
    assert_eq!(std::fs::read(work.join("nul.txt")).unwrap(), b"hi\0world");

    let search_nul = request(
        id("search-nul"),
        &digest,
        "work",
        "search",
        json!({"pattern":"hi","glob":"nul.txt"}),
    );
    let search_nul_res = run_exec(&mut stream, req_id, search_nul);
    req_id += 1;
    assert!(
        matches!(
            &search_nul_res,
            ExecuteOutcome::Succeeded { content, .. } if content == &json!([])
        ),
        "fs.search 应跳过含 NUL 的 nul.txt，实际：{search_nul_res:?}"
    );

    // fs.read 对第 9000 字节处的非法 UTF-8 须报告文件绝对字节偏移 9000。
    let read_offset = request(
        id("read-offset"),
        &digest,
        "work",
        "read",
        json!({"path":"offset.bin","missing_ok":null}),
    );
    let read_offset_res = run_exec(&mut stream, req_id, read_offset);
    assert!(
        matches!(
            &read_offset_res,
            ExecuteOutcome::Failed { error, .. }
                if error.code == "ToolError" && error.message.contains("index 9000")
        ),
        "fs.read 应报告绝对字节偏移 index 9000，实际：{read_offset_res:?}"
    );
}
