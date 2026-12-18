//! OCR：OpenAI 兼容视觉接口调用、跨进程排队、重试与结果解析。
//!
//! 截图、贴图、CLI 三个入口共用这里的实现，避免各自维护一套超时/退避：
//! 免费模型在高峰期「大概率 429」，参数一旦各自漂移，可用性就只剩一处是对的。
//!
//! 接口默认智谱（`glm-4.6v-flash`），但地址/模型/Key 都可在首选项里改：
//! 只要对方是 OpenAI 兼容的 `/chat/completions` 并接受 `data:` 图片 URL。
//!
//! 设计约束（详见 `.scratch/ocr/spec.md`）：
//! - 智谱免费模型限并发 1，而贴图是一图一进程，所以排队必须靠**跨进程文件锁**；
//! - 429 是秒回的，重试很便宜；成功耗时从 1 秒到 16 秒不等，单次超时不能太小；
//! - 请求只发选区，图片用 raw RGBA 重新编码 PNG（不带 EXIF/路径等元数据）。

use anyhow::{Context, Result};
use image::RgbaImage;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub(crate) mod view;

/// 默认接口：智谱开放平台的 OpenAI 兼容端点。
///
/// 首选项里可以改成任何 OpenAI 兼容服务（阿里云百炼、本地 Ollama/vLLM…），
/// 只要它接受 `image_url.url` 的 `data:` URL。
pub(crate) const DEFAULT_ENDPOINT: &str = "https://open.bigmodel.cn/api/paas/v4/chat/completions";
/// 默认模型：智谱免费视觉模型。
pub(crate) const DEFAULT_MODEL: &str = "glm-4.6v-flash";

/// 只要文字，不要解释。模型偶尔仍会包 markdown 围栏，`clean_text` 会兜底。
const PROMPT: &str =
    "请只输出图片中可见的文字，按原始版式保留换行，不要解释，不要使用 markdown 代码块。";

/// 长边上限。4K/高 DPI 选区直接上传会白烧 token，也会拖慢识别。
const MAX_EDGE: u32 = 2048;
/// base64 后的体积上限（接口侧约 10MB）。
const MAX_BASE64: usize = 9_500_000;

/// 单次请求超时。实测成功样本最长 16.3 s，60 s 留足余量。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// 整个识别（含重试）的时间预算。
const TOTAL_BUDGET: Duration = Duration::from_secs(120);
/// 取锁最长等待：一次识别最坏也要一分钟以上，排队不能比执行还短。
const LOCK_WAIT: Duration = Duration::from_secs(120);
const LOCK_POLL: Duration = Duration::from_millis(150);
/// 成功后继续持锁一小会儿，避开平台「1 秒内再发必 429」的窗口。
const COOLDOWN_AFTER_SUCCESS: Duration = Duration::from_millis(1500);

/// 8 次尝试 = 1 次首发 + 7 次重试。
const ATTEMPTS: u32 = 8;
/// 第 n 次失败后的等待秒数（实测 5 秒间隔成功率仅 2/10，必须指数退避）。
const BACKOFF_SECS: [u64; 7] = [2, 3, 5, 8, 12, 15, 20];

/// 识别失败的原因。退出码是 CLI 契约的一部分，集中在这里维护。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    /// 没有配置 API Key，或环境变量给了空值。
    NoKey,
    /// 等锁超过 [`LOCK_WAIT`]。
    QueueTimeout,
    /// 网络、HTTP、图片编码等请求侧失败。
    Request(String),
    /// 请求成功但没有任何文字。
    Empty,
}

impl Error {
    /// `pin-tool ocr` 的退出码：0/2/3/4/5，见 spec §8。
    pub(crate) fn exit_code(&self) -> i32 {
        match self {
            Self::NoKey => 2,
            Self::Request(_) => 3,
            Self::Empty => 4,
            Self::QueueTimeout => 5,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoKey => {
                write!(f, "未配置 API Key，请在首选项 → OCR 中填写")
            }
            Self::QueueTimeout => write!(f, "排队超时：前面还有识别任务没有结束"),
            Self::Request(message) => f.write_str(message),
            Self::Empty => f.write_str("未识别到文字"),
        }
    }
}

