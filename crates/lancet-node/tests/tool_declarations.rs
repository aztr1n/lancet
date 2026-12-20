// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

#[path = "../build/declaration.rs"]
mod declaration;
use lancet_node::{decl, tools::embedded_artifacts};
use lattice_cxp::{ReturnType, Ty};
use wasm_encoder::{ComponentSection as _, CustomSection, Encode as _};
use wit_component::{ComponentEncoder, StringEncoding, dummy_module, embed_component_metadata};
use wit_parser::{ManglingAndAbi, Resolve};

const HOST_WIT: &str = include_str!("../wit/lancet-host/host.wit");

fn parse_with_host(tool_wit: &str) -> (Resolve, wit_parser::PackageId, wit_parser::WorldId) {
    let mut resolve = Resolve::default();
    resolve
        .push_str("host.wit", HOST_WIT)
        .expect("解析宿主 WIT 失败");
    let pkg = resolve
        .push_str("tool.wit", tool_wit)
        .expect("解析测试工具 WIT 失败");
    let world = resolve
        .select_world(&[pkg], None)
        .expect("选择测试工具 world 失败");
    (resolve, pkg, world)
}

fn build_dummy_component(resolve: &Resolve, world: wit_parser::WorldId) -> Vec<u8> {
    let mut module = dummy_module(resolve, world, ManglingAndAbi::Standard32);
    embed_component_metadata(&mut module, resolve, world, StringEncoding::UTF8)
        .expect("嵌入组件元数据失败");
    ComponentEncoder::default()
        .module(&module)
        .expect("加载核心模块失败")
        .validate(true)
        .encode()
        .expect("编码虚拟组件失败")
}

fn pack_from_resolve(
    resolve: &Resolve,
    pkg: wit_parser::PackageId,
    world: wit_parser::WorldId,
) -> Vec<u8> {
    let mut comp = build_dummy_component(resolve, world);
    let wit_pkg = wit_component::encode(resolve, pkg).expect("编码 WIT 包失败");
    CustomSection {
        name: declaration::WIT_SECTION.into(),
        data: wit_pkg.into(),
    }
    .append_to_component(&mut comp);
    comp
}

fn build_packed_dummy(comp_wit: &str, doc_wit: &str) -> Vec<u8> {
    let (comp_resolve, _, comp_world) = parse_with_host(comp_wit);
    let mut component = build_dummy_component(&comp_resolve, comp_world);

    let (doc_resolve, doc_pkg, _) = parse_with_host(doc_wit);
    let wit_pkg_bytes = wit_component::encode(&doc_resolve, doc_pkg).expect("编码 WIT 包失败");
    let section = CustomSection {
        name: declaration::WIT_SECTION.into(),
        data: wit_pkg_bytes.into(),
    };
    section.append_to_component(&mut component);
    component
}

