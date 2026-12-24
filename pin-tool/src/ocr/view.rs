//! OCR 结果窗（`__ocr-view`）：排队/重试状态、可编辑结果、复制与另存。
//!
//! 一次识别对应一个独立进程：
//! - 截图浮层点击后立刻关闭，不把「关窗后还要活着」的视口生命周期塞回截图进程；
//! - 贴图进程同样只需要 spawn，不需要线程/mpsc；
//! - 关掉窗口就等于放弃这次识别，锁随进程退出自动释放。

use anyhow::{Context, Result};
use eframe::egui;
use image::RgbaImage;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ocr::{self, Error, Outcome, Stage};
use crate::save_dialog::{SaveDialog, SavePathChoice};

const WINDOW_TITLE: &str = "OCR 识别结果";
const DEFAULT_SIZE: [f32; 2] = [560.0, 420.0];
/// 「已复制」这类提示的显示时长。
const NOTICE_DURATION: Duration = Duration::from_secs(3);
/// 忙时刷新间隔：状态变化来自工作线程，必须主动要帧才看得到。
const BUSY_REPAINT: Duration = Duration::from_millis(120);

/// 工作线程 → 界面的消息。
///
/// `generation` 标记这条消息属于哪一次识别请求：「重新识别」会启动新的线程，
/// 但旧线程仍在运行，它的消息必须能被识别出来并丢弃。
enum Msg {
    Stage { stage: Stage, generation: u64 },
    Done { outcome: Outcome, generation: u64 },
    Failed { error: Error, generation: u64 },
}

pub(crate) fn run(file: PathBuf, ephemeral: bool) -> Result<()> {
    // 临时图的所有权只能由内部 spawn 显式声明；名字像 pin-*.pinraw 不足以
    // 证明文件属于本程序。直接调用隐藏命令时默认完整保留用户文件。
    let image = crate::fsutil::load_pin_image(&file)
        .with_context(|| format!("无法读取待识别图片 {}", file.display()))?;
    remove_temp_image(&file, ephemeral);
    let image = Arc::new(image);

    let (tx, rx) = std::sync::mpsc::channel();
    spawn_worker(image.clone(), tx, 0);

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(WINDOW_TITLE)
        .with_inner_size(DEFAULT_SIZE)
        .with_min_inner_size([400.0, 260.0])
        .with_resizable(true)
        // 与 daemon / 首选项共用 app id，任务栏才能归到同一组。
        .with_app_id("pin.tool.PinTool");
    if let Some(position) = cascade_position() {
        viewport = viewport.with_position(position);
    }
    let options = crate::renderer::native_options(viewport);

    crate::renderer::run_native(
        "pin-tool-ocr",
        options,
        Box::new(move |cc| Ok(Box::new(ViewApp::new(cc, image, rx)))),
    )
    .map_err(|err| anyhow::anyhow!("无法打开 OCR 结果窗：{err}（需要可用的图形会话）"))
}

/// 只有内部调用方明确声明 ephemeral 时才删除；默认路径不碰用户文件。
fn remove_temp_image(path: &std::path::Path, ephemeral: bool) {
    if ephemeral {
        let _ = std::fs::remove_file(path);
    }
}

/// 结果窗初始位置：主屏中心 + 按 PID 派生的 0–96 px 偏移。
///
/// 连点几次会开多个窗口，完全重叠时用户分不清哪个是最新的；
/// 这里用进程号而不是浏览器式的全局计数，避免引入跨进程状态。
fn cascade_position() -> Option<egui::Pos2> {
    let monitors = xcap::Monitor::all().ok()?;
    let monitor = monitors
        .iter()
        .find(|monitor| monitor.is_primary().unwrap_or(false))
        .or_else(|| monitors.first())?;
    // xcap 给的是物理像素，窗口坐标是逻辑点：与截图的换算约定保持一致。
    let scale = monitor.scale_factor().unwrap_or(1.0).max(0.5);
    let x = monitor.x().ok()? as f32 / scale;
    let y = monitor.y().ok()? as f32 / scale;
    let width = monitor.width().ok()? as f32 / scale;
    let height = monitor.height().ok()? as f32 / scale;
    let step = (std::process::id() % 5) as f32 * 24.0;
    Some(egui::Pos2::new(
        x + (width - DEFAULT_SIZE[0]) / 2.0 + step,
        y + (height - DEFAULT_SIZE[1]) / 2.0 + step,
    ))
}