/// 识别过程中的状态，供结果窗展示。文案在这里统一，窗口层不再拼字符串。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    /// 锁被别的进程占着。
    Queued,
    /// 请求已发出（含重试后的每次尝试）。
    Uploading,
    /// 第 `attempt` 次尝试之前等待 `wait_secs` 秒。
    Retry {
        attempt: u32,
        total: u32,
        wait_secs: u64,
    },
}

impl Stage {
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Queued => "排队中，前面还有识别任务…".to_string(),
            Self::Uploading => "正在上传并识别…".to_string(),
            Self::Retry {
                attempt,
                total,
                wait_secs,
            } => format!("模型繁忙，准备第 {attempt}/{total} 次尝试（{wait_secs} 秒后）…"),
        }
    }
}

/// 一次有效请求的配置（已合入环境变量覆盖）。
pub(crate) struct Settings {
    pub key: String,
    pub model: String,
    pub endpoint: String,
    /// 是否发送 `thinking: {"type":"disabled"}`。
    ///
    /// 只有智谱网关认识这个字段；指向其他厂商时默认不发，避免 400。
    pub thinking: bool,
}

/// 从配置 + 环境变量解析请求参数。
///
/// 界面上的三项（地址/模型/Key）是常规入口；环境变量只用于开发与救急。
/// 新名字 `PIN_TOOL_OCR_*` 优先，仍接受旧的 `PIN_TOOL_GLM_*`（首日版本用过的名字）。
pub(crate) fn settings(config: &crate::config::Config) -> Settings {
    let key = resolve_key(env("OCR_API_KEY", "GLM_API_KEY"), &config.ocr_api_key);
    let model = env("OCR_MODEL", "GLM_MODEL")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            let configured = config.ocr_model.trim();
            if configured.is_empty() {
                DEFAULT_MODEL.to_string()
            } else {
                configured.to_string()
            }
        });
    let endpoint = env("OCR_BASE_URL", "GLM_BASE_URL")
        .map(|value| normalize_endpoint(&value))
        .unwrap_or_else(|| normalize_endpoint(&config.ocr_base_url));
    let thinking = match env("OCR_THINKING", "GLM_THINKING") {
        Some(value) => !value.trim().eq_ignore_ascii_case("off"),
        None => endpoint.contains("bigmodel.cn"),
    };
    Settings {
        key,
        model,
        endpoint,
        thinking,
    }
}

/// 读新名字，读不到再退回旧名字（同一个后缀）。
fn env(prefix: &str, legacy: &str) -> Option<String> {
    crate::config::env_value(prefix).or_else(|| crate::config::env_value(legacy))
}

/// 决定用哪个 API Key：环境变量优先，其次配置项，两者都 trim。
///
/// 环境变量经常是从文件/复制粘贴来的（`export PIN_TOOL_OCR_API_KEY=$(cat key.txt)`），
/// 尾部带换行；如果不 trim，那个 `\n` 会原样进 `Authorization: Bearer` 头，
/// 平台返回 401，而界面显示「API Key 无效」，排查半天也找不到真正原因。
///
/// 全空白按空值处理（`recognize` 会回 `NoKey` 而不是发出一次注定失败的请求）。
fn resolve_key(env_key: Option<String>, config_key: &str) -> String {
    env_key
        .map(|value| value.trim().to_string())
        .unwrap_or_else(|| config_key.trim().to_string())
}

/// 把「base 地址」或「完整端点」统一成完整 `/chat/completions` 地址。
///
/// 用户从各家文档里抄来的地址形态不一（有的带 `/v1`，有的直接给完整端点），
/// 这里统一补全，避免“地址少一段就 404”这种哑巴错误。
pub(crate) fn normalize_endpoint(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return DEFAULT_ENDPOINT.to_string();
    }
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/chat/completions")
    }
}

/// 识别结果。
#[derive(Debug)]
pub(crate) struct Outcome {
    pub text: String,
    pub elapsed: Duration,
    /// 响应里的 `usage.total_tokens`；本地兼容服务可能没有。
    pub tokens: Option<u64>,
}

