//! 滚动拼接、运动先验、后滚搜索与视口的单元/回归测试。

use super::*;
use image::{imageops, Rgba};
use std::time::Duration;

fn noise(width: u32, height: u32, salt: u32) -> RgbaImage {
    let mut image = RgbaImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let mut state = x
                .wrapping_mul(0x9E37_79B1)
                .wrapping_add(y.wrapping_mul(0x85EB_CA77))
                .wrapping_add(salt);
            state ^= state >> 16;
            state = state.wrapping_mul(0x7FEB_352D);
            state ^= state >> 15;
            image.put_pixel(
                x,
                y,
                Rgba([
                    (state & 0xFF) as u8,
                    ((state >> 8) & 0xFF) as u8,
                    ((state >> 16) & 0xFF) as u8,
                    255,
                ]),
            );
        }
    }
    image
}

fn pattern(width: u32, height: u32) -> RgbaImage {
    noise(width, height, 0xC2B2_AE35)
}

fn frame_at(source: &RgbaImage, offset: u32, height: u32) -> RgbaImage {
    imageops::crop_imm(source, 0, offset, source.width(), height).to_image()
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// 把指定行整体提亮红色通道 3 个值，模拟「同一张卡片的两份副本里，其中一份的
/// 懒加载图片已经显示」。两份内容只差这几行像素：匹配分数略高，但远低于容差。
fn brighten_rows(image: &mut RgbaImage, rows: std::ops::Range<u32>) {
    for y in rows {
        for x in 0..image.width() {
            let pixel = *image.get_pixel(x, y);
            image.put_pixel(
                x,
                y,
                Rgba([pixel[0].saturating_add(3), pixel[1], pixel[2], pixel[3]]),
            );
        }
    }
}

/// 在右侧滚动条区域（匹配时被忽略的右边缘）画一段灰色竖条。
///
/// 只用于让整帧平均差越过 `unchanged_tolerance`，避免测试帧走进「整帧不变」
/// 分支；匹配采样宽度不含这几列，因此不会影响对齐结果。真实会话里滚动条
/// 本来就会随页面移动，属于同一种「画面变了但页面内容没变」的情况。
fn paint_scrollbar(image: &mut RgbaImage) {
    for y in 40..80u32 {
        for x in 56..64u32 {
            image.put_pixel(x, y, Rgba([200, 200, 200, 255]));
        }
    }
}

/// 一页「正文 → 同一张卡片 ×3 → 后续正文」的测试页（帧高 160）。
///
/// 卡片底部 16 行纯白：相邻帧的底部因此不会因为周期内容而逐行相同，避免被
/// 固定底栏检测误伤。第 1 张卡片带两行轻微提亮，模拟「这一份副本的图片已加载」。
fn page_with_repeated_cards() -> RgbaImage {
    let mut card = noise(64, 80, 55);
    for y in 64..80u32 {
        for x in 0..64u32 {
            card.put_pixel(x, y, Rgba([255, 255, 255, 255]));
        }
    }
    let mut page = noise(64, 800, 56);
    for top in [400u32, 480, 560] {
        imageops::overlay(&mut page, &card, 0, top as i64);
    }
    brighten_rows(&mut page, 410..412);
    page
}

/// 一页「正文 → 大片纯白留白 → 正文」的测试页（帧高 400）。
fn page_with_a_solid_gap() -> RgbaImage {
    let mut page = RgbaImage::from_pixel(64, 1600, Rgba([255, 255, 255, 255]));
    imageops::overlay(&mut page, &noise(64, 150, 11), 0, 0);
    imageops::overlay(&mut page, &noise(64, 1050, 12), 0, 550);
    page
}

/// 参考实现：对所有偏移做完整带评分（优化前的行为）。
fn full_band_scores(
    session: &Session,
    frame: &RgbaImage,
    band_top: u32,
    band_h: u32,
    tail_start: i64,
    tail_len: u32,
) -> Vec<(i64, f32)> {
    let tail = &session.canvas[(tail_start as usize) * session.width as usize * 4..];
    let max_q = tail_len - band_h;
    (0..=max_q)
        .map(|q| {
            let base = tail_start + q as i64 - band_top as i64;
            (
                base,
                band_score(
                    frame,
                    band_top,
                    band_h,
                    tail,
                    q,
                    session.width,
                    session.sample_width,
                    session.config.horizontal_stride,
                ),
            )
        })
        .collect()
}

#[test]
fn coarse_scan_still_refines_the_full_scan_best() {
    // 粗扫只用来挑候选；真正的匹配分数必须仍来自完整带评分。
    // 对唯一最优（随机纹理）页面，细扫结果必须包含全扫的最优 base。
    let source = pattern(96, 1600);
    let mut session = Session::new(frame_at(&source, 0, 220), ms(0), Config::default()).unwrap();
    let _ = session.feed(frame_at(&source, 90, 220), ms(100));
    let frame = frame_at(&source, 180, 220);
    let tail_len = frame.height().min(session.canvas_h);
    let tail_start = (session.canvas_h - tail_len) as i64;

    for band in session.candidate_bands(&frame, session.frame_h) {
        // 只比较「整条带都落在当前帧与画布重叠区」的候选带：
        // 越界的带没有真实对齐位置，全扫得到的只是伪最优，find_match 会在
        // validation_score 阶段拒绝它，不适合拿来当对比基准。
        let true_base = 180i64;
        let q_true = true_base + band.top as i64 - tail_start;
        if q_true < 0 || q_true + band.height as i64 > tail_len as i64 {
            continue;
        }
        let Some(refined) = session.band_scores(
            &frame,
            band.top,
            band.height,
            tail_start,
            tail_len,
            band.variance,
        ) else {
            continue;
        };
        let full = full_band_scores(
            &session,
            &frame,
            band.top,
            band.height,
            tail_start,
            tail_len,
        );
        let full_best = full.iter().min_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
        assert_eq!(
            full_best.0, true_base,
            "测试夹具本身应让全扫找到真实对齐位置（band top={}）",
            band.top
        );
        let matched = refined
            .iter()
            .find(|(base, _)| *base == full_best.0)
            .unwrap_or_else(|| {
                panic!(
                    "粗扫候选没有覆盖全扫最优 base={}（band top={}）",
                    full_best.0, band.top
                )
            });
        assert!(
            (matched.1 - full_best.1).abs() < 0.001,
            "细扫分数必须与全扫一致"
        );
        assert!(
            refined.len() <= COARSE_CANDIDATES * (2 * REFINE_WINDOW as usize + 1),
            "细扫只应覆盖候选邻域，不能退化成全扫"
        );
    }
}

fn expected(source: &RgbaImage, height: u32) -> Vec<u8> {
    imageops::crop_imm(source, 0, 0, source.width(), height)
        .to_image()
        .into_raw()
}

#[test]
fn appends_downward_continuously() {
    let source = pattern(96, 600);
    let mut session = Session::new(frame_at(&source, 0, 180), ms(0), Config::default()).unwrap();

    let first = session.feed(frame_at(&source, 60, 180), ms(100));
    assert_eq!(first.added, 60, "向下滚动 60px 只应追加 60 行");
    assert_eq!(first.stop, None);
    assert_eq!(first.matched.unwrap().base, 60);

    let second = session.feed(frame_at(&source, 130, 180), ms(200));
    assert_eq!(second.added, 70);
    assert_eq!(second.stop, None);

    let stitched = session.finish(StopReason::User);
    assert_eq!(stitched.image.dimensions(), (96, 310));
    assert_eq!(stitched.appended_rows, 130);
    assert_eq!(stitched.stop, StopReason::User);
    assert_eq!(
        Arc::try_unwrap(stitched.image).unwrap().into_raw(),
        expected(&source, 310)
    );
}

#[test]
fn supports_the_minimum_24px_overlap() {
    let source = pattern(64, 400);
    let mut session = Session::new(frame_at(&source, 0, 120), ms(0), Config::default()).unwrap();

    // 新帧从 96 开始，只剩 24px 重叠；顶部候选带必须能匹配。
    let progress = session.feed(frame_at(&source, 96, 120), ms(100));
    assert_eq!(progress.added, 96);
    assert_eq!(progress.stop, None);

    let stitched = session.finish(StopReason::User);
    assert_eq!(stitched.image.dimensions(), (64, 216));
    assert_eq!(
        Arc::try_unwrap(stitched.image).unwrap().into_raw(),
        expected(&source, 216)
    );
}

#[test]
fn below_minimum_overlap_is_not_stitched() {
    let source = pattern(64, 500);
    let mut session = Session::new(frame_at(&source, 0, 120), ms(0), Config::default()).unwrap();

    // 97/98/99 与画布都只剩 23/22/21px 重叠，不能猜测；三帧后停止。
    let first = session.feed(frame_at(&source, 97, 120), ms(100));
    assert_eq!(first.added, 0);
    assert_eq!(first.stop, None);
    let _ = session.feed(frame_at(&source, 98, 120), ms(200));
    let third = session.feed(frame_at(&source, 99, 120), ms(300));
    assert_eq!(third.stop, Some(StopReason::Lost));

    let stitched = session.finish(StopReason::User);
    assert_eq!(stitched.image.height(), 120);
    assert_eq!(stitched.stop, StopReason::Lost);
}

#[test]
fn a_fixed_header_is_stitched_only_once() {
    let source = pattern(96, 600);
    let header = pattern(96, 24);
    let frame_h = 180;
    // 抓取区域顶部 24px 固定不动，下面 156px 随页面滚动。
    let with_header = |offset: u32| {
        let mut frame = RgbaImage::new(96, frame_h);
        imageops::overlay(&mut frame, &header, 0, 0);
        imageops::overlay(&mut frame, &frame_at(&source, offset, frame_h - 24), 0, 24);
        frame
    };

    let mut session = Session::new(with_header(0), ms(0), Config::default()).unwrap();
    let progress = session.feed(with_header(60), ms(100));
    assert_eq!(progress.added, 60);
    assert_eq!(progress.stop, None);

    let stitched = session.finish(StopReason::User);
    let mut expected_image = RgbaImage::new(96, 240);
    imageops::overlay(&mut expected_image, &header, 0, 0);
    imageops::overlay(&mut expected_image, &frame_at(&source, 0, 216), 0, 24);
    assert_eq!(stitched.image.dimensions(), (96, 240));
    assert_eq!(
        Arc::try_unwrap(stitched.image).unwrap().into_raw(),
        expected_image.into_raw()
    );
}

/// 构造“滚动内容 + 帧底固定底栏”的帧。
fn frame_with_footer(
    source: &RgbaImage,
    offset: u32,
    frame_h: u32,
    footer: &RgbaImage,
) -> RgbaImage {
    let content_h = frame_h - footer.height();
    let mut frame = RgbaImage::new(source.width(), frame_h);
    imageops::overlay(&mut frame, &frame_at(source, offset, content_h), 0, 0);
    imageops::overlay(&mut frame, footer, 0, content_h as i64);
    frame
}

#[test]
fn a_fixed_footer_is_stitched_only_once() {
    // 选区底部 12px 是固定输入框：它逐帧覆盖在页面内容上。
    // 剔除后长图应只包含滚动内容，且高度与真实内容完全一致。
    let source = pattern(96, 600);
    let footer = noise(96, 12, 0xF007);
    let frame_h = 180;
    let content_h = frame_h - 12;

    let mut session = Session::new(
        frame_with_footer(&source, 0, frame_h, &footer),
        ms(0),
        Config::default(),
    )
    .unwrap();
    let first = session.feed(frame_with_footer(&source, 60, frame_h, &footer), ms(100));
    assert_eq!(first.added, 60, "固定底栏不应算新增行");
    assert_eq!(first.stop, None);

    let second = session.feed(frame_with_footer(&source, 130, frame_h, &footer), ms(200));
    assert_eq!(second.added, 70);

    let stitched = session.finish(StopReason::User);
    assert_eq!(stitched.image.height(), content_h + 130);
    assert_eq!(
        Arc::try_unwrap(stitched.image).unwrap().into_raw(),
        expected(&source, content_h + 130)
    );
}

#[test]
fn a_footer_only_page_does_not_grow_with_the_footer() {
    // 底栏占帧高的一小部分、内容区仍能滚动：画布高度只随内容增长。
    let source = pattern(80, 400);
    let footer = noise(80, 16, 0xBADF);
    let frame_h = 160;
    let mut session = Session::new(
        frame_with_footer(&source, 0, frame_h, &footer),
        ms(0),
        Config::default(),
    )
    .unwrap();

    for (index, offset) in [40u32, 80, 120].into_iter().enumerate() {
        let progress = session.feed(
            frame_with_footer(&source, offset, frame_h, &footer),
            ms(100 + index as u64 * 100),
        );
        assert_eq!(progress.added, 40, "每帧只应新增 40 行真实内容");
        assert_eq!(progress.stop, None);
    }

    let stitched = session.finish(StopReason::User);
    assert_eq!(stitched.image.height(), frame_h - 16 + 120);
    assert_eq!(
        Arc::try_unwrap(stitched.image).unwrap().into_raw(),
        expected(&source, frame_h - 16 + 120)
    );
}

#[test]
fn blank_bottom_margins_are_not_mistaken_for_a_footer() {
    // 文本页面底部正好是行距留白：连续两帧相同、且上方紧挨文字行，
    // 但它没有纹理，属于页面内容；必须原样保留，不能削掉。
    let mut source = RgbaImage::from_pixel(96, 900, Rgba([255, 255, 255, 255]));
    // 每 20 行一条 8 行高的文本，留 12 行行距；块内容各不相同。
    for top in (0..900).step_by(20) {
        let text = noise(96, 8, top);
        imageops::overlay(&mut source, &text, 0, top as i64);
    }
    let frame_h = 180;

    // 帧 0 的底部 12 行是留白（168..180）；滚动 20 行后底部 12 行
    // （源图 188..200）同样是留白，但这是页面内容。
    let mut session =
        Session::new(frame_at(&source, 0, frame_h), ms(0), Config::default()).unwrap();
    let progress = session.feed(frame_at(&source, 20, frame_h), ms(100));
    assert_eq!(progress.added, 20);

    let stitched = session.finish(StopReason::User);
    assert_eq!(stitched.image.height(), frame_h + 20);
    assert_eq!(
        Arc::try_unwrap(stitched.image).unwrap().into_raw(),
        expected(&source, frame_h + 20)
    );
}

#[test]
fn a_plain_page_keeps_its_bottom_rows() {
    // 普通页面：帧底就是滚动内容，检测必须不触发，拼接结果与改动前一致。
    let source = pattern(64, 600);
    let mut session = Session::new(frame_at(&source, 0, 180), ms(0), Config::default()).unwrap();
    let first = session.feed(frame_at(&source, 60, 180), ms(100));
    assert_eq!(first.added, 60);
    let second = session.feed(frame_at(&source, 130, 180), ms(200));
    assert_eq!(second.added, 70);

    let stitched = session.finish(StopReason::User);
    assert_eq!(stitched.image.dimensions(), (64, 310));
    assert_eq!(
        Arc::try_unwrap(stitched.image).unwrap().into_raw(),
        expected(&source, 310)
    );
}

#[test]
fn scrolling_up_does_not_duplicate_content() {
    let source = pattern(80, 600);
    let mut session = Session::new(frame_at(&source, 0, 160), ms(0), Config::default()).unwrap();
    let _ = session.feed(frame_at(&source, 60, 160), ms(100));
    let before = session.canvas_h;

    let progress = session.feed(frame_at(&source, 0, 160), ms(200));
    assert_eq!(progress.added, 0);
    assert_eq!(progress.stop, None);
    assert_eq!(progress.height, before);

    let stitched = session.finish(StopReason::User);
    assert_eq!(stitched.image.height(), before);
}

#[test]
fn unchanged_frames_do_not_end_the_session() {
    let source = pattern(64, 400);
    let first = frame_at(&source, 0, 120);
    let mut session = Session::new(first.clone(), ms(0), Config::default()).unwrap();
    for i in 1..=10 {
        let progress = session.feed(first.clone(), ms(i * 200));
        assert_eq!(progress.added, 0);
        assert_eq!(progress.stop, None);
    }
}

#[test]
fn pure_colour_frames_are_not_guessed() {
    let mut session = Session::new(
        RgbaImage::from_pixel(64, 120, Rgba([10, 20, 30, 255])),
        ms(0),
        Config::default(),
    )
    .unwrap();
    let _ = session.feed(
        RgbaImage::from_pixel(64, 120, Rgba([40, 50, 60, 255])),
        ms(100),
    );
    let _ = session.feed(
        RgbaImage::from_pixel(64, 120, Rgba([70, 80, 90, 255])),
        ms(200),
    );
    let progress = session.feed(
        RgbaImage::from_pixel(64, 120, Rgba([100, 110, 120, 255])),
        ms(300),
    );
    assert_eq!(progress.added, 0);
    assert_eq!(progress.stop, Some(StopReason::Lost));
}

/// 首屏就是纯色、始终没有内容时，扫到上限按 NoProgress 收尾，不无限滚。
#[test]
fn solid_scan_stops_after_the_silent_limit() {
    let config = Config {
        silent_step_limit: 3,
        ..Default::default()
    };
    let first = RgbaImage::from_pixel(64, 120, Rgba([250, 250, 250, 255]));
    let mut session = Session::new(first.clone(), ms(0), config).unwrap();
    for index in 0..2u64 {
        let progress = session.feed(first.clone(), ms(100 + index * 100));
        assert_eq!(progress.stop, None);
    }
    let progress = session.feed(first.clone(), ms(400));
    assert_eq!(progress.stop, Some(StopReason::NoProgress));
}

/// 前面全是纯色、最后出现内容：纯色空隙折叠掉，内容接在画布末尾。
#[test]
fn content_after_a_solid_gap_is_anchored_to_the_canvas_end() {
    let white = Rgba([250, 250, 250, 255]);
    let config = Config {
        silent_step_limit: 10,
        ..Default::default()
    };
    let mut session = Session::new(RgbaImage::from_pixel(64, 120, white), ms(0), config).unwrap();

    // 纯色段：整帧完全不变。
    for index in 0..3u64 {
        let progress = session.feed(RgbaImage::from_pixel(64, 120, white), ms(100 + index * 100));
        assert!(progress.silent);
        assert_eq!(progress.added, 0);
        assert_eq!(progress.stop, None);
    }

    // 内容从画面下半部分进入：上半仍是纯色，重叠区没有纹理，匹配必然失败。
    let mut frame = RgbaImage::from_pixel(64, 120, white);
    for y in 60..120u32 {
        for x in 0..64u32 {
            frame.put_pixel(x, y, Rgba([(x * 3) as u8, (y * 2) as u8, 30, 255]));
        }
    }
    let progress = session.feed(frame, ms(400));
    assert_eq!(progress.added, 60, "纯色空隙之后的内容必须接上");
    assert_eq!(progress.height, 180);
    assert_eq!(progress.stop, None);

    let stitched = session.finish(StopReason::User);
    // 内容第一行落在画布第 120 行（纯色空隙被折叠为 0 行）。
    assert_eq!(*stitched.image.get_pixel(0, 120), Rgba([0u8, 120, 30, 255]));
    assert_eq!(
        *stitched.image.get_pixel(32, 150),
        Rgba([96u8, 180, 30, 255])
    );
}

/// 锚点路径的分配失败必须映射成 `AllocationFailed`，不能当成「未对齐」。
///
/// 修复前 `append_after_a_solid_gap` 遇到 `try_reserve` 失败只 `return None`，
/// 调用方随后累计 `lost_streak`（最终 `Lost`），OOM 被误报成对齐失败。
#[test]
fn an_anchor_append_allocation_failure_stops_the_session() {
    let white = Rgba([250, 250, 250, 255]);
    let config = Config {
        silent_step_limit: 10,
        ..Default::default()
    };
    let mut session = Session::new(RgbaImage::from_pixel(64, 120, white), ms(0), config).unwrap();

    // 两帧完全不变：页面没有纵向滚动，纯色锚点证据攒够两帧。
    for index in 0..2u64 {
        let progress = session.feed(RgbaImage::from_pixel(64, 120, white), ms(100 + index * 100));
        assert_eq!(progress.added, 0);
        assert_eq!(progress.stop, None);
    }

    // 正文从下半部分进入、帧顶仍是纯白：走纯色锚点的追加路径。
    let mut frame = RgbaImage::from_pixel(64, 120, white);
    for y in 60..120u32 {
        for x in 0..64u32 {
            frame.put_pixel(x, y, Rgba([(x * 3) as u8, (y * 2) as u8, 30, 255]));
        }
    }
    session.force_allocation_failure = true;
    let progress = session.feed(frame, ms(300));

    assert_eq!(progress.added, 0);
    assert_eq!(progress.stop, Some(StopReason::AllocationFailed));
    assert_eq!(session.lost_streak, 0, "OOM 不能计入对齐失败");
    assert_eq!(session.canvas_h, 120, "失败时必须保留现有画布");
}

/// 纯色段里夹一帧局部动画（轮播/脉冲）时，页面并没有滚动，锚点证据不能被清掉。
///
/// 修复前 `NoAlignment` + `frames_mostly_static` 分支会把 `silent_streak` 清零，
/// 正文出现时锚点拒绝追加，纯色段后的内容整段丢失。
#[test]
fn a_local_animation_inside_a_solid_gap_keeps_the_content_after_it() {
    let white = Rgba([250, 250, 250, 255]);
    let config = Config {
        silent_step_limit: 10,
        ..Default::default()
    };
    let mut session = Session::new(RgbaImage::from_pixel(64, 120, white), ms(0), config).unwrap();

    // 第一帧：纯色段继续滚动，整帧完全不变。
    let first = session.feed(RgbaImage::from_pixel(64, 120, white), ms(100));
    assert_eq!(first.added, 0);
    assert_eq!(first.stop, None);

    // 第二帧：纯白留白里出现轮播/脉冲，压在候选带上让整帧对不上，但页面没动。
    let mut animated = RgbaImage::from_pixel(64, 120, white);
    for y in 40..70u32 {
        for x in 0..64u32 {
            animated.put_pixel(x, y, Rgba([0, 0, 255, 255]));
        }
    }
    let progress = session.feed(animated, ms(200));
    assert_eq!(progress.added, 0);
    assert_eq!(progress.stop, None, "动画只说明页面没滚动，不能判 Lost");

    // 第三帧：正文从画面下半部分进入，帧顶仍是纯白。
    let mut frame = RgbaImage::from_pixel(64, 120, white);
    for y in 60..120u32 {
        for x in 0..64u32 {
            frame.put_pixel(x, y, Rgba([(x * 3) as u8, (y * 2) as u8, 30, 255]));
        }
    }
    let progress = session.feed(frame, ms(300));
    assert_eq!(progress.added, 60, "局部动画不能吃掉纯色段之后的正文");
    assert_eq!(progress.height, 180);
    assert_eq!(progress.stop, None);
    assert_eq!(session.last_base, Some(60), "帧顶落在画布第 60 行");
}

/// 静止页面上出现大范围动画/弹窗时，锚点不能把画布已有的内容再追加一遍。
///
/// 帧顶纯白、画布底部也纯白，锚点条件全部满足；但这个「变化」只是动画，
/// 卡片正文早已在画布里。包含性检查必须拒绝，宁可少追加一次。
#[test]
fn an_animation_on_a_static_page_does_not_duplicate_stitched_content() {
    let mut source = RgbaImage::from_pixel(64, 400, Rgba([255, 255, 255, 255]));
    imageops::overlay(&mut source, &noise(64, 30, 83), 0, 20);
    let mut session = Session::new(frame_at(&source, 0, 120), ms(0), Config::default()).unwrap();
    // 两帧不变：页面静止，纯色锚点证据攒够两帧。
    let _ = session.feed(frame_at(&source, 0, 120), ms(100));
    let _ = session.feed(frame_at(&source, 0, 120), ms(200));

    // 只改画面下半部分（70/120 行）：帧顶 20 行仍是纯白，且变化比例超过一半，
    // 绕过「只是动画在变」的判定，直接走到锚点。
    let mut animated = frame_at(&source, 0, 120);
    imageops::overlay(&mut animated, &noise(64, 70, 84), 0, 50);
    let progress = session.feed(animated, ms(300));
    assert_eq!(progress.added, 0, "画布已有的正文不能再接一遍");
    assert_eq!(progress.height, 120, "画布不能增长");
    assert_eq!(progress.stop, None);
    assert!(
        progress.unaligned,
        "拒绝之后按未对齐回传，由用户决定是否回退"
    );
}

/// 纯色锚点追加后，`last_base` 必须落在「帧顶」而不是画布尾部。
///
/// `last_base` 同时参与运动先验、像素回退判定和整段画布回滚搜索；停在纯色段
/// 之前会让下一次正向匹配把跨纯色段的位移当成单帧步长。
#[test]
fn anchoring_after_a_solid_gap_moves_the_frame_top_position() {
    let page = page_with_a_solid_gap();
    let mut session = Session::new(frame_at(&page, 0, 400), ms(0), Config::default()).unwrap();

    // 先正常追加一帧，建立 100 行的步长（只由相邻两次正常对齐测得）。
    let first = session.feed(frame_at(&page, 100, 400), ms(100));
    assert_eq!(first.added, 100);
    assert_eq!(session.last_base, Some(100));
    assert_eq!(session.last_step, Some(100));

    // 纯白留白：没有纵向滚动，局部的正文进出只让整帧匹配失败。
    assert_eq!(session.feed(frame_at(&page, 200, 400), ms(200)).added, 0);
    assert_eq!(session.feed(frame_at(&page, 210, 400), ms(300)).added, 0);

    // 正文重新出现：跳过帧顶 150 行纯白，接上 250 行正文。
    let anchored = session.feed(frame_at(&page, 400, 400), ms(400));
    assert_eq!(anchored.added, 250);
    assert_eq!(anchored.height, 750);
    // 帧顶落在画布第 350 行（追加前的 500 行 - 跳过的 150 行），不是尾部 750。
    assert_eq!(session.last_base, Some(350));
    // 跨纯色段的位移不能记成普通步长。
    assert_eq!(session.last_step, Some(100));

    // 下一帧正常向下 50 行：帧顶 = 上一帧顶 + 步长。
    let next = session.feed(frame_at(&page, 450, 400), ms(500));
    assert_eq!(next.added, 50);
    assert_eq!(next.matched.unwrap().base, 400);
    assert_eq!(session.last_base, Some(400));
    assert_eq!(session.last_step, Some(50));
}

/// 锚点之后立刻小幅上滚：回退基准必须是新的帧顶，仍按「两帧确认」结束。
#[test]
fn manual_back_scroll_after_anchoring_needs_two_small_steps() {
    let page = page_with_a_solid_gap();
    let mut session = Session::new(frame_at(&page, 0, 400), ms(0), Config::default()).unwrap();
    session.set_manual_scroll(true);
    assert_eq!(session.feed(frame_at(&page, 100, 400), ms(100)).added, 100);
    let _ = session.feed(frame_at(&page, 200, 400), ms(200));
    let _ = session.feed(frame_at(&page, 210, 400), ms(300));
    assert_eq!(session.feed(frame_at(&page, 400, 400), ms(400)).added, 250);
    assert_eq!(session.last_base, Some(350));

    // 一次只退 60 行（≥48 但 < 1/4 屏 = 100）：单帧证据不足，先记候选。
    let first = session.feed(frame_at(&page, 340, 400), ms(500));
    assert_eq!(first.added, 0);
    assert_eq!(first.stop, None, "单帧小回退可能是错配，需要再次确认");
    // 第二次仍在上方：确认是回滚手势。
    let second = session.feed(frame_at(&page, 330, 400), ms(600));
    assert_eq!(second.stop, Some(StopReason::ScrolledBack));
}

/// 真正追加过内容之后，纯色锚点的证据必须清零：不能把下一段对不上的画面
/// 当成「纯色段之后出现的正文」猜着接上。
#[test]
fn a_real_append_clears_the_solid_gap_evidence() {
    let mut page = RgbaImage::from_pixel(64, 400, Rgba([255, 255, 255, 255]));
    imageops::overlay(&mut page, &noise(64, 60, 71), 0, 0);
    let mut session = Session::new(frame_at(&page, 0, 120), ms(0), Config::default()).unwrap();

    // 两帧不变，攒够锚点证据。
    assert_eq!(session.feed(frame_at(&page, 0, 120), ms(100)).added, 0);
    assert_eq!(session.feed(frame_at(&page, 0, 120), ms(200)).added, 0);
    // 真实滚动：内容上移 40 行，正常追加；锚点证据随之清零。
    let scrolled = session.feed(frame_at(&page, 40, 120), ms(300));
    assert_eq!(scrolled.added, 40);

    // 帧顶 60 行纯白 + 全新正文：对不上，但已经不能借用纯色锚点。
    let mut frame = RgbaImage::from_pixel(64, 120, Rgba([255, 255, 255, 255]));
    imageops::overlay(&mut frame, &noise(64, 60, 72), 0, 60);
    let progress = session.feed(frame, ms(400));
    assert_eq!(progress.added, 0, "滚动之后不能靠纯色锚点猜内容");
    assert!(progress.unaligned);
    assert_eq!(progress.stop, None);
}

#[test]
fn motion_prior_prefers_the_steady_step_over_a_wrong_low_score() {
    // 实测 Bing 结果页的候选：真实位置 252 被懒加载抬到 6.57（超过阈值 6.0），
    // 错误位置 118 因为大片空白只有 4.11。
    let candidates = [
        MatchInfo {
            base: 118,
            score: 4.11,
        },
        MatchInfo {
            base: 136,
            score: 4.76,
        },
        MatchInfo {
            base: 252,
            score: 6.57,
        },
    ];
    // 没有先验时按分数选（旧行为，会拼错）。
    let (chosen, prior_used) = choose_candidate(&candidates, None, 6.0).unwrap();
    assert_eq!(chosen.base, 118);
    assert!(!prior_used);
    // 有先验（上次 168、步长 84 → 预测 252）时选真实位置。
    let (chosen, prior_used) =
        choose_candidate(&candidates, Some((252, 84, Some(168))), 6.0).unwrap();
    assert_eq!(chosen.base, 252);
    assert!(prior_used);
}

#[test]
fn motion_prior_advances_past_a_duplicate_block() {
    // 重复内容：旧位置 1018 的分数是 0.0（和已拍内容完全相同），真正前进的
    // 1450 分数 5.87。自动滚动只会往下走，必须选前进的那个，否则一直 added=0。
    let candidates = [
        MatchInfo {
            base: 1018,
            score: 0.0,
        },
        MatchInfo {
            base: 1450,
            score: 5.87,
        },
    ];
    let (chosen, prior_used) =
        choose_candidate(&candidates, Some((1366, 116, Some(1250))), 6.0).unwrap();
    assert_eq!(chosen.base, 1450);
    assert!(prior_used);
}

#[test]
fn motion_prior_falls_back_when_the_prediction_has_no_candidate() {
    let candidates = [
        MatchInfo {
            base: 118,
            score: 4.11,
        },
        MatchInfo {
            base: 500,
            score: 3.9,
        },
    ];
    // 预测位置附近没有候选：退回全局最优，不硬套先验。
    let (chosen, prior_used) = choose_candidate(&candidates, Some((900, 84, None)), 6.0).unwrap();
    assert_eq!(chosen.base, 500);
    assert!(!prior_used);
    // 全部超过阈值：拒绝。
    let over = [MatchInfo {
        base: 10,
        score: 20.0,
    }];
    assert!(choose_candidate(&over, None, 6.0).is_none());
}

/// 运动先验的端到端接线：`find_match` 必须真的用 `predicted_base` / `last_base`。
///
/// 页面里同一张卡片出现三次（400/480/560）。当前帧的两半与旧副本 400..560 逐像素
/// 一致，而真正的前进位置 480..560 因为图片还没加载差了 2 行像素。只按分数会回到
/// 旧副本（画布已包含 → 0 行追加）；自动滚动的先验必须选「上一帧位置 + 步长」，
/// 并且严格前进。
#[test]
fn auto_scroll_motion_prior_keeps_the_forward_position_end_to_end() {
    let page = page_with_repeated_cards();
    let mut session = Session::new(frame_at(&page, 0, 160), ms(0), Config::default()).unwrap();
    session.set_auto_scroll(true);
    for (index, offset) in [80u32, 160, 240, 320, 400].into_iter().enumerate() {
        let progress = session.feed(frame_at(&page, offset, 160), ms((index as u64 + 1) * 100));
        assert_eq!(progress.added, 80, "稳定滚动时每帧追加 80 行");
        assert_eq!(progress.stop, None);
    }
    assert_eq!(session.last_base, Some(400));
    assert_eq!(session.last_step, Some(80));

    let mut frame = frame_at(&page, 480, 160);
    // 滚动条移动只改变整帧平均差（匹配区域不含右边缘），避免走进「整帧不变」分支。
    paint_scrollbar(&mut frame);
    let progress = session.feed(frame, ms(600));
    assert_eq!(
        progress.matched.expect("先验必须给出对齐位置").base,
        480,
        "必须选先验窗口内的前进位置，而不是分数更低的旧副本"
    );
    assert_eq!(progress.added, 80);
    assert_eq!(progress.stop, None);
    assert_eq!(session.last_base, Some(480));
}

#[test]
fn too_little_overlap_is_rejected() {
    // 帧高 400，一次滚动 370 行：只剩 30 行重叠（< 1/8 屏 = 50 行）。
    // 24px 短带刚好能放进这 30 行，但对齐证据不足，宁可不接；
    // 这种失败必须回传，手动模式才能提示「小步滚动」。
    let source = noise(64, 900, 21);
    let mut session = Session::new(frame_at(&source, 0, 400), ms(0), Config::default()).unwrap();
    let progress = session.feed(frame_at(&source, 370, 400), ms(100));
    assert_eq!(progress.added, 0);
    assert!(progress.matched.is_none());
    assert!(
        progress.overlap_rejected,
        "重叠不足必须回传，手动模式才能提示小步滚动"
    );
}

#[test]
fn noisy_but_aligned_frames_are_accepted() {
    let source = pattern(80, 500);
    let correct = frame_at(&source, 60, 140);
    let mut noisy = correct.clone();
    for (index, pixel) in noisy.pixels_mut().enumerate() {
        let delta = (index as i32 % 7) - 3;
        for channel in 0..3 {
            pixel[channel] = (pixel[channel] as i32 + delta).clamp(0, 255) as u8;
        }
    }

    let mut session = Session::new(frame_at(&source, 0, 140), ms(0), Config::default()).unwrap();
    let progress = session.feed(noisy, ms(100));
    assert_eq!(progress.added, 60);
    assert_eq!(progress.stop, None);
}

#[test]
fn an_exact_match_wins_over_periodic_near_misses() {
    // 周期性条纹 + 左侧一列随行号变化的浅色标记：真实偏移逐像素一致（0 分），
    // 次优只差几个像素；不能因为绝对余量不足 8 就把唯一解丢掉。
    let mut source = RgbaImage::new(64, 400);
    for y in 0..400u32 {
        for x in 0..64u32 {
            let value = ((y % 40) * 6) as u8;
            source.put_pixel(x, y, Rgba([value, value, value, 255]));
        }
        for x in 0..24u32 {
            source.put_pixel(x, y, Rgba([((y * 17) % 256) as u8, 0, 0, 255]));
        }
    }

    let mut session = Session::new(frame_at(&source, 0, 160), ms(0), Config::default()).unwrap();
    let progress = session.feed(frame_at(&source, 40, 160), ms(100));
    assert_eq!(progress.added, 40);
    assert_eq!(progress.stop, None);
    assert_eq!(progress.matched.unwrap().base, 40);
}

#[test]
fn sparse_text_page_uses_textured_long_band_for_alignment() {
    // 模拟行距很大的文档：四个固定 24px 短带恰好都落在空白行，
    // 旧算法会没有任何候选；64px 纹理带必须能找到真实偏移。
    let mut source = RgbaImage::from_pixel(64, 1000, Rgba([255, 255, 255, 255]));
    for top in [250, 400, 550, 700] {
        let text = noise(64, 8, top);
        imageops::overlay(&mut source, &text, 0, top as i64);
    }

    let frame_h = 514;
    let mut session =
        Session::new(frame_at(&source, 0, frame_h), ms(0), Config::default()).unwrap();
    let progress = session.feed(frame_at(&source, 200, frame_h), ms(100));

    assert_eq!(progress.added, 200);
    assert_eq!(progress.stop, None);
    assert_eq!(progress.matched.unwrap().base, 200);
}

#[test]
fn subpixel_neighbours_are_not_ambiguity_evidence() {
    let best = MatchInfo {
        base: 800,
        score: 3.0,
    };
    let near = MatchInfo {
        base: 803,
        score: 3.0,
    };
    let far = MatchInfo {
        base: 840,
        score: 3.2,
    };
    let candidates = [best, near, far];
    let second = ambiguity_second(&candidates, &best, AMBIGUITY_MIN_GAP)
        .expect("真正的重复块必须参与歧义判定");
    assert_eq!(second.base, 840, "3px 近邻属于同一次对齐，应被忽略");
    assert!(ambiguity_second(&candidates[..2], &best, AMBIGUITY_MIN_GAP).is_none());
}

#[test]
fn repeated_blocks_are_rejected_as_ambiguous() {
    let mut source = RgbaImage::new(64, 600);
    let block = pattern(64, 40);
    let unique = pattern(64, 600);
    for y in 0..600 {
        let row = if (80..=360).contains(&y) {
            imageops::crop_imm(&block, 0, (y - 80) % 40, 64, 1).to_image()
        } else {
            imageops::crop_imm(&unique, 0, y, 64, 1).to_image()
        };
        imageops::overlay(&mut source, &row, 0, y as i64);
    }

    let mut session = Session::new(frame_at(&source, 0, 200), ms(0), Config::default()).unwrap();
    let first = session.feed(frame_at(&source, 40, 200), ms(100));
    assert_eq!(first.added, 0);
    assert_eq!(first.stop, None);
    let _ = session.feed(frame_at(&source, 41, 200), ms(200));
    let third = session.feed(frame_at(&source, 42, 200), ms(300));
    assert_eq!(third.stop, Some(StopReason::Lost));
}

#[test]
fn size_change_stops_immediately() {
    let source = pattern(64, 300);
    let mut session = Session::new(frame_at(&source, 0, 100), ms(0), Config::default()).unwrap();
    let progress = session.feed(pattern(64, 120), ms(100));
    assert_eq!(progress.stop, Some(StopReason::SizeChanged));
    assert_eq!(
        session.finish(StopReason::User).stop,
        StopReason::SizeChanged
    );
}

#[test]
fn max_height_truncates_the_last_frame() {
    let source = pattern(64, 600);
    let config = Config {
        max_height: 220,
        ..Default::default()
    };
    let mut session = Session::new(frame_at(&source, 0, 180), ms(0), config).unwrap();
    let progress = session.feed(frame_at(&source, 60, 180), ms(100));
    assert_eq!(progress.added, 40);
    assert_eq!(progress.stop, Some(StopReason::MaxHeight));

    let stitched = session.finish(StopReason::User);
    assert_eq!(stitched.image.height(), 220);
    assert_eq!(stitched.stop, StopReason::MaxHeight);
    assert_eq!(
        Arc::try_unwrap(stitched.image).unwrap().into_raw(),
        expected(&source, 220)
    );
}

#[test]
fn max_canvas_bytes_truncates_wide_canvases() {
    // `max_height` 放到 600，真正起作用的必须是字节上限：
    // 64px 宽每行 256 字节，除给 last_frame 留 180 行外，画布最多 220 行。
    let source = pattern(64, 600);
    let config = Config {
        max_height: 600,
        max_bytes: 64 * 4 * (220 + 180),
        ..Default::default()
    };
    let mut session = Session::new(frame_at(&source, 0, 180), ms(0), config).unwrap();
    let progress = session.feed(frame_at(&source, 60, 180), ms(100));
    assert_eq!(progress.added, 40);
    assert_eq!(progress.stop, Some(StopReason::MaxHeight));

    let stitched = session.finish(StopReason::User);
    assert_eq!(stitched.image.height(), 220);
    assert_eq!(stitched.stop, StopReason::MaxHeight);
}

#[test]
fn a_first_frame_over_the_byte_budget_is_rejected() {
    let frame = RgbaImage::new(64, 120);
    let config = Config {
        max_bytes: 64 * 4 * 100,
        ..Default::default()
    };
    assert!(Session::new(frame, ms(0), config).is_none());
}

#[test]
fn first_frame_budget_includes_canvas_and_last_frame() {
    let frame_bytes = 64 * 4 * 120;
    let config = Config {
        max_bytes: frame_bytes + 1,
        ..Default::default()
    };
    assert!(Session::new(RgbaImage::new(64, 120), ms(0), config).is_none());
    let config = Config {
        max_bytes: frame_bytes * 2,
        ..Default::default()
    };
    assert!(Session::new(RgbaImage::new(64, 120), ms(0), config).is_some());
}

#[test]
fn narrow_selection_still_finds_the_offset() {
    // 宽 32 的选区只有中间 10 列有纹理，左右都是空白。旧的固定粗扫步长 16
    // 只采到 x=0/16（都空白），所有偏移分数相同、候选全偏；按选区宽度
    // 自适应步长后必须仍能唯一对齐到真实偏移 40。
    let mut source = RgbaImage::from_pixel(32, 600, Rgba([255, 255, 255, 255]));
    for y in 0..600u32 {
        for x in 4..14u32 {
            let mut state = x
                .wrapping_mul(0x9E37_79B1)
                .wrapping_add(y.wrapping_mul(0x85EB_CA77));
            state ^= state >> 16;
            state = state.wrapping_mul(0x7FEB_352D);
            state ^= state >> 15;
            source.put_pixel(
                x,
                y,
                Rgba([
                    (state & 0xFF) as u8,
                    ((state >> 8) & 0xFF) as u8,
                    ((state >> 16) & 0xFF) as u8,
                    255,
                ]),
            );
        }
    }

    let mut session = Session::new(frame_at(&source, 0, 120), ms(0), Config::default()).unwrap();
    let progress = session.feed(frame_at(&source, 40, 120), ms(100));
    assert_eq!(progress.matched.map(|info| info.base), Some(40));
    assert_eq!(progress.added, 40);
    assert_eq!(progress.stop, None);
}

#[test]
fn an_animated_but_static_page_is_not_lost() {
    // 选区底部有一条会变色的块：它压住了所有能提供信息的候选带，整帧匹配
    // 必然失败，但页面本身没有滚动。这种情况应按“无新增”处理，不能累加到
    // Lost（否则永远走不到 worker 的 Stable）。
    let band = |color: u8| {
        let mut frame = RgbaImage::from_pixel(64, 120, Rgba([255, 255, 255, 255]));
        for y in 40..70u32 {
            for x in 0..64u32 {
                frame.put_pixel(x, y, Rgba([color, color / 2, 255 - color, 255]));
            }
        }
        frame
    };

    let mut session = Session::new(band(0), ms(0), Config::default()).unwrap();
    for step in 1..=5u32 {
        let progress = session.feed(band((step * 40) as u8), ms(step as u64 * 200));
        assert_eq!(progress.added, 0, "动画不应被当成新内容");
        assert_eq!(progress.stop, None, "动画页面不应判 Lost");
    }
}

#[test]
fn max_frames_stops_after_the_last_frame() {
    let source = pattern(64, 400);
    let config = Config {
        max_frames: 2,
        ..Default::default()
    };
    let mut session = Session::new(frame_at(&source, 0, 120), ms(0), config).unwrap();
    let progress = session.feed(frame_at(&source, 30, 120), ms(100));
    assert_eq!(progress.stop, Some(StopReason::MaxFrames));
}

#[test]
fn timeout_stops_without_appending() {
    let source = pattern(64, 400);
    let mut session = Session::new(frame_at(&source, 0, 120), ms(0), Config::default()).unwrap();
    let progress = session.feed(frame_at(&source, 30, 120), ms(90_001));
    assert_eq!(progress.added, 0);
    assert_eq!(progress.stop, Some(StopReason::Timeout));
}

#[test]
fn no_progress_stops_before_the_first_append() {
    let source = pattern(64, 400);
    let first = frame_at(&source, 0, 120);
    let mut session = Session::new(first.clone(), ms(0), Config::default()).unwrap();
    let progress = session.feed(first, ms(20_001));
    assert_eq!(progress.stop, Some(StopReason::NoProgress));
}

#[test]
fn after_progress_a_pause_does_not_stop_the_session() {
    let source = pattern(64, 500);
    let mut session = Session::new(frame_at(&source, 0, 120), ms(0), Config::default()).unwrap();
    assert_eq!(session.feed(frame_at(&source, 30, 120), ms(100)).added, 30);
    let paused = frame_at(&source, 30, 120);
    let progress = session.feed(paused, ms(30_000));
    assert_eq!(progress.stop, None);
}

#[test]
fn manual_mode_ignores_the_no_progress_and_silent_budgets() {
    let source = pattern(64, 400);
    let first = frame_at(&source, 0, 120);
    let config = Config {
        // 故意压小预算：手动模式完全不看这两项，靠用户 F3 或时长上限兜底。
        silent_step_limit: 2,
        no_progress_timeout: Duration::from_millis(100),
        ..Default::default()
    };
    let mut session = Session::new(first.clone(), ms(0), config).unwrap();
    session.set_manual_scroll(true);

    for step in 1..=20 {
        let progress = session.feed(first.clone(), ms(step * 50));
        assert_eq!(progress.stop, None, "纯色/停住都不应在手动模式下结束");
    }
}

/// 手动模式不套用 `lost_limit`：连续「变了但完全对不上」只回传未对齐，
/// 是否放弃由用户按 F3 决定。同一组输入在自动模式下必须按 `Lost` 收尾。
#[test]
fn manual_mode_does_not_apply_the_lost_limit() {
    let source = noise(64, 900, 24);
    let config = Config {
        lost_limit: 3,
        ..Default::default()
    };
    let mut session = Session::new(frame_at(&source, 0, 160), ms(0), config.clone()).unwrap();
    session.set_manual_scroll(true);
    // 每帧都是与画布毫无重叠的新噪声：一定「变了但对不上」。
    for step in 1..=6u32 {
        let progress = session.feed(noise(64, 160, 100 + step), ms(step as u64 * 100));
        assert_eq!(progress.stop, None, "手动模式不能因为连续对不上而结束");
        assert!(progress.unaligned, "未对齐要回传给 HUD");
    }

    // 同一组输入在自动模式下必须停：锁住 `feed` 里的 `&& !self.manual_scroll`。
    let mut automatic = Session::new(frame_at(&source, 0, 160), ms(0), config).unwrap();
    let mut stop = None;
    for step in 1..=3u32 {
        stop = automatic
            .feed(noise(64, 160, 200 + step), ms(step as u64 * 100))
            .stop;
        if stop.is_some() {
            break;
        }
    }
    assert_eq!(stop, Some(StopReason::Lost));
}

#[test]
fn manual_mode_needs_two_small_contained_up_steps_before_ending() {
    let source = noise(64, 1200, 31);
    let mut session = Session::new(frame_at(&source, 0, 400), ms(0), Config::default()).unwrap();
    session.set_manual_scroll(true);
    assert_eq!(
        session.feed(frame_at(&source, 300, 400), ms(100)).added,
        300
    );

    // 第一次小幅向上（60px > 48px 阈值，但小于 1/4 屏）只是候选。
    let first = session.feed(frame_at(&source, 240, 400), ms(200));
    assert_eq!(first.added, 0);
    assert_eq!(first.stop, None, "单帧小回退可能是错配，需要再次确认");

    // 第二次仍在上方：确认是回滚手势。
    let second = session.feed(frame_at(&source, 220, 400), ms(300));
    assert_eq!(second.stop, Some(StopReason::ScrolledBack));

    let stitched = session.finish(StopReason::User);
    assert_eq!(stitched.stop, StopReason::ScrolledBack, "内部原因优先");
    assert_eq!(stitched.image.height(), 700, "回滚不能污染已拼画布");
}

#[test]
fn a_large_contained_up_step_ends_immediately() {
    let source = noise(64, 1200, 35);
    let mut session = Session::new(frame_at(&source, 0, 400), ms(0), Config::default()).unwrap();
    session.set_manual_scroll(true);
    assert_eq!(
        session.feed(frame_at(&source, 300, 400), ms(100)).added,
        300
    );

    // 一次退回 150px（> 1/4 屏）：不必等第二帧。
    let progress = session.feed(frame_at(&source, 150, 400), ms(200));
    assert_eq!(progress.added, 0);
    assert_eq!(progress.stop, Some(StopReason::ScrolledBack));
}

#[test]
fn a_forward_append_resets_the_back_candidate() {
    let source = noise(64, 1400, 32);
    let mut session = Session::new(frame_at(&source, 0, 400), ms(0), Config::default()).unwrap();
    session.set_manual_scroll(true);
    assert_eq!(
        session.feed(frame_at(&source, 300, 400), ms(100)).added,
        300
    );
    assert_eq!(
        session.feed(frame_at(&source, 240, 400), ms(200)).stop,
        None
    );

    // 用户又向下滚了一段：上一帧的「回退候选」必须作废。
    let forward = session.feed(frame_at(&source, 360, 400), ms(300));
    assert!(forward.added > 0);
    assert_eq!(
        session.feed(frame_at(&source, 300, 400), ms(400)).stop,
        None,
        "重新计数后，单帧小回退不能直接结束"
    );
}

#[test]
fn a_fast_up_scroll_beyond_the_tail_is_detected_by_the_full_canvas_search() {
    let source = noise(64, 2500, 33);
    let mut session = Session::new(frame_at(&source, 0, 400), ms(0), Config::default()).unwrap();
    session.set_manual_scroll(true);
    for (step, offset) in [300u32, 600, 900].into_iter().enumerate() {
        let progress = session.feed(frame_at(&source, offset, 400), ms((step as u64 + 1) * 100));
        assert_eq!(progress.added, 300, "正常向下三帧应各追加 300 行");
    }

    // 一次退回 700 行：大于一屏，画布尾部已经完全找不到这段内容。
    let progress = session.feed(frame_at(&source, 200, 400), ms(500));
    assert_eq!(progress.added, 0);
    assert_eq!(progress.stop, Some(StopReason::ScrolledBack));
    assert_eq!(
        session.finish(StopReason::User).image.height(),
        1300,
        "回滚帧不能拼进长图"
    );
}

#[test]
fn a_fast_down_scroll_is_not_mistaken_for_the_end() {
    let source = noise(64, 2500, 34);
    let mut session = Session::new(frame_at(&source, 0, 400), ms(0), Config::default()).unwrap();
    session.set_manual_scroll(true);
    for (step, offset) in [300u32, 600, 900].into_iter().enumerate() {
        session.feed(frame_at(&source, offset, 400), ms((step as u64 + 1) * 100));
    }

    // 全新的下一页内容（不在画布里）：应提示未对齐，而不是当成回滚结束。
    let progress = session.feed(frame_at(&source, 1500, 400), ms(500));
    assert_eq!(progress.stop, None);
    assert!(progress.unaligned);
}

#[test]
fn manual_mode_uses_the_longer_frame_budget() {
    let source = pattern(64, 900);
    let first = frame_at(&source, 0, 120);
    let config = Config {
        max_frames: 2,
        manual_max_frames: 4,
        ..Default::default()
    };
    let mut session = Session::new(first.clone(), ms(0), config).unwrap();
    session.set_manual_scroll(true);
    for step in 1..=2 {
        assert_eq!(session.feed(first.clone(), ms(step * 10)).stop, None);
    }
    // 首帧 + 3 次喂入 = 4 帧，达到手动上限。
    assert_eq!(
        session.feed(first, ms(30)).stop,
        Some(StopReason::MaxFrames)
    );
}

#[test]
fn an_unmatchable_change_is_reported_as_unaligned() {
    let source = noise(64, 900, 22);
    let mut session = Session::new(frame_at(&source, 0, 120), ms(0), Config::default()).unwrap();
    // 一次跳到完全没有重叠的位置：画面变了，但没有任何候选能对齐。
    let progress = session.feed(frame_at(&source, 600, 120), ms(100));
    assert_eq!(progress.added, 0);
    assert!(progress.matched.is_none());
    assert!(!progress.silent);
    assert!(progress.unaligned, "滚太快/跳变要回传给 HUD");
}

#[test]
fn a_successful_append_is_not_reported_as_unaligned() {
    let source = pattern(64, 400);
    let mut session = Session::new(frame_at(&source, 0, 120), ms(0), Config::default()).unwrap();
    let progress = session.feed(frame_at(&source, 30, 120), ms(100));
    assert!(progress.added > 0);
    assert!(!progress.unaligned);
    assert!(!progress.overlap_rejected);
}

#[test]
fn empty_first_frame_is_rejected() {
    assert!(Session::new(RgbaImage::new(0, 0), ms(0), Config::default()).is_none());
}

#[test]
fn internal_stop_wins_over_the_caller_reason() {
    let source = pattern(64, 400);
    let config = Config {
        max_frames: 2,
        ..Default::default()
    };
    let mut session = Session::new(frame_at(&source, 0, 120), ms(0), config).unwrap();
    let progress = session.feed(frame_at(&source, 30, 120), ms(100));
    assert_eq!(progress.stop, Some(StopReason::MaxFrames));
    assert_eq!(session.finish(StopReason::User).stop, StopReason::MaxFrames);
}

#[test]
fn caller_reason_is_used_while_the_session_is_running() {
    let source = pattern(64, 300);
    let session = Session::new(frame_at(&source, 0, 120), ms(0), Config::default()).unwrap();
    assert_eq!(
        session.finish(StopReason::CaptureFailed).stop,
        StopReason::CaptureFailed
    );
}

#[test]
fn a_successful_append_resets_the_lost_streak() {
    let source = pattern(64, 600);
    let mut session = Session::new(frame_at(&source, 0, 120), ms(0), Config::default()).unwrap();
    assert_eq!(session.feed(noise(64, 120, 1), ms(100)).stop, None);
    assert_eq!(session.feed(noise(64, 120, 2), ms(200)).stop, None);
    assert_eq!(session.feed(frame_at(&source, 30, 120), ms(300)).added, 30);
    assert_eq!(session.feed(noise(64, 120, 3), ms(400)).stop, None);
    assert_eq!(session.feed(noise(64, 120, 4), ms(500)).stop, None);
}

fn close(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 0.001,
        "expected {expected}, got {actual}"
    );
}

