// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! LANCET `fs.read` API 工具组件。

wit_bindgen::generate!({
    world: "fs-read",
    path: "wit",
    generate_all,
});

use exports::lancet::fs_read::fs::Guest;
use lancet::host::handles::{NulPolicy, ReadDir, ReadError};

struct FsRead;

impl Guest for FsRead {
    fn read(
        dir: &ReadDir,
        path: String,
        missing_ok: Option<bool>,
    ) -> Result<Option<String>, String> {
        match dir.read(&path, NulPolicy::Allow) {
            Ok(Some(content)) => Ok(Some(content)),
            Ok(None) if missing_ok == Some(true) => Ok(None),
            Ok(None) => Err(format!("文件不存在：{path}")),
            Err(ReadError::NonUtf8(msg) | ReadError::Other(msg)) => Err(msg),
            Err(ReadError::ContainsNul) => Err(format!("文件 `{path}` 包含 NUL 字节，不是纯文本")),
        }
    }
}

export!(FsRead);