/// 直接调用接口（CLI 与结果窗共用）。`on_stage` 只用于展示，不参与逻辑。
pub(crate) fn recognize(
    img: &RgbaImage,
    settings: &Settings,
    on_stage: &mut dyn FnMut(Stage),
) -> Result<Outcome, Error> {
    if settings.key.trim().is_empty() {
        return Err(Error::NoKey);
    }
    let started = Instant::now();
    // 编码（Lanczos3 缩放 + PNG + base64，可达几百毫秒）不消耗平台并发配额，
    // 必须在取锁之前做完：否则后面排队的进程要替前一个进程白等这段编码时间。
    let (b64, w, h) = encode_image(img)?;
    let mut lock = acquire_lock(started, on_stage)?;
    // 上一个请求刚结束时平台会短暂拒绝新请求（实测 1 秒内必 429）。
    // 冷却放在「取到锁之后」而不是「返回之前」：单次识别不必白等，
    // 只有紧接着的第二个请求才需要补时间。
    let cooldown = lock.cooldown_remaining();
    if !cooldown.is_zero() {
        let remaining = remaining_request_timeout(started.elapsed());
        if remaining.is_zero() {
            return Err(Error::Request("识别已达到 120 秒总预算".into()));
        }
        crate::debug_log!("ocr: cooldown {}ms", cooldown.as_millis());
        std::thread::sleep(cooldown.min(remaining));
    }

    on_stage(Stage::Uploading);
    // 只记尺寸/体积/模型，不记图片内容与识别正文。
    crate::debug_log!(
        "ocr: upload {}x{} b64={}kb model={}",
        w,
        h,
        b64.len() / 1024,
        settings.model
    );
    let body = request_body(settings, &b64).to_string();

    let mut last: Option<Error> = None;
    let mut attempts_made = 0;
    for attempt in 1..=ATTEMPTS {
        // 单次请求最多 60 秒，但还必须服从包含排队/退避的 120 秒总预算；
        // 否则排队 120 秒后再发一个完整 60 秒请求会实际拖到约 180 秒。
        let timeout = remaining_request_timeout(started.elapsed());
        if timeout.is_zero() {
            last = Some(Error::Request("识别已达到 120 秒总预算".into()));
            break;
        }
        let agent = ureq::AgentBuilder::new().timeout(timeout).build();
        attempts_made = attempt;
        match send(&agent, settings, &body) {
            Ok((text, tokens)) => {
                // 记下完成时间，让下一个请求在取锁时补冷却（不再拖慢本次返回）。
                lock.mark_success();
                let text = clean_text(&text);
                if text.is_empty() {
                    crate::debug_log!("ocr: empty elapsed={:.1}s", started.elapsed().as_secs_f32());
                    return Err(Error::Empty);
                }
                crate::debug_log!(
                    "ocr: ok elapsed={:.1}s tokens={:?} chars={}",
                    started.elapsed().as_secs_f32(),
                    tokens,
                    text.chars().count()
                );
                return Ok(Outcome {
                    text,
                    elapsed: started.elapsed(),
                    tokens,
                });
            }
            Err(failure) => {
                let retryable = failure.retryable;
                last = Some(failure.error);
                if !retryable || attempt == ATTEMPTS {
                    break;
                }
                let wait = BACKOFF_SECS[(attempt as usize - 1).min(BACKOFF_SECS.len() - 1)];
                if started.elapsed() + Duration::from_secs(wait) > TOTAL_BUDGET {
                    break;
                }
                on_stage(Stage::Retry {
                    attempt: attempt + 1,
                    total: ATTEMPTS,
                    wait_secs: wait,
                });
                crate::debug_log!("ocr: busy attempt={} wait={}s", attempt + 1, wait);
                std::thread::sleep(Duration::from_secs(wait));
            }
        }
    }

    let mut error = last.unwrap_or_else(|| Error::Request("识别失败".into()));
    if let Error::Request(message) = &mut error {
        if attempts_made > 1 {
            message.push_str(&format!("（共尝试 {attempts_made} 次）"));
        }
    }
    crate::debug_log!("ocr: failed attempts={} error={error}", attempts_made);
    Err(error)
}

