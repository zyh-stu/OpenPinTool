//! 历史记录/索引/回收的集成测试。
//!
//! 单独成文件是为了让 `history/mod.rs` 只保留生产代码；测试仍通过
//! `use super::*` 访问父模块的私有字段与方法。

use super::images::normalized_image_name;
use super::*;
use image::Rgba;

fn area(x: u32, y: u32, w: u32, h: u32, canvas_w: u32, canvas_h: u32, at: u64) -> Area {
    Area {
        x,
        y,
        w,
        h,
        canvas_w,
        canvas_h,
        origin_x: 0,
        origin_y: 0,
        at,
        image: None,
        source: String::new(),
        replayable: true,
        tall: false,
        region: None,
    }
}

fn image(w: u32, h: u32) -> RgbaImage {
    RgbaImage::from_pixel(w, h, Rgba([255, 0, 0, 255]))
}

#[test]
fn area_scales_to_current_canvas() {
    let a = area(100, 50, 200, 100, 1000, 500, 1);
    assert_eq!(a.to_preset(2000, 1000), (200.0, 100.0, 600.0, 300.0));
}

#[test]
fn area_is_identity_when_canvas_is_unchanged() {
    // 回放时当前画布就是记录当时的画布：恢复必须原样落在同一位置，
    // 任何比例换算在这里都应该是恒等映射（坐标同为底图像素）。
    let a = area(100, 50, 200, 100, 1000, 500, 1);
    assert_eq!(a.to_preset(1000, 500), (100.0, 50.0, 300.0, 150.0));
}

#[test]
fn area_is_clamped_to_current_canvas() {
    let a = area(900, 400, 300, 300, 1000, 500, 1);
    assert_eq!(a.to_preset(500, 250), (450.0, 200.0, 500.0, 250.0));
}

#[test]
fn region_records_round_trip_and_scale_with_the_canvas() {
    let mut a = area(100, 50, 200, 100, 1000, 500, 1);
    a.region = Some(vec![[100, 50, 200, 40], [100, 90, 80, 60]]);

    // 画布不变时形状原样恢复。
    assert_eq!(a.to_region(1000, 500), a.region);

    // 画布放大一倍：每块按同一比例缩放。
    assert_eq!(
        a.to_region(2000, 1000),
        Some(vec![[200, 100, 400, 80], [200, 180, 160, 120]])
    );

    // 没有形状的记录就是纯矩形。
    assert_eq!(area(0, 0, 10, 10, 100, 100, 1).to_region(100, 100), None);
}

#[test]
fn region_records_with_illegal_rects_are_dropped_instead_of_panicking() {
    let mut a = area(0, 0, 10, 10, 100, 100, 1);

    // 索引来自磁盘、可能被手改：i32 加法溢出的记录必须安全放弃，不能 panic。
    a.region = Some(vec![[i32::MAX, 0, 1, 1]]);
    assert_eq!(a.to_region(100, 100), None);
    a.region = Some(vec![[1, 0, i32::MAX, 1]]);
    assert_eq!(a.to_region(100, 100), None);

    // 负起点与零/负尺寸同样非法；一块非法即放弃整个形状，不返回半截结果。
    a.region = Some(vec![[0, 0, 10, 10], [-1, 0, 10, 10]]);
    assert_eq!(a.to_region(100, 100), None);
    a.region = Some(vec![[0, -1, 10, 10]]);
    assert_eq!(a.to_region(100, 100), None);
    a.region = Some(vec![[0, 0, 0, 10]]);
    assert_eq!(a.to_region(100, 100), None);
    a.region = Some(vec![[0, 0, 10, -1]]);
    assert_eq!(a.to_region(100, 100), None);
}

#[test]
fn legacy_records_without_a_region_still_load() {
    // 旧版本写的索引没有 `region` 字段：反序列化必须成功，并视为纯矩形。
    let json = r#"{"x":10,"y":20,"w":100,"h":50,"canvas_w":1000,"canvas_h":500}"#;
    let area: Area = serde_json::from_str(json).expect("旧记录必须可读");
    assert_eq!(area.region, None);
    assert_eq!(area.to_preset(1000, 500), (10.0, 20.0, 110.0, 70.0));
}

#[test]
fn region_records_serialize_compactly() {
    let mut plain = area(1, 2, 3, 4, 10, 10, 0);
    let json = serde_json::to_string(&plain).unwrap();
    assert!(!json.contains("region"), "纯矩形不写空字段：{json}");

    plain.region = Some(vec![[1, 2, 3, 4]]);
    let json = serde_json::to_string(&plain).unwrap();
    let restored: Area = serde_json::from_str(&json).unwrap();
    assert_eq!(restored.region, plain.region);
}

