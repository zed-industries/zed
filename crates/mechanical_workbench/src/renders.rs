//! Pictures of a part with light and shadow, which the engine renders.

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, bail};
use collections::BTreeMap;
use engineering_engine::{EngineSession, solidcraft::free_name};
use engineering_workbench::{
    MenuChoice,
    camera::{Camera, Vector, cross, dot},
};
use gpui::{
    AsyncApp, Entity, Image, ImageFormat, ObjectFit, PathPromptOptions, Pixels, Size, Task, img,
};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::{Value, json};
use ui::{Checkbox, ToggleState, Tooltip, prelude::*};

use crate::PartCanvas;

pub(crate) const POLL_DELAY: Duration = Duration::from_millis(40);
/// The most that the engine renders along a side, and in all.
const MOST_ALONG: f32 = 4096.;
const MOST_PIXELS: f32 = 4_000_000.;
/// The part of the camera's distance that a picture is high, without perspective.
const HEIGHT_PER_DISTANCE: f32 = 0.8;
/// Without a size of its own, a picture is as wide and high as the canvas.
const SIZES: [(&str, Option<[u32; 2]>); 4] = [
    ("As Shown", None),
    ("1920 × 1080", Some([1920, 1080])),
    ("1080 × 1920", Some([1080, 1920])),
    ("2000 × 2000", Some([2000, 2000])),
];

/// The lights that the engine uses by itself, which Zee has to name to leave
/// one out.
const LIGHTS: [Light; 3] = [
    Light::new("Key Light", [0.6, 0., 0.8], 3.),
    Light::new("Fill Light", [-0.8, 0., 0.6], 1.),
    Light::new("Rim Light", [0., -0.6, 0.8], 1.5),
];

struct Light {
    title: &'static str,
    /// Where it comes from.
    direction: Vector,
    intensity: f32,
}

impl Light {
    const fn new(title: &'static str, direction: Vector, intensity: f32) -> Self {
        Self {
            title,
            direction,
            intensity,
        }
    }
}

#[derive(Clone)]
struct Picture {
    title: SharedString,
    image: Arc<Image>,
}

/// The reply to SolidCraft's `render.settings.get`.
#[derive(Deserialize)]
struct Saved {
    #[serde(default)]
    setups: BTreeMap<SharedString, IgnoredAny>,
}

#[derive(Default)]
pub struct Renders {
    is_open: bool,
    is_ray_traced: bool,
    is_see_through: bool,
    /// Which of `SIZES`.
    size: usize,
    are_off: [bool; LIGHTS.len()],
    shots: Vec<SharedString>,
    shown: Option<Picture>,
    /// Stays beside the next picture.
    kept: Option<Picture>,
    running: Option<Task<()>>,
    _load: Option<Task<()>>,
}

impl Renders {
    pub fn is_open(&self) -> bool {
        self.is_open
    }

    /// What applies to every picture, next to where it is taken from.
    fn style(&self) -> Value {
        let mut style = json!({
            "replace": true,
            "transparent_background": self.is_see_through,
        });
        if self.is_ray_traced {
            let lights = LIGHTS.iter().zip(self.are_off);
            let lights: Vec<_> = lights
                .filter(|(_, is_off)| !is_off)
                .map(|(light, _)| {
                    json!({
                        "direction": light.direction,
                        "color": [1, 1, 1],
                        "intensity": light.intensity,
                    })
                })
                .collect();
            style["integrator"] = json!("raytrace");
            style["raytrace"] = json!({ "shadows": true, "lights": lights });
        }
        style
    }

    fn next_name(&self) -> String {
        let mut names = (self.shots.len() + 1..).map(|number| format!("Shot {number}"));
        names
            .find(|name| self.shots.iter().all(|shot| shot != name))
            .unwrap_or_default()
    }
}

/// Width and height for a picture of the canvas, as sharp as a dense screen.
fn fitting(canvas: Size<Pixels>) -> [u32; 2] {
    let (width, height) = (
        canvas.width.as_f32().max(1.),
        canvas.height.as_f32().max(1.),
    );
    let factor = (MOST_PIXELS / (width * height))
        .sqrt()
        .min(MOST_ALONG / width.max(height))
        .min(2.);
    [width, height].map(|side| ((side * factor) as u32).max(1))
}