/// 把带 alpha 的图铺到白底上；已完全不透明时借用原图（不拷贝）。
///
/// 为什么要 flatten：带洞截图的洞是 alpha=0，PNG 上传后多数 OCR 服务把它当
/// 黑色，整段文字会被识别成噪点。白底与「有洞但不透明」的视觉预期一致。
fn flatten_to_white(img: &RgbaImage) -> std::borrow::Cow<'_, RgbaImage> {
    if img.pixels().all(|pixel| pixel[3] == 255) {
        return std::borrow::Cow::Borrowed(img);
    }
    let mut out = img.clone();
    for pixel in out.pixels_mut() {
        let alpha = pixel[3] as u32;
        for channel in 0..3 {
            // src over white：半透明像素也按可见结果混合，而不是直接丢 alpha。
            pixel[channel] = ((pixel[channel] as u32 * alpha + 255 * (255 - alpha)) / 255) as u8;
        }
        pixel[3] = 255;
    }
    std::borrow::Cow::Owned(out)
}

/// 图片 → base64。返回 (base64, 实际宽, 实际高)。
fn encode_image(img: &RgbaImage) -> Result<(String, u32, u32), Error> {
    use base64::Engine as _;
    use image::ImageEncoder as _;

    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Err(Error::Request("选区为空，无法识别".into()));
    }
    // 带洞截图的洞是透明像素，多数 OCR 服务会把透明当黑色；先铺白底再上传。
    let flattened = flatten_to_white(img);
    let longest = w.max(h);
    let resized;
    let src: &RgbaImage = if longest > MAX_EDGE {
        let scale = MAX_EDGE as f32 / longest as f32;
        let nw = ((w as f32 * scale).round() as u32).max(1);
        let nh = ((h as f32 * scale).round() as u32).max(1);
        resized = image::imageops::resize(
            flattened.as_ref(),
            nw,
            nh,
            image::imageops::FilterType::Lanczos3,
        );
        &resized
    } else {
        flattened.as_ref()
    };

    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(
            src.as_raw(),
            src.width(),
            src.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|err| Error::Request(format!("图片编码失败：{err}")))?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    if b64.len() > MAX_BASE64 {
        return Err(Error::Request(format!(
            "图片过大（base64 {:.1}MB），请缩小选区后重试",
            b64.len() as f64 / (1024.0 * 1024.0)
        )));
    }
    Ok((b64, src.width(), src.height()))
}

fn request_body(settings: &Settings, b64: &str) -> serde_json::Value {
    // 统一发标准 data URL：智谱、阿里云百炼、Ollama 的 OpenAI 兼容接口都认；
    // 裸 base64 只有智谱宽容接受，换厂商会 400。
    let image_url = format!("data:image/png;base64,{b64}");
    let mut body = serde_json::json!({
        "model": settings.model,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "image_url", "image_url": { "url": image_url } },
                { "type": "text", "text": PROMPT }
            ]
        }]
    });
    if settings.thinking {
        body["thinking"] = serde_json::json!({ "type": "disabled" });
    }
    body
}

/// 一次发送的结果。`retryable` 与 `error` 分开：错误文案要保留原始原因，
/// 而「能不能重试」由状态码决定，不能靠字符串匹配。
struct Failure {
    error: Error,
    retryable: bool,
}

/// 单次同步请求可用的时间：既不超过常规 60 秒，也不越过总预算。
fn remaining_request_timeout(elapsed: Duration) -> Duration {
    REQUEST_TIMEOUT.min(TOTAL_BUDGET.saturating_sub(elapsed))
}