#[test]
fn replay_navigation_includes_the_live_capture() {
    // 初始显示当前画面；按 `,` 进入最新历史，再按 `.` 回到当前画面。
    assert_eq!(step(None, 3, -1, false), Step::History(2));
    assert_eq!(step(Some(2), 3, 1, false), Step::Live);
    // 在当前画面上继续向新：夹住（不循环）。
    assert_eq!(step(None, 3, 1, false), Step::Live);
    // 历史之间前后移动。
    assert_eq!(step(Some(2), 3, -1, false), Step::History(1));
    assert_eq!(step(Some(1), 3, 1, false), Step::History(2));
}

#[test]
fn replay_can_loop_or_clamp() {
    // 循环时：最旧的历史继续向旧 → 当前画面；当前画面继续向新 → 最旧历史。
    assert_eq!(step(Some(0), 3, -1, true), Step::Live);
    assert_eq!(step(None, 3, 1, true), Step::History(0));
    // 不循环时两头都夹住。
    assert_eq!(step(Some(0), 3, -1, false), Step::History(0));
    assert_eq!(step(None, 3, 1, false), Step::Live);
    // 没有历史时只有当前画面。
    assert_eq!(step(None, 0, -1, true), Step::Live);
}

#[test]
fn index_cap_drops_the_oldest_records_only() {
    let mut records: Vec<Area> = (0..5)
        .map(|i| area(i, 0, 10, 10, 100, 100, i as u64))
        .collect();

    assert_eq!(trim_index_to_cap(&mut records, 3), 2);
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].x, 2, "应保留最新的 3 条");
    assert_eq!(records[2].x, 4);

    // 未超上限时原样保留。
    assert_eq!(trim_index_to_cap(&mut records, 3), 0);
    assert_eq!(trim_index_to_cap(&mut records, 10), 0);
    assert_eq!(records.len(), 3);
}

#[test]
fn recording_past_the_cap_keeps_the_newest_entries() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    // 直接铺满上限（不写 2000 张 PNG），只为验证「记录一条后淘汰最旧一条」。
    history.index.records = (0..MAX_INDEX_RECORDS)
        .map(|i| area(i as u32, 0, 10, 10, 100, 100, i as u64))
        .collect();
    history.write_index().unwrap();

    history
        .record_success(
            &image(10, 10),
            area(MAX_INDEX_RECORDS as u32, 0, 10, 10, 100, 100, 9),
            "snip",
            None,
        )
        .unwrap();

    let reloaded = History::open(dir.path());
    assert_eq!(
        reloaded.areas().len(),
        MAX_INDEX_RECORDS,
        "索引条数必须有上限"
    );
    assert_eq!(
        reloaded.areas().first().unwrap().x,
        1,
        "淘汰的应是最旧一条（x=0）"
    );
    assert_eq!(
        reloaded.areas().last().unwrap().x,
        MAX_INDEX_RECORDS as u32,
        "最新的记录必须保留"
    );
    // `last` 独立于 records：淘汰旧记录后仍指向最新一次成功选区。
    assert_eq!(reloaded.last_area().unwrap().x, MAX_INDEX_RECORDS as u32);
}

#[test]
fn record_persists_area_and_base_image() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    history
        .record_success(&image(100, 80), area(1, 2, 10, 8, 100, 80, 7), "snip", None)
        .unwrap();

    let reloaded = History::open(dir.path());
    assert_eq!(reloaded.last_area().unwrap().x, 1);
    assert_eq!(reloaded.areas().len(), 1);
    let stored = reloaded.index.records[0].image.clone().unwrap();
    assert!(dir.path().join(&stored).exists());
    let entries = reloaded.replay_entries();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].base.exists());
    assert!(stored.starts_with("images/"));
}

#[test]
fn replay_entry_keeps_base_origin() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    let mut record = area(10, 20, 30, 40, 100, 80, 1);
    record.origin_x = -1920;
    record.origin_y = 42;
    history
        .record_success(&image(100, 80), record.clone(), "snip", None)
        .unwrap();

    let reloaded = History::open(dir.path());
    let entry = &reloaded.replay_entries()[0];
    assert_eq!(entry.origin, (-1920, 42));
    // 回放恢复选区靠的就是这条数据：必须原样带出，不能在进入覆盖层前丢掉。
    assert_eq!(entry.area.x, 10);
    assert_eq!(entry.area.y, 20);
    assert_eq!(entry.area.w, 30);
    assert_eq!(entry.area.h, 40);
    assert_eq!(entry.area.canvas_w, 100);
    assert_eq!(entry.area.canvas_h, 80);
}