/// The engine's camera that shows all that the canvas shows. It describes a
/// view by its turn around the upright axis, its slope, and its roll.
fn camera_for(camera: &Camera, canvas: Size<Pixels>, [width, height]: [u32; 2]) -> Value {
    let back = camera.back();
    let pitch = back[2].clamp(-1., 1.).asin();
    let yaw = if pitch.cos() > 1e-3 {
        (-back[0]).atan2(-back[1])
    } else {
        (-camera.right[1]).atan2(camera.right[0])
    };
    let level = [yaw.cos(), -yaw.sin(), 0.];
    let roll = dot(camera.right, cross(back, level)).atan2(dot(camera.right, level));
    let aspect = width as f32 / height as f32;
    let shown = canvas.height.as_f32().max(canvas.width.as_f32() / aspect);
    json!({
        "target": camera.target,
        "yaw": yaw,
        "pitch": pitch,
        "roll": roll,
        "distance": shown / camera.scale / HEIGHT_PER_DISTANCE,
        "fov": 0,
        "up": "z",
    })
}

async fn render(
    session: &Entity<EngineSession>,
    request: Value,
    cx: &mut AsyncApp,
) -> Result<Arc<Image>> {
    let query = |command: &'static str, arguments: Value, cx: &mut AsyncApp| {
        session.update(cx, |session, cx| session.query(command, arguments, cx))
    };
    let job = query("render.start", request, cx).await?["job"].take();
    loop {
        let status = query("render.status", json!({ "job": job }), cx).await?;
        match status["progress"]["phase"].as_str() {
            Some("completed") => break,
            Some("failed" | "cancelled") => {
                let error = &status["error"];
                let reason = error["message"].as_str().or(error.as_str());
                bail!("{}", reason.unwrap_or("The image could not be rendered."));
            }
            _ => cx.background_executor().timer(POLL_DELAY).await,
        }
    }
    let folder = tempfile::tempdir()?;
    let file = folder.path().join("render.png");
    query("render.export", json!({ "job": job, "path": file }), cx).await?;
    let bytes = std::fs::read(&file).context("could not read the image")?;
    Ok(Arc::new(Image::from_bytes(ImageFormat::PNG, bytes)))
}

impl PartCanvas {
    pub(crate) fn render_choice(&self, cx: &Context<Self>) -> MenuChoice {
        self.choice("Render an Image", cx, |this, _, cx| {
            this.renders.is_open = !this.renders.is_open;
            if !this.renders.is_open {
                this.renders.running = None;
                this.renders.shown = None;
                this.renders.kept = None;
            }
            this.load_shots(cx);
            cx.notify();
        })
        .on(self.renders.is_open)
    }

