//! 显示缩放与时间戳：与抓屏本身无关，单独成模块便于复用与测试。

/// GNOME Wayland 的缩放来源（按优先级）：
/// 1. Mutter `DisplayConfig.GetCurrentState` 的 `logical_monitors` 实际缩放；
/// 2. `~/.config/monitors.xml` 的当前配置；
/// 3. xcap 报的第一台显示器缩放。
///
/// 只对 GNOME Wayland 生效：X11 下这些值可能残留自上一次 Wayland 会话，套用会让
/// 贴图窗口缩小/放大到非 1:1；其它桌面（KDE 等）没有 Mutter 的接口与 monitors.xml，
/// 多一次注定失败的子进程调用只会拖慢贴图启动。
pub fn display_scale() -> f32 {
    #[cfg(target_os = "linux")]
    if crate::platform::is_wayland() && crate::platform::is_gnome() {
        match gdbus_current_state() {
            Ok(text) => match display_config::current_scale(&text) {
                Some(scale) => return scale,
                // 解析不出值（没有 active 逻辑监视器 / 文本不完整）时必须继续回退，
                // 不能像旧实现那样「值看起来合理就提前返回」，否则 monitors.xml
                // 永远走不到，多屏/分数缩放会拿到模式的 preferred_scale。
                None => crate::debug_log!(
                    "display: GetCurrentState 没有可用的 logical_monitors 缩放，回退 monitors.xml"
                ),
            },
            Err(err) => {
                crate::debug_log!(
                    "display: gdbus GetCurrentState 失败（{err:#}），回退 monitors.xml"
                )
            }
        }

        if let Some(dir) = dirs::config_dir() {
            match std::fs::read_to_string(dir.join("monitors.xml")) {
                Ok(xml) => match monitors_xml::scale(&xml) {
                    Some(scale) => return scale,
                    None => crate::debug_log!("display: monitors.xml 没有可用缩放，回退 xcap"),
                },
                Err(err) => {
                    crate::debug_log!("display: 读取 monitors.xml 失败（{err}），回退 xcap")
                }
            }
        }
    }
    primary_scale()
}

