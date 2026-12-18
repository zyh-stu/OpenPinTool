//! 选区形状：互不重叠的整数矩形集合，以及并/差、命中、包围盒、轮廓与编解码。
//!
//! 为什么用「矩形集合」而不是像素 mask 或多边形裁剪库：
//!
//! - 截图的几何本来就是像素坐标，整数矩形不存在取整误差，导出时选区内像素
//!   可以逐字节保持不变；
//! - 形状要写进历史、`--last` 要能恢复，矩形列表比 mask 小几个数量级；
//! - 一期不引入新依赖，布尔运算自己写几十行就够。
//!
//! 规模约束：`MAX_PARTS`。连续减出上千个碎片属于误用，命中/描边会明显变慢，
//! 因此并/差在超过上限时返回 `None`，由调用方拒绝本次操作并提示。
//!
//! 坐标约定：半开区间 `[x, x+w) × [y, y+h)`，与 `Selection::pixel_rect`
//! （floor 起点、ceil 终点）一致，也与图像像素坐标一致。

use super::selection::Selection;

/// 单个形状允许的最大矩形块数。
pub(crate) const MAX_PARTS: usize = 1024;

/// 一次「＋/－ 区域」的布尔操作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegionOp {
    Add,
    Subtract,
}

impl RegionOp {
    /// 操作提示（toast 与调试日志共用）。
    pub(crate) fn hint(self) -> &'static str {
        match self {
            Self::Add => "＋ 区域：拖拽要并入的矩形，Esc 取消",
            Self::Subtract => "－ 区域：拖拽要减掉的矩形，Esc 取消",
        }
    }

    pub(crate) fn apply(self, shape: &RegionShape, rect: RectI) -> Option<RegionShape> {
        match self {
            Self::Add => shape.clone().union_rect(rect),
            Self::Subtract => shape.clone().subtract_rect(rect),
        }
    }
}

/// 半开区间的整数矩形（截图像素）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RectI {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) w: i32,
    pub(crate) h: i32,
}

impl RectI {
    pub(crate) fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    fn right(self) -> i32 {
        self.x.saturating_add(self.w)
    }

    fn bottom(self) -> i32 {
        self.y.saturating_add(self.h)
    }

    fn area(self) -> i64 {
        // 用 i64：两块 4K 屏拼起来也不会溢出，`union_area == sum` 的比较才可靠。
        self.w as i64 * self.h as i64
    }

    pub(crate) fn is_valid(self) -> bool {
        self.w > 0
            && self.h > 0
            && self.x.checked_add(self.w).is_some()
            && self.y.checked_add(self.h).is_some()
    }

    /// 交集；只是相接（共享一条边）时返回 `None`，符合半开区间语义。
    fn intersect(self, other: RectI) -> Option<RectI> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        (x1 > x0 && y1 > y0).then(|| RectI::new(x0, y0, x1 - x0, y1 - y0))
    }

    pub(crate) fn contains_point(self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    /// 两个矩形的并集包围盒。
    fn union_bounds(self, other: RectI) -> RectI {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.right().max(other.right());
        let y1 = self.bottom().max(other.bottom());
        RectI::new(x0, y0, x1 - x0, y1 - y0)
    }

    /// 两个矩形「合并后仍是矩形」时返回并集，否则 `None`。
    ///
    /// 判定用面积而不是逐轴规则：`bbox_area == a + b - overlap` 同时覆盖
    /// 「同高左右相接」「同宽上下相接」「一个包含另一个」三种可合并情形，
    /// 而 L 形（bbox 多出空白）与部分重叠（并集不是矩形）会自然被排除。
    fn merge_if_rectangle(self, other: RectI) -> Option<RectI> {
        if self.right() < other.x
            || other.right() < self.x
            || self.bottom() < other.y
            || other.bottom() < self.y
        {
            return None;
        }
        let bbox = self.union_bounds(other);
        let overlap = self.intersect(other).map(RectI::area).unwrap_or(0);
        (bbox.area() == self.area() + other.area() - overlap).then_some(bbox)
    }

    /// 一块矩形减去另一块：最多切成 4 块（上、下、左、右）。
    fn split_by(self, cutter: RectI) -> Vec<RectI> {
        let Some(hit) = self.intersect(cutter) else {
            return vec![self];
        };
        let mut out = Vec::with_capacity(4);
        if hit.y > self.y {
            out.push(RectI::new(self.x, self.y, self.w, hit.y - self.y));
        }
        if hit.bottom() < self.bottom() {
            out.push(RectI::new(
                self.x,
                hit.bottom(),
                self.w,
                self.bottom() - hit.bottom(),
            ));
        }
        // 左右两块只取交集高度，避免与上下两块重叠（否则矩形集合不再互斥）。
        if hit.x > self.x {
            out.push(RectI::new(self.x, hit.y, hit.x - self.x, hit.h));
        }
        if hit.right() < self.right() {
            out.push(RectI::new(
                hit.right(),
                hit.y,
                self.right() - hit.right(),
                hit.h,
            ));
        }
        out
    }
}

