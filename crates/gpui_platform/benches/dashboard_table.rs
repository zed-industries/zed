//! A non-virtualized table shaped like zortax/gui-bench's GPUI dashboard.
//! Run with `--features bench-support`.

use std::{borrow::Cow, fmt, time::Duration};

use gpui::{
    App, BenchAppContext, Context, Div, Entity, FontWeight, InteractiveElement as _, IntoElement,
    Modifiers, MouseMoveEvent, ParentElement as _, PlatformInput, Render, ScrollDelta, ScrollEvent,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, point,
    prelude::FluentBuilder as _, px, rgb, size,
};

const WINDOW_WIDTH: f32 = 1280.;
const WINDOW_HEIGHT: f32 = 800.;
const HEADER_HEIGHT: f32 = 40.;
const ROW_HEIGHT: f32 = 44.;

static FONTS: &[&[u8]] = &[
    include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"),
    include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-SemiBold.ttf"),
];

struct Row {
    number: SharedString,
    customer: SharedString,
    initials: SharedString,
    status: SharedString,
    amount: SharedString,
    progress: f32,
    avatar: u32,
}

struct Table {
    rows: Vec<Row>,
    renders: usize,
    clicked: Option<usize>,
    sorted: bool,
}

impl Table {
    fn new(count: usize) -> Self {
        let names = [
            "Ada Lovelace",
            "Grace Hopper",
            "Alan Turing",
            "Edsger Dijkstra",
        ];
        let statuses = ["Paid", "Pending", "Refunded", "Shipped"];
        let rows = (0..count)
            .map(|index| {
                let name = names[index % names.len()];
                Row {
                    number: format!("#{}", 10_000 + index).into(),
                    customer: name.into(),
                    initials: name
                        .split(' ')
                        .filter_map(|word| word.chars().next())
                        .collect::<String>()
                        .into(),
                    status: statuses[index % statuses.len()].into(),
                    amount: format!("${}.{:02}", 20 + index * 7 % 900, index % 100).into(),
                    progress: (index * 13 % 100) as f32 / 100.,
                    avatar: [0x6366f1, 0xf59e0b, 0x10b981, 0xef4444][index % 4],
                }
            })
            .collect();
        Self {
            rows,
            renders: 0,
            clicked: None,
            sorted: false,
        }
    }
}

fn columns(height: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .flex_none()
        .w_full()
        .h(px(height))
        .px(px(16.))
        .border_b_1()
        .overflow_hidden()
}

fn row(index: usize, row: &Row, cx: &mut Context<Table>) -> impl IntoElement {
    columns(ROW_HEIGHT)
        .id(index)
        .on_click(cx.listener(move |table, _, _, cx| {
            table.clicked = Some(index);
            cx.notify();
        }))
        .border_color(rgb(0xeeeeee))
        .bg(rgb(0xffffff))
        .hover(|style| style.bg(rgb(0xf5f5ff)))
        .child(
            div()
                .w(px(120.))
                .text_color(rgb(0x777777))
                .child(row.number.clone()),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .w(px(260.))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .size(px(28.))
                        .rounded_full()
                        .bg(rgb(row.avatar))
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xffffff))
                        .child(row.initials.clone()),
                )
                .child(row.customer.clone()),
        )
        .child(
            div().w(px(140.)).child(
                div()
                    .h(px(22.))
                    .px(px(10.))
                    .rounded(px(11.))
                    .bg(rgb(0xe0f2fe))
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0x0369a1))
                    .child(row.status.clone()),
            ),
        )
        .child(
            div().w(px(200.)).child(
                div()
                    .w(px(160.))
                    .h(px(6.))
                    .rounded(px(3.))
                    .bg(rgb(0xe5e7eb))
                    .child(
                        div()
                            .h_full()
                            .w(px(160. * row.progress))
                            .rounded(px(3.))
                            .bg(rgb(0x6366f1)),
                    ),
            ),
        )
        .child(
            div()
                .flex()
                .flex_1()
                .justify_end()
                .font_weight(FontWeight::SEMIBOLD)
                .child(row.amount.clone()),
        )
}

impl Render for Table {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let count = self.rows.len();
        div()
            .id("scroll")
            .size_full()
            .overflow_y_scroll()
            .bg(rgb(0xf8fafc))
            .font_family("IBM Plex Sans")
            .text_size(px(14.))
            .text_color(rgb(0x111827))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .child(
                        columns(HEADER_HEIGHT)
                            .id("header")
                            .on_click(cx.listener(|table, _, _, cx| {
                                table.sorted = !table.sorted;
                                cx.notify();
                            }))
                            .bg(rgb(0xf1f5f9))
                            .child("Order  Customer  Status  Progress  Amount"),
                    )
                    .children(
                        self.rows
                            .iter()
                            .enumerate()
                            .map(|(index, data)| row(index, data, cx).into_any_element()),
                    )
                    .when(count == 0, |this| this.child("empty")),
            )
    }
}

#[derive(Clone, Copy)]
enum Scenario {
    Refresh(usize),
    Hover(usize),
    Scroll(usize),
}

impl fmt::Display for Scenario {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Scenario::Refresh(rows) => write!(formatter, "refresh-{rows}"),
            Scenario::Hover(rows) => write!(formatter, "hover-{rows}"),
            Scenario::Scroll(rows) => write!(formatter, "scroll-{rows}"),
        }
    }
}