#[test]
fn rejects_foreign_and_incompatible_host_imports() {
    let foreign_wasi = {
        let mut resolve = Resolve::default();
        resolve
            .push_str(
                "wasi.wit",
                r#"
                package wasi:cli@0.2.0;
                interface environment {
                    get-environment: func() -> list<tuple<string, string>>;
                }
                "#,
            )
            .unwrap();
        let pkg = resolve
            .push_str(
                "tool.wit",
                r#"
                package test:bad-wasi@0.1.0;
                interface api {
                    ping: func() -> string;
                }
                world tool {
                    import wasi:cli/environment@0.2.0;
                    export api;
                }
                "#,
            )
            .unwrap();
        let world = resolve.select_world(&[pkg], None).unwrap();
        pack_from_resolve(&resolve, pkg, world)
    };

    let incompatible_host = {
        let mut resolve = Resolve::default();
        resolve
            .push_str(
                "stale-host.wit",
                r#"
                package lancet:host@0.1.0;
                interface handles {
                    resource read-dir {
                        read: func(path: string) -> result<list<u8>, string>;
                    }
                }
                "#,
            )
            .unwrap();
        let pkg = resolve
            .push_str(
                "tool.wit",
                r#"
                package test:stale@0.1.0;
                interface api {
                    use lancet:host/handles@0.1.0.{read-dir};
                    read-one: func(dir: borrow<read-dir>, path: string) -> result<string, string>;
                }
                world tool {
                    import lancet:host/handles@0.1.0;
                    export api;
                }
                "#,
            )
            .unwrap();
        let world = resolve.select_world(&[pkg], None).unwrap();
        pack_from_resolve(&resolve, pkg, world)
    };

    for (name, bytes, expected_needle) in [
        ("导入外部接口", foreign_wasi, "wasi:cli/environment@0.2.0"),
        ("宿主方法签名不兼容", incompatible_host, "read-dir"),
    ] {
        let err = declaration::load_tool_declarations(name, &bytes)
            .expect_err(&format!("用例 `{name}` 应被拒绝"));
        let msg = format!("{err:#}");
        assert!(
            msg.contains(expected_needle),
            "用例 `{name}` 错误信息应写明 `{expected_needle}`，实际：{msg}"
        );
    }

    // 仅导入宿主接口子集（只含 read-dir 及其 read 方法）时应通过。
    let subset_wit = r#"
        package test:subset@0.1.0;
        interface api {
            use lancet:host/handles@0.1.0.{read-dir};
            /// 只读取单个文件。
            read-one: func(dir: borrow<read-dir>, path: string) -> result<option<string>, string>;
        }
        world tool {
            import lancet:host/handles@0.1.0;
            export api;
        }
    "#;
    let subset_bytes = {
        let mut resolve = Resolve::default();
        resolve
            .push_str(
                "subset-host.wit",
                r#"
                package lancet:host@0.1.0;
                interface handles {
                    enum nul-policy {
                        allow,
                        reject,
                    }
                    variant read-error {
                        non-utf8(string),
                        contains-nul,
                        other(string),
                    }
                    resource read-dir {
                        read: func(path: string, nul-policy: nul-policy) -> result<option<string>, read-error>;
                    }
                }
                "#,
            )
            .unwrap();
        let pkg = resolve.push_str("tool.wit", subset_wit).unwrap();
        let world = resolve.select_world(&[pkg], None).unwrap();
        pack_from_resolve(&resolve, pkg, world)
    };
    let subset_decls = declaration::load_tool_declarations("subset", &subset_bytes)
        .expect("仅导入宿主接口子集应允许通过");
    assert_eq!(subset_decls.len(), 1);
    assert_eq!(subset_decls[0].method, "read_one");
}

#[test]
fn rejects_missing_wit_section() {
    let wit = r#"
        package test:no-wit@0.1.0;
        interface api {
            use lancet:host/handles@0.1.0.{read-dir};
            read-one: func(dir: borrow<read-dir>, path: string) -> result<string, string>;
        }
        world tool {
            import lancet:host/handles@0.1.0;
            export api;
        }
    "#;
    let (resolve, pkg, world) = parse_with_host(wit);
    let wit_pkg = wit_component::encode(&resolve, pkg).unwrap();

    // 1. 完全没有 lancet:wit 段。
    let without_section = build_dummy_component(&resolve, world);
    let err_missing = declaration::load_tool_declarations("no-section", &without_section)
        .expect_err("缺少 lancet:wit 段的组件应被拒绝");
    let msg_missing = format!("{err_missing:#}");
    assert!(
        msg_missing.contains("缺少顶层") && msg_missing.contains(declaration::WIT_SECTION),
        "错误信息应写明缺少顶层 `lancet:wit` 段：{msg_missing}"
    );

    // 2. 只有嵌套核心模块里存在同名段。
    let nested_only = {
        let mut module = dummy_module(&resolve, world, ManglingAndAbi::Standard32);
        embed_component_metadata(&mut module, &resolve, world, StringEncoding::UTF8).unwrap();
        let sec = CustomSection {
            name: declaration::WIT_SECTION.into(),
            data: wit_pkg.into(),
        };
        module.push(wasm_encoder::Section::id(&sec));
        sec.encode(&mut module);
        ComponentEncoder::default()
            .module(&module)
            .unwrap()
            .validate(true)
            .encode()
            .unwrap()
    };
    let err_nested = declaration::load_tool_declarations("nested-only", &nested_only)
        .expect_err("只有嵌套核心模块存在 lancet:wit 段的组件应被拒绝");
    let msg_nested = format!("{err_nested:#}");
    assert!(
        msg_nested.contains("缺少顶层") && msg_nested.contains(declaration::WIT_SECTION),
        "错误信息应写明缺少顶层 `lancet:wit` 段：{msg_nested}"
    );
}