/// 由互不重叠的矩形块组成的选区形状。
///
/// `bounds` / `area` / `holes` / `loops` 都是构造期算好的缓存：绘制时每帧
/// 只需要克隆这几个已算好的向量，布尔运算与轮廓追踪只在形状真正变化时发生。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegionShape {
    parts: Vec<RectI>,
    bounds: RectI,
    area: u64,
    /// 包围盒内、形状外的矩形（预览压暗用）。
    holes: Vec<RectI>,
    /// 外轮廓与洞轮廓（闭合折线，坐标不含重复的起点）。
    loops: Vec<Vec<(i32, i32)>>,
}

impl RegionShape {
    /// 空形状（选区被减到什么都不剩）。
    fn empty() -> Self {
        Self {
            parts: Vec::new(),
            bounds: RectI::new(0, 0, 0, 0),
            area: 0,
            holes: Vec::new(),
            loops: Vec::new(),
        }
    }

    /// 由（可能未归一化的）矩形块构造；空列表得到空形状，超过块数上限返回 `None`。
    fn build(parts: Vec<RectI>) -> Option<Self> {
        if parts.is_empty() {
            return Some(Self::empty());
        }
        // 入口先按（有效）原始块数早退：`normalize` 是两两比较，碎片一多就是
        // O(n²)；超过上限的输入最终一定会被拒绝，没必要先花时间归一化。
        // 用「有效块」计数而不是 `parts.len()`，保持「无效矩形被忽略」的语义。
        if parts.iter().filter(|part| part.is_valid()).count() > MAX_PARTS {
            return None;
        }
        // 归一化只会合并/丢弃，不会新增块，因此这里之后不可能再超上限。
        let parts = normalize(parts);
        // `normalize` 会过滤掉无效矩形（宽或高 ≤ 0）：全部无效时得到空形状，
        // 不能再去索引 `parts[0]`。
        let Some(first) = parts.first().copied() else {
            return Some(Self::empty());
        };
        let mut bounds = first;
        let mut area = 0u64;
        for part in &parts {
            bounds = bounds.union_bounds(*part);
            area += part.area() as u64;
        }
        let holes = complement(&parts, bounds);
        let loops = trace_loops(&parts);
        Some(Self {
            parts,
            bounds,
            area,
            holes,
            loops,
        })
    }

    /// 由矩形选区构造（`Selection` 的浮点边界按 `pixel_rect` 取整）。
    pub(crate) fn from_selection(sel: Selection, iw: i32, ih: i32) -> Option<Self> {
        let (x, y, w, h) = sel.pixel_rect(iw as f32, ih as f32)?;
        Self::build(vec![RectI::new(x as i32, y as i32, w as i32, h as i32)])
    }

    /// 由历史记录里的 `[x, y, w, h]` 列表恢复。
    ///
    /// 越界或负宽高视为损坏记录：返回 `None`，调用方退回纯矩形选区，
    /// 而不是把形状悄悄夹成一个和 bbox 不一致的怪形状。
    pub(crate) fn decode(rects: &[[i32; 4]], iw: i32, ih: i32) -> Option<Self> {
        if rects.is_empty() {
            return None;
        }
        let mut shape: Option<Self> = None;
        for [x, y, w, h] in rects {
            let rect = RectI::new(*x, *y, *w, *h);
            if !rect.is_valid()
                || rect.x < 0
                || rect.y < 0
                || rect.right() > iw
                || rect.bottom() > ih
            {
                return None;
            }
            // 逐块 union 而不是直接 build：历史里如果混进重叠块，
            // 这里负责把它们拆成互斥集合，形状语义才不会翻倍。
            shape = Some(match shape {
                None => Self::build(vec![rect])?,
                Some(current) => current.union_rect(rect)?,
            });
        }
        shape.filter(|shape| !shape.is_empty())
    }

