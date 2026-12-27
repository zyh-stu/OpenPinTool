//! 「Pin Tool 首选项」窗口层：布局、录制按键、确认对话框与按钮编排。
//!
//! 这一层刻意只做界面：字段校验、配置生成、自启事务、热键实际值比较都在
//! [`crate::preferences::draft`] 与 [`crate::preferences::actions`] 里，
//! 因此窗口本身没有需要自动化测试的业务规则（沿用仓库对 egui 的手工验证方式）。
//!
//! 交互上几个容易做错、这里集中处理的点：
//! - 开机自启是即时事务，复选框只有事务成功后才跟随草稿状态；
//! - 有未保存修改时 Esc / 关闭窗口都要先确认，但点击自启不算“修改”；
//! - 录制热键时暂停该行文本编辑，否则按键会同时写进文本框。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use eframe::egui;

use crate::autostart::{platform_for_current_user, PlatformAutostart};
use crate::config;
use crate::hotkey::{Hotkey, Key as HotkeyKey, Modifiers as HotkeyModifiers};
use crate::hotkey_runtime::{format_updated_age, now_secs, Backend, HotkeyAction, HotkeyStatus};
use crate::open_path;
use crate::preferences::actions::{
    apply_autostart, daemon_running_at, describe_hotkey, save_preferences, HotkeyView, LoadedConfig,
};
use crate::preferences::draft::{
    normalize_dir, Draft, Field, FieldError, HotkeyBackend, OutputChoice, PinBackend,
};

const WINDOW_TITLE: &str = "Pin Tool 首选项";
/// 状态文件与锁探测的刷新周期。守护进程约 1 秒重绑一次，界面按同一节奏刷新即可。
const HOTKEY_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
/// 「已生效」提示的显示时长。
const NOTICE_DURATION: Duration = Duration::from_secs(4);
/// 录制时暂停文本编辑，用户仍可点击取消。
const RECORDING_HINT: &str = "按下组合键…（Esc 取消）";

/// 表单标签列宽（pt）：所有字段共用，右侧控件的左边缘因此对齐。
///
/// 用固定标签列而不是 `egui::Grid`：网格会把剩余宽度平均分给各单元格，
/// 文本框与按钮容易被挤成半宽；固定列 + 自适应控件列在最小窗口宽度下更稳。
const LABEL_COLUMN: f32 = 128.0;
/// 路径类文本框宽度：与标签列相加后仍能放进最小窗口宽度（560pt）。
const FIELD_WIDE: f32 = 320.0;
/// 接口地址文本框宽度（比路径略宽，常见 URL 更长）。
const FIELD_URL: f32 = 380.0;
/// 模型、下拉框等中等宽度控件。
const FIELD_MEDIUM: f32 = 220.0;
/// 数字输入框宽度。
const FIELD_SHORT: f32 = 88.0;
/// 热键文本框宽度。
const FIELD_HOTKEY: f32 = 150.0;

/// 用普通 eframe 窗口打开首选项。
///
/// 无图形环境时提前返回可读错误：eframe 的失败因后端而异（有的只打印、
/// 有的直接 panic），先检查会话变量能把“双击托盘却没反应”变成终端里的一句话。
pub fn run() -> Result<()> {
    require_graphical_session()?;

    let autostart = platform_for_current_user().context("无法确定开机自启位置")?;
    // 打开窗口时的配置就是“当前生效值”；解析失败会带回默认值与告警横幅。
    let loaded = LoadedConfig::from(config::load_with_warnings());

    let viewport = egui::ViewportBuilder::default()
        .with_title(WINDOW_TITLE)
        .with_inner_size([640.0, 760.0])
        .with_min_inner_size([560.0, 620.0])
        .with_resizable(true)
        // 与 daemon / packaging 使用同一个 app id，Wayland 下任务栏才能正确归组。
        .with_app_id("pin.tool.PinTool");
    let options = crate::renderer::native_options(viewport);

    crate::renderer::run_native(
        "pin-tool-preferences",
        options,
        Box::new(move |cc| Ok(Box::new(PreferencesApp::new(cc, loaded, autostart)))),
    )
    .map_err(|err| anyhow::anyhow!("无法打开首选项窗口：{err}（需要可用的图形会话）"))
}

#[cfg(target_os = "linux")]
fn require_graphical_session() -> Result<()> {
    let display = std::env::var_os("DISPLAY");
    let wayland = std::env::var_os("WAYLAND_DISPLAY");
    if graphical_session_available(display.as_deref(), wayland.as_deref()) {
        return Ok(());
    }
    anyhow::bail!("没有可用的图形环境（未设置 DISPLAY 或 WAYLAND_DISPLAY），无法打开首选项窗口")
}

#[cfg(not(target_os = "linux"))]
fn require_graphical_session() -> Result<()> {
    Ok(())
}

/// 只要有一个非空的显示会话变量就认为可以尝试创建窗口。
/// 真正能否连上合成器仍由 eframe 决定，这里只挡住“SSH/headless 下必失败”的情况。
#[cfg(target_os = "linux")]
fn graphical_session_available(
    display: Option<&std::ffi::OsStr>,
    wayland: Option<&std::ffi::OsStr>,
) -> bool {
    display.is_some_and(|value| !value.is_empty()) || wayland.is_some_and(|value| !value.is_empty())
}

/// 打开路径失败的归属，用来把内联错误显示在对应按钮下面。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenTarget {
    QuickSaveDir,
    HistoryDir,
    ClipboardHistoryDir,
    ConfigFile,
    ConfigDir,
}

/// 「打开系统快捷键设置」按桌面环境分派的入口（工单 09-4）。
///
/// 抽成纯函数 + 枚举是为了让分派表可被单测覆盖：真实桌面的入口程序只有在
/// 对应环境里才能实测，而 GNOME/KDE 的路由规则本身可以在任何平台验证。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyboardSettingsTarget {
    /// GNOME：`gnome-control-center keyboard`。
    Gnome,
    /// KDE Plasma：`systemsettings kcm_keys`。
    Kde,
    /// 其它桌面：没有已知入口，只能提示用户自行打开设置。
    Manual,
}

/// 入口分派表。GNOME 优先于 KDE 判定：两者不会同时成立，顺序只是防御
/// `XDG_CURRENT_DESKTOP` 被写成 `GNOME:KDE` 这类异常值时的确定行为。
fn keyboard_settings_target(is_gnome: bool, is_kde: bool) -> KeyboardSettingsTarget {
    if is_gnome {
        KeyboardSettingsTarget::Gnome
    } else if is_kde {
        KeyboardSettingsTarget::Kde
    } else {
        KeyboardSettingsTarget::Manual
    }
}

/// 首选项里可录制的快捷键行：两个全局动作 + 一个只在截图界面内生效的动作。
///
/// 不复用 `HotkeyAction`：那个枚举对应守护进程上报的 snip/paste 状态，
/// 界面内快捷键没有全局注册与实际键位，混进去会迫使状态文件多出无意义字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShortcutAction {
    Snip,
    Paste,
    Clipboard,
    QuickSavePath,
}