#[test]
fn tall_image_fits_screen_height_and_is_centered() {
    // 3000px 高的长图按屏高 80%（640pt）缩放，宽度等比并水平居中。
    let viewport = Viewport::new(1000.0, 3000.0, 500.0, 800.0).unwrap();
    close(viewport.scale(), 640.0 / 3000.0);
    close(
        viewport.content_x(),
        (500.0 - 1000.0 * 640.0 / 3000.0) / 2.0,
    );
    close(viewport.content_y(), 80.0);
    close(viewport.content_width(), 1000.0 * 640.0 / 3000.0);
    assert_eq!(viewport.max_offset(), 0.0);
    assert_eq!(viewport.visible_rows(), (0, 3000));
    assert!(viewport.at_top());
    assert!(viewport.at_bottom());
}

#[test]
fn narrow_image_is_centered_without_upscaling() {
    let viewport = Viewport::new(200.0, 1000.0, 500.0, 800.0).unwrap();
    close(viewport.scale(), 0.64);
    close(viewport.content_x(), 186.0);
    close(viewport.content_y(), 80.0);
    close(viewport.content_width(), 128.0);
    assert_eq!(viewport.visible_rows(), (0, 1000));
    assert_eq!(viewport.max_offset(), 0.0);
}

#[test]
fn short_image_keeps_1_to_1_and_is_centered() {
    let viewport = Viewport::new(200.0, 300.0, 500.0, 800.0).unwrap();
    assert_eq!(viewport.scale(), 1.0);
    assert_eq!(viewport.content_x(), 150.0);
    assert_eq!(viewport.content_y(), 250.0);
    assert_eq!(viewport.visible_rows(), (0, 300));
    assert_eq!(viewport.max_offset(), 0.0);
}