#[test]
fn replay_entries_dedupe_by_base_image_keeping_latest() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    history
        .record_success(&image(100, 80), area(1, 2, 10, 8, 100, 80, 1), "snip", None)
        .unwrap();
    // 第二张底图，稍后会被复用。
    history
        .record_success(&image(100, 80), area(5, 6, 10, 8, 100, 80, 2), "snip", None)
        .unwrap();
    let first = history.index.records[0].image.clone().unwrap();
    let second = history.index.records[1].image.clone().unwrap();

    // 复用第一张底图再圈选一次：索引里会有两条记录指向同一张底图。
    history
        .record_success(
            &image(100, 80),
            area(20, 30, 40, 20, 100, 80, 3),
            "snip",
            Some(first.clone()),
        )
        .unwrap();
    assert_eq!(history.areas().len(), 3, "索引本身不去重");
    assert_eq!(history.areas()[2].image.as_ref(), Some(&first));

    let entries = history.replay_entries();
    assert_eq!(entries.len(), 2, "回放列表每张底图只有一个入口");
    // 顺序按各底图的最新记录：第二张更早，复用后的第一张在尾段。
    assert_eq!(entries[0].relative, second);
    assert_eq!(entries[1].relative, first);
    // 恢复的是「该底图最后一次圈选位置」，不是最早那条。
    assert_eq!(entries[1].area.x, 20);
    assert_eq!(entries[1].area.y, 30);
    assert_eq!(entries[1].area.w, 40);
    assert_eq!(entries[1].area.h, 20);

    // 去重不影响按原始记录取数的接口。
    assert_eq!(history.areas().len(), 3);
    assert_eq!(history.last_area().unwrap().x, 20);
}

#[test]
fn replay_entries_skip_missing_base_images() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    history
        .record_success(
            &image(10, 10),
            area(1, 1, 10, 10, 100, 100, 1),
            "snip",
            None,
        )
        .unwrap();
    history
        .record_success(
            &image(10, 10),
            area(2, 2, 10, 10, 100, 100, 2),
            "snip",
            None,
        )
        .unwrap();
    assert_eq!(history.replay_entries().len(), 2);
    let first = history.index.records[0].image.clone().unwrap();
    std::fs::remove_file(dir.path().join(first)).unwrap();
    assert_eq!(history.replay_entries().len(), 1);
}

#[test]
fn base_size_cache_is_warmed_once_and_updated_on_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    assert_eq!(history.base_size(), 0);
    assert_eq!(history.size_cache.get(), Some(0), "首次查询后缓存生效");

    history
        .record_success(
            &image(10, 10),
            area(1, 1, 10, 10, 100, 100, 1),
            "snip",
            None,
        )
        .unwrap();
    // 写入新底图后缓存增量更新，不再重新枚举目录。
    let total = history.base_size();
    let actual: u64 = std::fs::read_dir(dir.path().join("images"))
        .unwrap()
        .flatten()
        .map(|entry| entry.metadata().unwrap().len())
        .sum();
    assert!(total > 0);
    assert_eq!(total, actual, "缓存总量要与目录实际大小一致");
}

#[test]
fn history_is_permanent() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    for i in 0..5 {
        history
            .record_success(
                &image(10, 10),
                area(i, i, 10, 10, 100, 100, i as u64),
                "snip",
                None,
            )
            .unwrap();
    }
    assert_eq!(history.areas().len(), 5);
    assert_eq!(history.replay_entries().len(), 5);
}

#[test]
fn size_warning_fires_once_per_threshold_bucket() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    history
        .record_success(
            &image(10, 10),
            area(1, 1, 10, 10, 100, 100, 1),
            "snip",
            None,
        )
        .unwrap();
    assert!(history.check_size_warning_with(1).is_some());
    assert!(history.check_size_warning_with(1).is_none());
    history
        .record_success(
            &image(10, 10),
            area(2, 2, 10, 10, 100, 100, 2),
            "snip",
            None,
        )
        .unwrap();
    assert!(history.check_size_warning_with(1).is_some());
}