struct PreferencesApp {
    draft: Draft,
    autostart: PlatformAutostart,
    config_path: PathBuf,
    autostart_path: String,
    app_id_path: Option<String>,
    /// 打开窗口时配置解析失败：此时禁止点击自启，避免用默认值覆盖坏文件。
    fatal_config: bool,
    daemon_running: bool,
    hotkey_status: Option<HotkeyStatus>,
    last_hotkey_refresh: Instant,
    /// 正在录制的热键动作。
    recording: Option<ShortcutAction>,
    /// 录制失败的原因（例如按下了不支持的键）。按动作保存，避免几行串味。
    record_error: Option<(ShortcutAction, String)>,
    discard_confirm: bool,
    restore_confirm: bool,
    clear_clipboard_confirm: bool,
    clipboard_notice: Option<String>,
    clipboard_capture_status: Option<crate::clipboard_history::CaptureStatus>,
    clipboard_count: usize,
    /// 用户已经确认放弃修改或保存成功：下一次 Close 请求直接放行。
    close_approved: bool,
    closing: bool,
    save_error: Option<String>,
    autostart_error: Option<String>,
    autostart_notice: Option<(String, Instant)>,
    open_error: Option<(OpenTarget, String)>,
    system_settings_error: Option<String>,
    /// 当前窗口标题（带未保存标记）；只在变化时发 Title 命令。
    title: String,
    /// OCR API Key 是否明文显示。默认遮罩，避免在截图/录屏里直接露出来。
    show_api_key: bool,
}

