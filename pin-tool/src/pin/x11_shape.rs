//! X11 / XWayland 上的贴图形状区域：洞透明 + 鼠标穿透。
//!
//! Windows 用 `SetWindowRgn` 同时裁剪绘制与命中；X11 上分两层：
//! - 有合成器时 ARGB 透明负责视觉，只需改 **ShapeInput**（命中测试）；
//! - 无合成器（Deepin 虚拟机等 `Compositing=false`）时窗口背景不透明，
//!   必须同时改 **ShapeBounding** 把洞从窗口形状里真正剪掉，否则洞里露出
//!   窗口的深色底，看起来仍是黑色。
//!
//! 因此这里按 [`should_clip_bounding`] 决定是否维护 ShapeBounding：有合成器
//! 时完全不碰它（Ubuntu/XWayland 实测曾恢复整窗后合成器仍缓存旧洞裁剪，切回
//! 棋盘蒙版洞仍透明）；只有无合成器才同时维护 ShapeBounding 与 ShapeInput。
//! ShapeInput 在菜单打开期间临时恢复整窗命中（保持既有菜单交互）。
//!
//! 约束：
//! - 只在 X11/XWayland 下可用（原生 Wayland 无按像素输入区域协议）；
//! - `pin_backend=auto` 在 Wayland 会话下本来就走 XWayland（子进程移除
//!   `WAYLAND_DISPLAY`），所以默认贴图就能用这个能力；
//! - 输入区域按「客户区物理像素」设置，缩放/窗口尺寸变化后要重设。

use x11rb::connection::Connection;
use x11rb::protocol::shape::{ConnectionExt as ShapeExt, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt as XprotoExt, PropMode, Rectangle, StackMode,
};

use super::PIN_WINDOW_TITLE;

/// 贴图窗口的 X11 输入区域句柄。
pub(super) struct X11Shaper {
    connection: x11rb::rust_connection::RustConnection,
    window: u32,
    /// 上一次应用的客户区尺寸；变化时即使洞没变也要重设。
    applied_size: Option<(i32, i32)>,
    /// 是否需要用 ShapeBounding 裁剪视觉区域。
    ///
    /// 有合成器时 ARGB 透明负责视觉，只需 ShapeInput；若同时改 ShapeBounding，
    /// Ubuntu/XWayland 的合成器在从洞恢复整窗后可能仍沿用缓存的旧裁剪，导致
    /// 切回棋盘蒙版后洞仍透出桌面（实测）。无合成器时才需要 ShapeBounding。
    clip_bounding: bool,
    /// 当前是否已对视觉区域（ShapeBounding）挖洞。
    bounding_holes: bool,
    /// 当前是否已对命中区域（ShapeInput）挖洞。
    input_holes: bool,
}

/// 是否需要 ShapeBounding 裁剪视觉区域。
///
/// 只有透明窗口不可用（无合成器的 X11）时才需要；有合成器的 ARGB 窗口不能
/// 碰 ShapeBounding，否则 XWayland 合成器可能缓存旧洞裁剪，切回蒙版仍透明。
pub(super) fn should_clip_bounding(transparent_backend: bool) -> bool {
    !transparent_backend
}

impl X11Shaper {
    /// 连接 DISPLAY 并找到本进程的贴图窗口。
    ///
    /// 找不到窗口返回 `None`（原生 Wayland 会话里 `DISPLAY` 可能不可用，
    /// 或窗口尚未映射）；调用方每帧重试即可。
    pub(super) fn new(window_id: Option<u32>, clip_bounding: bool) -> Option<Self> {
        let connection = x11rb::connect(None).ok()?.0;
        // 优先用 eframe 给出的真实窗口 id（多张贴图时不会串窗）；
        // 拿不到（罕见的句柄类型）再退回按标题扫描。
        let window = window_id.or_else(|| find_pin_window(&connection))?;
        crate::debug_log!("pin/x11: shaper 绑定窗口 0x{window:x}");
        Some(Self {
            connection,
            window,
            applied_size: None,
            clip_bounding,
            bounding_holes: false,
            input_holes: false,
        })
    }