#[test]
fn concurrent_writers_do_not_lose_records() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let mut handles = Vec::new();
    for i in 0..4u64 {
        let root = root.clone();
        handles.push(std::thread::spawn(move || {
            let mut history = History::open(root);
            history
                .record_success(&image(8, 8), area(0, 0, 8, 8, 8, 8, i), "snip", None)
                .unwrap();
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    // 每个进程都在拿到锁后重读索引，4 条记录必须全部保留。
    let history = History::open(root);
    assert_eq!(history.areas().len(), 4);
    assert_eq!(history.replay_entries().len(), 4);
}

#[test]
fn scroll_records_are_replayable_but_do_not_pollute_last_area() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    history
        .record_success(&image(100, 80), area(1, 2, 10, 8, 100, 80, 1), "snip", None)
        .unwrap();
    assert_eq!(image_files(dir.path()), 1);
    let mut scroll = area(0, 0, 20, 300, 20, 300, 2);
    scroll.source = "scroll".into();
    scroll.tall = true;
    history
        .record_success(&image(20, 300), scroll, "scroll", None)
        .unwrap();

    // 0.6.0 起长图也要落底图：回放需要整张页面作为可标注底图。
    assert_eq!(image_files(dir.path()), 2, "滚动长图必须写底图供回放");

    let reloaded = History::open(dir.path());
    assert_eq!(reloaded.areas().len(), 2);
    let entries = reloaded.replay_entries();
    assert_eq!(entries.len(), 2, "长图必须进入 , / . 回放列表");
    assert!(entries[1].area.tall, "回放端要能识别长图");
    assert_eq!(entries[1].area.source, "scroll");
    assert!(
        reloaded.areas()[1].image.is_some(),
        "可回放记录必须保留底图引用"
    );
    let last = reloaded.last_area().unwrap();
    assert_eq!(last.at, 1, "last_area 必须跳过滚动长图");
    assert_eq!(last.source, "snip");
    assert_eq!(reloaded.areas()[1].source, "scroll");
}

/// 0.4.0 之前为滚动长图写下的底图：下一次成功记录时必须回收。
#[test]
fn old_scroll_base_images_are_reclaimed_on_the_next_record() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join(IMAGE_DIR)).unwrap();
    let stale = root.join(IMAGE_DIR).join("old-scroll.png");
    std::fs::write(&stale, b"old scroll base").unwrap();

    let mut old = area(0, 0, 20, 300, 20, 300, 1);
    old.source = "scroll".into();
    old.replayable = false;
    old.image = Some(format!("{IMAGE_DIR}/old-scroll.png"));
    let index = Index {
        version: SCHEMA_VERSION,
        last: Some(old.clone()),
        records: vec![old],
    };
    std::fs::write(root.join(INDEX_FILE), serde_json::to_vec(&index).unwrap()).unwrap();

    let mut history = History::open(root);
    history
        .record_success(&image(4, 4), area(0, 0, 4, 4, 4, 4, 2), "snip", None)
        .unwrap();

    assert!(!stale.exists(), "旧版滚动长图底图必须被回收");
    let reloaded = History::open(root);
    assert!(reloaded.areas()[0].image.is_none(), "旧记录的引用必须清掉");
    assert!(
        reloaded.areas()[1].image.is_some(),
        "普通截图仍然要保留底图"
    );
    assert_eq!(image_files(root), 1, "只应保留普通截图的底图");
}

#[test]
fn history_image_paths_must_be_normalized_direct_children() {
    assert_eq!(normalized_image_name("images/base.png"), Some("base.png"));
    for invalid in [
        "",
        "base.png",
        "other/base.png",
        "../base.png",
        "images/../base.png",
        "images/./base.png",
        "images//base.png",
        "images\\base.png",
        "images/sub/base.png",
        "images",
        "images/",
    ] {
        assert!(
            normalized_image_name(invalid).is_none(),
            "非法路径必须被拒绝：{invalid:?}"
        );
    }
}

#[test]
fn prune_never_deletes_files_referenced_by_unsafe_index_paths() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("history");
    let outside = dir.path().join("outside.png");
    std::fs::create_dir_all(root.join(IMAGE_DIR)).unwrap();
    std::fs::write(&outside, b"outside").unwrap();
    std::fs::write(root.join(IMAGE_DIR).join("legit.png"), b"legit").unwrap();

    let mut history = History::open(&root);
    let mut parent = area(0, 0, 1, 1, 1, 1, 1);
    parent.image = Some("../outside.png".into());
    let mut nested = area(0, 0, 1, 1, 1, 1, 2);
    nested.image = Some("images/../../outside.png".into());
    let mut absolute = area(0, 0, 1, 1, 1, 1, 3);
    absolute.image = Some(outside.to_string_lossy().into_owned());
    let mut legit = area(0, 0, 1, 1, 1, 1, 4);
    legit.image = Some(format!("{IMAGE_DIR}/legit.png"));
    history.index.records = vec![parent, nested, absolute, legit];
    history.write_index().unwrap();

    let report = history.prune_to(1).unwrap();

    assert_eq!(report.removed, 4);
    assert!(report.is_ok(), "合法文件回收不应失败：{report:?}");
    assert!(outside.exists(), "越界路径不得删除历史目录外文件");
    assert!(!root.join(IMAGE_DIR).join("legit.png").exists());
}

