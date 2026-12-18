//! 贴图窗口的透明洞、菜单定位与运行时轮询测试。

use super::*;

#[cfg(test)]
mod hole_tests {
    use super::*;
    use image::Rgba;

    fn canvas(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_pixel(w, h, Rgba([10, 20, 30, 255]))
    }

    #[test]
    fn first_frame_window_level_respects_active_snip() {
        assert_eq!(pin_window_level(true), egui::WindowLevel::Normal);
        assert_eq!(pin_window_level(false), egui::WindowLevel::AlwaysOnTop);
    }

    #[test]
    fn outer_shadow_clips_never_cover_the_image_or_its_holes() {
        let window = Rect::from_min_max(Pos2::ZERO, Pos2::new(420.0, 320.0));
        let image = window.shrink(6.0);
        let clips = outer_shadow_clips(window, image);
        // 图片内部（含中心透明洞）不能被任何一块阴影裁剪区域覆盖。
        let center_hole = Rect::from_min_max(Pos2::new(150.0, 120.0), Pos2::new(250.0, 200.0));
        for clip in clips {
            assert!(!clip.intersects(center_hole), "shadow clip {clip:?}");
            assert!(!clip.contains(image.center()), "shadow clip {clip:?}");
        }
        // 四边留白都在裁剪区域内。
        for point in [
            Pos2::new(210.0, 2.0),
            Pos2::new(210.0, 318.0),
            Pos2::new(2.0, 160.0),
            Pos2::new(418.0, 160.0),
        ] {
            assert!(clips.iter().any(|clip| clip.contains(point)), "{point:?}");
        }
    }