    pub(crate) fn load_shots(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx).filter(|_| self.renders.is_open) else {
            return;
        };
        let saved = session.update(cx, |session, cx| {
            session.query_as::<Saved>("render.settings.get", json!({}), cx)
        });
        self.renders._load = Some(cx.spawn(async move |this, cx| {
            let saved = saved.await;
            let shown = this.update(cx, |this, cx| {
                match saved {
                    Ok(saved) => this.renders.shots = saved.setups.into_keys().collect(),
                    Err(error) => log::warn!("could not read the saved shots: {error:#}"),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its shots came: {error}");
            }
        }));
    }

    /// The size and the camera of a picture from where the person looks.
    fn shot_from_here(&self) -> Option<Value> {
        let camera = self.camera.as_ref()?;
        let canvas = self.bounds.size;
        let size = SIZES.get(self.renders.size).and_then(|(_, size)| *size);
        let size = size.unwrap_or_else(|| fitting(canvas));
        Some(json!({
            "camera": camera_for(camera, canvas, size),
            "width": size[0],
            "height": size[1],
        }))
    }

    fn save_shot(&mut self, cx: &mut Context<Self>) {
        if let Some(shot) = self.shot_from_here() {
            let arguments = json!({ "name": self.renders.next_name(), "set": shot });
            self.change("render.settings.set", arguments, cx);
        }
    }

    /// Renders a saved shot, or else what the canvas shows.
    fn render_shot(&mut self, shot: Option<SharedString>, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let mut request = self.renders.style();
        match &shot {
            Some(shot) => request["setup"] = json!(shot.as_ref()),
            None => match self.shot_from_here() {
                Some(settings) => request["settings"] = settings,
                None => return,
            },
        }
        let title = shot.unwrap_or_else(|| "This View".into());
        self.renders.running = Some(cx.spawn(async move |this, cx| {
            let image = render(&session, request, cx).await;
            let shown = this.update(cx, |this, cx| {
                this.renders.running = None;
                match image {
                    Ok(image) => this.renders.shown = Some(Picture { title, image }),
                    Err(error) => this.show_render_error(&error, cx),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its image came: {error}");
            }
        }));
        cx.notify();
    }

    fn show_render_error(&self, error: &anyhow::Error, cx: &mut Context<Self>) {
        self.design
            .update(cx, |design, cx| design.show_error(error, cx));
    }

    /// Renders every saved shot into a folder that the person chooses.
    fn render_all_shots(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Save Images Here".into()),
        });
        let (style, shots) = (self.renders.style(), self.renders.shots.clone());
        self.renders.running = Some(cx.spawn(async move |this, cx| {
            let saved: Result<_> = async {
                let folder = chosen
                    .await??
                    .and_then(|folders| folders.into_iter().next());
                let Some(folder) = folder else {
                    return Ok(None);
                };
                for shot in &shots {
                    let mut request = style.clone();
                    request["setup"] = json!(shot.as_ref());
                    let image = render(&session, request, cx).await?;
                    let name = format!("{}.png", shot.replace(['/', ':'], "-"));
                    std::fs::write(free_name(&folder.join(name)), &image.bytes)?;
                }
                Ok(Some(folder))
            }
            .await;
            let shown = this.update(cx, |this, cx| {
                this.renders.running = None;
                match saved {
                    Ok(Some(folder)) => this.tell_saved(&folder, cx),
                    Ok(None) => {}
                    Err(error) => this.show_render_error(&error, cx),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its images came: {error}");
            }
        }));
        cx.notify();
    }

    fn tell_saved(&self, path: &std::path::Path, cx: &mut Context<Self>) {
        let notice = format!("Saved to {}.", path.display());
        self.design
            .update(cx, |design, cx| design.show_notice(notice, cx));
    }

    fn save_picture(&mut self, cx: &mut Context<Self>) {
        let (Some(session), Some(picture)) = (self.session(cx), &self.renders.shown) else {
            return;
        };
        let image = picture.image.clone();
        let file: PathBuf = session.read(cx).project().with_extension("png");
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        let chosen = cx.prompt_for_new_path(file.parent().unwrap_or(&file), Some(&name));
        cx.spawn(async move |this, cx| {
            let saved: Result<_> = async {
                let Some(file) = chosen.await?? else {
                    return Ok(None);
                };
                std::fs::write(&file, &image.bytes)
                    .with_context(|| format!("could not write {}", file.display()))?;
                Ok(Some(file))
            }
            .await;
            let shown = this.update(cx, |this, cx| match saved {
                Ok(Some(file)) => this.tell_saved(&file, cx),
                Ok(None) => {}
                Err(error) => this.show_render_error(&error, cx),
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its image was saved: {error}");
            }
        })
        .detach();
    }

    /// Returns whether there was a picture to close.
    pub(crate) fn close_picture(&mut self) -> bool {
        self.renders.kept = None;
        self.renders.shown.take().is_some()
    }

    pub(crate) fn render_renders(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let renders = &self.renders;
        if !renders.is_open {
            return None;
        }
        let small = |id: &'static str, title: &'static str| {
            Button::new(id, title)
                .label_size(LabelSize::Small)
                .style(ButtonStyle::Outlined)
                .selected_style(ButtonStyle::Filled)
        };
        let sizes = SIZES.iter().enumerate().map(|(index, (title, _))| {
            small(title, title)
                .toggle_state(renders.size == index)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.renders.size = index;
                    cx.notify();
                }))
        });
        let sizes = h_flex().w_full().flex_wrap().gap_1().children(sizes);
        let check = |id: &'static str, title: &'static str, is_on: bool| {
            Checkbox::new(id, ToggleState::from(is_on))
                .label(title)
                .label_size(LabelSize::Small)
        };
        let traced = check("render-traced", "Shadows (Slower)", renders.is_ray_traced).on_click(
            cx.listener(|this, state: &ToggleState, _, cx| {
                this.renders.is_ray_traced = state.selected();
                cx.notify();
            }),
        );
        let see_through = check(
            "render-see-through",
            "Transparent Background",
            renders.is_see_through,
        )
        .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
            this.renders.is_see_through = state.selected();
            cx.notify();
        }));
        let lights = renders.is_ray_traced.then(|| {
            let lights = LIGHTS.iter().enumerate().map(|(index, light)| {
                let is_on = !renders.are_off[index];
                h_flex()
                    .w_full()
                    .justify_between()
                    .child(check(light.title, light.title, is_on).on_click(cx.listener(
                        move |this, state: &ToggleState, _, cx| {
                            this.renders.are_off[index] = !state.selected();
                            cx.notify();
                        },
                    )))
                    .child(
                        Button::new(("light-only", index), "Only This")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.renders.are_off = std::array::from_fn(|light| light != index);
                                cx.notify();
                            })),
                    )
            });
            v_flex().w_full().pl_2().children(lights)
        });
        let refusal = (!self.has_bodies()).then_some("There is no body to render");
        let is_running = renders.running.is_some();
        let start = small("render-start", "Render This View")
            .disabled(is_running || refusal.is_some())
            .on_click(cx.listener(|this, _, _, cx| this.render_shot(None, cx)));
        let save = small("render-save-shot", "Save Shot")
            .disabled(refusal.is_some())
            .tooltip(Tooltip::text("Keep this view and size in the design"))
            .on_click(cx.listener(|this, _, _, cx| this.save_shot(cx)));
        let shots = renders.shots.iter().enumerate().map(|(index, shot)| {
            let (rendered, removed) = (shot.clone(), shot.clone());
            h_flex()
                .w_full()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .debug_selector(|| format!("render-shot-{index}"))
                        .child(
                            Button::new(("render-shot", index), shot.clone())
                                .full_width()
                                .label_size(LabelSize::Small)
                                .disabled(is_running)
                                .tooltip(Tooltip::text("Render This Shot"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.render_shot(Some(rendered.clone()), cx)
                                })),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| format!("render-shot-remove-{index}"))
                        .child(
                            IconButton::new(("render-shot-remove", index), IconName::Trash)
                                .icon_size(IconSize::XSmall)
                                .tooltip(Tooltip::text("Delete Shot"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let shot = json!({ "name": removed.as_ref() });
                                    this.change("render.shot.remove", shot, cx);
                                })),
                        ),
                )
        });
        let all = (!renders.shots.is_empty()).then(|| {
            let button = small("render-all", "Render All Shots…")
                .disabled(is_running)
                .on_click(cx.listener(|this, _, _, cx| this.render_all_shots(cx)));
            div().debug_selector(|| "render-all".into()).child(button)
        });
        let buttons = h_flex().gap_1().flex_wrap();
        let named = |name: &'static str| div().debug_selector(move || name.into());
        Some(
            v_flex()
                .debug_selector(|| "render-panel".into())
                .w_full()
                .gap_1()
                .pb_2()
                .child(Label::new("Render an Image"))
                .child(sizes)
                .child(named("render-traced").child(traced))
                .children(lights)
                .child(see_through)
                .child(
                    buttons
                        .child(named("render-start").child(start))
                        .child(named("render-save-shot").child(save)),
                )
                .children(is_running.then(|| {
                    h_flex()
                        .justify_between()
                        .child(Label::new("Rendering…").size(LabelSize::Small))
                        .child(
                            Button::new("render-stop", "Stop")
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.renders.running = None;
                                    cx.notify();
                                })),
                        )
                }))
                .children(shots.collect::<Vec<_>>())
                .children(all)
                .child(ui::Divider::horizontal())
                .into_any_element(),
        )
    }

    /// The picture in front of the part, next to the one that was kept.
    pub(crate) fn render_picture(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let shown = self.renders.shown.as_ref()?;
        let kept = self.renders.kept.as_ref();
        let is_other = |kept: &&Picture| !Arc::ptr_eq(&kept.image, &shown.image);
        let pictures = kept.filter(is_other).into_iter().chain([shown]);
        let pictures = pictures.map(|picture| {
            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .gap_1()
                .items_center()
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_hidden()
                        .child(
                            // By itself, it would claim its own height.
                            img(picture.image.clone())
                                .absolute()
                                .size_full()
                                .object_fit(ObjectFit::Contain),
                        ),
                )
                .child(Label::new(picture.title.clone()).size(LabelSize::Small))
        });
        let button = |id: &'static str, title: &'static str| {
            Button::new(id, title)
                .label_size(LabelSize::Small)
                .style(ButtonStyle::Outlined)
        };
        let is_kept = kept.is_some_and(|kept| !is_other(&kept));
        let tools = h_flex()
            .w_full()
            .justify_end()
            .gap_1()
            .child(
                button("picture-keep", "Compare with the Next")
                    .selected_style(ButtonStyle::Filled)
                    .toggle_state(is_kept)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let shown = this.renders.shown.clone();
                        this.renders.kept = shown.filter(|_| !is_kept);
                        cx.notify();
                    })),
            )
            .child(
                div().debug_selector(|| "picture-save".into()).child(
                    button("picture-save", "Save Image…")
                        .on_click(cx.listener(|this, _, _, cx| this.save_picture(cx))),
                ),
            )
            .child(
                button("picture-close", "Close").on_click(cx.listener(|this, _, _, cx| {
                    this.close_picture();
                    cx.notify();
                })),
            );
        Some(
            v_flex()
                .debug_selector(|| "picture".into())
                .absolute()
                .inset_0()
                .occlude()
                .p_2()
                .gap_2()
                .bg(cx.theme().colors().editor_background)
                .child(tools)
                .child(
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .gap_2()
                        .children(pictures),
                )
                .into_any_element(),
        )
    }

    #[cfg(test)]
    pub(crate) fn picture(&self) -> Option<(SharedString, Arc<Image>)> {
        let shown = self.renders.shown.as_ref()?;
        Some((shown.title.clone(), shown.image.clone()))
    }

    #[cfg(test)]
    pub(crate) fn shot_names(&self) -> &[SharedString] {
        &self.renders.shots
    }

    #[cfg(test)]
    pub(crate) fn keep_only_light(&mut self, index: usize) {
        self.renders.is_ray_traced = true;
        self.renders.are_off = std::array::from_fn(|light| light != index);
    }
}