fn send(
    agent: &ureq::Agent,
    settings: &Settings,
    body: &str,
) -> Result<(String, Option<u64>), Failure> {
    let response = agent
        .post(&settings.endpoint)
        .set("Authorization", &format!("Bearer {}", settings.key))
        .set("Content-Type", "application/json")
        .send_string(body);

    let body_text = match response {
        Ok(response) => response.into_string().map_err(|err| Failure {
            error: Error::Request(format!("读取响应失败：{err}")),
            retryable: true,
        })?,
        Err(ureq::Error::Status(code, response)) => {
            // 错误体里通常有 `{"error":{"code":"1305",...}}`。只取状态码与错误码拼提示，
            // 不把响应正文（可能含请求回显）带进界面或日志。
            let detail = response.into_string().unwrap_or_default();
            let api_code = api_error_code(&detail);
            return Err(Failure {
                error: Error::Request(http_message(code, api_code.as_deref())),
                retryable: should_retry(code),
            });
        }
        Err(ureq::Error::Transport(transport)) => {
            // 地址写错/DNS 解析不到/端口没开属于配置错误：再重试 8 次只会让用户
            // 多等一分钟。只有 IO 类瞬时错误才值得退避重试。
            let retryable = !matches!(
                transport.kind(),
                ureq::ErrorKind::Dns
                    | ureq::ErrorKind::ConnectionFailed
                    | ureq::ErrorKind::InvalidUrl
                    | ureq::ErrorKind::UnknownScheme
            );
            return Err(Failure {
                error: Error::Request(format!("网络错误：{transport}")),
                retryable,
            });
        }
    };

    let value: serde_json::Value = serde_json::from_str(&body_text).map_err(|err| Failure {
        error: Error::Request(format!("响应不是合法 JSON：{err}")),
        retryable: true,
    })?;
    let text = extract_content(&value).ok_or_else(|| Failure {
        error: Error::Request("响应里没有 choices[0].message.content".into()),
        retryable: false,
    })?;
    let tokens = value
        .get("usage")
        .and_then(|usage| usage.get("total_tokens"))
        .and_then(|tokens| tokens.as_u64());
    Ok((text, tokens))
}

fn should_retry(status: u16) -> bool {
    status == 408 || status == 429 || status >= 500
}

/// 把 HTTP 状态码翻译成能指导用户下一步的文案。
fn http_message(status: u16, api_code: Option<&str>) -> String {
    let suffix = api_code
        .map(|code| format!("，错误码 {code}"))
        .unwrap_or_default();
    match status {
        401 => "API Key 无效（HTTP 401），请在首选项 → OCR 中检查".to_string(),
        402 => "账户余额不足（HTTP 402）".to_string(),
        429 => format!("模型繁忙（HTTP 429{suffix}）"),
        _ => format!("接口返回 HTTP {status}{suffix}"),
    }
}

/// 从错误体里取 `error.code`；智谱有时给字符串 `"1305"`，有时给数字。
fn api_error_code(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let code = value.get("error")?.get("code")?;
    code.as_str()
        .map(str::to_string)
        .or_else(|| code.as_u64().map(|code| code.to_string()))
}

/// 兼容两种 content 形态：字符串，或 `[{"type":"text","text":"…"}]` 数组。
fn extract_content(value: &serde_json::Value) -> Option<String> {
    let content = value
        .get("choices")?
        .get(0)?
        .get("message")?
        .get("content")?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let parts = content.as_array()?;
    let joined: Vec<&str> = parts
        .iter()
        .filter_map(|part| part.get("text").and_then(|text| text.as_str()))
        .collect();
    if joined.is_empty() {
        None
    } else {
        Some(joined.join("\n"))
    }
}

/// 去掉模型偶尔包上的 markdown 围栏，并统一换行。
///
/// 只处理「整段被 ``` 包住」这一种：正文里合法出现的反引号（例如代码截图）
/// 必须原样保留，不能见 ``` 就删。
fn clean_text(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();
    let cleaned = if trimmed.starts_with("```") && trimmed.ends_with("```") && trimmed.len() > 6 {
        let inner = &trimmed[3..trimmed.len() - 3];
        // 首行可能是语言标记（```text），整行丢掉。
        match inner.find('\n') {
            Some(index) => &inner[index + 1..],
            None => inner,
        }
    } else {
        trimmed
    };
    cleaned.trim().to_string()
}

/// 跨进程排队用的锁文件。
///
/// 用完即 Drop：排他锁绑定在文件句柄上，进程退出（包括被 kill）时操作系统会
/// 自动释放，不会留下「死锁」。
struct InterProcessLock {
    file: std::fs::File,
}