impl PreferencesApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        loaded: LoadedConfig,
        autostart: PlatformAutostart,
    ) -> Self {
        // 中文界面必须先装系统 CJK 字体，否则所有文案都是方框。
        crate::font::install(&cc.egui_ctx);

        let draft = Draft::from_config(
            &loaded.config,
            &autostart.status(),
            &loaded.warning_messages(),
        );
        let config_path = config::config_path();
        let autostart_path = autostart.autostart_location();
        let app_id_path = autostart.app_id_location();
        let daemon_running = daemon_running_at(&config::lock_path());

        Self {
            draft,
            autostart,
            config_path,
            autostart_path,
            app_id_path,
            fatal_config: loaded.config_is_broken(),
            daemon_running,
            hotkey_status: crate::hotkey_runtime::load(),
            last_hotkey_refresh: Instant::now(),
            recording: None,
            record_error: None,
            discard_confirm: false,
            restore_confirm: false,
            clear_clipboard_confirm: false,
            clipboard_notice: None,
            clipboard_capture_status: crate::clipboard_history::read_capture_status(),
            clipboard_count: crate::clipboard_history::store::load_entries()
                .map(|entries| entries.len())
                .unwrap_or(0),
            close_approved: false,
            closing: false,
            save_error: None,
            autostart_error: None,
            autostart_notice: None,
            open_error: None,
            system_settings_error: None,
            title: WINDOW_TITLE.to_string(),
            show_api_key: false,
        }
    }

    /// 有未保存修改时先确认。点击自启不会让草稿变 dirty，因此不会触发这里。
    fn request_close(&mut self) {
        if self.draft.is_dirty() {
            self.recording = None;
            self.discard_confirm = true;
        } else {
            self.closing = true;
        }
    }

    /// 窗口关闭按钮：有修改就拦下并弹确认，否则放行。
    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        if self.close_approved || !self.draft.is_dirty() {
            self.close_approved = true;
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        self.recording = None;
        self.discard_confirm = true;
    }

    /// Esc：录制中取消录制；否则有未保存修改就确认，没有就直接关闭。
    ///
    /// 刻意**不**检查文本框焦点：之前“焦点在输入框就忽略 Esc”会让用户在有修改时
    /// 按 Esc 毫无反应（还可能被误以为已经丢弃修改）。组合框弹层仍要自己处理 Esc，
    /// 所以保留 `any_popup_open` 判断。
    fn handle_escape(&mut self, ctx: &egui::Context) {
        if self.discard_confirm || self.restore_confirm {
            return;
        }
        if !ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            return;
        }
        let popup_open = ctx.memory(|memory| memory.any_popup_open());
        match escape_outcome(self.recording.is_some(), popup_open) {
            EscapeOutcome::Ignore => {}
            // 录制中的 Esc 只用于取消录制，不能顺势弹出“放弃修改”。
            EscapeOutcome::CancelRecording => {
                self.recording = None;
                self.record_error = None;
            }
            EscapeOutcome::RequestClose => self.request_close(),
        }
    }

    /// 录制下一组按键；单独按修饰键不会结束（egui 不会为修饰键产生 Key 事件）。
    ///
    /// Esc 由 [`PreferencesApp::handle_escape`] 优先处理，这里跳过，避免同一帧
    /// 既取消录制又报“暂不支持 Escape”。
    fn handle_recording(&mut self, ctx: &egui::Context) {
        let Some(action) = self.recording else {
            return;
        };
        let mut outcome = None;
        ctx.input(|input| {
            for event in &input.events {
                let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } = event
                else {
                    continue;
                };
                if *key == egui::Key::Escape {
                    continue;
                }
                match record_hotkey(*key, *modifiers) {
                    Ok(hotkey) => {
                        outcome = Some(RecordOutcome::Recorded(hotkey));
                        break;
                    }
                    Err(message) => {
                        outcome = Some(RecordOutcome::Invalid(message));
                        break;
                    }
                }
            }
        });

        match outcome {
            // 还在等下一个按键：持续重绘，否则没有输入事件时界面会停在旧帧。
            None => ctx.request_repaint(),
            Some(RecordOutcome::Recorded(hotkey)) => {
                set_hotkey(&mut self.draft, action, hotkey.format());
                self.record_error = None;
                self.recording = None;
            }
            Some(RecordOutcome::Invalid(message)) => {
                self.record_error = Some((action, message));
                self.recording = None;
            }
        }
    }

    /// 刷新“当前实际值”。Guard 进程可能刚启动/退出，界面不能停在打开时的快照。
    fn refresh_hotkeys(&mut self) {
        if self.last_hotkey_refresh.elapsed() < HOTKEY_REFRESH_INTERVAL {
            return;
        }
        self.last_hotkey_refresh = Instant::now();
        self.daemon_running = daemon_running_at(&config::lock_path());
        self.hotkey_status = crate::hotkey_runtime::load();
        self.clipboard_count = crate::clipboard_history::store::load_entries()
            .map(|entries| entries.len())
            .unwrap_or(0);
        self.clipboard_capture_status = crate::clipboard_history::read_capture_status();
    }

    /// 标题栏未保存标记：底部也有文字，但标题在任务栏里也看得到。
    fn sync_title(&mut self, ctx: &egui::Context) {
        let title = if self.draft.is_dirty() {
            format!("{WINDOW_TITLE} *")
        } else {
            WINDOW_TITLE.to_string()
        };
        if title != self.title {
            self.title = title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
    }

    fn try_save(&mut self) {
        // 窗口可能开了很久，自启条目可能已被外部增删；保存前按磁盘当前状态同步，
        // 否则会把打开时的旧快照写回 config.json（配置与实际系统状态再次分叉）。
        self.draft.sync_autostart_entry(self.autostart.status());
        // `fatal_config` 是打开窗口时的快照：配置已损坏时保存流程会先备份原文件。
        match save_preferences(
            &self.draft,
            self.autostart.as_ref(),
            self.fatal_config,
            &self.config_path,
            config::save,
        ) {
            Ok(_) => {
                self.save_error = None;
                // 保存成功即关闭；失败保留窗口与输入，让用户修正后重试。
                self.closing = true;
            }
            Err(err) => self.save_error = Some(err),
        }
    }

    /// 单个自启点击 = 一次独立事务；只有成功才更新复选框（草稿里由事务 mark）。
    fn apply_autostart_click(&mut self, enabled: bool) {
        let result = apply_autostart(
            &mut self.draft,
            enabled,
            self.autostart.as_ref(),
            || LoadedConfig::from(config::load_with_warnings()),
            config::save,
        );
        match result {
            Ok(()) => {
                self.autostart_error = None;
                self.autostart_notice = Some((
                    if enabled {
                        "已开启开机自启（下次登录生效）".to_string()
                    } else {
                        "已关闭开机自启".to_string()
                    },
                    Instant::now(),
                ));
            }
            Err(err) => {
                self.autostart_error = Some(err);
                self.autostart_notice = None;
            }
        }
    }

    /// 打开路径：统一在这里把 anyhow 错误转成可内联展示的中文文本。
    fn open_target(&mut self, target: OpenTarget) {
        let raw = match target {
            OpenTarget::QuickSaveDir => self.draft.values.quick_save_dir.clone(),
            OpenTarget::HistoryDir => self.draft.values.history_dir.clone(),
            OpenTarget::ClipboardHistoryDir => self.draft.values.clipboard_history_dir.clone(),
            OpenTarget::ConfigFile | OpenTarget::ConfigDir => String::new(),
        };
        let result = match target {
            OpenTarget::QuickSaveDir | OpenTarget::HistoryDir | OpenTarget::ClipboardHistoryDir => {
                // 与保存使用同一套 `~` 展开/绝对路径规则，避免“界面里能打开、保存却报错”。
                match normalize_dir(&raw, dirs::home_dir().as_deref()) {
                    Ok(path) => open_path::open_path(&path),
                    Err(err) => Err(anyhow::anyhow!("{err}")),
                }
            }
            OpenTarget::ConfigFile => open_path::open_path(&self.config_path),
            OpenTarget::ConfigDir => match self.config_path.parent() {
                Some(dir) => open_path::open_path(dir),
                None => Err(anyhow::anyhow!("配置路径没有父目录")),
            },
        };
        self.open_error = result.err().map(|err| (target, format!("{err:#}")));
    }

    /// 系统设置入口：Wayland 下 portal 可以拒绝/改写我们的请求，只能引导用户去系统设置。
    ///
    /// 桌面环境分派（工单 09-4）：GNOME → gnome-control-center keyboard；
    /// KDE → systemsettings kcm_keys；其它桌面没有已知的入口，只提示用户自行打开，
    /// 不盲启一个大概率不存在的程序。
    fn open_system_keyboard_settings(&mut self) {
        match keyboard_settings_target(crate::platform::is_gnome(), crate::platform::is_kde()) {
            KeyboardSettingsTarget::Gnome => {
                match std::process::Command::new("gnome-control-center")
                    .arg("keyboard")
                    .spawn()
                {
                    Ok(_) => self.system_settings_error = None,
                    Err(err) => {
                        self.system_settings_error = Some(format!(
                            "无法运行 gnome-control-center keyboard：{err}；请手动执行 `gnome-control-center keyboard`"
                        ));
                    }
                }
            }
            KeyboardSettingsTarget::Kde => {
                match std::process::Command::new("systemsettings")
                    .arg("kcm_keys")
                    .spawn()
                {
                    Ok(_) => self.system_settings_error = None,
                    Err(err) => {
                        self.system_settings_error = Some(format!(
                            "无法运行 systemsettings kcm_keys：{err}；请手动执行 `systemsettings kcm_keys`"
                        ));
                    }
                }
            }
            KeyboardSettingsTarget::Manual => {
                self.system_settings_error = Some(
                    "当前桌面环境没有已知的快捷键设置入口，请自行打开系统设置修改全局快捷键。"
                        .into(),
                );
            }
        }
    }

    fn show_hints(&self, ui: &mut egui::Ui, hints: &[String]) {
        if hints.is_empty() {
            return;
        }
        let color = ui.visuals().warn_fg_color;
        for hint in hints {
            ui.colored_label(color, format!("⚠ {hint}"));
        }
        ui.add_space(4.0);
    }

    fn show_open_error(&self, ui: &mut egui::Ui, target: OpenTarget) {
        let Some((failed, message)) = &self.open_error else {
            return;
        };
        if *failed != target {
            return;
        }
        let color = ui.visuals().error_fg_color;
        ui.colored_label(color, message);
    }

    fn action_bar(&mut self, ui: &mut egui::Ui, errors: &[FieldError]) {
        if let Some(error) = &self.save_error {
            let color = ui.visuals().error_fg_color;
            ui.colored_label(color, format!("保存失败：{error}"));
        }
        ui.add_space(4.0);
        let mut restore = false;
        let mut cancel = false;
        let mut save = false;
        ui.horizontal(|ui| {
            if ui.button("恢复默认").clicked() {
                restore = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // 校验不通过或无修改时禁用保存，避免误写文件。
                // 复用本帧已经算好的错误列表，不再在按钮里重复 resolve。
                save = ui
                    .add_enabled(self.draft.can_save_with(errors), egui::Button::new("保存"))
                    .clicked();
                cancel = ui.button("取消").clicked();
                if self.draft.is_dirty() {
                    let color = ui.visuals().warn_fg_color;
                    ui.colored_label(color, "有未保存修改");
                }
            });
        });

        if restore {
            self.restore_confirm = true;
        }
        if cancel {
            self.request_close();
        }
        if save {
            self.try_save();
        }
    }

    fn section_common(&mut self, ui: &mut egui::Ui, errors: &[FieldError]) {
        section(ui, "常规");

        let mut selected_output = OutputChoice::parse(&self.draft.values.default_output);
        form_row(ui, "默认输出", |ui| {
            egui::ComboBox::from_id_salt("default-output")
                .width(FIELD_MEDIUM)
                .selected_text(selected_output.map_or("（未知，请重新选择）", OutputChoice::label))
                .show_ui(ui, |ui| {
                    for choice in OutputChoice::ALL {
                        if ui
                            .selectable_label(selected_output == Some(choice), choice.label())
                            .clicked()
                        {
                            selected_output = Some(choice);
                            self.draft.values.default_output = choice.config_value().to_string();
                        }
                    }
                });
        });
        show_field_errors(ui, errors, Field::DefaultOutput);
        ui.add_space(6.0);

        let mut open = false;
        form_row(ui, "Quick Save 目录", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.draft.values.quick_save_dir)
                    .desired_width(FIELD_WIDE),
            );
            open = ui.button("打开目录").clicked();
        });
        if open {
            self.open_target(OpenTarget::QuickSaveDir);
        }
        show_field_errors(ui, errors, Field::QuickSaveDir);
        self.show_open_error(ui, OpenTarget::QuickSaveDir);
        form_hint(ui, "支持 ~/图片/PinTool 写法，保存时展开为绝对路径。");
        ui.add_space(6.0);

        // Linux 和 Windows 都有各自的自启后端；这里控制的是首选项入口，
        // 不能用单一 target 判断把 Windows 的开关错误隐藏掉。
        if cfg!(any(target_os = "linux", target_os = "windows")) {
            let mut checked = self.draft.autostart;
            // 复选框也对齐到控件列：与上面的表单行保持同一左边缘。
            let response = form_row(ui, "", |ui| {
                ui.add_enabled_ui(!self.fatal_config, |ui| {
                    ui.checkbox(&mut checked, "开机时自动启动")
                })
                .inner
            });
            if response.changed() && !self.fatal_config {
                // 传的是本地副本：事务失败时草稿不会被拨动，界面自然回滚。
                self.apply_autostart_click(checked);
            }
            form_hint(
                ui,
                "点击立即生效并写入配置，取消或 Esc 不会撤销；自启只在下一次登录生效。",
            );
            if self.fatal_config {
                let color = ui.visuals().warn_fg_color;
                indent_column(ui, |ui| {
                    ui.colored_label(
                        color,
                        "配置文件解析失败，已禁用自启开关；请先修复配置或保存重写默认值。",
                    );
                });
            }
            if let Some(error) = &self.autostart_error {
                let color = ui.visuals().error_fg_color;
                indent_column(ui, |ui| {
                    ui.colored_label(color, error);
                });
            }
            if let Some((notice, at)) = &self.autostart_notice {
                if at.elapsed() < NOTICE_DURATION {
                    indent_column(ui, |ui| {
                        ui.colored_label(egui::Color32::from_rgb(0, 150, 0), notice);
                    });
                }
            }
        } else {
            form_hint(ui, "当前平台不支持开机自启。");
        }
    }

    fn section_history(&mut self, ui: &mut egui::Ui, errors: &[FieldError]) {
        section(ui, "截图历史");
        let mut open = false;
        form_row(ui, "历史目录", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.draft.values.history_dir)
                    .desired_width(FIELD_WIDE),
            );
            open = ui.button("打开目录").clicked();
        });
        if open {
            self.open_target(OpenTarget::HistoryDir);
        }
        show_field_errors(ui, errors, Field::HistoryDir);
        self.show_open_error(ui, OpenTarget::HistoryDir);
        form_hint(
            ui,
            "换目录不会删除旧目录里的历史底图；历史底图不会自动清理。",
        );
        ui.add_space(6.0);

        form_row(ui, "", |ui| {
            ui.checkbox(
                &mut self.draft.values.history_loop_areas,
                "使用 , / . 在最早与最新历史之间循环",
            );
        });
    }

    fn section_pin(&mut self, ui: &mut egui::Ui, errors: &[FieldError]) {
        section(ui, "贴图");
        // Windows 没有 Wayland/X11 后端概念，整组隐藏；配置字段仍保留并原样写回。
        // 但校验在任何平台都生效：错误提示与提示语必须留在条件外，否则 Windows 上
        // 配置里出现 typo 时保存按钮永久灰着、界面又没有任何线索（复核 CFG-7）。
        let backend_controls = !cfg!(windows);
        if backend_controls {
            form_row(ui, "贴图后端", |ui| {
                let mut selected_backend = PinBackend::parse(&self.draft.values.pin_backend);
                for backend in PinBackend::ALL {
                    if ui
                        .radio(selected_backend == Some(backend), backend.label())
                        .clicked()
                    {
                        selected_backend = Some(backend);
                        self.draft.values.pin_backend = backend.config_value().to_string();
                    }
                }
            });
            // 只描述当前选中的后端：三条说明全列出来会把分组撑得很长。
            if let Some(backend) = PinBackend::parse(&self.draft.values.pin_backend) {
                form_hint(ui, backend_description(backend));
            }
            ui.add_space(6.0);
        }
        show_field_errors(ui, errors, Field::PinBackend);
        if let Some(hint) =
            hidden_backend_error_hint(backend_controls, has_field_error(errors, Field::PinBackend))
        {
            form_hint(ui, hint);
        }

        form_row(ui, "关闭贴图可恢复数", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.draft.values.max_closed_images)
                    .desired_width(FIELD_SHORT),
            );
        });
        show_field_errors(ui, errors, Field::MaxClosedImages);
        form_hint(
            ui,
            "关闭（Esc/双击）的贴图会进入恢复栈，再按「贴图」热键按原位置与缩放取回；\
             数量是栈容量，0 表示关闭即销毁。",
        );
        form_hint(
            ui,
            "取值范围 0–50，只影响之后的关闭；与截图历史无关（历史用 , / . 回放）。",
        );
    }

    /// OCR 分组：Key / 接口地址 / 模型 / 自动复制。
    ///
    /// 三项都做成可编辑，是为了能换厂商（阿里云百炼、本地 Ollama 等）而不必改代码；
    /// 默认值仍是智谱，填一个 Key 就能用。
    /// 这里刻意不做「测试连接」按钮：高峰期 429 很常见，一次测试的质量取决于运气，
    /// 反而误导用户；真正的验证入口是 `pin-tool ocr <图片>`。
    fn section_ocr(&mut self, ui: &mut egui::Ui, errors: &[FieldError]) {
        section(ui, "OCR");
        form_hint(
            ui,
            "截图工具栏和贴图右键菜单里的「OCR」会把选区图片上传到下面配置的接口。",
        );
        ui.add_space(6.0);

        form_row(ui, "API Key", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.draft.values.ocr_api_key)
                    .password(!self.show_api_key)
                    .desired_width(FIELD_WIDE)
                    .hint_text("按所选厂商填写"),
            );
            ui.checkbox(&mut self.show_api_key, "显示");
        });
        form_hint(
            ui,
            "保存在本机 config.json（`pin-tool config` 会打码）；留空表示不使用 OCR。",
        );
        ui.add_space(6.0);

        form_row(ui, "接口地址", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.draft.values.ocr_base_url)
                    .desired_width(FIELD_URL)
                    .hint_text(crate::ocr::DEFAULT_ENDPOINT),
            );
        });
        show_field_errors(ui, errors, Field::OcrBaseUrl);
        form_hint(
            ui,
            "任何 OpenAI 兼容的 /chat/completions 都可以；只写 base 地址（如 \
             https://dashscope.aliyuncs.com/compatible-mode/v1）保存时会自动补全。",
        );
        ui.add_space(6.0);

        form_row(ui, "模型", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.draft.values.ocr_model)
                    .desired_width(FIELD_MEDIUM)
                    .hint_text(crate::ocr::DEFAULT_MODEL),
            );
            if ui.button("恢复智谱默认").clicked() {
                self.draft.values.ocr_base_url = crate::ocr::DEFAULT_ENDPOINT.to_string();
                self.draft.values.ocr_model = crate::ocr::DEFAULT_MODEL.to_string();
            }
        });
        show_field_errors(ui, errors, Field::OcrModel);
        form_hint(
            ui,
            "智谱：glm-4.6v-flash（新模型，大图更准、高峰期拥挤）、glm-4v-flash（更稳更快，\
             小图约 1 秒）；阿里云百炼：qwen-vl-ocr；本地：Ollama 的 OpenAI 兼容地址 + 模型名。",
        );
        ui.add_space(6.0);

        form_row(ui, "", |ui| {
            ui.checkbox(
                &mut self.draft.values.ocr_auto_copy,
                "识别成功后自动复制到剪贴板",
            );
        });
        form_hint(
            ui,
            "接口地址不是智谱时不会发送 thinking 字段（可用 PIN_TOOL_OCR_THINKING=on 强制）。",
        );
    }

    fn section_clipboard_history(&mut self, ui: &mut egui::Ui, errors: &[FieldError]) {
        section(ui, "剪贴板历史");
        form_hint(
            ui,
            "后台记录复制的纯文本与位图图片（不保存 HTML/文件列表）；重复内容会提前到最前。",
        );
        ui.add_space(4.0);
        form_row(ui, "启用功能", |ui| {
            ui.checkbox(
                &mut self.draft.values.clipboard_history_enabled,
                "启用剪贴板历史（默认关闭）",
            );
        });
        form_hint(
            ui,
            "默认关闭：不监听系统剪贴板、不记录新内容；打开并保存后立即开始监听，设置会保留到下次启动。关闭后已有历史仍保留。",
        );
        ui.add_space(4.0);
        let mut open_dir = false;
        form_row(ui, "历史目录", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.draft.values.clipboard_history_dir)
                    .desired_width(FIELD_WIDE),
            );
            open_dir = ui.button("打开目录").clicked();
        });
        if open_dir {
            self.open_target(OpenTarget::ClipboardHistoryDir);
        }
        show_field_errors(ui, errors, Field::ClipboardHistoryDir);
        self.show_open_error(ui, OpenTarget::ClipboardHistoryDir);
        form_hint(
            ui,
            "支持绝对路径与 ~，保存时自动创建。默认：Linux ~/.local/share/pin-tool/clipboard-history，Windows %LOCALAPPDATA%\\pin-tool\\clipboard-history。更换目录只影响之后的读写，不会迁移或删除旧目录里的历史；清空只作用于已保存的当前目录。",
        );
        ui.add_space(6.0);
        form_row(ui, "最大条数", |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.draft.values.clipboard_max_items)
                    .desired_width(FIELD_SHORT),
            );
        });
        form_hint(
            ui,
            "默认 500，范围 1–5000；总容量固定 200MB，超出按最旧淘汰；单条上限 50MB。",
        );
        show_field_errors(ui, errors, Field::ClipboardMaxItems);
        ui.add_space(4.0);
        form_row(ui, "捕获状态", |ui| {
            let enabled = self.draft.values.clipboard_history_enabled;
            let saved_enabled = self.draft.saved_clipboard_history_enabled();
            if !enabled {
                ui.label(if saved_enabled {
                    "已启用；保存后停止监听"
                } else {
                    "已关闭（打开上方开关并保存后开始监听）"
                });
            } else if !saved_enabled {
                ui.label("已关闭（保存后开始监听）");
            } else if !self.daemon_running {
                ui.label("守护进程未运行；启动后才会记录");
            } else {
                match &self.clipboard_capture_status {
                    Some(status) if status.error.is_some() => {
                        let color = ui.visuals().error_fg_color;
                        ui.colored_label(color, status.error.as_deref().unwrap_or("监听不可用"));
                    }
                    Some(status) if status.state == "watching" => {
                        let last = status.last_capture.map(|_| "；已有捕获记录").unwrap_or("");
                        ui.colored_label(
                            egui::Color32::from_rgb(0, 140, 0),
                            format!("后台监听中{last}"),
                        );
                    }
                    Some(_) | None => {
                        ui.label("等待监听器上报…");
                    }
                }
            }
        });
        form_row(ui, "已有条目", |ui| {
            ui.monospace(format!("{} 条", self.clipboard_count));
            if ui.button("清空剪贴板历史…").clicked() {
                self.clear_clipboard_confirm = true;
            }
        });
        if let Some(notice) = &self.clipboard_notice {
            form_hint(ui, notice);
        }
        ui.add_space(8.0);
    }

    fn section_hotkeys(&mut self, ui: &mut egui::Ui, errors: &[FieldError]) {
        section(ui, "快捷键");
        form_hint(
            ui,
            "全局热键：截图（默认 F1）、贴图（默认 F3）、剪贴板历史（默认 Alt+V）；字母、数字、空格等可打印键必须搭配修饰键。",
        );
        ui.add_space(6.0);

        // 控件在 Windows 上隐藏，但错误提示与提示语必须留在条件外（同 section_pin）。
        let backend_controls = !cfg!(windows);
        if backend_controls {
            form_row(ui, "快捷键后端", |ui| {
                let mut selected_backend = HotkeyBackend::parse(&self.draft.values.hotkey_backend);
                for backend in HotkeyBackend::ALL {
                    if ui
                        .radio(selected_backend == Some(backend), backend.label())
                        .clicked()
                    {
                        selected_backend = Some(backend);
                        self.draft.values.hotkey_backend = backend.config_value().to_string();
                    }
                }
            });
            if let Some(backend) = HotkeyBackend::parse(&self.draft.values.hotkey_backend) {
                form_hint(ui, backend.description());
            }
            ui.add_space(6.0);
        }
        show_field_errors(ui, errors, Field::HotkeyBackend);
        if let Some(hint) = hidden_backend_error_hint(
            backend_controls,
            has_field_error(errors, Field::HotkeyBackend),
        ) {
            form_hint(ui, hint);
        }

        // 每帧只解析一次：两行各自再算一遍 warnings / describe_hotkey 会在
        // 打字时每键多出十几次 parse 与字符串分配（L13）。
        let warnings = self.draft.hotkey_warnings();
        let wayland = self
            .hotkey_status
            .as_ref()
            .is_some_and(|status| status.backend == Backend::Wayland);
        let snip_view = describe_hotkey(
            self.daemon_running,
            wayland,
            self.hotkey_status.as_ref(),
            HotkeyAction::Snip,
        );
        let paste_view = describe_hotkey(
            self.daemon_running,
            wayland,
            self.hotkey_status.as_ref(),
            HotkeyAction::Paste,
        );
        let clipboard_enabled = self.draft.values.clipboard_history_enabled;
        let clipboard_saved_enabled = self.draft.saved_clipboard_history_enabled();
        let mut clipboard_view = describe_hotkey(
            self.daemon_running,
            wayland,
            self.hotkey_status.as_ref(),
            HotkeyAction::Clipboard,
        );
        if !clipboard_enabled {
            clipboard_view = HotkeyView {
                notice: Some(if clipboard_saved_enabled {
                    "剪贴板历史已关闭；保存后解绑此全局热键".into()
                } else {
                    "剪贴板历史已关闭，不绑定此全局热键；打开开关并保存后生效".into()
                }),
                ..Default::default()
            };
        } else if !clipboard_saved_enabled {
            clipboard_view = HotkeyView {
                notice: Some("剪贴板历史尚未保存启用，保存后绑定此全局热键".into()),
                ..Default::default()
            };
        }

        self.hotkey_row(
            ui,
            errors,
            &warnings,
            Some(&snip_view),
            ShortcutAction::Snip,
        );
        ui.add_space(6.0);
        self.hotkey_row(
            ui,
            errors,
            &warnings,
            Some(&paste_view),
            ShortcutAction::Paste,
        );
        ui.add_space(6.0);
        self.hotkey_row(
            ui,
            errors,
            &warnings,
            Some(&clipboard_view),
            ShortcutAction::Clipboard,
        );
        ui.add_space(10.0);
        form_hint(
            ui,
            "截图界面内快捷键只在该界面生效，不是全局热键；默认 Ctrl+B 快速保存 PNG 并把 `@` 开头的绝对路径纯文本复制到剪贴板（含滚动长图）。",
        );
        self.hotkey_row(ui, errors, &warnings, None, ShortcutAction::QuickSavePath);
        ui.add_space(4.0);
        if self.daemon_running {
            if let Some(status) = &self.hotkey_status {
                // `updated` 是状态文件里唯一的时间线索：没有它，用户无法判断
                // “当前实际”是刚上报的还是很久以前的残影。
                form_hint(
                    ui,
                    &format!(
                        "状态最近上报：{}",
                        format_updated_age(now_secs(), status.updated)
                    ),
                );
            }
        }
        form_hint(ui, "录制时按 Esc 取消。");
        if !cfg!(windows) {
            form_hint(
                ui,
                "egui 在 Linux 无法捕获 Super 修饰键，录制会漏掉它，Super 组合请直接在文本框输入。",
            );
        }
        form_hint(ui, "PrintScreen 无法录制时，请在文本框里直接输入键名。");
    }

    fn hotkey_row(
        &mut self,
        ui: &mut egui::Ui,
        errors: &[FieldError],
        warnings: &[(Field, String)],
        view: Option<&HotkeyView>,
        action: ShortcutAction,
    ) {
        let field = action_field(action);
        let before = action_value(&self.draft, action).to_string();
        let mut text = before.clone();
        let mut changed = false;
        let mut start_recording = false;
        let mut cancel_recording = false;

        form_row(ui, action_label(action), |ui| {
            if self.recording == Some(action) {
                // 录制中不渲染文本框，否则按下的键会同时写进输入框。
                ui.label(RECORDING_HINT);
                if ui.button("取消录制").clicked() {
                    cancel_recording = true;
                }
            } else {
                changed = ui
                    .add(egui::TextEdit::singleline(&mut text).desired_width(FIELD_HOTKEY))
                    .changed();
                if ui.button("录制").clicked() {
                    start_recording = true;
                }
                // egui-winit 在 Linux 不暴露 Super：录制按钮永远抓不到它。
                // 常驻提示比“录完悄悄少一个修饰键”更能避免用户误以为成功。
                ui.add(
                    egui::Label::new(egui::RichText::new("Super 组合请直接输入").small().weak())
                        .wrap_mode(egui::TextWrapMode::Wrap),
                );
            }
        });

        if cancel_recording {
            self.recording = None;
        }
        if start_recording {
            self.recording = Some(action);
            self.record_error = None;
        }
        if changed && text != before {
            set_hotkey(&mut self.draft, action, text);
        }

        show_field_errors(ui, errors, field);
        if let Some((failed_action, message)) = &self.record_error {
            if *failed_action == action {
                let color = ui.visuals().error_fg_color;
                indent_column(ui, |ui| {
                    ui.colored_label(color, message);
                });
            }
        }
        // 警告不是校验错误：用警告色单独一行，不参与 can_save 判断。
        for (warn_field, message) in warnings {
            if *warn_field == field {
                let color = ui.visuals().warn_fg_color;
                indent_column(ui, |ui| {
                    ui.colored_label(color, format!("⚠ {message}"));
                });
            }
        }

        // 界面内快捷键没有守护进程注册状态；只有全局行展示实际键位与 portal 提示。
        if let Some(view) = view {
            if let Some(actual) = &view.actual {
                form_hint(ui, &format!("当前实际：{actual}"));
            }
            if let Some(notice) = &view.notice {
                form_hint(ui, notice);
            }
            if let Some(error) = &view.error {
                let color = ui.visuals().error_fg_color;
                indent_column(ui, |ui| {
                    ui.colored_label(color, error);
                });
            }
            if view.portal_mismatch {
                let color = ui.visuals().warn_fg_color;
                indent_column(ui, |ui| {
                    ui.colored_label(
                        color,
                        "portal 没有采用配置的组合键；应用侧只能发出请求，请在系统快捷键设置中确认。",
                    );
                });
                indent_column(ui, |ui| {
                    if ui.button("打开系统快捷键设置").clicked() {
                        self.open_system_keyboard_settings();
                    }
                });
            }
            if let Some(error) = &self.system_settings_error {
                let color = ui.visuals().error_fg_color;
                indent_column(ui, |ui| {
                    ui.colored_label(color, error);
                });
            }
        }
    }

    fn section_about(&mut self, ui: &mut egui::Ui) {
        section(ui, "关于");
        form_row(ui, "版本", |ui| {
            ui.monospace(format!("Pin Tool {}", env!("CARGO_PKG_VERSION")));
        });

        form_row(ui, "配置文件", |ui| {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(self.config_path.display().to_string())
                        .monospace()
                        .small(),
                )
                .wrap_mode(egui::TextWrapMode::Wrap),
            );
        });
        let mut open_config = false;
        let mut open_config_dir = false;
        form_row(ui, "", |ui| {
            open_config = ui.button("打开配置文件").clicked();
            open_config_dir = ui.button("打开配置目录").clicked();
        });
        if open_config {
            self.open_target(OpenTarget::ConfigFile);
        }
        self.show_open_error(ui, OpenTarget::ConfigFile);
        if open_config_dir {
            self.open_target(OpenTarget::ConfigDir);
        }
        self.show_open_error(ui, OpenTarget::ConfigDir);
        ui.add_space(6.0);

        form_row(ui, "开机自启位置", |ui| {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(&self.autostart_path)
                        .monospace()
                        .small(),
                )
                .wrap_mode(egui::TextWrapMode::Wrap),
            );
        });
        if let Some(app_id_path) = &self.app_id_path {
            form_row(ui, "app id 条目", |ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(app_id_path).monospace().small())
                        .wrap_mode(egui::TextWrapMode::Wrap),
                );
            });
            form_hint(
                ui,
                "关闭开机自启不会删除 app id 条目；它仍被运行中的守护进程使用。",
            );
        }
    }

    fn show_modals(&mut self, ctx: &egui::Context) {
        if self.clear_clipboard_confirm {
            let response =
                egui::Modal::new(egui::Id::new("clear-clipboard-history")).show(ctx, |ui| {
                    ui.heading("清空剪贴板历史？");
                    ui.label(format!(
                        "将删除全部 {} 条记录及保存的内容文件，且无法恢复。",
                        self.clipboard_count
                    ));
                    let root = crate::config::clipboard_history_dir();
                    ui.label(format!("目录：{}", root.display()));
                    ui.add_space(8.0);
                    let mut clear = false;
                    let mut cancel = false;
                    ui.horizontal(|ui| {
                        clear = ui.button("清空").clicked();
                        cancel = ui.button("取消").clicked();
                    });
                    (clear, cancel)
                });
            let (clear, cancel) = response.inner;
            if clear {
                self.clear_clipboard_confirm = false;
                match crate::clipboard_history::store::clear() {
                    Ok(count) => {
                        self.clipboard_count = 0;
                        self.clipboard_notice = Some(format!("已清空 {count} 条剪贴板历史"));
                    }
                    Err(err) => {
                        self.clipboard_notice = Some(format!("清空失败：{err:#}"));
                    }
                }
            } else if cancel || response.should_close() {
                self.clear_clipboard_confirm = false;
            }
            return;
        }

        if self.discard_confirm {
            let response = egui::Modal::new(egui::Id::new("discard-changes")).show(ctx, |ui| {
                ui.heading("放弃未保存的修改？");
                ui.label("窗口里的修改尚未保存，关闭后会丢失。");
                ui.add_space(8.0);
                let mut keep = false;
                let mut discard = false;
                ui.horizontal(|ui| {
                    keep = ui.button("继续编辑").clicked();
                    discard = ui.button("放弃修改").clicked();
                });
                (keep, discard)
            });
            let (keep, discard) = response.inner;
            if keep || response.should_close() {
                self.discard_confirm = false;
            }
            if discard {
                self.discard_confirm = false;
                self.close_approved = true;
                self.closing = true;
            }
            return;
        }

        if self.restore_confirm {
            let response = egui::Modal::new(egui::Id::new("restore-defaults")).show(ctx, |ui| {
                ui.heading("恢复默认设置？");
                ui.label("默认输出、目录、贴图后端与热键都会恢复为程序默认值。");
                ui.label("开机自启属于系统实际状态，不会因为恢复默认而关闭。");
                ui.add_space(8.0);
                let mut apply = false;
                let mut cancel = false;
                ui.horizontal(|ui| {
                    apply = ui.button("恢复默认").clicked();
                    cancel = ui.button("取消").clicked();
                });
                (apply, cancel)
            });
            let (apply, cancel) = response.inner;
            if apply {
                // 只重置草稿字段；用户仍需点「保存」才会写文件。
                self.draft.restore_defaults();
                self.restore_confirm = false;
            } else if cancel || response.should_close() {
                self.restore_confirm = false;
            }
        }
    }
}