/// 识别线程：一次窗口生命周期内可能被「重新识别」重启多次。
///
/// HTTP 请求本身无法真正取消：旧线程会一直跑到 `recognize` 返回为止。这里不给
/// 线程传中止信号，而是让每条消息带上 `generation`，由界面侧丢弃过期结果，
/// 保证旧请求再晚返回也写不回当前窗口。
fn spawn_worker(image: Arc<RgbaImage>, tx: Sender<Msg>, generation: u64) {
    let worker_tx = tx.clone();
    let spawned = std::thread::Builder::new()
        .name("ocr-request".into())
        .spawn(move || {
            let config = crate::config::load();
            let settings = ocr::settings(&config);
            let stage_tx = worker_tx.clone();
            let mut on_stage = move |stage: Stage| {
                let _ = stage_tx.send(Msg::Stage { stage, generation });
            };
            match ocr::recognize(&image, &settings, &mut on_stage) {
                Ok(outcome) => {
                    let _ = worker_tx.send(Msg::Done {
                        outcome,
                        generation,
                    });
                }
                Err(err) => {
                    let _ = worker_tx.send(Msg::Failed {
                        error: err,
                        generation,
                    });
                }
            }
        });
    if let Err(err) = spawned {
        let _ = tx.send(Msg::Failed {
            error: Error::Request(format!("无法启动识别线程：{err}")),
            generation,
        });
    }
}

/// 消息是否属于已作废的请求。
///
/// 抽成纯函数便于单测：判断只看代号是否等于当前值，不依赖线程或界面状态。
fn is_stale(current: u64, incoming: u64) -> bool {
    current != incoming
}

/// OCR「另存为」打开中的对话框与点击时的文本快照。
///
/// 对话框改为异步后，打开期间用户仍可继续编辑文本框；保存内容必须固定为
/// 点击按钮那一刻的文本，不能出现“保存后文本又变了一半”的错位。
struct PendingTextSave {
    dialog: SaveDialog,
    default: PathBuf,
    text: String,
}

struct ViewApp {
    image: Arc<RgbaImage>,
    rx: Receiver<Msg>,
    /// 当前有效的请求代号：每次「重新识别」自增，旧代号的消息一律丢弃。
    generation: u64,
    /// 当前阶段文案（排队/上传/重试）；完成后清空。
    status: String,
    /// 完成后的元信息行（耗时、tokens）。
    info: Option<String>,
    busy: bool,
    text: String,
    error: Option<String>,
    notice: Option<(String, Instant)>,
    /// 「另存为」对话框打开期间为 Some；打开期间按钮置灰防重复触发。
    pending_save: Option<PendingTextSave>,
}

impl ViewApp {
    fn new(cc: &eframe::CreationContext<'_>, image: Arc<RgbaImage>, rx: Receiver<Msg>) -> Self {
        // 结果里可能全是中文，必须先把 CJK 字体装上（贴图窗同样处理）。
        crate::font::install(&cc.egui_ctx);
        Self::with_state(image, rx)
    }

    /// 不依赖 `CreationContext` 的状态构造，供单测直接验证收发语义。
    ///
    /// 界面**不持有** `Sender`：只要窗口还留着一个 sender，worker 线程 panic 后
    /// channel 也不会断开，`TryRecvError::Disconnected` 永远不触发，界面就会
    /// 永久转圈（M8）。「重新识别」每次新建一条 channel 并替换 `rx`。
    fn with_state(image: Arc<RgbaImage>, rx: Receiver<Msg>) -> Self {
        Self {
            image,
            rx,
            generation: 0,
            status: "正在准备识别…".to_string(),
            info: None,
            busy: true,
            text: String::new(),
            error: None,
            notice: None,
            pending_save: None,
        }
    }