    /// 应用（或恢复）洞区域。
    ///
    /// `clear_active` 表示当前处于「透明 + 鼠标穿透」；`input_holes` 为
    /// false 时只保持视觉形状（菜单打开期间临时让命中返回整窗）。
    /// `client` 是窗口客户区物理像素尺寸。
    pub(super) fn apply(
        &mut self,
        holes: &[[i32; 4]],
        client: (i32, i32),
        clear_active: bool,
        input_holes: bool,
    ) {
        let (w, h) = client;
        if w <= 0 || h <= 0 {
            return;
        }
        let size_changed = self.applied_size != Some(client);
        if !clear_active || holes.is_empty() {
            if self.clip_bounding && (self.bounding_holes || self.applied_size != Some(client)) {
                self.restore(SK::BOUNDING);
                self.bounding_holes = false;
            }
            if self.input_holes || size_changed {
                self.restore(SK::INPUT);
                self.input_holes = false;
            }
            self.applied_size = Some(client);
            // 退出形状模式时也必须 flush：x11rb 会把 ShapeMask 缓存在连接里，
            // 不 flush 的话恢复请求永远不发给 X server，棋盘蒙版看起来“没反应”。
            let _ = self.connection.flush();
            return;
        }
        if self.clip_bounding && (size_changed || !self.bounding_holes) {
            if self.set_holes(SK::BOUNDING, holes, client) {
                self.bounding_holes = true;
            } else {
                // 失败时恢复默认形状，避免窗口半裁剪或永久缺一块。
                self.restore(SK::BOUNDING);
                self.bounding_holes = false;
            }
        }
        if input_holes {
            if size_changed || !self.input_holes {
                if self.set_holes(SK::INPUT, holes, client) {
                    self.input_holes = true;
                } else {
                    self.restore(SK::INPUT);
                    self.input_holes = false;
                }
            }
        } else if self.input_holes || size_changed {
            self.restore(SK::INPUT);
            self.input_holes = false;
        }
        self.applied_size = Some(client);
        let _ = self.connection.flush();
    }

    /// 先设为整窗，再逐个减去洞；两步都成功才算生效。
    fn set_holes(&self, sk: SK, holes: &[[i32; 4]], client: (i32, i32)) -> bool {
        let (w, h) = client;
        let full = [Rectangle {
            x: 0,
            y: 0,
            width: w as u16,
            height: h as u16,
        }];
        if self
            .connection
            .shape_rectangles(
                SO::SET,
                sk,
                x11rb::protocol::xproto::ClipOrdering::UNSORTED,
                self.window,
                0,
                0,
                &full,
            )
            .is_err()
        {
            return false;
        }
        let rects: Vec<Rectangle> = holes
            .iter()
            .map(|[x, y, hw, hh]| Rectangle {
                x: (*x).clamp(0, w) as i16,
                y: (*y).clamp(0, h) as i16,
                width: (*hw).clamp(0, w) as u16,
                height: (*hh).clamp(0, h) as u16,
            })
            .collect();
        self.connection
            .shape_rectangles(
                SO::SUBTRACT,
                sk,
                x11rb::protocol::xproto::ClipOrdering::UNSORTED,
                self.window,
                0,
                0,
                &rects,
            )
            .is_ok()
    }

    fn restore(&self, sk: SK) {
        let _ = self
            .connection
            .shape_mask(SO::SET, sk, self.window, 0, 0, x11rb::NONE);
    }
}

/// 菜单窗口识别：进程归属一致，且几何尺寸在菜单尺寸 ±8 物理像素内。
///
/// 菜单是 eframe 的 deferred viewport，实测标题不会落到 WM_NAME
/// （xwininfo 显示 unnamed），因此只能靠几何尺寸区分。但**尺寸远不足以
/// 唯一识别**：root 下随时可能有其它程序尺寸相近的窗口（对话框、输入法
/// 候选窗、其它贴图进程等）。所以必须同时校验 `_NET_WM_PID`，否则会把
/// `WM_TRANSIENT_FOR` 写到无关窗口上，或把无关窗口提到最上层。
///
/// `window_pid` 为 `None`（属性缺失 / 读取失败 / 类型不符）时一律不匹配：
/// 宁可本次不动，也不能误改别人的窗口。
fn menu_window_matches(
    window_pid: Option<u32>,
    geom: (u16, u16),
    want_pid: u32,
    want: (i32, i32),
) -> bool {
    if window_pid != Some(want_pid) {
        return false;
    }
    let (want_w, want_h) = want;
    (geom.0 as i32 - want_w).abs() <= 8 && (geom.1 as i32 - want_h).abs() <= 8
}

