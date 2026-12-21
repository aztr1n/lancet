// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! LANCET `fs.search` API 工具组件。

wit_bindgen::generate!({
    world: "fs-search",
    path: "wit",
    generate_all,
});

use exports::lancet::fs_search::fs::{Guest, SearchHit};
use lancet::host::handles::ReadDir;

struct FsSearch;

impl Guest for FsSearch {
    fn search(
        dir: &ReadDir,
        pattern: String,
        glob: Option<String>,
    ) -> Result<Vec<SearchHit>, String> {
        // 未显式指定 `.git` 路径段时跳过 `.git/` 目录，避免全仓搜索撞到版本库元数据。
        let skip_git = glob
            .as_deref()
            .is_none_or(|pat| !pat.split('/').any(|seg| seg == ".git"));
        let hits = dir.search(&pattern, glob.as_deref(), skip_git)?;
        Ok(hits
            .into_iter()
            .map(|hit| SearchHit {
                path: hit.path,
                line_no: hit.line_no,
                text: hit.text,
            })
            .collect())
    }
}

export!(FsSearch);