impl eframe::App for PreferencesApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.closing {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        self.handle_close_request(ctx);
        // 先处理 Esc：录制中只取消录制，不应落到“放弃修改”确认。
        self.handle_escape(ctx);
        self.handle_recording(ctx);
        self.refresh_hotkeys();
        self.sync_title(ctx);

        let errors = self.draft.errors();
        let hints = self.draft.hints();

        egui::TopBottomPanel::bottom("preferences-actions").show(ctx, |ui| {
            self.action_bar(ui, &errors);
        });
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    self.show_hints(ui, &hints);
                    self.section_common(ui, &errors);
                    self.section_history(ui, &errors);
                    self.section_clipboard_history(ui, &errors);
                    self.section_pin(ui, &errors);
                    self.section_ocr(ui, &errors);
                    self.section_hotkeys(ui, &errors);
                    self.section_about(ui);
                    ui.add_space(12.0);
                });
        });

        self.show_modals(ctx);
        // 即使没有输入事件也每秒刷新一次“当前实际值”与守护进程状态。
        ctx.request_repaint_after(HOTKEY_REFRESH_INTERVAL);
    }
}

enum RecordOutcome {
    Recorded(Hotkey),
    Invalid(String),
}

/// Esc 的意图。抽成纯函数是为了让“录制优先、弹层优先”的顺序可以被测试，
/// 而不是只能靠手工点窗口验证。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EscapeOutcome {
    Ignore,
    CancelRecording,
    RequestClose,
}