    fn drain_messages(&mut self) {
        loop {
            match self.rx.try_recv() {
                // 过期请求的消息直接丢弃并继续排空队列：旧线程不会停止，
                // 它的 Stage/Done/Failed 都可能晚到，不能覆盖当前这一轮的状态。
                Ok(Msg::Stage { stage, generation }) => {
                    if is_stale(self.generation, generation) {
                        continue;
                    }
                    self.status = stage.label();
                    self.busy = true;
                }
                Ok(Msg::Done {
                    outcome,
                    generation,
                }) => {
                    if is_stale(self.generation, generation) {
                        continue;
                    }
                    self.text = outcome.text;
                    self.info = Some(match outcome.tokens {
                        Some(tokens) => format!(
                            "识别完成 · {:.1}s · {tokens} tokens",
                            outcome.elapsed.as_secs_f32()
                        ),
                        None => format!("识别完成 · {:.1}s", outcome.elapsed.as_secs_f32()),
                    });
                    self.status.clear();
                    self.busy = false;
                    self.auto_copy();
                }
                Ok(Msg::Failed { error, generation }) => {
                    if is_stale(self.generation, generation) {
                        continue;
                    }
                    self.error = Some(error.to_string());
                    self.status.clear();
                    self.busy = false;
                }
                Err(TryRecvError::Empty) => break,
                // 线程异常结束（panic）：不要永远转圈。
                Err(TryRecvError::Disconnected) => {
                    if self.busy {
                        self.error = Some("识别线程意外结束".to_string());
                    }
                    self.status.clear();
                    self.busy = false;
                    break;
                }
            }
        }
    }

    /// 识别成功后的自动复制。配置在**完成时**重读：
    /// 用户在识别过程中改了首选项，下一次动作就能生效。
    fn auto_copy(&mut self) {
        if !crate::config::load().ocr_auto_copy {
            return;
        }
        match crate::clipboard::set_text(&self.text) {
            Ok(()) => self.set_notice("已复制到剪贴板"),
            Err(err) => {
                let color_free = format!("{err:#}");
                self.error = Some(format!("自动复制失败：{color_free}"));
            }
        }
    }

    fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now()));
    }

    fn retry(&mut self) {
        // 先作废旧代号再启新线程：旧线程不会被真正中止（HTTP 请求无法取消），
        // 但它的消息从此刻起都会被当成过期结果丢弃。新 channel 也让旧 sender
        // 失效；界面自己不留 sender，worker 死亡才能通过 Disconnected 看出来。
        self.generation = self.generation.wrapping_add(1);
        self.error = None;
        self.info = None;
        self.text.clear();
        self.busy = true;
        self.status = "正在准备识别…".to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        self.rx = rx;
        spawn_worker(self.image.clone(), tx, self.generation);
    }

    fn save_text(&mut self) {
        if self.pending_save.is_some() {
            return;
        }
        let config = crate::config::load();
        let stamp = crate::capture::timestamp_name();
        let stem = stamp.strip_suffix(".png").unwrap_or(&stamp);
        let name = format!("OCR_{}.txt", stem.trim_start_matches("PinTool_"));
        let default = config.quick_save_dir.join(name);
        let _ = std::fs::create_dir_all(&config.quick_save_dir);
        crate::debug_log!("ocr: save as requested default={}", default.display());
        self.pending_save = Some(PendingTextSave {
            dialog: SaveDialog::start(&default),
            default,
            text: self.text.clone(),
        });
    }

    /// 轮询异步保存对话框；结果到了再写文件并显示提示。
    fn poll_save(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.pending_save.as_mut() else {
            return;
        };
        let choice = match pending.dialog.poll() {
            Some(choice) => choice,
            None => {
                ctx.request_repaint_after(Duration::from_millis(30));
                return;
            }
        };
        let pending = self.pending_save.take().unwrap();
        let path = match choice {
            SavePathChoice::Picked(path) => path,
            SavePathChoice::Cancelled => {
                crate::debug_log!("ocr: save dialog cancelled");
                ctx.request_repaint();
                return;
            }
            // 没有可用的系统文件对话框（Linux 缺 zenity/kdialog/DDE）时不要变成
            // 死按钮：落到 Quick Save 目录并说清楚。
            SavePathChoice::Unavailable => pending.default,
        };
        crate::debug_log!("ocr: save dialog picked {}", path.display());
        match crate::fsutil::write_atomic(&path, pending.text.as_bytes()) {
            Ok(()) => self.set_notice(format!("已保存 {}", path.display())),
            Err(err) => self.error = Some(format!("保存失败：{err:#}")),
        }
        ctx.request_repaint();
    }

    fn action_bar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        let can_use_text = !self.text.is_empty();
        ui.horizontal(|ui| {
            // 「复制」按钮已移除：识别成功默认自动复制（ocr_auto_copy），
            // 需要重新复制编辑后的内容时直接选中文本 Ctrl+C，不再占一个按钮。
            if ui
                .add_enabled(
                    can_use_text && self.pending_save.is_none(),
                    egui::Button::new("另存为"),
                )
                .clicked()
            {
                self.save_text();
            }
            if ui
                .add_enabled(!self.busy, egui::Button::new("重新识别"))
                .clicked()
            {
                self.retry();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("关闭").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                // 文本框可编辑，提示用户改完再复制是正常用法。
                ui.weak("结果可编辑");
            });
        });
    }
}