/// 读取窗口的 `_NET_WM_PID`。
///
/// 返回 `None` 表示属性缺失、读取失败，或值不是单个 32 位整数。`get_property`
/// 指定了 CARDINAL 类型：属性类型不符时服务器返回 format=0、value 为空，
/// 因此下面的 `format != 32` 同时覆盖了「类型不对」的情况。
///
/// 值的字节序是连接自身的字节序（x11rb 新建连接即本机字节序），故用
/// `from_ne_bytes` 解析。
fn window_pid(connection: &x11rb::rust_connection::RustConnection, window: u32) -> Option<u32> {
    let atom = connection
        .intern_atom(false, b"_NET_WM_PID")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let reply = connection
        .get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    if reply.format != 32 {
        return None;
    }
    let bytes: [u8; 4] = reply.value.get(..4)?.try_into().ok()?;
    Some(u32::from_ne_bytes(bytes))
}

/// 菜单窗口首次可见后：标记为贴图窗口的 transient 并显式置顶。
///
/// 两件事必须在**同一个已验证窗口**上完成：菜单是 deferred viewport，
/// 首次可见前后 root 的子窗口列表会变（新窗口映射、旧窗口销毁/重排）。
/// 若像以前那样各自 `connect` + `query_tree` 一次，两次枚举可能各选中
/// 不同窗口——一次给 A 写 transient、一次把 B 抬起来，菜单本身仍被贴图
/// 压住，而无关窗口被误改。这里只枚举一次、只校验一次，transient 与
/// raise 都作用在同一个 `window` 句柄上。
///
/// `pin` 是本进程的贴图窗口句柄；拿不到时无法写 `WM_TRANSIENT_FOR`，
/// 直接放弃（不猜测、不误改其它窗口）。
/// 返回 `true` 表示已经找到并处理了菜单窗口；`false` 时调用方可以过几帧重试
/// （菜单首次可见后的尺寸/映射需要几帧才稳定）。
pub(super) fn attach_menu(pin: Option<u32>, size: (i32, i32)) -> bool {
    let Some(pin) = pin else { return false };
    let Ok((connection, screen_num)) = x11rb::connect(None) else {
        return false;
    };
    let root = connection.setup().roots[screen_num].root;
    let Ok(cookie) = connection.query_tree(root) else {
        return false;
    };
    let Ok(reply) = cookie.reply() else {
        return false;
    };
    let want_pid = std::process::id();
    for &window in &reply.children {
        if window == pin {
            continue;
        }
        let Ok(geom_cookie) = connection.get_geometry(window) else {
            continue;
        };
        let Ok(geom) = geom_cookie.reply() else {
            continue;
        };
        let pid = window_pid(&connection, window);
        if !menu_window_matches(pid, (geom.width, geom.height), want_pid, size) {
            continue;
        }
        // X11 的窗口管理器会把 transient 子窗口排在父窗口之上，这是比
        // `_NET_WM_STATE_ABOVE` 堆叠顺序更可靠的「菜单压住贴图」机制。
        let data = pin.to_ne_bytes();
        let _ = connection.change_property(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            32,
            1,
            &data,
        );
        // 两个窗口同为 always-on-top 时堆叠顺序不可靠，仍需显式 raise。
        let _ = connection.configure_window(
            window,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        );
        let _ = connection.flush();
        crate::debug_log!("pin/x11: 菜单窗口 0x{window:x} 设为 transient(pin=0x{pin:x}) 并置顶");
        return true;
    }
    false
}

