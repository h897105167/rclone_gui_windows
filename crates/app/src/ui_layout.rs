//! 设置页在真实布局下会不会把控件挤出卡片。
//!
//! 这里跑的是 Slint 自带的测试后端：它真的做一遍布局求解，所以能读出每个
//! 元素的绝对矩形。源码字符串测试只能证明「写下了哪些断点」，证明不了
//! 「窗口真的变窄时控件还在卡片里」—— 后者才是用户看到的故障。
//!
//! 判据是几何，不是像素：`Card` 没有 `clip: true`，超宽的子项不会被裁掉，
//! 而是画到卡片外面、压到邻卡上。所以要求「子项矩形落在卡片内容区矩形内」。
//!
//! 已知覆盖不到的部分，写在这里以免被误当成已验证：
//! - 文字超出自身单元格时（`Text` 的矩形仍等于单元格）看不出来。
//! - 没有截图比对，配色、描边、抗锯齿一律未验。
//! - DPI 只切换缩放因子；逻辑尺寸不变时几何也不会变，这里主要证明高分屏下不炸。
//!
//! 取样要跟着视口走：`find_all()` 不返回滚出视口的元素（那里的可见性判断是
//! 裁剪矩形相交，不是控件的 `visible` 属性），所以矮窗口下第三张卡一开始
//! 根本不在结果里。测试因此逐屏滚动取样，把每屏的矩形都换算成相对内容区
//! 左上角的坐标再比较；第三张卡「滚下去才出现」本身就是矮窗口仍能滚到它的证据。

use std::collections::BTreeMap;

use i_slint_backend_testing::{ElementHandle, ElementQuery};
use slint::ComponentHandle;

use crate::{MainWindow, NavG};

/// 浮点比较的容差（逻辑像素）。布局求解会留下亚像素误差。
const EPS: f32 = 0.5;

/// 常规页三张卡的内容区 id，按界面上从左到右的顺序。
const CARD_IDS: [&str; 3] = ["appearance-body", "light-body", "shell-body"];

/// 滚动取样最多走这么多屏。正常内容两三屏就到底，超出说明视口没跟着动。
const MAX_PASSES: usize = 64;

#[derive(Clone, Copy, Debug)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Rect {
    fn of(element: &ElementHandle) -> Self {
        let position = element.absolute_position();
        let size = element.size();
        Self {
            x: position.x,
            y: position.y,
            w: size.width,
            h: size.height,
        }
    }

    /// 平移到以 `(dx, dy)` 为原点，用来把绝对坐标换成相对内容区的坐标。
    fn shifted(&self, dx: f32, dy: f32) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            w: self.w,
            h: self.h,
        }
    }

    fn right(&self) -> f32 {
        self.x + self.w
    }

    fn bottom(&self) -> f32 {
        self.y + self.h
    }

    /// 没被选中的条件元素、被隐藏的项会留在树里但尺寸为 0，不参与判定。
    fn is_empty(&self) -> bool {
        self.w <= EPS || self.h <= EPS
    }

    fn contains(&self, other: &Rect) -> bool {
        other.x >= self.x - EPS
            && other.y >= self.y - EPS
            && other.right() <= self.right() + EPS
            && other.bottom() <= self.bottom() + EPS
    }

    fn intersects(&self, other: &Rect) -> bool {
        self.x < other.right() - EPS
            && other.x < self.right() - EPS
            && self.y < other.bottom() - EPS
            && other.y < self.bottom() - EPS
    }
}

/// 按局部 id 找元素；看不见（滚出视口）或没有就返回 `None`。
///
/// 不用 `find_by_element_id` 是因为它要求写全 `组件名::局部id`，而组件名属于
/// 编译期细节；这里只匹配 `::局部id` 后缀，撞名（大于一个命中）照样立刻失败。
fn find_one(ui: &MainWindow, local_id: &str) -> Option<ElementHandle> {
    let suffix = format!("::{local_id}");
    let hits: Vec<ElementHandle> = ElementQuery::from_root(ui)
        .find_all()
        .into_iter()
        .filter(|element| {
            element
                .id()
                .is_some_and(|id| id.as_str().ends_with(suffix.as_str()))
        })
        .collect();
    assert!(
        hits.len() <= 1,
        "id 以 {suffix} 结尾的元素不该重复，实际 {} 个。{}",
        hits.len(),
        describe_tree(ui)
    );
    hits.into_iter().next()
}