/// 调用 Mutter 取显示状态，返回 gdbus 打印的 GVariant 文本。
///
/// 显式超时：这段代码在贴图/粘贴的同步启动路径上，gdbus 在 D-Bus 或合成器
/// 卡住时会一直等。`--timeout` 只约束 D-Bus 方法调用，进程本身还可能卡在
/// 建连/启动阶段，所以再加一层进程级截止时间，超时直接 kill。
#[cfg(target_os = "linux")]
fn gdbus_current_state() -> anyhow::Result<String> {
    use anyhow::{bail, Context};

    /// D-Bus 方法调用的上限（秒），gdbus 的 `--timeout` 只接受整数秒。
    const CALL_TIMEOUT_SECS: u32 = 2;

    let call_timeout = CALL_TIMEOUT_SECS.to_string();
    // 进程级截止时间由共享 helper 保证（它还会并发读走 stdout/stderr，
    // 不会因为输出超过管道容量而死锁）。
    let out = crate::platform::run_command_bounded(
        "gdbus",
        &[
            "call",
            "--session",
            "--timeout",
            &call_timeout,
            "--dest",
            "org.gnome.Mutter.DisplayConfig",
            "--object-path",
            "/org/gnome/Mutter/DisplayConfig",
            "--method",
            "org.gnome.Mutter.DisplayConfig.GetCurrentState",
        ],
        std::time::Duration::from_secs(3),
    )
    .context("无法执行 gdbus GetCurrentState")?;
    if !out.status.success() {
        bail!(
            "gdbus 退出失败（{:?}）：{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `~/.config/monitors.xml` 的缩放解析。
///
/// 单独成模块并允许在非 Linux 平台编译：逻辑是纯字符串处理，真实调用方只有
/// Linux Wayland；让测试在任意平台都能跑，才能覆盖「多份 configuration /
/// 非 active 显示器 / 非法 scale」这些基线。
///
/// 为什么不能「取第一个 `<scale>`」：monitors.xml 会长期保留多份
/// `<configuration>`（换过显示器、切换过布局、跑过 X11 会话都留档），每份里
/// 还可能有多台显示器。读第一份/第一台会拿到过期布局的缩放，覆盖层与贴图就会
/// 整体缩放错误，且改配置也修不好。
#[cfg(any(target_os = "linux", test))]
mod monitors_xml {
    /// 合理缩放区间。
    ///
    /// 小于 0.5 或大于 5 倍的显示缩放现实中不存在，出现这种值只可能是过期配置、
    /// 别的显示器条目或文件损坏；沿用 gdbus 分支同一区间，避免把异常值当真理。
    const MIN_SCALE: f32 = 0.5;
    const MAX_SCALE: f32 = 5.0;

    pub(super) fn plausible_scale(value: f32) -> bool {
        (MIN_SCALE..=MAX_SCALE).contains(&value)
    }

    /// 取当前生效配置的缩放；解析不出合法值时返回 `None`，由调用方回退 xcap。
    pub(super) fn scale(xml: &str) -> Option<f32> {
        let configs = blocks(xml, "configuration");
        if configs.is_empty() {
            return None;
        }

        // 第一轮：只认显式标了 `is-active` 的显示器块。这是 DisplayConfig 的
        // 运行时字段，部分版本/第三方工具写出的 monitors.xml 会带上；带了就最准。
        for config in &configs {
            for monitor in monitor_blocks(config) {
                if active_flag(monitor) == Some(true) {
                    if let Some(scale) = monitor_scale(monitor) {
                        return Some(scale);
                    }
                }
            }
        }

        // 第二轮：Wayland 会话的当前布局是 `logical`。带 `physical`（或没有
        // layoutmode，见下一轮）的配置通常是旧会话残留，先跳过。
        for config in configs.iter().filter(|config| is_logical_layout(config)) {
            if let Some(scale) = first_usable_scale(config) {
                return Some(scale);
            }
        }

        // 第三轮：很旧的 monitors.xml 没有 layoutmode，只能退回第一份配置。
        // 此时无法区分新旧，至少仍然过滤掉显式 `is-active=no` 与非法 scale。
        configs.iter().find_map(|config| first_usable_scale(config))
    }

    fn first_usable_scale(config: &str) -> Option<f32> {
        monitor_blocks(config)
            .into_iter()
            .filter(|monitor| active_flag(monitor) != Some(false))
            .find_map(monitor_scale)
    }

    /// `<logicalmonitor>` 才是带 `<scale>` 的那层（Wayland/新版布局）；
    /// 只有它不存在时（老版本把 scale 写在 `<monitor>` 上）才退回 `<monitor>`。
    fn monitor_blocks(config: &str) -> Vec<&str> {
        let logical = blocks(config, "logicalmonitor");
        if logical.is_empty() {
            blocks(config, "monitor")
        } else {
            logical
        }
    }

    fn is_logical_layout(config: &str) -> bool {
        xml_text(config, "layoutmode").map(|mode| mode.trim() == "logical") == Some(true)
    }

    /// `Some(true/false)` 表示块里有 `is-active`；`None` 表示这个版本不写它。
    fn active_flag(block: &str) -> Option<bool> {
        let value = xml_text(block, "is-active")?;
        Some(matches!(value.trim(), "yes" | "true" | "1"))
    }

    fn monitor_scale(block: &str) -> Option<f32> {
        let value = xml_text(block, "scale")?.trim().parse::<f32>().ok()?;
        plausible_scale(value).then_some(value)
    }

    /// 取 `<tag>` 第一次出现的内容。
    fn xml_text<'a>(block: &'a str, tag: &str) -> Option<&'a str> {
        blocks(block, tag).into_iter().next()
    }

    /// 取出所有 `<tag …>…</tag>` 之间的内容。
    ///
    /// 手写扫描而不是引入 XML 依赖：这里只需要读几个扁平标签，monitors.xml 由
    /// Mutter 生成，不会有同名嵌套。标签名后必须紧跟 `>`、`/` 或空白，
    /// 否则 `<monitors>` 会被误当成 `<monitor>`。
    fn blocks<'a>(text: &'a str, tag: &str) -> Vec<&'a str> {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        let mut out = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find(&open) {
            let after = &rest[start + open.len()..];
            if !after.starts_with(|c: char| c == '>' || c == '/' || c.is_whitespace()) {
                // 只是同前缀的另一个标签（`<monitors>` / `<monitorspec>`）。
                rest = after;
                continue;
            }
            let Some(gt) = after.find('>') else { break };
            let body = &after[gt + 1..];
            let Some(end) = body.find(&close) else { break };
            out.push(&body[..end]);
            rest = &body[end + close.len()..];
        }
        out
    }
}

