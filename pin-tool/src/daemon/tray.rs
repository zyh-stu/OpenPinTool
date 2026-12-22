//! 系统托盘（StatusNotifierItem）：自绘图标、菜单、宿主就绪后的重试。

use anyhow::{Context, Result};
use std::sync::mpsc::Sender;

use super::Command;

#[cfg(target_os = "linux")]
fn start_tray(tx: Sender<Command>) -> Result<ksni::blocking::Handle<Tray>> {
    use ksni::blocking::TrayMethods;

    // `assume_sni_available(true)`：宿主（GNOME 的 AppIndicator 扩展）还没挂上总线时
    // 也算“启动成功”，由 ksni 自己监听 `org.kde.StatusNotifierWatcher` 的
    // NameOwnerChanged，宿主一出现就注册、宿主消失后再出现会自动重新注册。
    // 这样用户中途启停扩展时不需要重启 daemon，也就不会再出现“扩展开着但图标没了”。
    Tray { tx }
        .assume_sni_available(true)
        .spawn()
        .context("无法注册系统托盘（需要 StatusNotifierItem 宿主）")
}

/// 启动托盘，并在遇到**硬性** D-Bus 错误时短暂重试。
///
/// 宿主缺失不再算失败（见 `start_tray` 的 `assume_sni_available`），所以这里只为
/// 「会话总线刚起来、名字服务暂时不可用」这类瞬时错误兜底；正常登录时几乎总是一次成功。
pub(super) fn spawn_tray_when_ready(tx: Sender<Command>) {
    std::thread::Builder::new()
        .name("pin-tool-tray".into())
        .spawn(move || {
            for attempt in 0..15 {
                match start_tray(tx.clone()) {
                    Ok(handle) => {
                        // Handle 一旦 drop 就会移除托盘项，所以线程必须一直持有它。
                        let _keep_alive = handle;
                        loop {
                            std::thread::sleep(std::time::Duration::from_secs(3600));
                        }
                    }
                    Err(err) => {
                        if attempt == 0 {
                            eprintln!("pin-tool: 等待系统托盘宿主…（{err:#}）");
                        }
                        std::thread::sleep(std::time::Duration::from_secs(2));
                    }
                }
            }
            eprintln!("pin-tool: 系统托盘不可用；全局热键仍生效，结束守护进程请用 kill");
        })
        .ok();
}

/// 托盘图标：与 exe、窗口图标共用 `brand` 的同一张母版。
///
/// SNI 规定的像素格式是 ARGB32（网络字节序，即 A,R,G,B），所以这里把
/// `brand::rgba` 的通道旋转一位，而不是再维护一份绘制代码。
fn tray_icons() -> Vec<ksni::Icon> {
    [32, 64]
        .into_iter()
        .map(|size| ksni::Icon {
            width: size,
            height: size,
            // ksni 的尺寸是 i32，brand 用 u32；这里只有 32/64 两个正数常量。
            data: crate::brand::argb(size as u32),
        })
        .collect()
}

struct Tray {
    tx: Sender<Command>,
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "pin-tool".into()
    }

    fn title(&self) -> String {
        "Pin Tool".into()
    }

    fn icon_name(&self) -> String {
        // 使用自绘图标，避免主题里的通用截图/三点图标。
        String::new()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        tray_icons()
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.tx.send(Command::Snip);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{MenuItem, StandardItem};
        let send = |tx: Sender<Command>, cmd: Command| {
            Box::new(move |_: &mut Tray| {
                let _ = tx.send(cmd);
            }) as Box<dyn Fn(&mut Tray) + Send>
        };
        vec![
            StandardItem {
                // 热键现在可在首选项里改绑，托盘无法得知当前绑定（Wayland 由
                // portal 决定），因此不再写死 “(F1)/(F3)” 提示，避免误导。
                label: "截图".into(),
                activate: send(self.tx.clone(), Command::Snip),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "贴图".into(),
                activate: send(self.tx.clone(), Command::Paste),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "剪贴板历史".into(),
                activate: send(self.tx.clone(), Command::ClipboardHistory),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "首选项…".into(),
                activate: send(self.tx.clone(), Command::Preferences),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "打开配置目录".into(),
                activate: Box::new(|_| {
                    if let Some(dir) = crate::config::config_path().parent() {
                        // 统一走 open_path（工单 10a 遗留）：与首选项同一条路径，
                        // 能在找不到默认程序时拿到失败信息，而不是静默丢一个
                        // spawn 错误；这里在托盘服务线程里等待打开器返回，
                        // xdg-open 正常派发后立即退出，不会卡住菜单。
                        if let Err(err) = crate::open_path::open_path(dir) {
                            crate::debug_log!("tray: 打开配置目录失败: {err:#}");
                        }
                    }
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "退出".into(),
                activate: send(self.tx.clone(), Command::Quit),
                ..Default::default()
            }
            .into(),
        ]
    }
}

#[cfg(test)]
mod tests {
    /// 托盘图标必须是 ARGB32 的正方形，且含不透明像素（不然托盘上是空的）。
    #[test]
    fn tray_icon_draws_pixels() {
        let icons = super::tray_icons();
        assert_eq!(icons.len(), 2);
        for icon in icons {
            assert_eq!(icon.data.len(), (icon.width * icon.height * 4) as usize);
            let opaque = icon.data.chunks(4).filter(|pixel| pixel[0] > 0).count();
            assert!(opaque > 50, "icon looks empty: {opaque} pixels");
        }
    }
}