fn escape_outcome(recording: bool, popup_open: bool) -> EscapeOutcome {
    if popup_open {
        // 下拉框等弹层要自己消费 Esc，否则一次 Esc 会把整个窗口关掉。
        EscapeOutcome::Ignore
    } else if recording {
        EscapeOutcome::CancelRecording
    } else {
        EscapeOutcome::RequestClose
    }
}

/// 热键动作 → 错误归属字段。窗口里所有热键映射都从这里走，
/// 不再在每个 match 里重复写 `_ => unreachable!`。
fn action_field(action: ShortcutAction) -> Field {
    match action {
        ShortcutAction::Snip => Field::SnipHotkey,
        ShortcutAction::Paste => Field::PasteHotkey,
        ShortcutAction::Clipboard => Field::ClipboardHotkey,
        ShortcutAction::QuickSavePath => Field::QuickSavePathHotkey,
    }
}

fn action_label(action: ShortcutAction) -> &'static str {
    match action {
        ShortcutAction::Snip => "截图热键",
        ShortcutAction::Paste => "贴图热键",
        ShortcutAction::Clipboard => "剪贴板历史热键",
        ShortcutAction::QuickSavePath => "快速保存并复制路径",
    }
}

fn action_value(draft: &Draft, action: ShortcutAction) -> &str {
    match action {
        ShortcutAction::Snip => &draft.values.snip_hotkey,
        ShortcutAction::Paste => &draft.values.paste_hotkey,
        ShortcutAction::Clipboard => &draft.values.clipboard_hotkey,
        ShortcutAction::QuickSavePath => &draft.values.quick_save_path_hotkey,
    }
}