/// `org.gnome.Mutter.DisplayConfig.GetCurrentState` 的文本解析。
///
/// 与 `monitors_xml` 一样，纯字符串处理，允许在非 Linux 平台编译，让「单屏
/// 100%–200%、双屏不同缩放、非 active 配置、字段缺失」这些基线在任意平台都能测。
///
/// 为什么读 `logical_monitors`：它的签名是 `a(iiduba(ssss)a{sv})`，第 3 项
/// `d` 就是该逻辑监视器**实际生效**的缩放。旧实现读的是 monitor 的 mode 元组
/// `(s i i d d as a{sv})` 里的 `preferred_scale`（第 5 项），那是该分辨率模式的
/// 优选缩放，不是用户设置的值；分数缩放或多屏不同缩放时两者可以完全不同。
#[cfg(any(target_os = "linux", test))]
mod display_config {
    use super::monitors_xml::plausible_scale;

    /// 取当前生效的缩放；解析不出合法值时返回 `None`，由调用方继续回退。
    ///
    /// 多显示器时取 `primary`（逻辑监视器第 5 项）那台的缩放：虚拟屏原点与
    /// XWayland 的坐标基准都来自主屏，贴图启动时只能用一个标量。没有 primary
    /// 标记（或 primary 的字段不可用）时退回第一台。
    pub(super) fn current_scale(text: &str) -> Option<f32> {
        // 顶层是 `(uint32 version, monitors, logical_monitors, properties)`。
        let elements = split_fields(group_body(text, '(', ')')?);
        let logical = group_body(elements.get(2)?, '[', ']')?;

        let mut first_usable = None;
        for monitor in split_fields(logical) {
            let Some(body) = group_body(monitor, '(', ')') else {
                continue;
            };
            let fields = split_fields(body);
            // 至少要有 x、y、scale 三个字段才能判断这是逻辑监视器。
            let Some(scale) = fields.get(2).and_then(|f| f.trim().parse::<f32>().ok()) else {
                continue;
            };
            if !plausible_scale(scale) {
                continue;
            }
            if fields.get(4).map(|f| f.trim() == "true") == Some(true) {
                return Some(scale);
            }
            first_usable.get_or_insert(scale);
        }
        first_usable
    }