#[test]
fn reuse_image_rejects_paths_outside_history_images() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("history");
    let outside = dir.path().join("outside.png");
    std::fs::write(&outside, b"outside").unwrap();
    let mut history = History::open(&root);

    history
        .record_success(
            &image(2, 2),
            area(0, 0, 2, 2, 2, 2, 1),
            "snip",
            Some("../outside.png".into()),
        )
        .unwrap();

    let stored = history.areas()[0].image.clone().unwrap();
    assert!(
        normalized_image_name(&stored).is_some(),
        "必须改写为安全路径"
    );
    assert!(root.join(&stored).is_file());
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
}

#[test]
fn replay_entries_reject_parent_paths_even_when_the_filename_exists() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("history");
    std::fs::create_dir_all(root.join(IMAGE_DIR)).unwrap();
    std::fs::write(root.join(IMAGE_DIR).join("same.png"), b"inside").unwrap();
    let outside = dir.path().join("same.png");
    std::fs::write(&outside, b"outside").unwrap();

    let mut history = History::open(&root);
    let mut record = area(0, 0, 1, 1, 1, 1, 1);
    record.image = Some("../same.png".into());
    history.index.records = vec![record];
    history.write_index().unwrap();

    assert!(
        history.replay_entries().is_empty(),
        "不得借用 images 下的同名文件绕过 ParentDir 校验"
    );
}

/// 新底图也不能沿 `images` 目录符号链接写到历史目录之外。
#[cfg(unix)]
#[test]
fn record_success_rejects_a_symbolic_link_images_directory() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("history");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    symlink(&outside, root.join(IMAGE_DIR)).unwrap();
    let mut history = History::open(&root);

    assert!(history
        .record_success(&image(2, 2), area(0, 0, 2, 2, 2, 2, 1), "snip", None)
        .is_err());
    assert_eq!(
        std::fs::read_dir(&outside).unwrap().count(),
        0,
        "不得向链接目标写入新底图"
    );
}

/// 最终文件是符号链接时，即使链接目标仍在历史目录内，也不算普通底图。
#[cfg(unix)]
#[test]
fn prune_leaves_symbolic_link_images_untouched() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("history");
    std::fs::create_dir_all(root.join(IMAGE_DIR)).unwrap();
    let target = dir.path().join("target.png");
    std::fs::write(&target, b"target").unwrap();
    let link = root.join(IMAGE_DIR).join("link.png");
    symlink(&target, &link).unwrap();

    let mut history = History::open(&root);
    let mut record = area(0, 0, 1, 1, 1, 1, 1);
    record.image = Some(format!("{IMAGE_DIR}/link.png"));
    history.index.records = vec![record];
    history.write_index().unwrap();

    let report = history.prune_to(0).unwrap();
    assert!(report.is_ok(), "符号链接不应被当普通文件删除：{report:?}");
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert!(target.exists());
}

/// `images` 自身链接到外部目录时，旧实现会通过它枚举并删除外部文件。
#[cfg(unix)]
#[test]
fn prune_rejects_a_symbolic_link_images_directory() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("history");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let victim = outside.join("victim.png");
    std::fs::write(&victim, b"victim").unwrap();

    let mut history = History::open(&root);
    let mut record = area(0, 0, 1, 1, 1, 1, 1);
    record.image = Some(format!("{IMAGE_DIR}/victim.png"));
    history.index.records = vec![record];
    history.write_index().unwrap();
    symlink(&outside, root.join(IMAGE_DIR)).unwrap();

    assert!(
        history.replay_entries().is_empty(),
        "不得沿目录符号链接读取外部底图"
    );
    assert!(history.prune_to(0).is_err(), "外部图片目录必须被拒绝");
    assert!(victim.exists(), "绝不能沿目录符号链接删除外部文件");
    assert_eq!(History::open(&root).areas().len(), 1, "失败时索引保持不变");

    let report = history.clear().unwrap();
    assert!(!report.is_ok(), "clear 也不能沿目录符号链接清理");
    assert!(victim.exists());
}