fn set_hotkey(draft: &mut Draft, action: ShortcutAction, text: String) {
    match action {
        ShortcutAction::Snip => draft.values.snip_hotkey = text,
        ShortcutAction::Paste => draft.values.paste_hotkey = text,
        ShortcutAction::Clipboard => draft.values.clipboard_hotkey = text,
        ShortcutAction::QuickSavePath => draft.values.quick_save_path_hotkey = text,
    }
}

/// 把 egui 的按键事件转成热键模型。单独修饰键不会到这里（egui 不产生 Key 事件）。
fn record_hotkey(key: egui::Key, modifiers: egui::Modifiers) -> Result<Hotkey, String> {
    let mapped = map_egui_key(key)
        .ok_or_else(|| format!("暂不支持按键 {}；请在文本框里手动输入", key.name()))?;
    // 修饰键与按键映射都复用 hotkey 模块的同一张表：截图界面匹配配置值时
    // 走的是同一套转换，避免“录制存下来的键在界面里匹配不到”。
    let modifiers = HotkeyModifiers::from_egui(modifiers);
    Hotkey::new(modifiers, mapped).map_err(|err| err.to_string())
}

/// egui 的按键名与热键模型不是一一对应：F25–F35、标点、回车都没有对应项。
fn map_egui_key(key: egui::Key) -> Option<HotkeyKey> {
    HotkeyKey::from_egui(key)
}