    /// 构造一个只带「关闭窗口」事件的输入帧。
    fn close_request_input(shift: bool) -> egui::RawInput {
        let mut raw = egui::RawInput {
            modifiers: egui::Modifiers {
                shift,
                ..Default::default()
            },
            ..Default::default()
        };
        raw.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                events: vec![egui::ViewportEvent::Close],
                ..Default::default()
            },
        );
        raw
    }

    #[test]
    fn system_close_requests_are_intercepted_with_escape_semantics() {
        // M2：Alt+F4 / 任务栏关闭必须和 Esc 走同一条收尾路径，不能直接销毁 viewport。
        let mut input = None;
        let ctx = egui::Context::default();
        let _ = ctx.run(close_request_input(false), |ctx| {
            input = close_request_is_destroy(ctx);
        });
        assert_eq!(input, Some(false), "无修饰键时进关闭栈（可恢复）");

        let mut input = None;
        let ctx = egui::Context::default();
        let _ = ctx.run(close_request_input(true), |ctx| {
            input = close_request_is_destroy(ctx);
        });
        assert_eq!(input, Some(true), "Shift 与 Esc 一致：销毁");

        let mut input = Some(false);
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            input = close_request_is_destroy(ctx);
        });
        assert_eq!(input, None, "没有关闭请求时不能拦下窗口");
    }

    #[test]
    fn menu_hit_mapping_excludes_padding_and_clamps_to_image() {
        // 透明后端 pad=6、不透明后端 pad=2 都必须映射一致，测试不能依赖本机
        // 实际探测到的渲染后端，否则 Windows 回退 wgpu / 无合成器 X11 会误红。
        for pad in [PIN_PAD, PIN_PAD_OPAQUE] {
            let side = 200.0 + pad * 2.0;
            let rect = Rect::from_min_max(Pos2::ZERO, Pos2::new(side, side));
            assert_eq!(
                pointer_image_pixel_with_pad(Pos2::new(pad, pad), rect, (100, 100), pad),
                Some((0, 0))
            );
            assert_eq!(
                pointer_image_pixel_with_pad(
                    Pos2::new(pad + 199.9, pad + 199.9),
                    rect,
                    (100, 100),
                    pad
                ),
                Some((99, 99))
            );
            // 阴影留白不属于图片：右键不应在留白上打开菜单。
            assert_eq!(
                pointer_image_pixel_with_pad(
                    Pos2::new(pad * 0.5, pad + 50.0),
                    rect,
                    (100, 100),
                    pad
                ),
                None
            );
            assert_eq!(
                pointer_image_pixel_with_pad(
                    Pos2::new(pad + 50.0, side - pad * 0.5),
                    rect,
                    (100, 100),
                    pad
                ),
                None
            );
            // 空图/极小窗口不能除零或越界。
            assert_eq!(
                pointer_image_pixel_with_pad(Pos2::new(pad, pad), rect, (0, 0), pad),
                None
            );
        }
    }

    #[test]
    fn checker_pattern_alternates_and_tiles_seamlessly() {
        assert_eq!(hole_color(0, 0), CHECKER_LIGHT);
        assert_eq!(hole_color(CHECKER_BLOCK, 0), CHECKER_DARK);
        assert_eq!(hole_color(0, CHECKER_BLOCK), CHECKER_DARK);
        assert_eq!(hole_color(CHECKER_BLOCK, CHECKER_BLOCK), CHECKER_LIGHT);
        // 平铺纹理边长是 2 个块：跨过一整块纹理边界后花纹必须接得上。
        assert_eq!(
            hole_color(0, 0),
            hole_color(CHECKER_BLOCK * 2, CHECKER_BLOCK * 2)
        );
        assert_eq!(hole_color(5, 5), hole_color(11, 11), "同一块内颜色一致");
    }

    #[test]
    fn opaque_image_has_no_holes() {
        assert!(transparent_rects(&canvas(20, 10)).is_empty());
    }

    #[test]
    fn transparent_rects_merge_rows_into_one_rect() {
        let mut img = canvas(20, 10);
        for y in 2..6 {
            for x in 4..9 {
                img.put_pixel(x, y, Rgba([0, 0, 0, 0]));
            }
        }
        assert_eq!(transparent_rects(&img), vec![[4, 2, 5, 4]]);
    }

    #[test]
    fn transparent_rects_keep_separate_holes_apart() {
        let mut img = canvas(20, 10);
        // 左上一个洞、右下另一个洞；两行区间不同，不能并成一片。
        for y in 1..3 {
            for x in 1..4 {
                img.put_pixel(x, y, Rgba([0, 0, 0, 0]));
            }
        }
        for y in 6..9 {
            for x in 12..19 {
                img.put_pixel(x, y, Rgba([0, 0, 0, 0]));
            }
        }
        let rects = transparent_rects(&img);
        assert_eq!(rects.len(), 2, "{rects:?}");
        assert!(rects.contains(&[1, 1, 3, 2]));
        assert!(rects.contains(&[12, 6, 7, 3]));
    }

    #[test]
    fn transparent_rects_cover_edge_touching_holes() {
        let mut img = canvas(8, 4);
        // 贴着左上角、一直延伸到右边界的一整行。
        for x in 0..8 {
            img.put_pixel(x, 0, Rgba([0, 0, 0, 0]));
        }
        assert_eq!(transparent_rects(&img), vec![[0, 0, 8, 1]]);
    }

    #[test]
    fn hole_region_maps_image_pixels_to_client_pixels() {
        // 图片 100×100、ppp=1，客户区 = 图片 200 + 两侧留白 → 图片缩放恰好 2.0。
        let holes = [[10, 20, 30, 40]];
        for (pad, ppp, client, want) in [
            (PIN_PAD, 1.0, (212, 212), (26, 46, 60, 80)),
            (PIN_PAD, 2.0, (424, 424), (52, 92, 120, 160)),
            (PIN_PAD_OPAQUE, 1.0, (204, 204), (22, 42, 60, 80)),
            (PIN_PAD_OPAQUE, 2.0, (408, 408), (44, 84, 120, 160)),
        ] {
            let rects = hole_region_rects_with_pad(&holes, 100, 100, client, ppp, pad);
            assert_eq!(rects, vec![want], "pad={pad} ppp={ppp}");
        }
    }

    #[test]
    fn hole_region_never_produces_empty_rects() {
        // 极小窗口/极小洞时至少 1px，避免 CreateRectRgn 拿到退化矩形。
        for pad in [PIN_PAD, PIN_PAD_OPAQUE] {
            let rects = hole_region_rects_with_pad(&[[0, 0, 1, 1]], 1000, 1000, (12, 12), 1.0, pad);
            assert_eq!(rects.len(), 1);
            let (_, _, w, h) = rects[0];
            assert!(w > 0 && h > 0);
        }
    }

    #[test]
    fn hole_outline_follows_the_scaled_hole_edges() {
        // 图片 100×100 画进 200×200 的矩形：放大 2 倍，虚线向外扩 0.5pt。
        let image_rect = Rect::from_min_max(Pos2::ZERO, Pos2::new(200.0, 200.0));
        let paths = hole_outline_paths(&[[10, 20, 30, 10]], image_rect, (100, 100));
        assert_eq!(paths.len(), 1);
        let edges = paths[0];
        let expected = [
            (Pos2::new(19.5, 39.5), Pos2::new(80.5, 39.5)),
            (Pos2::new(80.5, 39.5), Pos2::new(80.5, 60.5)),
            (Pos2::new(80.5, 60.5), Pos2::new(19.5, 60.5)),
            (Pos2::new(19.5, 60.5), Pos2::new(19.5, 39.5)),
        ];
        for (got, want) in edges.iter().zip(expected) {
            assert!((got.0 - want.0).length() < 0.01, "{got:?} != {want:?}");
            assert!((got.1 - want.1).length() < 0.01, "{got:?} != {want:?}");
        }
    }

    #[test]
    fn hole_outline_is_empty_without_holes() {
        let image_rect = Rect::from_min_max(Pos2::ZERO, Pos2::new(20.0, 20.0));
        assert!(hole_outline_paths(&[], image_rect, (10, 10)).is_empty());
        assert!(hole_outline_shapes(&[], image_rect, (10, 10)).is_empty());
    }

    #[test]
    fn hole_outline_shapes_are_line_segments_for_each_hole() {
        // 缓存的是「展开后的线段」：每洞 4 条边 × 黑白两遍，至少各产生一段 dash。
        let image_rect = Rect::from_min_max(Pos2::ZERO, Pos2::new(40.0, 40.0));
        let shapes = hole_outline_shapes(&[[5, 5, 20, 20]], image_rect, (40, 40));
        assert!(!shapes.is_empty());
        assert!(shapes
            .iter()
            .all(|shape| matches!(shape, egui::Shape::LineSegment { .. })));
        // 同样的输入重复生成必须完全一致（缓存命中时直接复用这份结果）。
        let again = hole_outline_shapes(&[[5, 5, 20, 20]], image_rect, (40, 40));
        assert_eq!(shapes.len(), again.len());
    }

    #[test]
    fn save_dialog_only_treats_the_cancel_code_as_cancel() {
        // L25：其它非零退出是运行失败，要能落到 kdialog/Quick Save 兜底。
        assert!(dialog_cancelled(Some(1)), "zenity/kdialog 的取消码是 1");
        assert!(!dialog_cancelled(Some(2)), "运行失败不能被当成取消");
        assert!(!dialog_cancelled(None), "被信号杀死同样不是取消");
    }

    #[test]
    fn fill_holes_matches_a_full_alpha_scan() {
        // L26：只遍历洞矩形必须与「整图扫 alpha」逐字节一致。
        let mut img = canvas(6, 5);
        img.put_pixel(1, 1, Rgba([0, 0, 0, 0]));
        img.put_pixel(2, 1, Rgba([0, 0, 0, 0]));
        img.put_pixel(4, 3, Rgba([0, 0, 0, 0]));
        let rects = transparent_rects(&img);

        let mut expected = img.clone();
        for (x, y, pixel) in expected.enumerate_pixels_mut() {
            if pixel[3] == 0 {
                *pixel = Rgba(hole_color(x, y));
            }
        }
        assert_eq!(fill_holes(&img, &rects).into_raw(), expected.into_raw());
    }

    #[test]
    fn target_ui_scale_follows_live_ppp_outside_xwayland() {
        #[cfg(not(target_os = "linux"))]
        {
            assert_eq!(target_ui_scale(1.75, 1.0), 1.75, "换显示器后要跟随 ppp");
        }
        #[cfg(target_os = "linux")]
        {
            // XWayland 的 ppp 恒为表面缩放，真实分数缩放仍取 spawn 时的值。
            assert_eq!(target_ui_scale(2.0, 1.25), 1.25);
        }
        assert!(target_ui_scale(0.0, 1.0) >= 0.1, "异常缩放要有下限");
    }

    #[test]
    fn menu_opens_down_right_of_the_anchor() {
        let work = Rect::from_min_max(Pos2::ZERO, Pos2::new(1920.0, 1080.0));
        let pos = place_menu(Pos2::new(100.0, 80.0), egui::vec2(160.0, 120.0), Some(work));
        assert_eq!(pos, Pos2::new(102.0, 82.0));
    }

    #[test]
    fn menu_flips_when_it_would_leave_the_screen() {
        let work = Rect::from_min_max(Pos2::ZERO, Pos2::new(1920.0, 1080.0));
        let size = egui::vec2(160.0, 120.0);
        // 右下角：既放不下右边也放不下下边 → 翻到锚点左上方。
        let pos = place_menu(Pos2::new(1900.0, 1060.0), size, Some(work));
        assert_eq!(pos, Pos2::new(1900.0 - 2.0 - 160.0, 1060.0 - 2.0 - 120.0));
    }

    #[test]
    fn menu_is_clamped_to_the_work_area() {
        let work = Rect::from_min_max(Pos2::new(0.0, 40.0), Pos2::new(1920.0, 1080.0));
        let size = egui::vec2(160.0, 120.0);
        // 锚点贴着上边界：不能把菜单翻到工作区外面。
        let pos = place_menu(Pos2::new(4.0, 41.0), size, Some(work));
        assert_eq!(pos, Pos2::new(6.0, 43.0));
        // 锚点在工作区左上角外（多屏钳制的极端值）：贴住可用区域左上角。
        let pos = place_menu(Pos2::new(-50.0, -50.0), size, Some(work));
        assert_eq!(pos, Pos2::new(0.0, 40.0));
    }

    #[test]
    fn menu_without_work_area_keeps_the_anchor() {
        // 拿不到显示器信息（Wayland / 多屏口径不一致）时不做钳制，
        // 宁可挨边也不能把菜单挪到错误的坐标。
        let pos = place_menu(Pos2::new(1900.0, 1060.0), egui::vec2(160.0, 120.0), None);
        assert_eq!(pos, Pos2::new(1902.0, 1062.0));
    }
}

