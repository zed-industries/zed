use std::path::PathBuf;

use engineering_engine::kelvin::{BoardHouse, CheckLevel, FabricationReport};
use gpui::{ImageSource, img};

use super::*;

/// Beside the board, so that the files stay with the project.
const OUTPUT_FOLDER: &str = "fab";
const PICTURE_HEIGHT: Pixels = px(150.);

/// The files that were made for a manufacturer, and what the checks found.
#[derive(Default)]
pub(super) struct Manufacturing {
    is_running: bool,
    result: Option<Files>,
}

struct Files {
    house: BoardHouse,
    folder: PathBuf,
    pictures: Vec<Arc<std::path::Path>>,
    report: FabricationReport,
}

impl Files {
    fn count(&self, level: CheckLevel) -> usize {
        let checks = self.report.checks.iter();
        checks.filter(|check| check.level == level).count()
    }

    fn summary(&self) -> String {
        let house = self.house.name();
        match (self.count(CheckLevel::Fail), self.count(CheckLevel::Warn)) {
            (0, 0) => format!("Ready for {house}. All checks passed."),
            (0, 1) => format!("Ready for {house}, with 1 warning."),
            (0, warnings) => format!("Ready for {house}, with {warnings} warnings."),
            (1, _) => format!("Not ready for {house}: 1 check failed."),
            (failed, _) => format!("Not ready for {house}: {failed} checks failed."),
        }
    }
}

impl DesignCanvas {
    pub(super) fn manufacturing_menu(&self, cx: &Context<Self>) -> Tool {
        let busy = self
            .manufacturing
            .is_running
            .then_some("The files are being made");
        let houses = BoardHouse::ALL.into_iter().map(|house| {
            let label = format!("Gerber Files for {}", house.name());
            Self::choice(label, cx, move |this, _, cx| this.manufacture(house, cx))
                .unavailable(busy)
        });
        Tool::Menu {
            id: "manufacture",
            label: "Manufacture".into(),
            choices: houses.collect(),
        }
    }

    pub(super) fn manufacture(&mut self, house: BoardHouse, cx: &mut Context<Self>) {
        if self.manufacturing.is_running || !self.is_board_saved(cx) {
            return;
        }
        let board = self.design.read(cx).abs_path().clone();
        let folder = board.with_file_name(OUTPUT_FOLDER).join(house.id());
        self.manufacturing.is_running = true;
        self.manufacturing.result = None;
        cx.notify();
        let made = cx.background_spawn(async move {
            let report = Kelvin::locate().fabricate(&board, house, &folder).await?;
            let name = board.file_stem().unwrap_or_default().to_string_lossy();
            let pictures = ["top", "bottom"]
                .map(|side| folder.join(format!("{name}-{}-{side}.png", house.id())));
            let pictures = pictures.into_iter().filter(|picture| picture.is_file());
            anyhow::Ok(Files {
                house,
                pictures: pictures.map(Into::into).collect(),
                folder,
                report,
            })
        });
        cx.spawn(async move |this, cx| {
            let made = made.await;
            let shown = this.update(cx, |this, cx| {
                this.manufacturing.is_running = false;
                match made {
                    Ok(files) => {
                        for picture in &files.pictures {
                            // A second run writes the same files again.
                            ImageSource::from(picture.clone()).remove_asset(cx);
                        }
                        let notice = format!(
                            "{} The files are in {}.",
                            files.summary(),
                            files.folder.display()
                        );
                        this.manufacturing.result = Some(files);
                        this.design
                            .update(cx, |design, cx| design.show_notice(notice, cx));
                    }
                    Err(error) => this
                        .design
                        .update(cx, |design, cx| design.show_error(&error, cx)),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the board closed before its files were made: {error}");
            }
        })
        .detach();
    }

    pub(super) fn render_manufacturing(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        let files = self.manufacturing.result.as_ref()?;
        let small = |text: SharedString| Label::new(text).size(LabelSize::Small);
        let faults = [CheckLevel::Fail, CheckLevel::Warn];
        let faults = faults.into_iter().flat_map(|level| {
            let checks = files.report.checks.iter();
            checks.filter(move |check| check.level == level)
        });
        let rows = faults.map(|check| {
            let (icon, color) = if check.level == CheckLevel::Fail {
                (IconName::XCircle, Color::Error)
            } else {
                (IconName::Warning, Color::Warning)
            };
            h_flex()
                .items_start()
                .gap_1()
                .child(Icon::new(icon).size(IconSize::Small).color(color))
                .child(
                    v_flex()
                        .min_w_0()
                        .child(small(check.title.clone()))
                        .child(small(check.detail.clone()).color(Color::Muted)),
                )
        });
        let passed = format!("{} checks passed", files.count(CheckLevel::Pass));
        let folder = files.folder.clone();
        Some(
            v_flex()
                .debug_selector(|| "manufacturing".into())
                .w_full()
                .pt_3()
                .gap_1()
                .child(
                    h_flex()
                        .justify_between()
                        .child(Label::new(files.house.name()))
                        .child(
                            IconButton::new("close-manufacturing", IconName::Close)
                                .icon_size(IconSize::Small)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.manufacturing.result = None;
                                    cx.notify();
                                })),
                        ),
                )
                .child(small(files.summary().into()))
                .children(
                    files
                        .pictures
                        .iter()
                        .map(|picture| img(picture.clone()).w_full().h(PICTURE_HEIGHT)),
                )
                .children(rows)
                .child(small(passed.into()).color(Color::Muted))
                .child(
                    Button::new("show-manufacturing-files", "Show Files in Finder")
                        .label_size(LabelSize::Small)
                        .on_click(move |_, _, cx| cx.reveal_path(&folder)),
                ),
        )
    }

    /// Forgets the files that show an earlier state of the board.
    pub(super) fn outdate_manufacturing(&mut self) {
        self.manufacturing.result = None;
    }

    #[cfg(test)]
    pub(super) fn manufactured(&self) -> Option<(usize, &std::path::Path)> {
        let files = self.manufacturing.result.as_ref()?;
        Some((files.count(CheckLevel::Pass), &files.folder))
    }
}