#[test]
fn scrolling_is_disabled_when_the_whole_image_fits() {
    let mut viewport = Viewport::new(1000.0, 3000.0, 500.0, 800.0).unwrap();
    assert_eq!(viewport.set_offset(-10.0), 0.0);
    assert_eq!(viewport.scroll_by_points(100.0), 0.0);
    assert_eq!(viewport.set_offset(99_999.0), 0.0);
    assert_eq!(viewport.set_offset(f32::NAN), 0.0);
    assert_eq!(viewport.scroll_fraction(), 0.0);
    assert_eq!(viewport.visible_fraction(), 1.0);
}

#[test]
fn preview_downscale_matches_display_resolution() {
    // 1:1 或接近 1:1 的图不降采样。
    assert_eq!(preview_downscale(1.0, 2.0), 1);
    assert_eq!(preview_downscale(0.48, 2.0), 1);
    // 本机历史里的 1232×3539：在 1040pt 高屏上约 0.235 点/像素。
    assert_eq!(preview_downscale(0.235, 2.0), 2);
    // 2 万像素高的 4K 长图：约 0.042 点/像素，降 6 倍后仍高于显示分辨率。
    assert_eq!(preview_downscale(0.042, 2.0), 6);
    // 异常输入不能算出 0，也不能 panic。
    assert_eq!(preview_downscale(0.0, 2.0), 1);
    assert_eq!(preview_downscale(f32::NAN, 2.0), 1);
    assert_eq!(preview_downscale(0.0001, 2.0), 64);
}

