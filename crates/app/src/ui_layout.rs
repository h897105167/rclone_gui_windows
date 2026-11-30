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

use i_slint_backend_testing::{ElementHandle, ElementQuery};
use slint::ComponentHandle;

use crate::{MainWindow, NavG};

/// 浮点比较的容差（逻辑像素）。布局求解会留下亚像素误差。
const EPS: f32 = 0.5;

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

/// 按局部 id 找元素。
///
/// 不用 `find_by_element_id` 是因为它要求写全 `组件名::局部id`，而组件名属于
/// 编译期细节；这里只匹配 `::局部id` 后缀，并断言唯一命中，撞名会立刻失败。
fn by_id(ui: &MainWindow, local_id: &str) -> ElementHandle {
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
    assert_eq!(
        hits.len(),
        1,
        "id 以 {suffix} 结尾的元素应当唯一，实际 {} 个（debug info 没开时这里是 0）",
        hits.len()
    );
    hits.into_iter().next().expect("刚断言过长度为一")
}

fn name_of(element: &ElementHandle) -> String {
    element
        .id()
        .map(|id| id.to_string())
        .unwrap_or_else(|| "<无 id>".to_string())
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
        // 1380 宽才够 1180px 的页内宽，三列卡片只在这里出现。
        Case {
            name: "三列/中文",
            width: 1380,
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

    let page = Rect::of(&by_id(&ui, "settings-body"));
    let viewport = Rect::of(&by_id(&ui, "settings-scroll"));
    assert!(
        !viewport.is_empty(),
        "{tag}: 设置页滚动区没有尺寸，布局根本没算（检查 build.rs 是否开了 debug info）"
    );
    assert!(
        !page.is_empty(),
        "{tag}: 设置页内容区没有尺寸，常规页可能没挂上"
    );
    assert!(
        page.w <= viewport.w + EPS,
        "{tag}: 内容宽 {:.1} 超过视口宽 {:.1}，整页只能往右滚、右侧控件被切",
        page.w,
        viewport.w
    );

    let mut cards: Vec<(&str, Rect)> = Vec::new();
    for local_id in ["appearance-body", "light-body", "shell-body"] {
        let card = by_id(&ui, local_id);
        let card_rect = Rect::of(&card);
        assert!(
            !card_rect.is_empty(),
            "{tag}: {local_id} 没有尺寸，卡片没排上"
        );
        assert!(
            page.contains(&card_rect),
            "{tag}: {local_id} 落在页面内容区之外：{card_rect:?} 不在 {page:?} 内"
        );

        for child in card.query_descendants().find_all() {
            let child_rect = Rect::of(&child);
            if child_rect.is_empty() {
                continue;
            }
            assert!(
                card_rect.contains(&child_rect),
                "{tag}: {local_id} 里的 {} 被挤出卡片：{child_rect:?} 超出 {card_rect:?}",
                name_of(&child)
            );
        }
        cards.push((local_id, card_rect));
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
    let row = Rect::of(&by_id(&ui, "startup-row"));
    let mut boxes: Vec<(&str, Rect)> = Vec::new();
    for local_id in ["check-autostart", "check-silent", "check-close-tray"] {
        let item = Rect::of(&by_id(&ui, local_id));
        assert!(!item.is_empty(), "{tag}: {local_id} 没有尺寸，复选框没排上");
        assert!(
            row.contains(&item),
            "{tag}: {local_id} 超出所在行：{item:?} 不在 {row:?} 内"
        );
        boxes.push((local_id, item));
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

    // 内容比视口高时必须真的能滚到最后一屏，否则底部控件永远看不见。
    let content_bottom = cards.iter().map(|(_, r)| r.bottom()).fold(0.0, f32::max);
    if content_bottom > viewport.bottom() + EPS {
        let scroll = by_id(&ui, "settings-scroll");
        let before = Rect::of(&by_id(&ui, "settings-body")).y;
        scroll.scroll(0.0, 400.0);
        let after = Rect::of(&by_id(&ui, "settings-body")).y;
        assert!(
            after < before - EPS,
            "{tag}: 内容底边 {content_bottom:.1} 超出视口底边 {:.1}，但滚动没有生效\
             （内容顶边 {before:.1} → {after:.1}），底部卡片无法到达",
            viewport.bottom()
        );
    }
}