    /// 取第一组 `open`/`close` 包围的内容；字符串里的括号与逗号不参与计数。
    ///
    /// 输入可能带 GVariant 类型注解（如 `@a(iiduba(ssss)a{sv}) [...]`），
    /// 注解里有 `(` 但没有 `[`，所以「第一个 open」就是目标的起始。
    fn group_body(text: &str, open: char, close: char) -> Option<&str> {
        let start = text.find(open)?;
        let mut depth = 0usize;
        let mut in_str = false;
        let mut escaped = false;
        for (offset, ch) in text[start..].char_indices() {
            if in_str {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '\'' {
                    in_str = false;
                }
                continue;
            }
            match ch {
                '\'' => in_str = true,
                // 用 `c if c == open` 而不是字面量：调用方决定配对的是哪一对括号。
                c if c == open => depth += 1,
                c if c == close => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(&text[start + 1..start + offset]);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// 按顶层逗号拆分字段：括号/方括号/花括号与单引号字符串内部的逗号不算。
    fn split_fields(text: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut start = 0usize;
        let mut depth = 0i32;
        let mut in_str = false;
        let mut escaped = false;
        for (offset, ch) in text.char_indices() {
            if in_str {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '\'' {
                    in_str = false;
                }
                continue;
            }
            match ch {
                '\'' => in_str = true,
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    out.push(text[start..offset].trim());
                    start = offset + 1;
                }
                _ => {}
            }
        }
        out.push(text[start..].trim());
        out
    }
}

fn primary_scale() -> f32 {
    let scale = xcap::Monitor::all()
        .ok()
        .and_then(|m| m.first().and_then(|m| m.scale_factor().ok()))
        .unwrap_or(1.0);
    // 与 gdbus / monitors.xml 两条来源同一区间：异常的 Xft.dpi 可能给出
    // 巨大或接近 0 的缩放，采用它会把贴图窗口缩成一条缝。
    if (0.5..=5.0).contains(&scale) {
        scale
    } else {
        1.0
    }
}

/// 本地时间戳文件名（`PinTool_YYYY-MM-DD_HH-MM-SS.png`）。
///
/// 文件名是给用户看的，必须是本地时间：Windows 上没有 `localtime_r`，
/// 统一走 [`crate::logging::local_now`]（Windows 内部是 `GetLocalTime`）。
/// 早期这里直接用 epoch 秒推 UTC，东八区凌晨保存的截图文件名会差一天。
pub fn timestamp_name() -> String {
    if let Some((y, mo, d, h, mi, s)) = crate::logging::local_now() {
        return format!("PinTool_{y:04}-{mo:02}-{d:02}_{h:02}-{mi:02}-{s:02}.png");
    }

    // 拿不到本地时间（极罕见）时退回 UTC：文件名至少要稳定、不 panic。
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = now / 86_400;
    let secs = now % 86_400;
    let (y, m, d) = civil_from_days(days as i64);
    format!(
        "PinTool_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}.png",
        y,
        m,
        d,
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 文件名必须用本地时间：用 UTC 会让东八区凌晨的截图文件名差一天。
    #[test]
    fn timestamp_name_uses_local_time() {
        let before = crate::logging::local_now();
        let name = timestamp_name();
        let after = crate::logging::local_now();

        let matches = |parts: Option<(i32, u32, u32, u32, u32, u32)>| {
            parts
                .map(|(y, mo, d, h, mi, _s)| {
                    name.starts_with(&format!("PinTool_{y:04}-{mo:02}-{d:02}_{h:02}-{mi:02}-"))
                })
                .unwrap_or(false)
        };
        assert!(matches(before) || matches(after), "{name} 应与本地时间一致");
    }

    /// 多份 `<configuration>` 时只认显式 active 的显示器块：
    /// 旧配置里的 `2` 是过期布局，采用它会让覆盖层整体缩放错误。
    #[test]
    fn monitors_xml_prefers_active_monitor_block() {
        let xml = r#"<monitors version="2">
  <configuration>
    <layoutmode>logical</layoutmode>
    <logicalmonitor>
      <scale>2</scale>
      <monitor><monitorspec><connector>HDMI-1</connector></monitorspec></monitor>
    </logicalmonitor>
  </configuration>
  <configuration>
    <layoutmode>logical</layoutmode>
    <logicalmonitor>
      <scale>1.25</scale>
      <monitor><monitorspec><connector>eDP-1</connector></monitorspec></monitor>
      <is-active>yes</is-active>
    </logicalmonitor>
  </configuration>
</monitors>"#;
        assert_eq!(monitors_xml::scale(xml), Some(1.25));
    }

    /// 同一份配置里有多台显示器时，`is-active=no` 的条目必须跳过。
    #[test]
    fn monitors_xml_skips_inactive_monitor() {
        let xml = r#"<monitors version="2">
  <configuration>
    <logicalmonitor><scale>3</scale><is-active>no</is-active></logicalmonitor>
    <logicalmonitor><scale>1.5</scale><is-active>yes</is-active></logicalmonitor>
  </configuration>
</monitors>"#;
        assert_eq!(monitors_xml::scale(xml), Some(1.5));
    }

    /// 非法 scale（`0.1`、`99`、非数字）不能采用，否则窗口被压成一条缝。
    #[test]
    fn monitors_xml_rejects_implausible_scale() {
        let single = |scale: &str| {
            format!(
                "<monitors><configuration><logicalmonitor><scale>{scale}</scale>\
                 </logicalmonitor></configuration></monitors>"
            )
        };
        assert_eq!(monitors_xml::scale(&single("0.1")), None);
        assert_eq!(monitors_xml::scale(&single("99")), None);
        assert_eq!(monitors_xml::scale(&single("abc")), None);
        // 区间边界本身是合法值。
        assert_eq!(monitors_xml::scale(&single("0.5")), Some(0.5));
        assert_eq!(monitors_xml::scale(&single("5.0")), Some(5.0));
    }

    /// 没有 `is-active` 时优先 Wayland 的 `logical` 布局，跳过旧的物理布局配置。
    #[test]
    fn monitors_xml_skips_stale_physical_layout() {
        let xml = r#"<monitors version="2">
  <configuration>
    <layoutmode>physical</layoutmode>
    <logicalmonitor><scale>2</scale></logicalmonitor>
  </configuration>
  <configuration>
    <layoutmode>logical</layoutmode>
    <logicalmonitor><scale>1.25</scale></logicalmonitor>
  </configuration>
</monitors>"#;
        assert_eq!(monitors_xml::scale(xml), Some(1.25));
    }

    /// 很旧的 monitors.xml 把 scale 直接写在 `<monitor>` 上，没有 logicalmonitor。
    #[test]
    fn monitors_xml_supports_old_monitor_blocks() {
        let xml = r#"<monitors version="1">
  <configuration>
    <monitor>
      <connector>eDP-1</connector>
      <scale>1.5</scale>
    </monitor>
  </configuration>
</monitors>"#;
        assert_eq!(monitors_xml::scale(xml), Some(1.5));
    }

    /// 损坏/无关的 XML 要安静返回 `None`，交给 xcap 回退，不能 panic。
    #[test]
    fn monitors_xml_without_usable_configuration_is_none() {
        assert_eq!(monitors_xml::scale(""), None);
        assert_eq!(
            monitors_xml::scale(r#"<monitors version="2"></monitors>"#),
            None
        );
        assert_eq!(
            monitors_xml::scale("<configuration><logicalmonitor><scale>1.25</scale>"),
            None,
            "没有闭合标签的截断文件不能误读"
        );
    }

    /// 与 gdbus 输出同形的 `GetCurrentState` 文本。
    ///
    /// monitors 里的 current mode 故意给出 `preferred_scale = 1.666…`（与逻辑
    /// 缩放不同），用来证明解析取的是 `logical_monitors`，不是旧的 `fields[4]`。
    fn display_state(logical_monitors: &str) -> String {
        format!(
            "(uint32 1, \
             [(('DP-1', 'DEL', 'DELL U2720Q', 'ABC123'), \
               [('3840x2160@60.000', 3840, 2160, 60.0, 1.6666666269302368, [1.0, 1.25], \
                 {{'is-current': <true>, 'is-preferred': <true>}})], \
               {{'is-builtin': <false>, 'display-name': <'Dell, Inc. 27\"'>, 'is-for-lease': <false>}})], \
             [{logical_monitors}], \
             {{'layout-mode': <uint32 1>, 'supports-changing-layout-mode': <true>}})"
        )
    }

    /// 一个逻辑监视器元组：`(iiduba(ssss)a{sv})` 的实际顺序。
    fn logical_monitor(x: i32, y: i32, scale: &str, primary: bool, connector: &str) -> String {
        format!(
            "({x}, {y}, {scale}, uint32 0, {primary}, \
             [('{connector}', 'DEL', 'DELL U2720Q', 'ABC123')], @a{{sv}} {{}})"
        )
    }

    /// 单屏 100% / 125% / 150% / 200%：取 logical_monitors 第 3 项的实际缩放。
    #[test]
    fn display_config_reads_logical_monitor_scale() {
        for scale in ["1.0", "1.25", "1.5", "2.0"] {
            let text = display_state(&logical_monitor(0, 0, scale, true, "DP-1"));
            assert_eq!(
                display_config::current_scale(&text),
                scale.parse::<f32>().ok(),
                "screen scale {scale}"
            );
        }
    }

    /// 回归：mode 元组的 `preferred_scale`（1.666…）不是实际缩放（1.25）。
    #[test]
    fn display_config_ignores_mode_preferred_scale() {
        let text = display_state(&logical_monitor(0, 0, "1.25", true, "DP-1"));
        assert_eq!(display_config::current_scale(&text), Some(1.25));
    }

    /// 双屏不同缩放：取 primary 的逻辑监视器，与出现顺序无关；没有标记时取第一台。
    #[test]
    fn display_config_prefers_primary_logical_monitor() {
        let text = display_state(&format!(
            "{}, {}",
            logical_monitor(0, 0, "2.0", false, "eDP-1"),
            logical_monitor(3840, 0, "1.25", true, "DP-1"),
        ));
        assert_eq!(display_config::current_scale(&text), Some(1.25));

        let text = display_state(&format!(
            "{}, {}",
            logical_monitor(0, 0, "1.25", true, "DP-1"),
            logical_monitor(-1920, 0, "2.0", false, "HDMI-1"),
        ));
        assert_eq!(display_config::current_scale(&text), Some(1.25));

        let text = display_state(&format!(
            "{}, {}",
            logical_monitor(0, 0, "1.0", false, "eDP-1"),
            logical_monitor(1920, 0, "2.0", false, "HDMI-1"),
        ));
        assert_eq!(display_config::current_scale(&text), Some(1.0));
    }

    /// 没有 active 逻辑监视器（显示器全关 / 非 active 配置）时必须回退。
    #[test]
    fn display_config_without_active_logical_monitors_is_none() {
        assert_eq!(display_config::current_scale(&display_state("")), None);
        assert_eq!(
            display_config::current_scale(&display_state("@a(iiduba(ssss)a{sv}) []")),
            None
        );
    }

    /// 非法 scale、字段缺失、截断文本都要返回 `None`，交给 monitors.xml/xcap。
    #[test]
    fn display_config_rejects_malformed_state() {
        for text in ["", "garbage", "(uint32 1, [", "(uint32 1, [], []]"] {
            assert_eq!(display_config::current_scale(text), None, "{text:?}");
        }
        for scale in ["abc", "99", "0.1", ""] {
            let text = display_state(&logical_monitor(0, 0, scale, true, "DP-1"));
            assert_eq!(
                display_config::current_scale(&text),
                None,
                "scale {scale:?} 不能采用"
            );
        }
        // 缺少 scale 字段（只有 x、y）的元组必须跳过。
        let text = display_state("(0, 0, uint32 0, true, [], @a{sv} {})");
        assert_eq!(display_config::current_scale(&text), None);
    }

    /// 显示名等属性里的逗号不能把字段切碎（旧实现按 ", " 盲切）。
    #[test]
    fn display_config_handles_commas_inside_strings_and_props() {
        let logical = "(0, 0, 1.5, uint32 0, true, [('DP-1', 'DEL', 'Dell, Inc.', 'ABC')], \
                       @a{sv} {'label': <'primary, left'>})";
        assert_eq!(
            display_config::current_scale(&display_state(logical)),
            Some(1.5)
        );
    }
}
