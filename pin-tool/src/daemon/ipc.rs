//! 守护进程的本地命令通道。
//!
//! GNOME 自定义快捷键只能执行一条命令，不能像 portal 那样直接给进程发事件。
//! 这里在 `$XDG_RUNTIME_DIR/pin-tool/daemon.sock` 上开一个 Unix socket，
//! `pin-tool trigger snip|paste` 把动作转给已经在运行的守护进程，从而保留
//! 单实例、F1 唤起当前截图、F3 在截图时贴图这些行为。
//!
//! 安全边界：`XDG_RUNTIME_DIR` 本身是 0700，socket 再设为 0600；协议只接受
//! 固定动作，不执行任意命令。socket 路径不接受外部输入，避免 shell 注入。

use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Duration;

use super::protocol::Request;
use super::Command;

/// socket 路径。与锁文件、热键状态文件同在运行时目录。
pub(crate) fn socket_path() -> PathBuf {
    crate::config::runtime_dir().join("daemon.sock")
}

/// 监听器的生存期守卫：退出时删除 socket，避免下次启动连到死文件。
pub(crate) struct ListenerGuard {
    path: PathBuf,
}

impl Drop for ListenerGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 启动监听线程。失败只应影响 `trigger` 命令，不影响托盘和热键本身，
/// 因此调用方可以记录日志后继续运行。
pub(crate) fn start(tx: Sender<Command>) -> Result<ListenerGuard> {
    start_at(&socket_path(), tx)
}

fn start_at(path: &Path, tx: Sender<Command>) -> Result<ListenerGuard> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("无法创建运行时目录 {}", parent.display()))?;
    }

    // 上次异常退出可能留下 socket 文件。先探测是否仍有进程在监听：
    // 能连上说明另一个实例在跑（锁文件应已阻止），不能盲目删除。
    if path.exists() {
        match UnixStream::connect(path) {
            Ok(_) => bail!("命令通道已被占用：{}", path.display()),
            Err(_) => {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    let listener =
        UnixListener::bind(path).with_context(|| format!("无法监听命令通道 {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("无法设置命令通道权限 {}", path.display()))?;

    let path = path.to_path_buf();
    std::thread::Builder::new()
        .name("pin-tool-ipc".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let tx = tx.clone();
                // 每个连接派生短命线程（工单 09-2）：accept 循环必须立刻回来接
                // 下一个客户端。曾经是单线程顺序处理——一个连上不写数据的客户端
                // 会占满 2 秒读超时，期间 gnome-custom 快捷键触发的 `trigger`
                // 全部排队，表现为「按 F1 没反应」。
                // 读超时、64 字节上限、白名单解析都保持在 `read_trigger` 里不变。
                std::thread::Builder::new()
                    .name("pin-tool-ipc-conn".into())
                    .spawn(move || {
                        if let Some(trigger) = read_trigger(stream) {
                            // 主循环已退出时 send 失败；连接线程到此为止即可，
                            // 监听线程随进程一起结束（socket 由 ListenerGuard 删除）。
                            let _ = tx.send(trigger.command());
                        }
                    })
                    .ok();
            }
        })
        .context("无法启动命令通道线程")?;

    Ok(ListenerGuard { path })
}

/// 读取一条动作；超时、超长、未知内容都静默丢弃。
fn read_trigger(stream: UnixStream) -> Option<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut buffer = String::new();
    // 限制读取量：协议只有 `snip\n` / `paste\n`，不接受大块输入。
    // 超时/连接异常时 read_to_string 返回 Err，但已经读到的内容仍在 buffer 里：
    // 客户端写完请求却不关连接时，不能把一条完整请求一起丢掉。
    let _ = stream.take(64).read_to_string(&mut buffer);
    Request::parse(&buffer)
}

/// 客户端入口：把一个动作发给正在运行的守护进程。
pub(crate) fn trigger(trigger: Request) -> Result<()> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path).with_context(|| {
        format!(
            "无法连接守护进程（{}）；请确认 `pin-tool daemon` 正在运行",
            path.display()
        )
    })?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .context("无法设置命令通道写超时")?;
    stream
        .write_all(format!("{}\n", trigger.as_str()).as_bytes())
        .context("无法写入命令通道")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn parses_only_the_two_documented_actions() {
        assert_eq!(Request::parse("snip\n"), Some(Request::Snip));
        assert_eq!(Request::parse(" paste \n"), Some(Request::Paste));
        assert_eq!(Request::parse("quit"), None);
        assert_eq!(Request::parse("snip\npaste"), None);
    }

    #[test]
    fn listener_forwards_a_trigger_and_the_socket_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let (tx, rx) = mpsc::channel();

        let guard = start_at(&path, tx).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o600,
            "命令通道只允许当前用户访问"
        );

        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(b"snip\n").unwrap();
        drop(client);

        let command = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(command, Command::Snip));

        drop(guard);
        assert!(!path.exists(), "退出后必须删除 socket");
    }

    #[test]
    fn a_silent_client_does_not_block_later_triggers() {
        // 工单 09-2 的回归测试：修复前 accept 是单线程顺序处理，
        // 这个连上不写的客户端会占满 2 秒读超时，后面的 trigger 收不到。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let (tx, rx) = mpsc::channel();

        let guard = start_at(&path, tx).unwrap();
        // 占位客户端：连上但不发任何数据，一直挂着。
        let _silent = UnixStream::connect(&path).unwrap();

        // 真实 `trigger()` 写完就让流随作用域结束而关闭（EOF 是协议的一部分，
        // `read_to_string` 靠它确认「这条请求写完了」），这里照真实时序来。
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(b"paste\n").unwrap();
        drop(client);

        let started = std::time::Instant::now();
        let command = rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(command, Command::Paste));
        // 静默客户端的 2 秒读超时还在跑，第二个请求也必须在毫秒级送达。
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "第二个请求被静默客户端阻塞了 {}ms",
            started.elapsed().as_millis()
        );

        drop(guard);
    }
}