/// 遍历整棵窗口树、按窗口标题找到贴图主窗口（仅在 eframe 没给句柄时兜底）。
///
/// 为什么走整棵树而不是只看 root 子窗口：WM 可能把窗口 reparent 到 frame 下，
/// 直接枚举 root 子窗口会漏掉真正的客户区窗口。
///
/// 标题之外还必须校验 `_NET_WM_PID` 是本进程、且窗口已映射可见：标题是本程序
/// 写死的 `PIN_WINDOW_TITLE`，多实例并存时只按标题会选中另一个 pin-tool 进程
/// 的窗口，把 ShapeInput 写到别人的窗上。
fn find_pin_window(connection: &x11rb::rust_connection::RustConnection) -> Option<u32> {
    let root = connection.setup().roots.first()?.root;
    let mut stack = vec![root];
    while let Some(window) = stack.pop() {
        if let Ok(title) = get_window_title(connection, window) {
            if title == PIN_WINDOW_TITLE
                && window_pid(connection, window) == Some(std::process::id())
                && window_is_viewable(connection, window)
            {
                return Some(window);
            }
        }
        if let Ok(cookie) = connection.query_tree(window) {
            if let Ok(reply) = cookie.reply() {
                stack.extend(reply.children);
            }
        }
    }
    None
}

fn get_window_title(
    connection: &x11rb::rust_connection::RustConnection,
    window: u32,
) -> Result<String, x11rb::errors::ReplyError> {
    let atom = connection
        .intern_atom(false, b"_NET_WM_NAME")
        .map_err(x11rb::errors::ReplyError::from)?
        .reply()?
        .atom;
    let reply = connection
        .get_property(
            false,
            window,
            atom,
            // winit 把 `_NET_WM_NAME` 写成 UTF8_STRING；按 STRING 请求时类型
            // 不匹配，X11 会返回空值，标题就永远匹配不到。
            x11rb::protocol::xproto::AtomEnum::ANY,
            0,
            1024,
        )
        .map_err(x11rb::errors::ReplyError::from)?
        .reply()?;
    Ok(String::from_utf8_lossy(&reply.value).into_owned())
}

/// 窗口当前是否已映射可见。
fn window_is_viewable(connection: &x11rb::rust_connection::RustConnection, window: u32) -> bool {
    connection
        .get_window_attributes(window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|attrs| attrs.map_state == x11rb::protocol::xproto::MapState::VIEWABLE)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::{menu_window_matches, should_clip_bounding};

    #[test]
    fn bounding_clip_is_only_for_opaque_backends() {
        // 有合成器的 X11/XWayland 只改 ShapeInput；无合成器才需要 ShapeBounding。
        assert!(!should_clip_bounding(true));
        assert!(should_clip_bounding(false));
    }

    const PID: u32 = 4242;
    const WANT: (i32, i32) = (300, 200);

    #[test]
    fn matches_same_pid_and_exact_size() {
        assert!(menu_window_matches(Some(PID), (300, 200), PID, WANT));
    }

    #[test]
    fn matches_size_tolerance_boundary() {
        // ±8 是边界，仍算匹配。
        assert!(menu_window_matches(Some(PID), (292, 192), PID, WANT));
        assert!(menu_window_matches(Some(PID), (308, 208), PID, WANT));
        // 只差一个方向也算匹配。
        assert!(menu_window_matches(Some(PID), (292, 200), PID, WANT));
        assert!(menu_window_matches(Some(PID), (300, 208), PID, WANT));
    }

    #[test]
    fn rejects_size_outside_tolerance() {
        assert!(!menu_window_matches(Some(PID), (291, 200), PID, WANT));
        assert!(!menu_window_matches(Some(PID), (309, 200), PID, WANT));
        assert!(!menu_window_matches(Some(PID), (300, 191), PID, WANT));
        assert!(!menu_window_matches(Some(PID), (300, 209), PID, WANT));
    }

    #[test]
    fn rejects_other_process() {
        assert!(!menu_window_matches(Some(PID + 1), (300, 200), PID, WANT));
        assert!(!menu_window_matches(Some(1), (300, 200), PID, WANT));
    }

    #[test]
    fn rejects_missing_pid() {
        // 属性缺失 / 读取失败 / 类型不符都归为 None：宁可不动也不误改。
        assert!(!menu_window_matches(None, (300, 200), PID, WANT));
        assert!(!menu_window_matches(None, (0, 0), PID, WANT));
    }
}