impl InterProcessLock {
    /// 距上一次成功请求不足 [`COOLDOWN_AFTER_SUCCESS`] 时，返回还差多少。
    ///
    /// 完成时间写在锁文件里而不是内存里：配额是平台侧、按账号算的，
    /// 排队的是不同进程，只有共享文件能让它们看到彼此。
    fn cooldown_remaining(&mut self) -> Duration {
        use std::io::{Read, Seek, SeekFrom};

        if self.file.seek(SeekFrom::Start(0)).is_err() {
            return Duration::ZERO;
        }
        let mut text = String::new();
        if self.file.read_to_string(&mut text).is_err() {
            return Duration::ZERO;
        }
        let Ok(finished_ms) = text.trim().parse::<u128>() else {
            // 首次运行（空文件）或格式不认识：不等待。
            return Duration::ZERO;
        };
        let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
            return Duration::ZERO;
        };
        let now_ms = now.as_millis();
        if now_ms <= finished_ms {
            // 时钟回拨：宁可少等，也不要卡住。
            return Duration::ZERO;
        }
        COOLDOWN_AFTER_SUCCESS.saturating_sub(Duration::from_millis((now_ms - finished_ms) as u64))
    }

    /// 记录本次成功完成的时间（毫秒时间戳），供下一个进程计算冷却。
    fn mark_success(&mut self) {
        use std::io::{Seek, SeekFrom, Write};

        let _ = self.file.set_len(0);
        if self.file.seek(SeekFrom::Start(0)).is_err() {
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let _ = self.file.write_all(now.to_string().as_bytes());
        let _ = self.file.flush();
    }
}

impl Drop for InterProcessLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

/// 取 `runtime/ocr.lock` 的排他锁，最长等 [`LOCK_WAIT`]。
///
/// 用轮询而不是阻塞锁：既要把「排队中」反馈给界面，也要能超时退出。
fn acquire_lock(
    started: Instant,
    on_stage: &mut dyn FnMut(Stage),
) -> Result<InterProcessLock, Error> {
    use fs2::FileExt as _;

    let dir = crate::config::runtime_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|err| Error::Request(format!("无法创建运行时目录：{err}")))?;
    let path = dir.join("ocr.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|err| Error::Request(format!("无法打开 {}：{err}", path.display())))?;

    let deadline = Instant::now() + LOCK_WAIT;
    let mut announced = false;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(InterProcessLock { file }),
            Err(err) if is_busy(&err) => {}
            // 权限/只读文件系统等真错误：再等也不会有结果。
            Err(err) => {
                return Err(Error::Request(format!(
                    "无法锁定 {}：{err}",
                    path.display()
                )))
            }
        }
        if Instant::now() >= deadline || started.elapsed() >= LOCK_WAIT {
            return Err(Error::QueueTimeout);
        }
        if !announced {
            on_stage(Stage::Queued);
            announced = true;
        }
        std::thread::sleep(LOCK_POLL);
    }
}

/// `try_lock_exclusive` 的失败是不是「别人正拿着锁」。
///
/// 白名单与其它跨进程锁共用（`fsutil::lock_is_busy`，见 pitfalls §7.1）：
/// Windows 的 `ERROR_LOCK_VIOLATION` 按 raw code 认；Unix 的 `PermissionDenied`
/// 是真权限问题，再等也不会有结果。
fn is_busy(err: &std::io::Error) -> bool {
    crate::fsutil::lock_is_busy(err)
}

/// 把图写成临时 raw，再启动结果窗进程。
///
/// 结果窗自己负责取锁、上传、展示；调用方（截图/贴图）不等待，
/// 这样贴图进程不需要线程，截图进程也能在浮层关闭后正常退出。
pub(crate) fn spawn_viewer(img: &RgbaImage) -> Result<()> {
    let path: PathBuf = crate::fsutil::save_temp_raw(img)?;
    let exe = crate::platform::windowless_executable()?;
    let mut command = viewer_command(&exe, &path);
    if let Err(err) = command.spawn() {
        // 启动失败就没人会读这张临时图了，立刻删掉。
        let _ = std::fs::remove_file(&path);
        return Err(err).context("failed to launch the OCR window");
    }
    Ok(())
}