#[cfg(test)]
mod runtime_poll_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// 首帧（没有任何上一次记录）必须立即读一次状态文件，否则隐藏/降层会
    /// 先按默认状态画一帧再纠正。
    #[test]
    fn first_frame_polls_immediately() {
        let now = Instant::now();
        assert!(should_poll(now, None, RUNTIME_POLL_INTERVAL));
    }

    /// 拖动/缩放期间每帧都会进来，但间隔没到就不能再读盘。
    #[test]
    fn skips_until_the_interval_elapses() {
        let base = Instant::now();
        let now = base + Duration::from_millis(499);
        assert!(!should_poll(now, Some(base), RUNTIME_POLL_INTERVAL));
    }

    /// 到点（含刚好等于间隔）就应该读，不能因为比较写错而永远差一帧。
    #[test]
    fn polls_at_and_after_the_interval() {
        let base = Instant::now();
        let exact = base + RUNTIME_POLL_INTERVAL;
        assert!(should_poll(exact, Some(base), RUNTIME_POLL_INTERVAL));
        let late = base + RUNTIME_POLL_INTERVAL * 2;
        assert!(should_poll(late, Some(base), RUNTIME_POLL_INTERVAL));
    }

    /// `last` 落在未来（时钟回拨/测试注入）时饱和为 0：最多多等一个间隔，
    /// 不能 panic，也不能让轮询永久停摆。
    #[test]
    fn future_timestamp_does_not_panic() {
        let base = Instant::now();
        let last = base + Duration::from_secs(1);
        assert!(!should_poll(base, Some(last), RUNTIME_POLL_INTERVAL));
        let later = last + RUNTIME_POLL_INTERVAL;
        assert!(should_poll(later, Some(last), RUNTIME_POLL_INTERVAL));
    }
}