#[test]
fn point_and_image_coordinates_round_trip() {
    let viewport = Viewport::new(1000.0, 3000.0, 500.0, 800.0).unwrap();
    let (left, top) = (viewport.content_x(), viewport.content_y());
    let (width, height) = (viewport.content_width(), 640.0);
    for point in [
        (left, top),
        (left + width * 0.5, top + height * 0.5),
        (left + width, top + height),
    ] {
        let image = viewport.point_to_image(point);
        let screen = viewport.image_to_screen(image);
        close(screen.0, point.0);
        close(screen.1, point.1);
    }
    let (x, y) = viewport.image_to_screen((500.0, 1500.0));
    close(x, left + width * 0.5);
    close(y, top + height * 0.5);
    assert_eq!(viewport.point_to_image((left, top)), (0.0, 0.0));
}

#[test]
fn narrow_image_maps_top_and_bottom_rows() {
    let viewport = Viewport::new(200.0, 1000.0, 500.0, 800.0).unwrap();
    assert_eq!(viewport.image_to_screen((0.0, 0.0)), (186.0, 80.0));
    assert_eq!(viewport.point_to_image((186.0, 80.0)), (0.0, 0.0));
    assert_eq!(viewport.image_to_screen((200.0, 1000.0)), (314.0, 720.0));
    assert_eq!(viewport.point_to_image((314.0, 720.0)), (200.0, 1000.0));
}