fn backend_description(backend: PinBackend) -> &'static str {
    match backend {
        PinBackend::Auto => "优先使用原生 Wayland，不可用时回退 X11。",
        PinBackend::Wayland => "清晰、跟随分数缩放；置顶与任务栏表现由合成器决定。",
        PinBackend::X11 => "可以稳定置顶、不占任务栏；分数缩放时可能略模糊。",
    }
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(12.0);
    // 比默认 Heading 小一号：分组标题要能区分层级，但不能把纵向空间吃掉。
    ui.label(egui::RichText::new(title).size(16.0).strong());
    ui.add_space(4.0);
    ui.separator();
    ui.add_space(6.0);
}

/// 表单行：左侧固定宽度标签 + 右侧控件（可继续追加按钮）。
fn form_row<R>(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.horizontal(|ui| {
        if label.is_empty() {
            ui.add_space(LABEL_COLUMN + ui.spacing().item_spacing.x);
        } else {
            ui.add_sized(
                egui::vec2(LABEL_COLUMN, ui.spacing().interact_size.y),
                egui::Label::new(label).wrap_mode(egui::TextWrapMode::Truncate),
            );
        }
        add(ui)
    })
    .inner
}

/// 字段下方的说明文字：缩进到控件列、小一号灰色，避免与正文抢注意力。
fn form_hint(ui: &mut egui::Ui, text: &str) {
    indent_column(ui, |ui| {
        ui.add(
            egui::Label::new(egui::RichText::new(text).small().weak())
                .wrap_mode(egui::TextWrapMode::Wrap),
        );
    });
}

/// 缩进到控件列的一行内容（错误/警告等多色提示用）。
fn indent_column(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.add_space(LABEL_COLUMN + ui.spacing().item_spacing.x);
        add(ui);
    });
}

fn show_field_errors(ui: &mut egui::Ui, errors: &[FieldError], field: Field) {
    let color = ui.visuals().error_fg_color;
    for error in errors.iter().filter(|error| error.field == field) {
        ui.colored_label(color, &error.message);
    }
}