    pub(crate) fn encode(&self) -> Vec<[i32; 4]> {
        self.parts.iter().map(|p| [p.x, p.y, p.w, p.h]).collect()
    }

    pub(crate) fn bounds(&self) -> RectI {
        self.bounds
    }

    /// 形状在屏幕坐标下的 bbox（`sel` 必须与它一致）。
    pub(crate) fn to_selection(&self) -> Selection {
        Selection {
            x0: self.bounds.x as f32,
            y0: self.bounds.y as f32,
            x1: self.bounds.right() as f32,
            y1: self.bounds.bottom() as f32,
        }
    }

    pub(crate) fn contains(&self, x: i32, y: i32) -> bool {
        self.parts.iter().any(|part| part.contains_point(x, y))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    pub(crate) fn is_single_rect(&self) -> bool {
        self.parts.len() == 1
    }

    /// 形状的矩形块。只在测试/调试里用于观察切分结果。
    #[cfg(test)]
    pub(crate) fn parts(&self) -> &[RectI] {
        &self.parts
    }

    /// 包围盒内、形状外的矩形（带洞时非空）。
    pub(crate) fn holes(&self) -> &[RectI] {
        &self.holes
    }

    /// 外轮廓与洞轮廓；每条形如 `[(x, y); n]`，按顺序连接后**回到起点闭合**。
    pub(crate) fn boundary_loops(&self) -> &[Vec<(i32, i32)>] {
        &self.loops
    }

    /// 某一行的覆盖区间（绝对 x，按升序返回）。
    ///
    /// 块之间互不重叠，因此区间天然互斥，不需要再做合并；调用方按顺序清零间隙即可。
    /// 把第 `y` 行的覆盖区间写入 `out`（先清空），供逐行遍历复用缓冲。
    pub(crate) fn row_spans_into(&self, y: i32, out: &mut Vec<(i32, i32)>) {
        out.clear();
        out.extend(
            self.parts
                .iter()
                .filter(|part| y >= part.y && y < part.bottom())
                .map(|part| (part.x, part.right())),
        );
        out.sort_unstable();
    }

    /// 第 `y` 行的覆盖区间（测试用；热路径走 `row_spans_into` 复用缓冲）。
    #[cfg(test)]
    pub(crate) fn row_spans(&self, y: i32) -> Vec<(i32, i32)> {
        let mut spans = Vec::new();
        self.row_spans_into(y, &mut spans);
        spans
    }

    /// 并入一个矩形；超过块数上限时返回 `None`。
    ///
    /// 无效矩形（w/h ≤ 0）是 no-op，与 `subtract_rect` 对称：当前调用链都
    /// 经过 `pixel_rect` 过滤，传不进无效矩形，但一旦未来有新调用方漏掉校验，
    /// 「并入空矩形把选区变没了」比「什么都不发生」难排查得多。
    pub(crate) fn union_rect(self, rect: RectI) -> Option<Self> {
        if !rect.is_valid() {
            return Some(self);
        }
        if self.parts.is_empty() {
            return Self::build(vec![rect]);
        }
        // 已完全覆盖：no-op（也要避免把被包含的矩形又切成碎片）。
        let covered: i64 = self
            .parts
            .iter()
            .map(|part| part.intersect(rect).map(RectI::area).unwrap_or(0))
            .sum();
        if covered == rect.area() {
            // 新矩形已被形状完全覆盖：no-op。
            return Some(self);
        }
        if covered == self.area as i64 {
            // 形状被新矩形完全包住：结果就是这一块。
            return Self::build(vec![rect]);
        }
        // 先把 rect 覆盖到的部分挖掉，再把 rect 整块并入：两块集合天然互斥。
        let mut parts: Vec<RectI> = Vec::with_capacity(self.parts.len() + 4);
        for part in self.parts {
            parts.extend(part.split_by(rect));
        }
        parts.push(rect);
        Self::build(parts)
    }

    /// 减去一个矩形；减空时返回 `is_empty()` 的形状，超过块数上限返回 `None`。
    pub(crate) fn subtract_rect(self, rect: RectI) -> Option<Self> {
        if !rect.is_valid() || self.parts.is_empty() {
            return Some(self);
        }
        let mut parts: Vec<RectI> = Vec::with_capacity(self.parts.len() + 4);
        for part in self.parts {
            parts.extend(part.split_by(rect));
        }
        Self::build(parts)
    }
}

/// 合并能合并的块，并保证块互不重叠、顺序稳定（按 y、x 排序）。
///
/// 只做「并后仍是矩形」的合并：碎片式并集无法两两合并，但也不会因此膨胀。
///
/// 复杂度：旧实现每合并一次就 `break` 到最外层、从 0 重扫，碎片多时拖动预览会
/// 退化成 O(n³) 级假死。这里改成「前向单遍 + 有界回看」：
/// - 前向：合并后块变大，游标停在原处继续与后面的块比（不回到 0）；
/// - 回看：前向合并可能让这一块与**更早**的块并成矩形（典型场景是「把洞填回去」，
///   中间的洞被补上后，上下两条边会连成整条），这时才回到那个更早的索引重扫。
///
/// 回看仍保证最终没有可并块（否则「单块结果不保留形状」之类的语义会漂移），
/// 但每次回看都必然让块数减一，重启次数以合并次数为上界；碎片极多且几乎无法
/// 合并的输入只走前向扫描，约为 O(n²)。
fn normalize(parts: Vec<RectI>) -> Vec<RectI> {
    let mut parts: Vec<RectI> = parts.into_iter().filter(|part| part.is_valid()).collect();
    let mut i = 0;
    'outer: while i < parts.len() {
        let mut j = i + 1;
        while j < parts.len() {
            if let Some(union) = parts[i].merge_if_rectangle(parts[j]) {
                parts[i] = union;
                parts.remove(j);
                // 合并后的块可能还能与后面的块继续合并：停在原地继续扫。
                j = i + 1;
            } else {
                j += 1;
            }
        }
        // 回看更早的块：命中就回到它的索引重扫（前向 + 回看），否则才前进。
        let mut back = None;
        for k in 0..i {
            if let Some(union) = parts[k].merge_if_rectangle(parts[i]) {
                parts[k] = union;
                parts.remove(i);
                back = Some(k);
                break;
            }
        }
        if let Some(k) = back {
            i = k;
            continue 'outer;
        }
        i += 1;
    }
    parts.sort_by_key(|part| (part.y, part.x));
    parts
}