/// 内部结果窗命令统一声明临时图所有权，避免viewer按文件名猜测并删除用户文件。
fn viewer_command(exe: &std::path::Path, path: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    command
        .arg("__ocr-view")
        .arg("--file")
        .arg(path)
        .arg("--ephemeral");
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_settings(thinking: bool) -> Settings {
        Settings {
            key: "test-key".to_string(),
            model: DEFAULT_MODEL.to_string(),
            endpoint: DEFAULT_ENDPOINT.to_string(),
            thinking,
        }
    }

    #[test]
    fn internal_viewer_command_explicitly_claims_ephemeral_file() {
        let command = viewer_command(
            std::path::Path::new("pin-tool"),
            std::path::Path::new("pin-test.pinraw"),
        );
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect();
        assert_eq!(
            args,
            vec!["__ocr-view", "--file", "pin-test.pinraw", "--ephemeral"]
        );
    }

    #[test]
    fn request_timeout_shrinks_with_the_total_budget() {
        assert_eq!(remaining_request_timeout(Duration::ZERO), REQUEST_TIMEOUT);
        assert_eq!(
            remaining_request_timeout(Duration::from_secs(90)),
            Duration::from_secs(30)
        );
        assert_eq!(
            remaining_request_timeout(TOTAL_BUDGET),
            Duration::ZERO,
            "总预算耗尽后不能再发起同步请求"
        );
        assert_eq!(
            remaining_request_timeout(TOTAL_BUDGET + Duration::from_secs(1)),
            Duration::ZERO
        );
    }

    #[test]
    fn backoff_is_monotonic_and_covers_all_retries() {
        assert_eq!(BACKOFF_SECS.len() as u32, ATTEMPTS - 1);
        for pair in BACKOFF_SECS.windows(2) {
            assert!(pair[1] >= pair[0], "退避必须单调不减：{BACKOFF_SECS:?}");
        }
        // 总退避必须落在总预算内，否则两套参数互相矛盾。
        let total: u64 = BACKOFF_SECS.iter().sum();
        assert!(total < TOTAL_BUDGET.as_secs(), "{total}s");
    }

    #[test]
    fn retry_only_on_transient_statuses() {
        for status in [408, 429, 500, 502, 503] {
            assert!(should_retry(status), "{status}");
        }
        for status in [400, 401, 402, 404] {
            assert!(!should_retry(status), "{status}");
        }
    }

    #[test]
    fn body_carries_image_and_thinking_only_when_enabled() {
        let body = request_body(&test_settings(true), "AAAA");
        assert_eq!(body["thinking"]["type"], "disabled");
        assert_eq!(
            body["messages"][0]["content"][0]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );
        assert_eq!(body["messages"][0]["content"][1]["type"], "text");

        let body = request_body(&test_settings(false), "AAAA");
        assert!(
            body.get("thinking").is_none(),
            "本地兼容服务不该收到 thinking"
        );
    }

    #[test]
    fn content_supports_string_and_parts_array() {
        let plain = serde_json::json!({
            "choices": [{ "message": { "content": "第一行\n第二行" } }]
        });
        assert_eq!(extract_content(&plain).as_deref(), Some("第一行\n第二行"));

        let parts = serde_json::json!({
            "choices": [{ "message": { "content": [
                { "type": "text", "text": "甲" },
                { "type": "text", "text": "乙" }
            ]}}]
        });
        assert_eq!(extract_content(&parts).as_deref(), Some("甲\n乙"));
        assert!(extract_content(&serde_json::json!({})).is_none());
    }

    #[test]
    fn clean_text_strips_outer_fence_but_keeps_inner_backticks() {
        assert_eq!(clean_text("```text\n甲\n乙\n```"), "甲\n乙");
        assert_eq!(clean_text("  甲\r\n乙  "), "甲\n乙");
        // 正文中间的反引号不能动。
        let inner = "print(`a`)\n```\nx\n```";
        assert_eq!(clean_text(inner), inner);
        assert_eq!(clean_text("```\n```"), "");
    }

    #[test]
    fn oversized_images_are_downscaled_to_the_long_edge_limit() {
        let img = RgbaImage::new(4096, 1000);
        let (b64, w, h) = encode_image(&img).unwrap();
        assert_eq!(w, MAX_EDGE);
        assert_eq!(h, 500, "等比缩放");
        assert!(!b64.is_empty());
    }

    #[test]
    fn small_images_are_sent_untouched() {
        let img = RgbaImage::new(100, 40);
        let (_, w, h) = encode_image(&img).unwrap();
        assert_eq!((w, h), (100, 40));
    }

    #[test]
    fn empty_selection_is_rejected() {
        let img = RgbaImage::new(0, 0);
        match encode_image(&img) {
            Err(Error::Request(message)) => assert!(message.contains("选区为空")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn transparent_holes_are_flattened_onto_white() {
        // 带洞截图的洞是 alpha=0：上传前必须铺白底，否则 OCR 会把洞当黑块。
        let mut img = RgbaImage::from_pixel(4, 4, image::Rgba([10, 20, 30, 255]));
        img.put_pixel(0, 0, image::Rgba([10, 20, 30, 0]));
        img.put_pixel(1, 0, image::Rgba([0, 0, 0, 128]));
        let flat = flatten_to_white(&img);
        assert_eq!(flat.get_pixel(0, 0), &image::Rgba([255, 255, 255, 255]));
        // 半透明按“叠在白底上的可见结果”混合。
        assert_eq!(flat.get_pixel(1, 0), &image::Rgba([127, 127, 127, 255]));
        // 不透明像素原样保留。
        assert_eq!(flat.get_pixel(2, 2), &image::Rgba([10, 20, 30, 255]));

        // 完全不透明时不拷贝（借用原图）。
        let opaque = RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255]));
        assert!(matches!(
            flatten_to_white(&opaque),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn missing_key_fails_before_any_request() {
        let img = RgbaImage::new(8, 8);
        let settings = Settings {
            key: "   ".to_string(),
            model: DEFAULT_MODEL.to_string(),
            endpoint: DEFAULT_ENDPOINT.to_string(),
            thinking: true,
        };
        match recognize(&img, &settings, &mut |_| {}) {
            Err(Error::NoKey) => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn exit_codes_match_the_cli_contract() {
        assert_eq!(Error::NoKey.exit_code(), 2);
        assert_eq!(Error::Request(String::new()).exit_code(), 3);
        assert_eq!(Error::Empty.exit_code(), 4);
        assert_eq!(Error::QueueTimeout.exit_code(), 5);
    }

    #[test]
    fn base_url_and_full_endpoint_normalize_to_the_same_thing() {
        assert_eq!(
            normalize_endpoint("https://open.bigmodel.cn/api/paas/v4"),
            DEFAULT_ENDPOINT
        );
        assert_eq!(
            normalize_endpoint(" https://open.bigmodel.cn/api/paas/v4/ "),
            DEFAULT_ENDPOINT
        );
        assert_eq!(normalize_endpoint(DEFAULT_ENDPOINT), DEFAULT_ENDPOINT);
        assert_eq!(
            normalize_endpoint("http://127.0.0.1:11434/v1"),
            "http://127.0.0.1:11434/v1/chat/completions"
        );
        // 空值回退默认，而不是拼出 `/chat/completions` 这种无效地址。
        assert_eq!(normalize_endpoint("   "), DEFAULT_ENDPOINT);
    }

    #[test]
    fn api_key_from_env_is_trimmed_before_use() {
        // 尾随换行（`$(cat key.txt)` 的常见产物）会让 Authorization 头带上 \n → 401。
        assert_eq!(
            resolve_key(Some(" sk-abc123\n".into()), "config-key"),
            "sk-abc123"
        );
        assert_eq!(
            resolve_key(Some("\r\n\tsk-abc123 \t".into()), "config-key"),
            "sk-abc123"
        );
        // 环境变量优先于配置项。
        assert_eq!(resolve_key(Some("env-key".into()), "config-key"), "env-key");
        // 全空白保持「未配置」语义：recognize 会直接返回 NoKey，不发请求。
        assert_eq!(resolve_key(Some(" \n\t ".into()), "config-key"), "");
        // 没有环境变量时用配置项，同样 trim。
        assert_eq!(resolve_key(None, "  config-key \n"), "config-key");
    }

    #[test]
    fn settings_follow_config_and_skip_thinking_for_other_providers() {
        let mut config = crate::config::Config {
            ocr_api_key: " config-key ".into(),
            ocr_model: " custom-model ".into(),
            ocr_base_url: "https://example.com/v1".into(),
            ..Default::default()
        };

        let resolved = settings(&config);
        assert_eq!(resolved.key, "config-key");
        assert_eq!(resolved.model, "custom-model");
        assert_eq!(resolved.endpoint, "https://example.com/v1/chat/completions");
        // 非智谱网关不发送 thinking。
        assert!(!resolved.thinking);

        // 空白模型名回退默认，避免把空字符串发给接口。
        config.ocr_model = "   ".into();
        assert_eq!(settings(&config).model, DEFAULT_MODEL);
    }
}