fn scenarios() -> Vec<Scenario> {
    [30, 300, 3_000]
        .into_iter()
        .flat_map(|rows| {
            [
                Scenario::Refresh(rows),
                Scenario::Hover(rows),
                Scenario::Scroll(rows),
            ]
        })
        .collect()
}

#[gpui::bench(inputs = scenarios(), input_name = "frame", group = "DashboardTable", fps = 144)]
fn table(scenario: &Scenario, cx: &mut BenchAppContext) {
    let scenario = *scenario;
    let rows = match scenario {
        Scenario::Refresh(rows) | Scenario::Hover(rows) | Scenario::Scroll(rows) => rows,
    };
    cx.update(|cx: &mut App| {
        cx.text_system()
            .add_fonts(FONTS.iter().map(|font| Cow::Borrowed(*font)).collect())
    })
    .expect("failed to load fonts");

    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT)));
    let table: Entity<Table> =
        window.update(|window, cx| window.replace_root(cx, |_, _| Table::new(rows)));
    cx.run_until_idle();
    window.update(|window, _| window.refresh());
    cx.run_until_idle();

    let glyphs = window.update(|window, _| {
        let scene = window.rendered_scene();
        scene.monochrome_sprites.len() + scene.subpixel_sprites.len()
    });
    assert!(
        glyphs > 100,
        "no text rendered ({glyphs}); real platform text system required"
    );

    let renders_before = window.update(|_, cx| table.read(cx).renders);
    let mut step = 0usize;
    match scenario {
        Scenario::Refresh(_) => cx.bench_renderer(table.clone(), |_, window, cx| {
            step += 1;
            window.refresh();
            cx.notify();
        }),
        Scenario::Hover(_) => cx.bench_renderer(table.clone(), |_, window, cx| {
            step += 1;
            let row = 2 + step % 2;
            window.dispatch_event(
                PlatformInput::MouseMove(MouseMoveEvent {
                    position: point(px(400.), px(HEADER_HEIGHT + ROW_HEIGHT * row as f32 + 22.)),
                    pressed_button: None,
                    modifiers: Modifiers::default(),
                }),
                cx,
            );
        }),
        Scenario::Scroll(_) => cx.bench_renderer(table.clone(), |_, window, cx| {
            step += 1;
            let direction = if (step / 4).is_multiple_of(2) {
                -1.
            } else {
                1.
            };
            window.dispatch_event(
                PlatformInput::Scroll(ScrollEvent {
                    position: point(px(400.), px(400.)),
                    delta: ScrollDelta::Pixels(point(px(0.), px(direction * 10.))),
                    modifiers: Modifiers::default(),
                    touch_phase: Default::default(),
                    source: Default::default(),
                }),
                cx,
            );
        }),
    }
    let renders = window.update(|_, cx| table.read(cx).renders) - renders_before;

    // The last frame must match what rendering the same state from scratch paints, so a
    // frame that skipped rendering can't pass with stale output.
    macro_rules! snapshot {
        () => {
            window.update(|window, _| {
                let scene = window.rendered_scene();
                format!(
                    "{:?}\n{:?}\n{:?}",
                    scene.quads, scene.monochrome_sprites, scene.subpixel_sprites
                )
            })
        };
    }
    let drawn = snapshot!();
    window.update(|window, _| window.refresh());
    cx.run_until_idle();
    let rendered = snapshot!();
    assert!(
        drawn == rendered,
        "{scenario}: the last frame differs from a full render"
    );
    if matches!(scenario, Scenario::Hover(_)) {
        let hovered = gpui::Background::from(gpui::Hsla::from(rgb(0xf5f5ff)));
        let has_hover = window.update(|window, _| {
            window
                .rendered_scene()
                .quads
                .iter()
                .any(|quad| quad.background == hovered)
        });
        assert!(has_hover, "no hovered row was painted");
    }

    // Listeners painted by a frame that skipped rendering must still fire.
    let target = point(px(400.), px(HEADER_HEIGHT + ROW_HEIGHT * 5. + 22.));
    window.update(|window, cx| {
        window.dispatch_event(
            PlatformInput::MouseMove(MouseMoveEvent {
                position: target,
                pressed_button: None,
                modifiers: Modifiers::default(),
            }),
            cx,
        );
    });
    cx.run_until_idle();
    let row_under_mouse = window.update(|window, cx| {
        window.dispatch_event(
            PlatformInput::MouseDown(gpui::MouseDownEvent {
                button: gpui::MouseButton::Left,
                position: target,
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        );
        window.dispatch_event(
            PlatformInput::MouseUp(gpui::MouseUpEvent {
                button: gpui::MouseButton::Left,
                position: target,
                modifiers: Modifiers::default(),
                click_count: 1,
            }),
            cx,
        );
        table.read(cx).clicked
    });
    assert!(
        row_under_mouse.is_some(),
        "{scenario}: clicking a row did nothing"
    );
    assert!(step > 0);
    let _ = renders;
}

gpui::bench_group! {
    name = benches;
    config = criterion::Criterion::default()
        .sample_size(10)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2))
        .without_plots();
    targets = table
}
gpui::bench_main!(benches);