#[test]
fn rejects_mismatched_documented_exports() {
    let base_wit = r#"
        package acme:sample@0.1.0;
        interface tool {
            use lancet:host/handles@0.1.0.{read-dir};
            record hit {
                path: string,
                line: u32,
            }
            search: func(dir: borrow<read-dir>, query: string) -> result<list<hit>, string>;
            ping: func(dir: borrow<read-dir>) -> result<_, string>;
        }
        world sample {
            import lancet:host/handles@0.1.0;
            export tool;
        }
    "#;

    let mismatch_cases = [
        (
            "参数类型不同",
            r#"
            package acme:sample@0.1.0;
            interface tool {
                use lancet:host/handles@0.1.0.{read-dir};
                record hit {
                    path: string,
                    line: u32,
                }
                search: func(dir: borrow<read-dir>, query: u32) -> result<list<hit>, string>;
                ping: func(dir: borrow<read-dir>) -> result<_, string>;
            }
            world sample {
                import lancet:host/handles@0.1.0;
                export tool;
            }
            "#,
            "query",
        ),
        (
            "参数名不同",
            r#"
            package acme:sample@0.1.0;
            interface tool {
                use lancet:host/handles@0.1.0.{read-dir};
                record hit {
                    path: string,
                    line: u32,
                }
                search: func(dir: borrow<read-dir>, needle: string) -> result<list<hit>, string>;
                ping: func(dir: borrow<read-dir>) -> result<_, string>;
            }
            world sample {
                import lancet:host/handles@0.1.0;
                export tool;
            }
            "#,
            "needle",
        ),
        (
            "少一个函数",
            r#"
            package acme:sample@0.1.0;
            interface tool {
                use lancet:host/handles@0.1.0.{read-dir};
                record hit {
                    path: string,
                    line: u32,
                }
                search: func(dir: borrow<read-dir>, query: string) -> result<list<hit>, string>;
            }
            world sample {
                import lancet:host/handles@0.1.0;
                export tool;
            }
            "#,
            "ping",
        ),
        (
            "记录字段不同",
            r#"
            package acme:sample@0.1.0;
            interface tool {
                use lancet:host/handles@0.1.0.{read-dir};
                record hit {
                    path: string,
                    row: u32,
                }
                search: func(dir: borrow<read-dir>, query: string) -> result<list<hit>, string>;
                ping: func(dir: borrow<read-dir>) -> result<_, string>;
            }
            world sample {
                import lancet:host/handles@0.1.0;
                export tool;
            }
            "#,
            "row",
        ),
    ];

    for (name, doc_wit, expected_diff) in mismatch_cases {
        let bytes = build_packed_dummy(base_wit, doc_wit);
        let err = declaration::load_tool_declarations(name, &bytes)
            .expect_err(&format!("用例 `{name}` 应被拒绝"));
        let msg = format!("{err:#}");
        assert!(
            msg.contains(expected_diff),
            "用例 `{name}` 报错应写明差异 `{expected_diff}`，实际：{msg}"
        );
    }

    // 经 use 引入的宿主记录不同：组件使用真实 HOST_WIT，lancet:wit 副本里 entry.is-dir 改为 u32。
    let host_use_wit = r#"
        package acme:host-use@0.1.0;
        interface tool {
            use lancet:host/handles@0.1.0.{read-dir, entry};
            list-items: func(dir: borrow<read-dir>, path: string) -> result<list<entry>, string>;
        }
        world sample {
            import lancet:host/handles@0.1.0;
            export tool;
        }
    "#;
    let host_use_bytes = {
        let (comp_resolve, _, comp_world) = parse_with_host(host_use_wit);
        let mut comp = build_dummy_component(&comp_resolve, comp_world);

        let mut doc_resolve = Resolve::default();
        let stale_host_wit = HOST_WIT.replacen("is-dir: bool", "is-dir: u32", 1);
        doc_resolve.push_str("host.wit", &stale_host_wit).unwrap();
        let doc_pkg = doc_resolve.push_str("tool.wit", host_use_wit).unwrap();
        let wit_pkg_bytes = wit_component::encode(&doc_resolve, doc_pkg).unwrap();
        CustomSection {
            name: declaration::WIT_SECTION.into(),
            data: wit_pkg_bytes.into(),
        }
        .append_to_component(&mut comp);
        comp
    };
    let host_use_err = declaration::load_tool_declarations("stale-use-record", &host_use_bytes)
        .expect_err("经 use 引入的过期宿主记录定义应被拒绝");
    let host_use_msg = format!("{host_use_err:#}");
    assert!(
        host_use_msg.contains("is-dir"),
        "过期宿主记录报错应写明差异 `is-dir`，实际：{host_use_msg}"
    );

    // 只改注释：签名相同，应保留原文。
    let updated_docs_wit = r#"
        package acme:sample@0.1.0;
        interface tool {
            use lancet:host/handles@0.1.0.{read-dir};
            /// 更新后的匹配记录说明。
            record hit {
                /// 文件相对路径。
                path: string,
                /// 命中行号。
                line: u32,
            }
            /// 更新后的搜索函数说明。
            search: func(dir: borrow<read-dir>, query: string) -> result<list<hit>, string>;
            /// 连通性探测，路径 C:\tmp，标记 "ok"
            ping: func(dir: borrow<read-dir>) -> result<_, string>;
        }
        world sample {
            import lancet:host/handles@0.1.0;
            export tool;
        }
    "#;
    let ok_bytes = build_packed_dummy(base_wit, updated_docs_wit);
    let decls = declaration::load_tool_declarations("docs-only", &ok_bytes)
        .expect("仅改动 WIT 注释时应通过签名核对");
    let search_decl = decls
        .iter()
        .find(|d| d.method == "search")
        .expect("应包含 tool.search");
    assert_eq!(
        search_decl.docs.as_deref().map(str::trim),
        Some("更新后的搜索函数说明。")
    );

    assert_eq!(
        decls
            .iter()
            .find(|d| d.method == "ping")
            .unwrap()
            .docs
            .as_deref(),
        Some(r#"连通性探测，路径 C:\tmp，标记 "ok""#)
    );
}

fn product_tool(method: &str) -> decl::ToolDecl {
    embedded_artifacts()
        .into_iter()
        .flat_map(|a| a.decls)
        .find(|tool| tool.method == method)
        .unwrap_or_else(|| panic!("缺少产品工具 {method}"))
}

#[test]
fn search_record_preserves_types_and_docs() {
    let search = product_tool("search");
    let [hit] = search.records.as_slice() else {
        panic!("搜索工具应声明一条记录类型");
    };
    assert_eq!(hit.name, "SearchHit");
    assert_eq!(hit.docs.as_deref(), Some("文本搜索命中记录。"));
    let line = hit.fields.iter().find(|f| f.name == "line_no").unwrap();
    assert_eq!(line.ty, Ty::Int);
    assert!(line.docs.as_ref().unwrap().contains("命中行号"));
    assert_eq!(
        search.returns,
        ReturnType::Result {
            ok: Some(Ty::List(Box::new(Ty::Record(hit.name.clone()))))
        }
    );
}

fn sample(params: &str) -> anyhow::Result<Vec<decl::ToolDecl>> {
    let wit = format!(
        "package test:sample; interface tool {{ use lancet:host/handles@0.1.0.{{read-dir}}; type path = string; get-item: func({params}) -> result<path,string>; }} world sample {{ import lancet:host/handles@0.1.0; export tool; }}"
    );
    let (resolve, pkg, world) = parse_with_host(&wit);
    declaration::load_tool_declarations("sample", &pack_from_resolve(&resolve, pkg, world))
}
#[test]
fn handle_position_and_identifiers() {
    let tools = sample("rel-path: path, dir: borrow<read-dir>, limit: option<u32>").unwrap();
    let tool = &tools[0];
    assert_eq!(tool.method, "get_item");
    assert_eq!(tool.handle_param_index, 1);
    assert_eq!(tool.params[0].name, "rel_path");
    assert_eq!(tool.params[0].ty, Ty::String);
}
#[test]
fn rejects_invalid_parameters() {
    for (params, reason) in [
        ("p: string", "缺少"),
        ("d: borrow<read-dir>, other: borrow<read-dir>", "多个"),
        ("d: own<read-dir>", "borrow"),
        ("d: borrow<read-dir>, a: list<borrow<read-dir>>", "顶层"),
        ("d: borrow<read-dir>, a: char", "char"),
        ("d: borrow<read-dir>, a: option<option<u8>>", "嵌套"),
        ("d: borrow<read-dir>, a: option<u8>, b: bool", "末尾"),
    ] {
        let err = sample(params).unwrap_err().to_string();
        assert!(err.contains(reason), "{params}：{err}");
    }
}
#[test]
fn rejects_method_and_record_conflicts_across_components() {
    let mut pipe = product_tool("pipe");
    pipe.records[0].docs = Some("冲突的记录说明".into());
    assert!(
        declaration::check_tool_conflicts(&[product_tool("run"), pipe])
            .unwrap_err()
            .to_string()
            .contains("ProcOutput")
    );
    let mut write = product_tool("write");
    write.method = "read".into();
    assert!(
        declaration::check_tool_conflicts(&[product_tool("read"), write])
            .unwrap_err()
            .to_string()
            .contains("WriteDir")
    );
}
