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
    let mut binary = vec![b'a'; 9000];
    binary.push(0xff);
    std::fs::write(work.join("binary"), &binary).unwrap();
    std::fs::write(work.join("nul.bin"), b"hello\0world").unwrap();
    for (name, mib) in [("sparse-127.bin", 127u64), ("sparse-129.bin", 129)] {
        std::fs::File::create(work.join(name))
            .unwrap()
            .set_len(mib * 1024 * 1024)
            .unwrap();
    }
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
            Ok(json!("第一行\nhello")),
        ),
        (
            "list",
            json!({"path":"absent","missing_ok":true}),
            Ok(Value::Null),
        ),
        (
            "search",
            json!({"pattern":"hello","glob":null}),
            Ok(json!([
                {"path":".gitignore","line_no":1,"text":"hello"},
                {"path":"a","line_no":2,"text":"hello"},
                {"path":"crates/sub/lib.rs","line_no":1,"text":"pub fn hello() {}"},
                {"path":"link","line_no":2,"text":"hello"}
            ])),
        ),
        (
            "search",
            json!({"pattern":"hello","glob":"crates/**"}),
            Ok(json!([
                {"path":"crates/sub/lib.rs","line_no":1,"text":"pub fn hello() {}"}
            ])),
        ),
        (
            "search",
            json!({"pattern":"hello","glob":"binary"}),
            Ok(json!([])),
        ),
        (
            "search",
            json!({"pattern":"hello","glob":".git/**"}),
            Ok(json!([
                {"path":".git/config","line_no":1,"text":"hello"}
            ])),
        ),
        (
            "read",
            json!({"path":"nul.bin","missing_ok":null}),
            Ok(json!("hello\0world")),
        ),
        (
            "edit",
            json!({"path":"nul.bin","old":"hello","new":"hi","all":null}),
            Ok(Value::Null),
        ),
        (
            "search",
            json!({"pattern":"hi","glob":"nul.bin"}),
            Ok(json!([])),
        ),
        ("read", json!({"path":"escape","missing_ok":true}), Err("")),
        (
            "read",
            json!({"path":"binary","missing_ok":true}),
            Err("index 9000"),
        ),
        (
            "read",
            json!({"path":"sparse-129.bin","missing_ok":null}),
            Err("超过单次读取上限"),
        ),
        ("search", json!({"pattern":"[","glob":null}), Err("")),
    ]
    .into_iter()
    .enumerate()
    {
        let req = request(id(&i.to_string()), &digest, "work", method, args);
        let result = run_exec(&mut stream, i as u64 + 3, req);
        match expected {
            Ok(value) => {
                assert!(
                    matches!(&result, ExecuteOutcome::Succeeded { content, .. } if content == &value),
                    "用例 {i}（{method}）期望成功并匹配 {value}，实际：{result:?}"
                )
            }
            Err(needle) => assert!(
                matches!(
                    &result,
                    ExecuteOutcome::Failed { error, .. }
                        if error.code == "ToolError" && error.message.contains(needle)
                ),
                "用例 {i}（{method}）期望含 `{needle}` 的 ToolError，实际：{result:?}"
            ),
        }
    }
    assert_eq!(std::fs::read(work.join("nul.bin")).unwrap(), b"hi\0world");
}