#[cfg(test)]
mod runtime_snapshot_tests {
    use super::*;

    fn write(root: &std::path::Path, name: &str, text: &str) {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join(name), text).unwrap();
    }

    #[test]
    fn missing_runtime_files_mean_visible_and_no_snip() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = RuntimeSnapshot::read_at(dir.path(), |_| true);
        assert_eq!(
            snapshot,
            RuntimeSnapshot {
                images_visible: true,
                snip_active: false,
            }
        );
    }

    #[test]
    fn snapshot_combines_visibility_and_live_marker() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "state.json", r#"{"images_visible":false}"#);
        write(dir.path(), "snip-active", "4242");

        let live = RuntimeSnapshot::read_at(dir.path(), |pid| pid == 4242);
        assert_eq!(
            live,
            RuntimeSnapshot {
                images_visible: false,
                snip_active: true,
            }
        );

        // PID 已退出（旧标记残留）：不能继续把贴图压在 Normal 层。
        let dead = RuntimeSnapshot::read_at(dir.path(), |_| false);
        assert_eq!(
            dead,
            RuntimeSnapshot {
                images_visible: false,
                snip_active: false,
            }
        );
    }

    #[test]
    fn invalid_marker_pid_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "snip-active", "not-a-pid");
        assert!(!RuntimeSnapshot::read_at(dir.path(), |_| true).snip_active);
    }
}