#[cfg(test)]
mod tests {
    use engineering_workbench::camera::normalized;
    use gpui::{px, size};

    use super::*;

    #[test]
    fn test_a_picture_shows_what_the_canvas_shows() {
        let canvas = size(px(800.), px(400.));
        assert_eq!(fitting(canvas), [1600, 800]);
        let [width, height] = fitting(size(px(4000.), px(2000.)));
        assert!(width * height <= 4_194_304 && width <= 4096);

        let mut camera = Camera::new();
        for direction in [
            [1., -1.2, 0.9],
            [0., -1., 0.],
            [0., 0., 1.],
            [-1., 0.5, -0.3],
        ] {
            camera.look_from(normalized(direction));
            let shown = camera_for(&camera, canvas, [1600, 800]);
            let number = |name: &str| shown[name].as_f64().unwrap() as f32;
            let (yaw, pitch) = (number("yaw"), number("pitch"));
            let back = [
                -pitch.cos() * yaw.sin(),
                -pitch.cos() * yaw.cos(),
                pitch.sin(),
            ];
            assert!(dot(back, camera.back()) > 0.999, "{direction:?}");
            assert!(number("roll").abs() < 1e-3, "{direction:?}");
            // A square picture has to be higher to be as wide.
            let square = camera_for(&camera, canvas, [900, 900]);
            let ratio = square["distance"].as_f64().unwrap() / shown["distance"].as_f64().unwrap();
            assert!((ratio - 2.).abs() < 1e-3);
        }
    }
}