#[test]
fn corrupt_index_aborts_record_and_prune_without_overwriting_original() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let original = br#"{"version":4,"records":"#;
    std::fs::write(root.join(INDEX_FILE), original).unwrap();
    let mut history = History::open(root);

    assert!(history
        .record_success(&image(2, 2), area(0, 0, 2, 2, 2, 2, 1), "snip", None)
        .is_err());
    assert!(history.prune_to(0).is_err());
    assert_eq!(std::fs::read(root.join(INDEX_FILE)).unwrap(), original);
    assert!(!root.join(IMAGE_DIR).exists(), "写回中止时不得新写底图");
    assert!(root
        .read_dir()
        .unwrap()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().contains("corrupt")));
}

#[test]
fn corrupt_index_backup_is_a_single_file_and_is_cleared_with_history() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join(INDEX_FILE), br#"{"version":4,"records":"#).unwrap();

    // 损坏索引在用户修复前每次加载都会尝试备份；固定名保证只有一份。
    let _first = History::open(root);
    let _second = History::open(root);
    let backups: Vec<_> = root
        .read_dir()
        .unwrap()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("index.json.corrupt")
        })
        .collect();
    assert_eq!(backups.len(), 1, "重复加载不能堆积备份");

    let mut history = History::open(root);
    history.clear().unwrap();
    assert!(
        !root.join("index.json.corrupt").exists(),
        "清空历史要连备份一起删"
    );
    assert!(!root.join(INDEX_FILE).exists());
}

#[test]
fn index_io_error_aborts_writes_instead_of_using_an_empty_index() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // 目录不是合法索引文件，read_to_string 会稳定返回非 NotFound 错误。
    std::fs::create_dir(root.join(INDEX_FILE)).unwrap();
    let mut history = History::open(root);

    assert!(history
        .record_success(&image(2, 2), area(0, 0, 2, 2, 2, 2, 1), "snip", None)
        .is_err());
    assert!(history.prune_to(0).is_err());
    assert!(root.join(INDEX_FILE).is_dir(), "原目标必须保持不变");
    assert!(!root.join(IMAGE_DIR).exists(), "加载失败时不得继续写文件");
}

/// 索引 rename 失败时，底图必须仍然存在；释放占用后重试应成功回收。
#[cfg(windows)]
#[test]
fn prune_commits_index_before_deleting_base_images() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    history
        .record_success(&image(4, 4), area(0, 0, 4, 4, 4, 4, 1), "snip", None)
        .unwrap();
    let relative = history.areas()[0].image.clone().unwrap();
    let base = dir.path().join(&relative);
    let original_index = std::fs::read(dir.path().join(INDEX_FILE)).unwrap();

    // 允许读取但不允许删除/改名，精准制造「索引提交失败、底图可删」。
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0x1)
        .open(dir.path().join(INDEX_FILE))
        .unwrap();
    assert!(history.prune_to(0).is_err());
    assert!(base.exists(), "索引未提交时不得先删底图");
    assert_eq!(
        std::fs::read(dir.path().join(INDEX_FILE)).unwrap(),
        original_index
    );
    drop(held);

    let report = history.prune_to(0).unwrap();
    assert!(report.is_ok(), "释放占用后应可重试：{report:?}");
    assert!(!base.exists());
}

/// 删除失败不能扣减预算，也不能假报成功；索引先提交，孤儿文件留待重试。
#[cfg(windows)]
#[test]
fn prune_reports_delete_failures_and_retries_orphans() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    history
        .record_success(&image(4, 4), area(0, 0, 4, 4, 4, 4, 1), "snip", None)
        .unwrap();
    let first = dir.path().join(history.areas()[0].image.clone().unwrap());
    history
        .record_success(&image(4, 4), area(1, 1, 2, 2, 4, 4, 2), "snip", None)
        .unwrap();
    let second = dir.path().join(history.areas()[1].image.clone().unwrap());
    let first_size = std::fs::metadata(&first).unwrap().len();

    // 仍允许枚举大小，但拒绝删除，稳定模拟文件被其他进程占用。
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0x1)
        .open(&first)
        .unwrap();
    let report = history.prune_to(1).unwrap();

    assert_eq!(report.removed, 2, "两条记录都已从索引裁剪");
    assert_eq!(report.deleted, 1, "只有第二个文件删除成功");
    assert_eq!(report.failed, 1);
    assert!(!report.budget_met, "失败文件仍占预算");
    assert_eq!(report.bytes_remaining, first_size, "失败删除不得扣减预算");
    assert_eq!(report.retry_paths, vec![first.clone()]);
    assert!(first.exists());
    assert!(!second.exists());
    assert!(
        History::open(dir.path()).areas().is_empty(),
        "索引必须先提交"
    );
    drop(held);

    let retry = history.prune_to(0).unwrap();
    assert!(retry.is_ok(), "孤儿文件应可重试：{retry:?}");
    assert_eq!(retry.deleted, 1);
    assert_eq!(retry.bytes_remaining, 0);
    assert!(!first.exists());
}