#[test]
fn tiny_and_invalid_sizes_are_handled() {
    let viewport = Viewport::new(1.0, 1.0, 500.0, 800.0).unwrap();
    assert_eq!(viewport.scale(), 1.0);
    assert_eq!(viewport.content_x(), 249.5);
    assert_eq!(viewport.content_y(), 399.5);
    assert_eq!(viewport.max_offset(), 0.0);
    assert_eq!(viewport.visible_rows(), (0, 1));

    assert!(Viewport::new(0.0, 10.0, 500.0, 800.0).is_none());
    assert!(Viewport::new(10.0, 0.0, 500.0, 800.0).is_none());
    assert!(Viewport::new(10.0, 10.0, 0.0, 800.0).is_none());
    assert!(Viewport::new(10.0, 10.0, 500.0, 0.0).is_none());
    assert!(Viewport::new(f32::NAN, 10.0, 500.0, 800.0).is_none());
    assert!(Viewport::new(10.0, f32::INFINITY, 500.0, 800.0).is_none());
}

#[test]
fn finish_truncates_a_canvas_that_is_one_row_off() {
    // M12：canvas_h 与缓冲区长度靠三处手工同步；失配时按整行截断收尾，不能 panic。
    let source = pattern(64, 64);

    let mut short = Session::new(frame_at(&source, 0, 40), ms(0), Config::default()).unwrap();
    let (width, rows) = (short.width, short.canvas_h);
    let row_bytes = width as usize * 4;
    short.canvas.truncate(short.canvas.len() - row_bytes);
    let stitched = short.finish(StopReason::User);
    assert_eq!(stitched.image.dimensions(), (width, rows - 1));
    assert_eq!(
        stitched.image.as_raw().len(),
        stitched.image.width() as usize * stitched.image.height() as usize * 4
    );

    let mut long = Session::new(frame_at(&source, 0, 40), ms(0), Config::default()).unwrap();
    let rows = long.canvas_h;
    long.canvas.extend(std::iter::repeat_n(0u8, row_bytes));
    let stitched = long.finish(StopReason::User);
    assert_eq!(stitched.image.dimensions(), (width, rows));
    assert_eq!(
        stitched.image.as_raw().len(),
        stitched.image.width() as usize * stitched.image.height() as usize * 4
    );
}