/// 包围盒内、矩形集合外的补集，按横向切片生成矩形。
///
/// 只在形状变化时调用；结果直接用于压暗绘制，块数远小于包围盒像素数。
fn complement(parts: &[RectI], bounds: RectI) -> Vec<RectI> {
    if parts.is_empty() {
        return Vec::new();
    }
    let mut ys: Vec<i32> = vec![bounds.y, bounds.bottom()];
    for part in parts {
        ys.push(part.y);
        ys.push(part.bottom());
    }
    ys.sort_unstable();
    ys.dedup();

    let mut out: Vec<RectI> = Vec::new();
    for pair in ys.windows(2) {
        let (y0, y1) = (pair[0], pair[1]);
        if y1 <= y0 {
            continue;
        }
        // 该横向切片内被形状覆盖的 x 区间（形状互不重叠，区间天然互斥）。
        let mut spans: Vec<(i32, i32)> = parts
            .iter()
            .filter(|part| part.y <= y0 && part.bottom() >= y1)
            .map(|part| (part.x.max(bounds.x), part.right().min(bounds.right())))
            .filter(|(x0, x1)| x1 > x0)
            .collect();
        spans.sort_unstable();
        let mut cursor = bounds.x;
        let push = |x0: i32, x1: i32, out: &mut Vec<RectI>| {
            if x1 <= x0 {
                return;
            }
            // 与上一个切片同 x 区间时向下延伸，避免一条竖边被切成十几个矩形。
            if let Some(last) = out.last_mut() {
                if last.y + last.h == y0 && last.x == x0 && last.w == x1 - x0 {
                    last.h += y1 - y0;
                    return;
                }
            }
            out.push(RectI::new(x0, y0, x1 - x0, y1 - y0));
        };
        for (x0, x1) in spans {
            if x0 > cursor {
                push(cursor, x0, &mut out);
            }
            cursor = cursor.max(x1);
        }
        if cursor < bounds.right() {
            push(cursor, bounds.right(), &mut out);
        }
    }
    out
}