fn image_files(root: &std::path::Path) -> usize {
    std::fs::read_dir(root.join(IMAGE_DIR))
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
                .count()
        })
        .unwrap_or(0)
}

/// 不需要等下一次截图：`history prune` 也应回收旧版滚动长图底图。
#[test]
fn prune_reclaims_old_scroll_bases_without_a_new_record() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join(IMAGE_DIR)).unwrap();
    let stale = root.join(IMAGE_DIR).join("old-scroll.png");
    std::fs::write(&stale, b"old scroll base").unwrap();

    let mut old = area(0, 0, 20, 300, 20, 300, 1);
    old.source = "scroll".into();
    old.replayable = false;
    old.image = Some(format!("{IMAGE_DIR}/old-scroll.png"));
    let index = Index {
        version: SCHEMA_VERSION,
        last: Some(old.clone()),
        records: vec![old],
    };
    std::fs::write(root.join(INDEX_FILE), serde_json::to_vec(&index).unwrap()).unwrap();

    let mut history = History::open(root);
    let report = history.prune_to(1 << 30).unwrap();
    assert_eq!(report.removed, 0);
    assert!(report.is_ok(), "正常 prune 不应报告失败：{report:?}");
    assert!(!stale.exists(), "prune 必须回收不可回放长图底图");
    let reloaded = History::open(root);
    assert!(reloaded.areas()[0].image.is_none(), "引用必须一并清掉");
}

#[test]
fn damaged_record_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path()).unwrap();
    let text = r#"{
        "version": 4,
        "last": null,
        "records": [
            {"x":1,"y":2,"w":3,"h":4,"canvas_w":10,"canvas_h":10,"at":1,"image":"images/a.png","source":"snip"},
            {"x":"bad"}
        ]
    }"#;
    std::fs::write(dir.path().join(INDEX_FILE), text).unwrap();
    let history = History::open(dir.path());
    assert_eq!(history.areas().len(), 1);
    assert!(
        history.areas()[0].replayable,
        "旧记录缺少 replayable 时必须默认可回放"
    );
    assert!(
        !history.areas()[0].tall,
        "旧记录缺少 tall 时必须默认按普通画面回放"
    );
    assert!(dir
        .path()
        .read_dir()
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().contains("corrupt")));
}

#[test]
fn reuse_image_does_not_write_a_second_base() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    history
        .record_success(&image(10, 10), area(1, 1, 10, 10, 10, 10, 1), "snip", None)
        .unwrap();
    let stored = history.index.records[0].image.clone().unwrap();
    let images_before = std::fs::read_dir(dir.path().join(IMAGE_DIR))
        .unwrap()
        .count();

    // 模拟回放后再截图：复用同一张底图，不应新增 PNG。
    history
        .record_success(
            &image(10, 10),
            area(2, 2, 5, 5, 10, 10, 2),
            "snip",
            Some(stored.clone()),
        )
        .unwrap();

    assert_eq!(history.index.records.len(), 2);
    assert_eq!(
        history.index.records[1].image.as_deref(),
        Some(stored.as_str())
    );
    assert_eq!(
        std::fs::read_dir(dir.path().join(IMAGE_DIR))
            .unwrap()
            .count(),
        images_before
    );
}

#[test]
fn prune_drops_oldest_records_and_orphans() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    for i in 0..4 {
        history
            .record_success(
                &image(32, 32),
                area(i, i, 8, 8, 32, 32, i as u64),
                "snip",
                None,
            )
            .unwrap();
    }
    // 遗留一张没有任何记录引用的底图（模拟 v3 升级后的孤儿）。
    let orphan = dir.path().join(IMAGE_DIR).join("orphan.png");
    std::fs::write(&orphan, b"stale").unwrap();

    let report = history.prune_to(0).unwrap();
    assert_eq!(report.removed, 4);
    assert!(report.is_ok(), "正常 prune 不应报告失败：{report:?}");
    assert!(history.index.records.is_empty());
    assert!(!orphan.exists());
}