/// 找那些不论滚到哪都该出现的元素（视口本身、内容区）。
fn by_id(ui: &MainWindow, local_id: &str) -> ElementHandle {
    find_one(ui, local_id).unwrap_or_else(|| {
        panic!(
            "找不到 id 以 ::{local_id} 结尾的元素：既没进树，也可能滚出了视口。{}",
            describe_tree(ui)
        )
    })
}

/// 查找失败时要的现场：树里到底有哪些元素、各自带的第一个 id 是什么。
///
/// 每个元素可以带多个 id，而 `ElementHandle::id()` 只返回第一个，所以这里
/// 打印的是「第一个 id」——若某个 id 明明写了却没被找到，看这份清单就知道
/// 它是被别的 id 顶掉了，还是根本没进树。
fn describe_tree(ui: &MainWindow) -> String {
    const SHOWN: usize = 160;
    let mut names: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut anonymous = 0usize;
    for element in ElementQuery::from_root(ui).find_all() {
        total += 1;
        let Some(id) = element.id().filter(|id| !id.as_str().is_empty()) else {
            anonymous += 1;
            continue;
        };
        let entry = match element.type_name() {
            Some(type_name) => format!("{type_name}[{id}]"),
            None => id.to_string(),
        };
        if !names.contains(&entry) {
            names.push(entry);
        }
    }
    if total == 0 {
        return "树里一个元素都没有：测试后端没装上，或构建没开 debug info".to_string();
    }
    let listed = names.len().min(SHOWN);
    format!(
        "树里共 {total} 个元素，其中 {anonymous} 个没有 id，另有 {} 个不同 id（列前 {listed} 个）：{}",
        names.len(),
        names.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ")
    )
}

fn name_of(element: &ElementHandle) -> String {
    element
        .id()
        .map(|id| id.to_string())
        .unwrap_or_else(|| "<无 id>".to_string())
}

/// 把测试时钟往前推，让缓动走完，并把新出现的条件元素实例化。
///
/// 设置页得滚到第二屏才看得见下面的卡片，而滚轮滚动是 180ms 的缓动
/// （i-slint-core 的 `WHEEL_SCROLL_DURATION`），不推进时钟就取样，读到的是
/// 滚动前的坐标。后端自带的 `mock_elapsed_time` 只在对包外的 `internal`
/// 特性下导出，那个特性又会把仓库内的测试字体 `include_bytes!` 进编译，
/// 装在发布包上会直接编译失败；所以这里照它的步骤自己推。
///
/// 最后一步不能省：设置页本身挂在 `if NavG.idx == 8` 之下，其中「资源管理器集成」
/// 那张卡又挂在 `if root.tab == 0` 之下。条件元素要跑一次实例化才会进入元素树，
/// 只切属性不跑这一步，`find_all()` 里永远看不到那张卡。
fn advance_test_clock(ui: &MainWindow, ms: u64) {
    let tick = i_slint_core::animations::CURRENT_ANIMATION_DRIVER.with(|driver| {
        let mut tick = driver.current_tick();
        tick += std::time::Duration::from_millis(ms);
        driver.update_animations(tick);
        tick
    });
    i_slint_core::timers::TimerList::maybe_activate_timers(tick);
    i_slint_core::properties::ChangeTracker::run_change_handlers();
    i_slint_core::window::WindowInner::from_pub(ui.window()).ensure_tree_instantiated();
}

/// 一张卡片在某次取样里的样子：内容区矩形，加上当时看得见的后代元素。
struct Card {
    rect: Rect,
    /// 后代元素的 (id 或 `<无 id>`，相对内容区左上角的矩形)。
    parts: Vec<(String, Rect)>,
}

