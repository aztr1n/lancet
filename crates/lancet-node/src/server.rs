// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! Unix 域套接字服务、连接内多路复用分派与断连取消。

use std::io;
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::{
    calls::{Ledger, Operation},
    execute, skills, state,
};
use anyhow::Context as _;
use lancet_node::{dispatch::Dispatcher, read_dir::HostDir};
use lattice_cxp::{
    CXP_VERSION, Capabilities, Catalog, DescribeOk, Frame, NodeName, Request, Response,
    node_socket_path, read_frame, write_frame,
};
use rustix::fs::{FlockOperation, Mode, OFlags};

/// 连接线程共享的节点服务状态。
pub struct NodeView {
    pub node_id: String,
    pub capabilities: Capabilities,
    pub catalog: Catalog,
    pub skill_dirs: Vec<(HostDir, bool)>,
    pub dispatcher: Dispatcher,
    pub ledger: Ledger,
}

/// 同名节点共用锁文件，只有持锁者才能清理残留套接字。
pub fn serve(home: &Path, name: &NodeName, view: NodeView) -> anyhow::Result<()> {
    let sock_path = node_socket_path(home, name);
    state::create_private_dir(&home.join(".lattice"))?;
    state::create_private_dir(sock_path.parent().expect("套接字有上级目录"))?;
    let lock_path = sock_path.with_extension("lock");
    let lock = rustix::fs::open(
        &lock_path,
        OFlags::CREATE | OFlags::RDWR | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .with_context(|| format!("打开节点锁 {} 失败", lock_path.display()))?;
    rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive).with_context(|| {
        format!(
            "无法取得节点 {} 的独占锁 {}",
            name.as_str(),
            lock_path.display()
        )
    })?;
    remove_stale_socket(&sock_path)?;
    let staging_path = sock_path.with_extension("tmp");
    remove_stale_socket(&staging_path)?;
    let listener = UnixListener::bind(&staging_path)
        .with_context(|| format!("无法绑定临时 Unix 域套接字：{}", staging_path.display()))?;
    if let Err(err) =
        std::fs::set_permissions(&staging_path, std::fs::Permissions::from_mode(0o600))
    {
        let _ = std::fs::remove_file(&staging_path);
        return Err(err).with_context(|| {
            format!(
                "无法设置 Unix 域套接字权限为 0600：{}",
                staging_path.display()
            )
        });
    }
    // 发布前先收紧为 0600，避免在 chmod 窗口内暴露宽松权限的套接字。
    if let Err(err) = std::fs::rename(&staging_path, &sock_path) {
        let _ = std::fs::remove_file(&staging_path);
        return Err(err).with_context(|| {
            format!(
                "无法发布 Unix 域套接字 {} -> {}",
                staging_path.display(),
                sock_path.display()
            )
        });
    }
    let shared = Arc::new(view);
    let mut next_conn_id = 1u64;

    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let conn_id = next_conn_id;
                next_conn_id += 1;
                let shared = Arc::clone(&shared);
                if let Err(err) = std::thread::Builder::new().spawn(move || {
                    handle_connection(stream, conn_id, &shared);
                }) {
                    eprintln!("警告：无法创建连接处理线程：{err}");
                }
            }
            Err(err) => {
                eprintln!("警告：接受套接字连接失败：{err}");
            }
        }
    }
    Ok(())
}

fn remove_stale_socket(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("无法删除旧的套接字文件：{}", path.display())),
    }
}

fn is_authorized_peer(stream: &UnixStream) -> bool {
    match rustix::net::sockopt::socket_peercred(stream) {
        Ok(cred) => cred.uid == rustix::process::geteuid(),
        Err(_) => false,
    }
}