/// 把轮廓提取成闭合折线：先按网格切段，抵消共享边，再追环。
///
/// 必须先把每条边切到「所有块的 x/y 边界」组成的网格上：否则洞的拐角会落在
/// 另一条边的中部（T 型接点），追环时会走进与起点无关的环里绕不出来。
/// 切段后每个顶点的入度等于出度，沿边消耗式遍历一定能回到起点。
///
/// 方向约定：屏幕坐标（y 向下）下每条边按顺时针绕行，外轮廓与洞轮廓因此
/// 能用同一套 `closed_line` 描边，不需要区分正负方向。
fn trace_loops(parts: &[RectI]) -> Vec<Vec<(i32, i32)>> {
    type Edge = ((i32, i32), (i32, i32));
    let mut xs: Vec<i32> = Vec::with_capacity(parts.len() * 2);
    let mut ys: Vec<i32> = Vec::with_capacity(parts.len() * 2);
    for part in parts {
        xs.push(part.x);
        xs.push(part.right());
        ys.push(part.y);
        ys.push(part.bottom());
    }
    xs.sort_unstable();
    xs.dedup();
    ys.sort_unstable();
    ys.dedup();

    let mut counts: std::collections::HashMap<Edge, i32> = std::collections::HashMap::new();
    let add =
        |from: (i32, i32), to: (i32, i32), counts: &mut std::collections::HashMap<Edge, i32>| {
            *counts.entry((from, to)).or_insert(0) += 1;
        };
    for part in parts {
        for pair in xs.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if a >= part.x && b <= part.right() {
                add((a, part.y), (b, part.y), &mut counts);
                add((b, part.bottom()), (a, part.bottom()), &mut counts);
            }
        }
        for pair in ys.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if a >= part.y && b <= part.bottom() {
                add((part.right(), a), (part.right(), b), &mut counts);
                add((part.x, b), (part.x, a), &mut counts);
            }
        }
    }
    // 相邻两块共享的边方向相反，抵消后就只剩真正的轮廓。
    let keys: Vec<Edge> = counts.keys().copied().collect();
    for edge in keys {
        let reverse = (edge.1, edge.0);
        let forward_count = counts.get(&edge).copied().unwrap_or(0);
        let reverse_count = counts.get(&reverse).copied().unwrap_or(0);
        let cancel = forward_count.min(reverse_count);
        if cancel > 0 {
            counts.insert(edge, forward_count - cancel);
            if edge != reverse {
                counts.insert(reverse, reverse_count - cancel);
            }
        }
    }

    let mut outgoing: std::collections::HashMap<
        (i32, i32),
        std::collections::VecDeque<(i32, i32)>,
    > = std::collections::HashMap::new();
    for (edge, count) in counts {
        for _ in 0..count.max(0) {
            outgoing.entry(edge.0).or_default().push_back(edge.1);
        }
    }
    // 固定顺序，保证同一形状每次 trace 出同样的环（单测与日志可比对）。
    for targets in outgoing.values_mut() {
        targets.make_contiguous().sort_unstable();
    }

    let mut starts: Vec<(i32, i32)> = outgoing.keys().copied().collect();
    starts.sort_unstable();
    let mut loops = Vec::new();
    for start in starts {
        // 一个顶点可能同时属于外轮廓与洞轮廓（斜角相接），逐个消耗它的出边。
        while outgoing
            .get(&start)
            .map(|list| !list.is_empty())
            .unwrap_or(false)
        {
            let mut path = vec![start];
            let mut current = start;
            // 边走边消耗：`pop_front` 是 O(1)，病态接点上的大量出边也不会
            // 退化成 O(E²)（L17）。
            loop {
                let next = outgoing.get_mut(&current).and_then(|list| list.pop_front());
                let Some(next) = next else { break };
                current = next;
                if current == start {
                    break;
                }
                path.push(current);
            }
            if path.len() >= 2 {
                loops.push(simplify_loop(path));
            }
        }
    }
    loops
}