/// 在卡片记到的后代里按局部 id 找矩形。
fn part_rect(card: &Card, local_id: &str) -> Option<Rect> {
    let suffix = format!("::{local_id}");
    let hits: Vec<Rect> = card
        .parts
        .iter()
        .filter(|(name, _)| name.ends_with(suffix.as_str()))
        .map(|(_, rect)| *rect)
        .collect();
    assert!(
        hits.len() <= 1,
        "卡片里 id 以 {suffix} 结尾的元素记到了 {} 份",
        hits.len()
    );
    hits.into_iter().next()
}

/// 逐屏取样攒下来的几何，坐标都相对内容区左上角。
#[derive(Default)]
struct Seen {
    viewport: Option<Rect>,
    page: Option<Rect>,
    cards: BTreeMap<&'static str, Card>,
}

impl Seen {
    /// 记下当前滚动位置上看得见的东西，返回内容区顶边的绝对 y。
    ///
    /// 返回 `None` 表示连内容区都看不见，说明布局没算出来，调用方据此报错。
    fn record(&mut self, ui: &MainWindow) -> Option<f32> {
        let page = Rect::of(&find_one(ui, "settings-body")?);
        if self.page.is_none() && !page.is_empty() {
            self.page = Some(page.shifted(-page.x, -page.y));
        }
        if self.viewport.is_none() {
            if let Some(rect) = find_one(ui, "settings-scroll").map(|element| Rect::of(&element)) {
                if !rect.is_empty() {
                    self.viewport = Some(rect);
                }
            }
        }

        for card_id in CARD_IDS {
            let Some(element) = find_one(ui, card_id) else {
                continue;
            };
            let rect = Rect::of(&element).shifted(-page.x, -page.y);
            if rect.is_empty() {
                continue;
            }
            let card = self.cards.entry(card_id).or_insert_with(|| Card {
                rect,
                parts: Vec::new(),
            });
            for part in element.query_descendants().find_all() {
                let part_rect = Rect::of(&part).shifted(-page.x, -page.y);
                if part_rect.is_empty() {
                    continue;
                }
                let name = name_of(&part);
                let seen_before = card.parts.iter().any(|(seen, rect)| {
                    *seen == name
                        && (rect.x - part_rect.x).abs() <= EPS
                        && (rect.y - part_rect.y).abs() <= EPS
                        && (rect.w - part_rect.w).abs() <= EPS
                        && (rect.h - part_rect.h).abs() <= EPS
                });
                if !seen_before {
                    card.parts.push((name, part_rect));
                }
            }
        }

        Some(page.y)
    }

    fn complete(&self) -> bool {
        self.viewport.is_some()
            && self.page.is_some()
            && CARD_IDS.iter().all(|&id| self.cards.contains_key(id))
    }

    fn missing(&self) -> String {
        let mut missing: Vec<&str> = Vec::new();
        if self.viewport.is_none() {
            missing.push("settings-scroll");
        }
        if self.page.is_none() {
            missing.push("settings-body");
        }
        for id in CARD_IDS {
            if !self.cards.contains_key(id) {
                missing.push(id);
            }
        }
        missing.join("、")
    }
}

struct Case {
    name: &'static str,
    width: i32,
    height: i32,
    scale: f32,
    english: bool,
}

/// 一台机器上 `init_no_event_loop()` 只能成功一次（平台是进程级单例），
/// 所以整个文件只有一个 `#[test]`，各档位在它内部循环。
#[test]
fn the_settings_page_keeps_its_controls_inside_the_cards() {
    i_slint_backend_testing::init_no_event_loop();

    let cases = [
        // 窗口最小尺寸：940 宽时设置页只有一列卡片，是最窄的真实场景。
        Case {
            name: "最小宽度/中文",
            width: 940,
            height: 600,
            scale: 1.0,
            english: false,
        },
        // 默认尺寸：两列卡片，首卡内容区约 438px，三个复选框并排最挤的就在这里。
        Case {
            name: "默认尺寸/中文",
            width: 1200,
            height: 760,
            scale: 1.0,
            english: false,
        },
        // 页内宽要够 1180px 才有三列，而侧栏固定占 220px，所以窗口得 1400 以上。
        Case {
            name: "三列/中文",
            width: 1460,
            height: 900,
            scale: 1.0,
            english: false,
        },
        // 英文文案普遍比中文长，同样的卡片宽度最容易溢出。
        Case {
            name: "默认尺寸/英文",
            width: 1200,
            height: 760,
            scale: 1.0,
            english: true,
        },
        Case {
            name: "最小宽度/英文",
            width: 940,
            height: 600,
            scale: 1.0,
            english: true,
        },
        // 高分屏：证明缩放因子不会让布局失效（逻辑尺寸不变，几何也不该变）。
        Case {
            name: "默认尺寸/1.5x",
            width: 1200,
            height: 760,
            scale: 1.5,
            english: false,
        },
    ];

    for case in &cases {
        check_case(case);
    }
}