impl eframe::App for ViewApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_messages();
        self.poll_save(ctx);

        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        egui::TopBottomPanel::bottom("ocr-actions").show(ctx, |ui| self.action_bar(ui));
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                if self.busy {
                    ui.spinner();
                    ui.label(&self.status);
                } else if let Some(info) = &self.info {
                    ui.label(info);
                }
                if let Some((notice, at)) = &self.notice {
                    if at.elapsed() < NOTICE_DURATION {
                        ui.colored_label(egui::Color32::from_rgb(0, 150, 0), notice);
                    } else {
                        self.notice = None;
                    }
                }
            });
            if let Some(error) = &self.error {
                let color = ui.visuals().error_fg_color;
                ui.colored_label(color, error);
            }
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_sized(
                        ui.available_size(),
                        egui::TextEdit::multiline(&mut self.text)
                            .desired_width(f32::INFINITY)
                            .hint_text("识别结果会显示在这里"),
                    );
                });
        });

        if self.busy {
            // 状态由工作线程推进，没有输入事件时也要持续刷帧。
            ctx.request_repaint_after(BUSY_REPAINT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocr_view_keeps_matching_filename_unless_ephemeral_is_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let user_file = dir.path().join("pin-用户照片.pinraw");
        std::fs::write(&user_file, b"keep me").unwrap();

        remove_temp_image(&user_file, false);
        assert!(user_file.exists(), "默认不能按文件名删除用户文件");

        remove_temp_image(&user_file, true);
        assert!(!user_file.exists(), "内部临时图显式声明后才删除");
    }

    #[test]
    fn stale_generation_is_dropped() {
        assert!(!is_stale(3, 3), "同一代号的当前请求必须处理");
        assert!(is_stale(3, 2), "旧代号的 Stage/Done/Failed 必须丢弃");
        assert!(is_stale(1, 0), "重新识别后，初始请求的结果也算过期");
    }

    #[test]
    fn worker_death_stops_the_spinner() {
        // M8：界面不持有 Sender；worker 的 sender 全部 drop 后必须走
        // Disconnected 分支，而不是永远显示「正在准备识别…」。
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = ViewApp::with_state(Arc::new(RgbaImage::new(4, 4)), rx);
        assert!(app.busy, "初始状态在等识别结果");

        drop(tx); // 模拟 worker 线程结束（panic 时 sender 同样是 drop）
        app.drain_messages();

        assert!(!app.busy, "线程结束后不能继续转圈");
        assert_eq!(app.error.as_deref(), Some("识别线程意外结束"));
        assert!(app.status.is_empty());
    }
}