fn handle_connection(mut stream: UnixStream, conn_id: u64, shared: &Arc<NodeView>) {
    if !is_authorized_peer(&stream) {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }
    let Ok(Some(first)) = read_frame::<_, Request>(&mut stream) else {
        return;
    };
    let Request::Hello { supported_versions } = first.message else {
        return;
    };
    if !supported_versions.contains(&CXP_VERSION) {
        let _ = write_frame(
            &mut stream,
            &Frame {
                request_id: first.request_id,
                message: Response::HelloUnsupported {
                    supported_versions: vec![CXP_VERSION],
                },
            },
        );
        return;
    }

    let hello_ok = Frame {
        request_id: first.request_id,
        message: Response::HelloOk {
            version: CXP_VERSION,
            node_id: shared.node_id.clone(),
            capabilities: shared.capabilities,
        },
    };
    if write_frame(&mut stream, &hello_ok).is_err() {
        return;
    }

    let Ok(writer_stream) = stream.try_clone() else {
        return;
    };
    let writer = Arc::new(Mutex::new(writer_stream));

    while let Ok(Some(frame)) = read_frame::<_, Request>(&mut stream) {
        let received_at = Instant::now();
        if !dispatch_request(frame, received_at, conn_id, shared, &writer) {
            break;
        }
    }

    shared.ledger.cancel_connection(conn_id);
    // 立即关闭底层双向套接字，避免执行线程尚持有写端克隆时读端未及时感知断开。
    let _ = stream.shutdown(Shutdown::Both);
}

fn dispatch_request(
    frame: Frame<Request>,
    received_at: Instant,
    conn_id: u64,
    shared: &Arc<NodeView>,
    writer: &Arc<Mutex<UnixStream>>,
) -> bool {
    match frame.message {
        // 握手后再次收到 hello：关闭连接，不回复。
        Request::Hello { .. } => false,
        Request::Describe => write_reply(
            writer,
            frame.request_id,
            Response::DescribeOk(DescribeOk::new(
                shared.catalog.clone(),
                skills::scan(&shared.skill_dirs),
            )),
        ),
        Request::Cancel { call_id } => {
            shared.ledger.cancel(&call_id);
            write_reply(writer, frame.request_id, Response::CancelOk)
        }
        Request::Receipt { call_id } => {
            let lookup = shared.ledger.query_receipt(&call_id);
            write_reply(writer, frame.request_id, Response::ReceiptResult { lookup })
        }
        Request::Execute {
            call_id,
            catalog_digest,
            handle,
            method,
            arguments,
            remaining_ms,
            output_limit,
        } => {
            let operation = Operation {
                call_id,
                catalog_digest,
                handle,
                method,
            };
            match shared
                .ledger
                .admit_execute(conn_id, operation, shared.catalog.digest(), |op| {
                    shared
                        .dispatcher
                        .prepare_call(&op.handle, &op.method, &arguments, output_limit)
                }) {
                Ok(admitted) => {
                    let deadline = received_at + Duration::from_millis(remaining_ms);
                    let shared_bg = Arc::clone(shared);
                    let writer_bg = Arc::clone(writer);
                    let request_id = frame.request_id;
                    if let Err(err) = std::thread::Builder::new()
                        .name(format!("tool-exec-{conn_id}-{request_id}"))
                        .spawn(move || {
                            let response =
                                execute::run_admitted(admitted, deadline, &shared_bg.ledger);
                            write_reply(&writer_bg, request_id, response);
                        })
                    {
                        crate::calls::fatal_error(
                            anyhow::Error::new(err).context("无法创建执行线程"),
                        );
                    }
                    true
                }
                Err((code, message)) => write_reply(
                    writer,
                    frame.request_id,
                    Response::Rejected { code, message },
                ),
            }
        }
    }
}

fn write_reply(writer: &Mutex<UnixStream>, request_id: u64, message: Response) -> bool {
    let mut guard = writer.lock().expect("套接字写锁不应中毒");
    write_frame(
        &mut *guard,
        &Frame {
            request_id,
            message,
        },
    )
    .is_ok()
}