#[test]
fn prune_to_zero_clears_the_last_area_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    history
        .record_success(&image(8, 8), area(1, 1, 4, 4, 8, 8, 1), "snip", None)
        .unwrap();
    assert!(history.last_area().is_some());

    let report = history.prune_to(0).unwrap();
    assert!(report.is_ok(), "正常 prune 不应报告失败：{report:?}");
    assert!(history.last_area().is_none(), "内存里的 last 必须一并清掉");

    // 落盘索引也不能留下指向已删除底图的「最近记录」。
    assert!(History::open(dir.path()).last_area().is_none());
}

#[test]
fn prune_keeps_a_shared_base_until_the_last_reference_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    history
        .record_success(&image(16, 16), area(1, 1, 8, 8, 16, 16, 1), "snip", None)
        .unwrap();
    let shared = history.index.records[0].image.clone().unwrap();
    history
        .record_success(
            &image(16, 16),
            area(2, 2, 8, 8, 16, 16, 2),
            "snip",
            Some(shared.clone()),
        )
        .unwrap();
    let base = dir.path().join(&shared);
    assert!(base.exists());

    // 预算 1 字节：两条记录都要删，共享底图在最后一条引用消失后才删。
    let report = history.prune_to(1).unwrap();
    assert_eq!(report.removed, 2);
    assert!(report.is_ok(), "正常 prune 不应报告失败：{report:?}");
    assert!(!base.exists());
    assert!(history.index.records.is_empty());
}

#[test]
fn legacy_v3_index_starts_empty_without_touching_images() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(INDEX_FILE),
        r#"{"version":3,"areas":[],"images":[]}"#,
    )
    .unwrap();
    let history = History::open(dir.path());
    assert!(history.areas().is_empty());
    assert!(history.replay_entries().is_empty());
}

#[test]
fn clear_empties_the_in_memory_index() {
    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    history
        .record_success(&image(10, 10), area(1, 1, 8, 8, 10, 10, 1), "snip", None)
        .unwrap();
    assert_eq!(history.areas().len(), 1);

    let report = history.clear().unwrap();

    assert!(report.is_ok(), "正常清理不应报告失败：{report:?}");
    assert_eq!(report.removed, 1);
    // 清空后同一进程不能再回放旧记录（以前 `clear(&self)` 只删文件、
    // 内存索引不动，`areas()` 仍返回已删除的条目）。
    assert!(history.areas().is_empty());
    assert!(history.last_area().is_none());
    assert!(history.replay_entries().is_empty());
    assert_eq!(history.base_size(), 0, "大小缓存也要失效");

    // 重新打开同样确认磁盘上确实空了。
    let reloaded = History::open(dir.path());
    assert!(reloaded.areas().is_empty());
}

/// 删除失败必须上报，不能吞掉错误后返回成功（复核 CFG-4）。
///
/// 用 `share_mode(0)` 持有底图句柄，让删除稳定失败。该注入手段是
/// Windows 专属：Unix 上删只读文件仍然成功，目录权限则会连临时目录清理
/// 都弄脏，无法可靠模拟「单个文件删不掉」。
#[cfg(windows)]
#[test]
fn clear_reports_files_it_cannot_delete() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let mut history = History::open(dir.path());
    history
        .record_success(&image(10, 10), area(1, 1, 8, 8, 10, 10, 1), "snip", None)
        .unwrap();
    let images = dir.path().join(IMAGE_DIR);
    let held_path = images.join(
        std::path::Path::new(history.areas()[0].image.as_ref().unwrap())
            .file_name()
            .unwrap(),
    );

    let _held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&held_path)
        .unwrap();

    let report = history.clear().unwrap();

    assert!(!report.is_ok(), "有文件删不掉时不能报成功：{report:?}");
    assert_eq!(report.failed, 1, "只应统计被占用的那一个文件：{report:?}");
    assert_eq!(report.removed, 0, "底图没删掉就不能算删除成功");
    let first = report.first_error.as_deref().expect("必须保留首个错误");
    assert!(
        first.contains("images"),
        "首个错误要带路径线索，方便用户关掉占用程序：{first}"
    );
    // 即使有文件失败，用户要的「清空历史」在索引层面已经生效。
    assert!(history.areas().is_empty());
    assert!(history.last_area().is_none());
}