/// 某个字段是否有校验错误（窗口层决定要不要追加提示语时用）。
fn has_field_error(errors: &[FieldError], field: Field) -> bool {
    errors.iter().any(|error| error.field == field)
}

/// 后端控件被平台隐藏、但校验仍然生效时的补救提示。
///
/// Windows 不显示 `pin_backend` / `hotkey_backend` 控件。只把红字搬出来还不够：
/// 用户看不到控件，也就不知道去哪里改。这里明确给出两条出路（改配置文件 /
/// 恢复默认），避免保存按钮永久灰着却没有任何线索（复核 CFG-7）。
fn hidden_backend_error_hint(controls_visible: bool, has_error: bool) -> Option<&'static str> {
    (has_error && !controls_visible).then_some(
        "该后端字段在当前平台不生效（控件已隐藏）；请直接编辑配置文件，或点「恢复默认」。",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_settings_dispatch_covers_gnome_kde_and_other_desktops() {
        use KeyboardSettingsTarget::{Gnome, Kde, Manual};
        assert_eq!(keyboard_settings_target(true, true), Gnome);
        assert_eq!(keyboard_settings_target(true, false), Gnome);
        assert_eq!(keyboard_settings_target(false, true), Kde);
        assert_eq!(keyboard_settings_target(false, false), Manual);
    }

    #[test]
    fn maps_supported_egui_keys_to_the_hotkey_model() {
        assert_eq!(map_egui_key(egui::Key::S), Some(HotkeyKey::Letter('S')));
        assert_eq!(map_egui_key(egui::Key::Num0), Some(HotkeyKey::Digit(0)));
        assert_eq!(map_egui_key(egui::Key::F24), Some(HotkeyKey::Function(24)));
        assert_eq!(map_egui_key(egui::Key::ArrowUp), Some(HotkeyKey::Up));
        assert_eq!(map_egui_key(egui::Key::Enter), None, "回车不在支持集合里");
    }

    #[test]
    fn recording_uses_modifiers_and_rejects_printable_keys_without_them() {
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            record_hotkey(egui::Key::S, ctrl_shift).unwrap().format(),
            "Ctrl+Shift+S"
        );
        // 可打印键无修饰键会被全局热键吞掉，录制结果同样要经过模型校验。
        let err = record_hotkey(egui::Key::Num0, egui::Modifiers::NONE).unwrap_err();
        assert!(err.contains("必须搭配"), "{err}");
        assert_eq!(
            record_hotkey(
                egui::Key::Num0,
                egui::Modifiers {
                    ctrl: true,
                    ..Default::default()
                }
            )
            .unwrap()
            .format(),
            "Ctrl+0"
        );
    }

    #[test]
    fn function_keys_can_be_recorded_alone() {
        assert_eq!(
            record_hotkey(egui::Key::F24, egui::Modifiers::NONE)
                .unwrap()
                .format(),
            "F24"
        );
        let err = record_hotkey(egui::Key::Space, egui::Modifiers::NONE).unwrap_err();
        assert!(err.contains("必须搭配"), "{err}");
    }

    #[test]
    fn unsupported_keys_report_a_readable_error() {
        let err = record_hotkey(egui::Key::Enter, egui::Modifiers::NONE).unwrap_err();
        assert!(err.contains("暂不支持"), "{err}");
        assert!(err.contains("手动输入"), "{err}");
    }

    #[test]
    fn hotkey_action_maps_to_the_right_field_label_and_draft_slot() {
        // 录制、取值、红字归属都走同一套映射；这里验证两个动作不会写串。
        let mut draft = Draft::with_home(
            &crate::config::Config::default(),
            &crate::autostart::EntryStatus::Missing,
            &[],
            None,
        );

        assert_eq!(action_field(ShortcutAction::Snip), Field::SnipHotkey);
        assert_eq!(action_field(ShortcutAction::Paste), Field::PasteHotkey);
        assert_eq!(
            action_field(ShortcutAction::QuickSavePath),
            Field::QuickSavePathHotkey
        );
        assert_eq!(action_label(ShortcutAction::Snip), "截图热键");
        assert_eq!(action_label(ShortcutAction::Paste), "贴图热键");
        assert_eq!(
            action_label(ShortcutAction::QuickSavePath),
            "快速保存并复制路径"
        );

        set_hotkey(&mut draft, ShortcutAction::Snip, "Ctrl+Shift+S".into());
        assert_eq!(action_value(&draft, ShortcutAction::Snip), "Ctrl+Shift+S");
        assert_eq!(action_value(&draft, ShortcutAction::Paste), "F3");
        assert_eq!(
            action_value(&draft, ShortcutAction::QuickSavePath),
            "Ctrl+B"
        );

        set_hotkey(&mut draft, ShortcutAction::Paste, "Alt+F4".into());
        assert_eq!(action_value(&draft, ShortcutAction::Paste), "Alt+F4");

        set_hotkey(
            &mut draft,
            ShortcutAction::QuickSavePath,
            "Ctrl+Alt+B".into(),
        );
        assert_eq!(
            action_value(&draft, ShortcutAction::QuickSavePath),
            "Ctrl+Alt+B"
        );
    }

    #[test]
    fn escape_cancels_recording_before_asking_to_discard() {
        // 录制中按 Esc 只取消录制；不再因为文本框焦点或草稿 dirty 而失效。
        assert_eq!(
            escape_outcome(true, false),
            EscapeOutcome::CancelRecording,
            "录制中的 Esc 必须优先取消录制"
        );
        // 非录制状态下交给 request_close：dirty 会弹确认，clean 会直接关闭。
        assert_eq!(escape_outcome(false, false), EscapeOutcome::RequestClose);
        // 弹层打开时让弹层自己处理 Esc。
        assert_eq!(escape_outcome(false, true), EscapeOutcome::Ignore);
        assert_eq!(escape_outcome(true, true), EscapeOutcome::Ignore);
    }

    #[test]
    fn hidden_backend_controls_still_surface_errors_with_a_hint() {
        // CFG-7：Windows 隐藏了后端控件，但字段仍参与校验。错误必须照样显示，
        // 并在控件不可见时告诉用户去哪里改，否则保存按钮永久灰着且无线索。
        let errors = vec![FieldError {
            field: Field::PinBackend,
            message: "不支持的贴图后端「gpu」".into(),
        }];
        assert!(has_field_error(&errors, Field::PinBackend));
        assert!(!has_field_error(&errors, Field::HotkeyBackend));

        let hint = hidden_backend_error_hint(false, true).expect("控件隐藏且有错误时必须给提示");
        assert!(hint.contains("配置文件"), "{hint}");
        assert!(hint.contains("恢复默认"), "{hint}");
        assert_eq!(
            hidden_backend_error_hint(true, true),
            None,
            "控件可见时错误就显示在控件下方，不再叠加提示"
        );
        assert_eq!(hidden_backend_error_hint(false, false), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn graphical_session_detection_accepts_x11_or_wayland() {
        use std::ffi::OsStr;
        assert!(graphical_session_available(Some(OsStr::new(":99")), None));
        assert!(graphical_session_available(
            None,
            Some(OsStr::new("wayland-0"))
        ));
        assert!(!graphical_session_available(None, None));
        assert!(!graphical_session_available(Some(OsStr::new("")), None));
    }
}