fn check_case(case: &Case) {
    let ui = MainWindow::new().expect("MainWindow 构造失败");
    // 8 是设置页在侧栏里的序号；不切过去 SettingsView 根本不会被实例化，
    // 下面按 id 找元素会一个都找不到。
    ui.global::<NavG>().set_idx(8);
    if case.english {
        // 必须在新组件之后切换：语言是线程局部的，构建前调用会拿不到译文。
        crate::apply_slint_language(rcgui_i18n::Lang::En);
    }

    let logical = || {
        slint::WindowSize::Logical(slint::LogicalSize::new(
            case.width as f32,
            case.height as f32,
        ))
    };

    // show() 之前的尺寸决定第一次布局的窗口大小（show() 会读它），
    // 所以先给一次，免得第一次布局按默认的 800×600 算出来再纠正。
    ui.window().set_size(logical());

    // show() 里才把根元素接上窗口，并立刻按当时的缩放因子写一次根元素尺寸。
    ui.show().expect("窗口显示失败");

    let window = ui.window();
    if (case.scale - 1.0).abs() > f32::EPSILON {
        // 缩放事件本身只改缩放因子、不重排根元素，所以改完再显式给一次逻辑尺寸。
        // 走 Logical 而不是 Physical：这样根元素拿到的就是 1200×760 本身，
        // 不会因为缩放因子被再换算一遍。
        window
            .dispatch_event_with_result(slint::platform::WindowEvent::ScaleFactorChanged {
                scale_factor: case.scale,
            })
            .expect("派发缩放因子事件失败：DPI 这档没测到");
        window.set_size(logical());
    }

    let tag = format!(
        "{} {}×{} @{}x",
        case.name, case.width, case.height, case.scale
    );

    // 分屏取样：滚出视口的元素不在 find_all() 的结果里，只有滚到它才看得见。
    // 取样前先跑一次实例化，让刚切过去的设置页和它里面按页签显示的元素都进树。
    advance_test_clock(&ui, 0);
    let scroll = by_id(&ui, "settings-scroll");
    let mut seen = Seen::default();
    let mut previous: Option<f32> = None;
    let mut step = 0.0f32;
    for pass in 1..=MAX_PASSES {
        let y = seen.record(&ui).unwrap_or_else(|| {
            panic!(
                "{tag}: 第 {pass} 屏连内容区都看不见，布局没算出来\
                 （检查 build.rs 是否开了 debug info）。{}",
                describe_tree(&ui)
            )
        });
        // 先判齐没齐：补齐之后位置不动是正常的（已经到底），不算「滚不动」。
        let complete = seen.complete();
        if let Some(previous) = previous {
            // 往下滚，内容区顶边只会变小；没齐又不变就是已经到底、剩下的拿不到。
            if !complete {
                assert!(
                    y < previous - EPS,
                    "{tag}: 滚到底还缺 {}（内容顶边停在 {y:.1}）。{}",
                    seen.missing(),
                    describe_tree(&ui)
                );
            }
        }
        previous = Some(y);
        if complete {
            break;
        }
        assert!(
            pass < MAX_PASSES,
            "{tag}: 取样 {pass} 屏仍缺 {}。{}",
            seen.missing(),
            describe_tree(&ui)
        );
        if step == 0.0 {
            // 屏与屏之间留四成重叠，免得正好卡在接缝里的控件两屏都没记到。
            step = (seen.viewport.map_or(600.0, |viewport| viewport.h) * 0.6).max(48.0);
        }
        scroll.scroll(0.0, step);
        // 滚轮滚动是 180ms 的缓动（i-slint-core items/flickable.rs 的
        // WHEEL_SCROLL_DURATION），不等它走完就读位置会读到滚动前的坐标。
        advance_test_clock(&ui, 220);
    }
    assert!(
        seen.complete(),
        "{tag}: 取样 {MAX_PASSES} 屏仍缺 {}。{}",
        seen.missing(),
        describe_tree(&ui)
    );

    let viewport = seen.viewport.expect("取样成功时视口一定记到了");
    let page = seen.page.expect("取样成功时内容区一定记到了");
    assert!(
        page.w <= viewport.w + EPS,
        "{tag}: 内容宽 {:.1} 超过视口宽 {:.1}，整页只能往右滚、右侧控件被切",
        page.w,
        viewport.w
    );

    let mut cards: Vec<(&str, Rect)> = Vec::new();
    for card_id in CARD_IDS {
        let card = seen
            .cards
            .get(card_id)
            .unwrap_or_else(|| panic!("{tag}: 卡片 {card_id} 滚遍全页也没出现"));
        assert!(
            !card.rect.is_empty(),
            "{tag}: {card_id} 没有尺寸，卡片没排上"
        );
        assert!(
            page.contains(&card.rect),
            "{tag}: {card_id} 落在页面内容区之外：{:?} 不在 {page:?} 内",
            card.rect
        );
        assert!(
            !card.parts.is_empty(),
            "{tag}: {card_id} 里一个可见元素都没记到，这条断言等于没做"
        );
        for (name, part) in &card.parts {
            assert!(
                card.rect.contains(part),
                "{tag}: {card_id} 里的 {name} 被挤出卡片：{part:?} 超出 {:?}",
                card.rect
            );
        }
        cards.push((card_id, card.rect));
    }

    // 卡片之间不许互相压住。body 相对卡片四周各缩进 16px，所以 body 不相交
    // 就意味着卡片本身不相交。
    for i in 0..cards.len() {
        for j in (i + 1)..cards.len() {
            let (left_name, left) = cards[i];
            let (right_name, right) = cards[j];
            assert!(
                !left.intersects(&right),
                "{tag}: {left_name} 与 {right_name} 重叠：{left:?} / {right:?}"
            );
        }
    }

    // 三个复选框并排是首卡里最宽的一行，单独再验一遍行内关系。
    let appearance = seen
        .cards
        .get("appearance-body")
        .expect("三张卡都在才会走到这里");
    let row = part_rect(appearance, "startup-row")
        .unwrap_or_else(|| panic!("{tag}: 首卡里找不到 startup-row 的矩形"));
    let mut boxes: Vec<(&str, Rect)> = Vec::new();
    for local_id in ["check-autostart", "check-silent", "check-close-tray"] {
        let item = part_rect(appearance, local_id)
            .unwrap_or_else(|| panic!("{tag}: 首卡里找不到 {local_id} 的矩形"));
        assert!(!item.is_empty(), "{tag}: {local_id} 没有尺寸，复选框没排上");
        assert!(
            row.contains(&item),
            "{tag}: {local_id} 超出所在行：{item:?} 不在 {row:?} 内"
        );
        boxes.push((local_id, item));
    }
    let top = boxes[0].1.y;
    for (name, rect) in &boxes {
        assert!(
            (rect.y - top).abs() <= EPS,
            "{tag}: {name} 没和另外两个复选框落在同一行（y {:.1}，另两个在 {top:.1}）",
            rect.y
        );
    }
    for i in 0..boxes.len() {
        for j in (i + 1)..boxes.len() {
            let (left_name, left) = boxes[i];
            let (right_name, right) = boxes[j];
            assert!(
                !left.intersects(&right),
                "{tag}: {left_name} 与 {right_name} 在行内压在一起：{left:?} / {right:?}"
            );
        }
    }

    // 内容比视口高时，「第三张卡要滚下去才出现」本身就是滚得到的证据：
    // 取样循环一旦滚不动，会在「滚到底还缺 …」那条断言上直接失败。
}