/// 去掉闭合折线上共线的中间点（网格切段会引入 (10,0) 这类冗余拐点）。
fn simplify_loop(path: Vec<(i32, i32)>) -> Vec<(i32, i32)> {
    let n = path.len();
    if n < 3 {
        return path;
    }
    let mut out = Vec::with_capacity(n);
    for index in 0..n {
        let prev = path[(index + n - 1) % n];
        let current = path[index];
        let next = path[(index + 1) % n];
        let collinear = (prev.0 == current.0 && current.0 == next.0)
            || (prev.1 == current.1 && current.1 == next.1);
        if !collinear {
            out.push(current);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(rects: &[(i32, i32, i32, i32)]) -> RegionShape {
        let parts = rects
            .iter()
            .map(|r| RectI::new(r.0, r.1, r.2, r.3))
            .collect();
        RegionShape::build(parts).expect("形状不应超过块数上限")
    }

    fn loop_is_closed(loop_points: &[(i32, i32)]) -> bool {
        loop_points.len() >= 4
            && loop_points
                .iter()
                .zip(loop_points.iter().cycle().skip(1))
                .all(|(a, b)| a.0 == b.0 || a.1 == b.1)
    }

    #[test]
    fn all_invalid_rects_build_an_empty_shape_instead_of_panicking() {
        // 入口承诺「无效矩形被忽略」；全部无效时必须得到空形状，不能索引 parts[0]。
        let built = RegionShape::build(vec![
            RectI::new(0, 0, 0, 10),
            RectI::new(5, 5, 10, 0),
            RectI::new(1, 1, -4, -4),
        ])
        .expect("无效矩形不计入块数上限");
        assert!(built.is_empty());
        assert_eq!(built.encode(), Vec::<[i32; 4]>::new());
    }

    #[test]
    fn overlapping_add_merges_into_one_rect() {
        let base = shape(&[(0, 0, 10, 10)]);
        let merged = base.union_rect(RectI::new(5, 5, 10, 10)).unwrap();
        assert_eq!(merged.bounds(), RectI::new(0, 0, 15, 15));
        assert_eq!(merged.encode().len(), 3, "重叠部分不能重复计数");
        assert_eq!(merged.parts().iter().map(|p| p.area()).sum::<i64>(), 175);
    }

    #[test]
    fn adjacent_add_merges_without_a_seam() {
        let base = shape(&[(0, 0, 10, 10)]);
        let merged = base.union_rect(RectI::new(10, 0, 10, 10)).unwrap();
        assert!(merged.is_single_rect(), "同高左右相接必须合成一块");
        assert_eq!(merged.bounds(), RectI::new(0, 0, 20, 10));
        assert_eq!(merged.area, 200);
    }

    #[test]
    fn contained_add_is_a_no_op() {
        let base = shape(&[(0, 0, 20, 20)]);
        let same = base.clone().union_rect(RectI::new(5, 5, 5, 5)).unwrap();
        assert_eq!(same, base);
    }

    #[test]
    fn invalid_rects_are_no_ops_for_both_operations() {
        let base = shape(&[(0, 0, 10, 10)]);
        // w/h ≤ 0 的矩形在并/差里都必须是 no-op：语义对称，且不能把选区悄悄变空。
        let added = base.clone().union_rect(RectI::new(5, 5, 0, 5)).unwrap();
        assert_eq!(added, base, "并入无效矩形不能改变形状");
        let cut = base.clone().subtract_rect(RectI::new(5, 5, 5, 0)).unwrap();
        assert_eq!(cut, base, "减去无效矩形不能改变形状");

        // 空形状 + 无效矩形：仍然保持为空，而不是凭空造出一块。
        assert!(RegionShape::empty()
            .union_rect(RectI::new(0, 0, 0, 0))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn subtract_inside_creates_a_hole() {
        let base = shape(&[(0, 0, 20, 20)]);
        let with_hole = base.subtract_rect(RectI::new(5, 5, 10, 10)).unwrap();
        assert!(!with_hole.contains(10, 10), "洞里的点不属于形状");
        assert!(with_hole.contains(1, 1));
        assert_eq!(with_hole.area, 300);
        assert_eq!(with_hole.holes(), [RectI::new(5, 5, 10, 10)]);
        assert_eq!(with_hole.boundary_loops().len(), 2, "外轮廓 + 洞轮廓");
    }

    #[test]
    fn subtracting_everything_leaves_an_empty_shape() {
        let base = shape(&[(0, 0, 20, 20)]);
        let empty = base.subtract_rect(RectI::new(0, 0, 20, 20)).unwrap();
        assert!(empty.is_empty());
        assert!(!empty.is_single_rect());
        assert_eq!(empty.bounds(), RectI::new(0, 0, 0, 0));
    }

    #[test]
    fn disjoint_subtract_is_a_no_op() {
        let base = shape(&[(0, 0, 10, 10)]);
        let same = base
            .clone()
            .subtract_rect(RectI::new(50, 50, 5, 5))
            .unwrap();
        assert_eq!(same, base);
    }

    #[test]
    fn subtract_splits_one_rect_into_two() {
        let base = shape(&[(0, 0, 10, 10)]);
        let split = base.subtract_rect(RectI::new(4, 0, 2, 10)).unwrap();
        assert_eq!(split.encode(), vec![[0, 0, 4, 10], [6, 0, 4, 10]]);
        assert_eq!(split.bounds(), RectI::new(0, 0, 10, 10));
    }

    #[test]
    fn bounds_area_and_contains_use_half_open_ranges() {
        let shape = shape(&[(10, 20, 5, 5)]);
        assert_eq!(shape.bounds(), RectI::new(10, 20, 5, 5));
        assert_eq!(shape.area, 25);
        assert!(shape.contains(10, 20));
        assert!(shape.contains(14, 24));
        assert!(!shape.contains(15, 24), "右边界是开区间");
        assert!(!shape.contains(14, 25), "下边界是开区间");
    }

    #[test]
    fn part_limit_rejects_runaway_shapes() {
        // 直接构造 1025 个互不相接的 1×2 块：build 必须拒绝，而不是把碎片无限算下去。
        let over: Vec<RectI> = (0..MAX_PARTS as i32 + 1)
            .map(|i| RectI::new(i * 2, 0, 1, 2))
            .collect();
        assert!(RegionShape::build(over).is_none(), "超过块数上限必须被拒绝");

        // 恰好等于上限时可以构造（上限本身不是错误）。
        let at_limit: Vec<RectI> = (0..MAX_PARTS as i32)
            .map(|i| RectI::new(i * 2, 0, 1, 2))
            .collect();
        let shape = RegionShape::build(at_limit).expect("上限内应可构造");
        assert_eq!(shape.parts().len(), MAX_PARTS);
    }

    #[test]
    fn encode_decode_round_trip() {
        let base = shape(&[(0, 0, 20, 20)])
            .subtract_rect(RectI::new(5, 5, 10, 10))
            .unwrap();
        let decoded = RegionShape::decode(&base.encode(), 40, 40).unwrap();
        assert_eq!(decoded, base);
    }

    #[test]
    fn decode_rejects_bad_rects() {
        assert!(
            RegionShape::decode(&[], 100, 100).is_none(),
            "空列表不是形状"
        );
        assert!(RegionShape::decode(&[[0, 0, 0, 10]], 100, 100).is_none());
        assert!(RegionShape::decode(&[[0, 0, 10, -1]], 100, 100).is_none());
        assert!(RegionShape::decode(&[[90, 0, 20, 10]], 100, 100).is_none());
        assert!(RegionShape::decode(&[[i32::MAX, 0, 1, 1]], 100, 100).is_none());
        assert!(RegionShape::decode(&[[0, i32::MAX, 1, 1]], 100, 100).is_none());
        assert!(RegionShape::decode(&[[0, 0, 10, 10]], 100, 100).is_some());
    }

    #[test]
    fn boundary_loops_of_an_l_shape_are_one_closed_loop() {
        let l = shape(&[(0, 0, 20, 10), (0, 10, 10, 10)]);
        let loops = l.boundary_loops();
        assert_eq!(loops.len(), 1, "L 形只有一条外轮廓");
        assert_eq!(loops[0].len(), 6, "L 形外轮廓有 6 个拐点");
        assert!(loop_is_closed(&loops[0]));
    }

    #[test]
    fn boundary_loops_of_a_rect_are_one_closed_loop() {
        let loops = shape(&[(2, 3, 4, 5)]).boundary_loops().to_vec();
        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0], vec![(2, 3), (6, 3), (6, 8), (2, 8)]);
        assert!(loop_is_closed(&loops[0]));
    }

    #[test]
    fn complement_is_exactly_the_hole() {
        let with_hole = shape(&[(0, 0, 20, 20)])
            .subtract_rect(RectI::new(5, 5, 10, 10))
            .unwrap();
        // 洞 = 包围盒内、形状外的全部像素；环形的补集就是那一块洞。
        assert_eq!(with_hole.holes(), [RectI::new(5, 5, 10, 10)]);
        let total: i64 = with_hole.holes().iter().map(|hole| hole.area()).sum();
        assert_eq!(total, 20 * 20 - 300);
    }

    #[test]
    fn row_spans_follow_the_parts_in_that_row() {
        let with_hole = shape(&[(0, 0, 20, 20)])
            .subtract_rect(RectI::new(5, 5, 10, 10))
            .unwrap();
        assert_eq!(with_hole.row_spans(0), [(0, 20)]);
        assert_eq!(with_hole.row_spans(5), [(0, 5), (15, 20)]);
        assert_eq!(with_hole.row_spans(19), [(0, 20)]);
        assert_eq!(with_hole.row_spans(20), []);
    }

    #[test]
    fn from_selection_rounds_outward_and_rejects_empty() {
        let sel = Selection::from_drag((10.2, 10.2), (20.8, 20.8));
        let shape = RegionShape::from_selection(sel, 100, 100).unwrap();
        assert_eq!(shape.bounds(), RectI::new(10, 10, 11, 11));
        assert_eq!(
            shape.to_selection(),
            Selection::from_drag((10.0, 10.0), (21.0, 21.0))
        );
        assert!(
            RegionShape::from_selection(Selection::from_drag((0.0, 0.0), (0.0, 0.0)), 10, 10)
                .is_none()
        );
    }

    #[test]
    fn many_disjoint_fragments_keep_exact_pixels() {
        // 上限数量的碎片：`normalize` 不应合并它们，也不应重复/丢失像素。
        // 用块数、面积与抽样命中判定结果，不依赖绝对耗时。
        let parts: Vec<RectI> = (0..MAX_PARTS as i32)
            .map(|i| RectI::new(i * 2, 0, 1, 2))
            .collect();
        let shape = RegionShape::build(parts).expect("上限内应可构造");
        assert_eq!(shape.parts().len(), MAX_PARTS);
        assert_eq!(
            shape.bounds(),
            RectI::new(0, 0, MAX_PARTS as i32 * 2 - 1, 2)
        );

        let area: i64 = shape.parts().iter().map(|part| part.area()).sum();
        assert_eq!(area as u64, shape.area, "碎片面积不能被重复计数");
        let holes: i64 = shape.holes().iter().map(|hole| hole.area()).sum();
        assert_eq!(
            holes + area,
            shape.bounds().area(),
            "洞 + 形状必须恰好铺满包围盒"
        );

        // 每块之间留 1px 空隙：抽样确认碎片内的点在、间隙的点不在。
        for i in [0, MAX_PARTS as i32 / 2, MAX_PARTS as i32 - 1] {
            assert!(shape.contains(i * 2, 0), "碎片 {i} 必须被包含");
            assert!(!shape.contains(i * 2 + 1, 0), "碎片之间必须是空的");
        }
    }

    #[test]
    fn oversized_fragment_lists_are_rejected_before_normalizing() {
        // 远超上限：必须在 `normalize` 之前早退（否则两两比较会让拖动预览假死）。
        let over: Vec<RectI> = (0..MAX_PARTS as i32 * 8)
            .map(|i| RectI::new(i * 2, 0, 1, 2))
            .collect();
        assert!(RegionShape::build(over).is_none(), "超上限必须直接拒绝");
    }

    #[test]
    fn invalid_rects_do_not_count_toward_the_part_limit() {
        // 无效矩形保持被忽略的语义，不能让有效块因为数量统计被误拒。
        let mut parts: Vec<RectI> = (0..MAX_PARTS as i32)
            .map(|_| RectI::new(0, 0, 0, 5))
            .collect();
        parts.push(RectI::new(1, 1, 2, 2));
        let shape = RegionShape::build(parts).expect("只有一块有效矩形");
        assert!(shape.is_single_rect());
        assert_eq!(shape.bounds(), RectI::new(1, 1, 2, 2));
    }

    #[test]
    fn long_runs_of_adjacent_strips_still_coalesce() {
        // 单遍扫描也必须能把连续相接的条带合并成一块，避免留下上千个可并块。
        let strips: Vec<RectI> = (0..300).map(|i| RectI::new(0, i * 2, 10, 2)).collect();
        let shape = RegionShape::build(strips).expect("块数在上限内");
        assert!(shape.is_single_rect(), "连续条带必须合并为一块");
        assert_eq!(shape.bounds(), RectI::new(0, 0, 10, 600));
        assert_eq!(shape.area, 6000);
        assert!(shape.holes().is_empty());
        assert_eq!(shape.boundary_loops().len(), 1);
    }
}
