use std::{
    fmt::Display,
    num::{NonZero, NonZeroU32, NonZeroU64},
    rc::Rc,
    str::FromStr,
};

use editor::Editor;
use futures::channel::oneshot;
use gpui::{
    AccessibleAction, ClickEvent, Entity, FocusHandle, Focusable, FontWeight, Modifiers, Role,
    TaskExt, TextAlign, TextStyleRefinement, WeakEntity,
};

use settings::{
    CenteredPaddingSettings, CodeFade, DelayMs, FontSize, FontWeightContent, InactiveOpacity,
    MinimumContrast, PixelSetting,
};
use ui::prelude::*;
use zed_actions::editor::{MoveDown, MoveUp};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NumberFieldMode {
    #[default]
    Read,
    Edit,
}

pub trait NumberFieldType: Display + Copy + Clone + Sized + PartialOrd + FromStr + 'static {
    fn default_format(value: &Self) -> String {
        format!("{}", value)
    }
    fn default_step() -> Self;
    fn large_step() -> Self;
    fn small_step() -> Self;
    fn min_value() -> Self;
    fn max_value() -> Self;
    fn saturating_add(self, rhs: Self) -> Self;
    fn saturating_sub(self, rhs: Self) -> Self;
}

macro_rules! impl_newtype_numeric_stepper_float {
    ($type:ident, $default:expr, $large:expr, $small:expr, $min:expr, $max:expr) => {
        impl NumberFieldType for $type {
            fn default_step() -> Self {
                $default.into()
            }

            fn large_step() -> Self {
                $large.into()
            }

            fn small_step() -> Self {
                $small.into()
            }

            fn min_value() -> Self {
                $min.into()
            }

            fn max_value() -> Self {
                $max.into()
            }

            fn saturating_add(self, rhs: Self) -> Self {
                $type((self.0 + rhs.0).min(Self::max_value().0))
            }

            fn saturating_sub(self, rhs: Self) -> Self {
                $type((self.0 - rhs.0).max(Self::min_value().0))
            }
        }
    };
}

macro_rules! impl_newtype_numeric_stepper_int {
    ($type:ident, $default:expr, $large:expr, $small:expr, $min:expr, $max:expr) => {
        impl NumberFieldType for $type {
            fn default_step() -> Self {
                $default.into()
            }

            fn large_step() -> Self {
                $large.into()
            }

            fn small_step() -> Self {
                $small.into()
            }

            fn min_value() -> Self {
                $min.into()
            }

            fn max_value() -> Self {
                $max.into()
            }

            fn saturating_add(self, rhs: Self) -> Self {
                $type(self.0.saturating_add(rhs.0).min(Self::max_value().0))
            }

            fn saturating_sub(self, rhs: Self) -> Self {
                $type(self.0.saturating_sub(rhs.0).max(Self::min_value().0))
            }
        }
    };
}

#[rustfmt::skip]
impl_newtype_numeric_stepper_float!(FontWeight, 50., 100., 10., FontWeight::THIN, FontWeight::BLACK);
impl_newtype_numeric_stepper_float!(
    FontWeightContent,
    50.,
    100.,
    10.,
    FontWeightContent::THIN,
    FontWeightContent::BLACK
);
impl_newtype_numeric_stepper_float!(CodeFade, 0.1, 0.2, 0.05, 0.0, 0.9);
impl_newtype_numeric_stepper_float!(FontSize, 1.0, 4.0, 0.5, 6.0, 72.0);
impl_newtype_numeric_stepper_float!(MinimumContrast, 1., 10., 0.5, 0.0, 106.0);
impl_newtype_numeric_stepper_float!(PixelSetting, 1.0, 10.0, 0.5, 0.0, f32::MAX);
impl_newtype_numeric_stepper_int!(DelayMs, 100, 500, 10, 0, 2000);
impl_newtype_numeric_stepper_float!(
    CenteredPaddingSettings,
    0.05,
    0.2,
    0.1,
    CenteredPaddingSettings::MIN_PADDING,
    CenteredPaddingSettings::MAX_PADDING
);

impl NumberFieldType for InactiveOpacity {
    fn default_step() -> Self {
        Self(0.1)
    }

    fn large_step() -> Self {
        Self(0.2)
    }

    fn small_step() -> Self {
        Self(0.05)
    }

    fn min_value() -> Self {
        Self(0.)
    }

    fn max_value() -> Self {
        Self(1.)
    }

    fn saturating_add(self, rhs: Self) -> Self {
        offset_opacity(self.0, rhs.0)
    }

    fn saturating_sub(self, rhs: Self) -> Self {
        offset_opacity(self.0, -rhs.0)
    }
}

fn offset_opacity(value: f32, offset: f32) -> InactiveOpacity {
    // Step from the displayed decimals to keep common changes like 0.96 to
    // 0.86 from introducing extra digits now that settings preserve precision.
    let decimal = |value: f32| value.to_string().parse::<f64>().unwrap_or(f64::from(value));
    InactiveOpacity((decimal(value) + decimal(offset)).clamp(0., 1.) as f32)
}

macro_rules! impl_numeric_stepper_int {
    ($type:ident) => {
        impl NumberFieldType for $type {
            fn default_step() -> Self {
                1
            }

            fn large_step() -> Self {
                10
            }

            fn small_step() -> Self {
                1
            }

            fn min_value() -> Self {
                <$type>::MIN
            }

            fn max_value() -> Self {
                <$type>::MAX
            }

            fn saturating_add(self, rhs: Self) -> Self {
                self.saturating_add(rhs)
            }

            fn saturating_sub(self, rhs: Self) -> Self {
                self.saturating_sub(rhs)
            }
        }
    };
}

macro_rules! impl_numeric_stepper_nonzero_int {
    ($nonzero:ty, $inner:ty) => {
        impl NumberFieldType for $nonzero {
            fn default_step() -> Self {
                <$nonzero>::new(1).unwrap()
            }

            fn large_step() -> Self {
                <$nonzero>::new(10).unwrap()
            }

            fn small_step() -> Self {
                <$nonzero>::new(1).unwrap()
            }

            fn min_value() -> Self {
                <$nonzero>::MIN
            }

            fn max_value() -> Self {
                <$nonzero>::MAX
            }

            fn saturating_add(self, rhs: Self) -> Self {
                let result = self.get().saturating_add(rhs.get());
                <$nonzero>::new(result.max(1)).unwrap()
            }

            fn saturating_sub(self, rhs: Self) -> Self {
                let result = self.get().saturating_sub(rhs.get()).max(1);
                <$nonzero>::new(result).unwrap()
            }
        }
    };
}

macro_rules! impl_numeric_stepper_float {
    ($type:ident) => {
        impl NumberFieldType for $type {
            fn default_format(value: &Self) -> String {
                format!("{:.2}", value)
            }

            fn default_step() -> Self {
                1.0
            }

            fn large_step() -> Self {
                10.0
            }

            fn small_step() -> Self {
                0.1
            }

            fn min_value() -> Self {
                <$type>::MIN
            }

            fn max_value() -> Self {
                <$type>::MAX
            }

            fn saturating_add(self, rhs: Self) -> Self {
                (self + rhs).clamp(Self::min_value(), Self::max_value())
            }

            fn saturating_sub(self, rhs: Self) -> Self {
                (self - rhs).clamp(Self::min_value(), Self::max_value())
            }
        }
    };
}

impl_numeric_stepper_float!(f32);
impl_numeric_stepper_float!(f64);
impl_numeric_stepper_int!(isize);
impl_numeric_stepper_int!(usize);
impl_numeric_stepper_int!(i32);
impl_numeric_stepper_int!(u32);
impl_numeric_stepper_int!(i64);
impl_numeric_stepper_int!(u64);

impl_numeric_stepper_nonzero_int!(NonZeroU32, u32);
impl_numeric_stepper_nonzero_int!(NonZeroU64, u64);
impl_numeric_stepper_nonzero_int!(NonZero<usize>, usize);

type OnChangeCallback<T> = Rc<dyn Fn(&T, &mut Window, &mut App) + 'static>;

#[derive(IntoElement, RegisterComponent)]
pub struct NumberField<T: NumberFieldType = usize> {
    id: ElementId,
    value: T,
    focus_handle: FocusHandle,
    mode: Entity<NumberFieldMode>,
    /// Stores a weak reference to the editor when in edit mode, so buttons can update its text
    edit_editor: Entity<Option<WeakEntity<Editor>>>,
    /// Stores the on_change callback in Entity state so it's not stale in focus_out handlers
    on_change_state: Entity<Option<OnChangeCallback<T>>>,
    /// Lets a render distinguish a pending edit from text already synced or submitted.
    synced_text: Entity<String>,
    pending_writes: Entity<usize>,
    format: Box<dyn FnOnce(&T) -> String>,
    large_step: T,
    small_step: T,
    step: T,
    min_value: T,
    max_value: T,
    on_reset: Option<Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>>,
    on_change: Rc<dyn Fn(&T, &mut Window, &mut App) + 'static>,
    tab_index: Option<isize>,
    aria_label: Option<SharedString>,
    aria_description: Option<SharedString>,
}

impl<T: NumberFieldType> NumberField<T> {
    pub fn new(id: impl Into<ElementId>, value: T, window: &mut Window, cx: &mut App) -> Self {
        let id = id.into();

        let (mode, focus_handle, edit_editor, on_change_state, synced_text, pending_writes) =
            window.with_id(id.clone(), |window| {
                let mode = window.use_state(cx, |_, _| NumberFieldMode::default());
                let focus_handle = window.use_state(cx, |_, cx| cx.focus_handle());
                let edit_editor = window.use_state(cx, |_, _| None);
                let on_change_state: Entity<Option<OnChangeCallback<T>>> =
                    window.use_state(cx, |_, _| None);
                let synced_text = window.use_state(cx, |_, _| String::new());
                let pending_writes = window.use_state(cx, |_, _| 0);
                (
                    mode,
                    focus_handle,
                    edit_editor,
                    on_change_state,
                    synced_text,
                    pending_writes,
                )
            });

        Self {
            id,
            mode,
            edit_editor,
            on_change_state,
            synced_text,
            pending_writes,
            value,
            focus_handle: focus_handle.read(cx).clone(),
            format: Box::new(T::default_format),
            large_step: T::large_step(),
            step: T::default_step(),
            small_step: T::small_step(),
            min_value: T::min_value(),
            max_value: T::max_value(),
            on_reset: None,
            on_change: Rc::new(|_, _, _| {}),
            tab_index: None,
            aria_label: None,
            aria_description: None,
        }
    }

    pub fn min(mut self, min: T) -> Self {
        self.min_value = min;
        self
    }

    pub fn max(mut self, max: T) -> Self {
        self.max_value = max;
        self
    }

    pub fn mode(self, mode: NumberFieldMode, cx: &mut App) -> Self {
        self.mode.write(cx, mode);
        self
    }

    pub fn tab_index(mut self, tab_index: isize) -> Self {
        self.tab_index = Some(tab_index);
        self
    }

    pub fn on_change(mut self, on_change: impl Fn(&T, &mut Window, &mut App) + 'static) -> Self {
        self.on_change = Rc::new(on_change);
        self
    }

    pub fn on_change_with_completion(
        self,
        write: impl Fn(
            &T,
            &mut Window,
            &mut App,
        ) -> anyhow::Result<oneshot::Receiver<anyhow::Result<()>>>
        + 'static,
    ) -> Self {
        let pending_writes = self.pending_writes.clone();
        self.on_change(move |value, window, cx| match write(value, window, cx) {
            Ok(completion) => {
                pending_writes.update(cx, |pending, _| *pending += 1);
                let pending_writes = pending_writes.downgrade();
                cx.spawn(async move |cx| {
                    let result = completion.await;
                    if let Some(pending_writes) = pending_writes.upgrade() {
                        pending_writes.update(cx, |pending, cx| {
                            *pending -= 1;
                            cx.notify();
                        });
                    }
                    result??;
                    Ok::<_, anyhow::Error>(())
                })
                .detach_and_log_err(cx);
            }
            Err(error) => log::error!("Failed to change numeric setting: {error:#}"),
        })
    }

    /// Sets the label announced by assistive technology.
    pub fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.aria_label = Some(label.into());
        self
    }

    /// Sets the supplementary description announced by assistive technology
    /// after the field's name, role, and value.
    pub fn aria_description(mut self, description: impl Into<SharedString>) -> Self {
        self.aria_description = Some(description.into());
        self
    }

    fn sync_on_change_state(&self, cx: &mut App) {
        self.on_change_state
            .update(cx, |state, _| *state = Some(self.on_change.clone()));
    }
}

#[derive(Clone, Copy)]
enum ValueChangeDirection {
    Increment,
    Decrement,
}

/// Best-effort conversion of a numeric field value to `f64` for reporting to
/// assistive technology. Goes through the `Display` representation because
/// `NumberFieldType` has no general numeric conversion.
fn a11y_numeric_value(value: &impl Display) -> Option<f64> {
    format!("{}", value).parse::<f64>().ok()
}

/// Best-effort conversion of an assistive-technology-provided `f64` back into
/// a field value. Falls back to the rounded value for integer field types.
fn a11y_value_to_field_value<T: NumberFieldType>(value: f64) -> Option<T> {
    format!("{}", value)
        .parse::<T>()
        .ok()
        .or_else(|| format!("{}", value.round()).parse::<T>().ok())
}

impl<T: NumberFieldType> RenderOnce for NumberField<T> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // Sync the on_change callback to Entity state so focus_out handlers can access it
        self.sync_on_change_state(cx);

        let is_edit_mode = matches!(*self.mode.read(cx), NumberFieldMode::Edit);

        let get_step = {
            let large_step = self.large_step;
            let step = self.step;
            let small_step = self.small_step;
            move |modifiers: Modifiers| -> T {
                if modifiers.shift {
                    large_step
                } else if modifiers.alt {
                    small_step
                } else {
                    step
                }
            }
        };

        let clamp_value = {
            let min = self.min_value;
            let max = self.max_value;
            move |value: T| -> T {
                if value < min {
                    min
                } else if value > max {
                    max
                } else {
                    value
                }
            }
        };

        let change_value = {
            move |current: T, step: T, direction: ValueChangeDirection| -> T {
                let new_value = match direction {
                    ValueChangeDirection::Increment => current.saturating_add(step),
                    ValueChangeDirection::Decrement => current.saturating_sub(step),
                };
                clamp_value(new_value)
            }
        };

        let get_current_value = {
            let value = self.value;
            let edit_editor = self.edit_editor.clone();

            Rc::new(move |cx: &App| -> T {
                if !is_edit_mode {
                    return value;
                }
                edit_editor
                    .read(cx)
                    .as_ref()
                    .and_then(|weak| weak.upgrade())
                    .and_then(|editor| editor.read(cx).text(cx).parse::<T>().ok())
                    .unwrap_or(value)
            })
        };

        let update_editor_text = {
            let edit_editor = self.edit_editor.clone();
            let synced_text = self.synced_text.clone();

            Rc::new(move |new_value: T, window: &mut Window, cx: &mut App| {
                if !is_edit_mode {
                    return;
                }
                let Some(editor) = edit_editor
                    .read(cx)
                    .as_ref()
                    .and_then(|weak| weak.upgrade())
                else {
                    return;
                };
                let text = new_value.to_string();
                synced_text.write(cx, text.clone());
                editor.update(cx, |editor, cx| {
                    editor.set_text(text, window, cx);
                });
            })
        };

        let step_value = {
            let on_change = self.on_change.clone();
            let get_current_value = get_current_value.clone();
            let update_editor_text = update_editor_text.clone();

            Rc::new(
                move |direction: ValueChangeDirection,
                      modifiers: Modifiers,
                      window: &mut Window,
                      cx: &mut App| {
                    let current_value = get_current_value(cx);
                    let step = get_step(modifiers);
                    let new_value = change_value(current_value, step, direction);

                    update_editor_text(new_value, window, cx);
                    on_change(&new_value, window, cx);
                },
            )
        };

        let set_value = {
            let on_change = self.on_change.clone();
            let update_editor_text = update_editor_text.clone();

            move |raw_value: f64, window: &mut Window, cx: &mut App| {
                let Some(parsed) = a11y_value_to_field_value::<T>(raw_value) else {
                    return;
                };
                let new_value = clamp_value(parsed);
                update_editor_text(new_value, window, cx);
                on_change(&new_value, window, cx);
            }
        };

        let bg_color = cx.theme().colors().surface_background;
        let hover_bg_color = cx.theme().colors().element_hover;

        let border_color = cx.theme().colors().border_variant;
        let focus_border_color = cx.theme().colors().border_focused;

        let base_button = |icon: IconName| {
            h_flex()
                .cursor_pointer()
                .p_1p5()
                .size_full()
                .justify_center()
                .overflow_hidden()
                .border_1()
                .border_color(border_color)
                .bg(bg_color)
                .hover(|s| s.bg(hover_bg_color))
                .focus_visible(|s| s.border_color(focus_border_color).bg(hover_bg_color))
                .child(Icon::new(icon).size(IconSize::Small))
        };

        h_flex()
            .id(self.id.clone())
            .role(Role::SpinButton)
            .when_some(self.aria_label.clone(), |this, label| {
                this.aria_label(label)
            })
            .when_some(self.aria_description.clone(), |this, description| {
                this.aria_description(description)
            })
            .when_some(a11y_numeric_value(&self.value), |this, value| {
                this.aria_numeric_value(value)
            })
            .when_some(a11y_numeric_value(&self.min_value), |this, min| {
                this.aria_min_numeric_value(min)
            })
            .when_some(a11y_numeric_value(&self.max_value), |this, max| {
                this.aria_max_numeric_value(max)
            })
            .when_some(a11y_numeric_value(&self.step), |this, step| {
                this.aria_numeric_value_step(step)
            })
            // Some assistive technology (e.g. Orca via AT-SPI's Value
            // interface) can only set an absolute value, while other screen
            // readers dispatch Increment/Decrement, so support all three.
            .on_a11y_action(AccessibleAction::SetValue, {
                move |data, window, cx| {
                    if let Some(gpui::accesskit::ActionData::NumericValue(value)) = data {
                        set_value(*value, window, cx);
                    }
                }
            })
            .on_a11y_action(AccessibleAction::Increment, {
                let step_value = step_value.clone();
                move |_, window, cx| {
                    step_value(
                        ValueChangeDirection::Increment,
                        Modifiers::default(),
                        window,
                        cx,
                    );
                }
            })
            .on_a11y_action(AccessibleAction::Decrement, {
                let step_value = step_value.clone();
                move |_, window, cx| {
                    step_value(
                        ValueChangeDirection::Decrement,
                        Modifiers::default(),
                        window,
                        cx,
                    );
                }
            })
            .track_focus(&self.focus_handle)
            .gap_1()
            .when_some(self.on_reset, |this, on_reset| {
                this.child(
                    IconButton::new("reset", IconName::RotateCcw)
                        .icon_size(IconSize::Small)
                        .aria_label("Reset to Default")
                        .when_some(self.tab_index, |this, _| this.tab_index(0isize))
                        .on_click(on_reset),
                )
            })
            .child({
                h_flex()
                    .map(|decrement| {
                        let decrement_handler = {
                            let step_value = step_value.clone();

                            move |click: &ClickEvent, window: &mut Window, cx: &mut App| {
                                step_value(
                                    ValueChangeDirection::Decrement,
                                    click.modifiers(),
                                    window,
                                    cx,
                                );
                            }
                        };

                        decrement.child(
                            base_button(IconName::Dash)
                                .id((self.id.clone(), "decrement_button"))
                                .debug_selector(|| "number_field_decrement".into())
                                .role(Role::Button)
                                .aria_label("Decrement")
                                .rounded_tl_sm()
                                .rounded_bl_sm()
                                .when_some(self.tab_index, |this, _| this.tab_index(0isize))
                                .on_click(decrement_handler),
                        )
                    })
                    .child({
                        h_flex()
                            .min_w_16()
                            .w_full()
                            .self_stretch()
                            .border_y_1()
                            .border_color(border_color)
                            .bg(bg_color)
                            .in_focus(|this| this.border_color(focus_border_color))
                            .child(match *self.mode.read(cx) {
                                NumberFieldMode::Read => h_flex()
                                    .px_1()
                                    .flex_1()
                                    .justify_center()
                                    .child(
                                        Label::new((self.format)(&self.value)).color(Color::Muted),
                                    )
                                    .into_any_element(),
                                NumberFieldMode::Edit => {
                                    let expected_text = format!("{}", self.value);

                                    let editor = window.use_state(cx, {
                                        let expected_text = expected_text.clone();
                                        let synced_text = self.synced_text.clone();
                                        let step_value = step_value.clone();

                                        move |window, cx| {
                                            let mut editor = Editor::single_line(window, cx);

                                            editor.set_text_style_refinement(TextStyleRefinement {
                                                color: Some(cx.theme().colors().text),
                                                text_align: Some(TextAlign::Center),
                                                ..Default::default()
                                            });

                                            editor.set_text(expected_text.clone(), window, cx);
                                            synced_text.write(cx, expected_text);

                                            let editor_weak = cx.entity().downgrade();

                                            self.edit_editor.update(cx, |state, _| {
                                                *state = Some(editor_weak.clone());
                                            });

                                            let step_editor = {
                                                let step_value = step_value.clone();
                                                move |direction,
                                                      window: &mut Window,
                                                      cx: &mut App| {
                                                    if let Some(editor) = editor_weak.upgrade()
                                                        && editor.read(cx).text(cx).parse::<T>().is_ok()
                                                    {
                                                        step_value(
                                                            direction,
                                                            window.modifiers(),
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                }
                                            };
                                            editor
                                                .register_action::<MoveUp>({
                                                    let step_editor = step_editor.clone();
                                                    move |_, window, cx| {
                                                        step_editor(ValueChangeDirection::Increment, window, cx);
                                                    }
                                                })
                                                .detach();
                                            editor
                                                .register_action::<MoveDown>(move |_, window, cx| {
                                                    step_editor(ValueChangeDirection::Decrement, window, cx);
                                                })
                                                .detach();

                                            cx.on_focus_out(&editor.focus_handle(cx), window, {
                                                let on_change_state = self.on_change_state.clone();
                                                move |editor, _, window, cx| {
                                                    let text = editor.text(cx);
                                                    if text == *synced_text.read(cx) {
                                                        return;
                                                    }
                                                    let Ok(parsed_value) = text.parse::<T>() else {
                                                        let previous_text = synced_text.read(cx).clone();
                                                        editor.set_text(previous_text, window, cx);
                                                        return;
                                                    };
                                                    let new_value = clamp_value(parsed_value);
                                                    let submitted_text = new_value.to_string();
                                                    synced_text.write(cx, submitted_text.clone());
                                                    if text != submitted_text {
                                                        editor.set_text(submitted_text, window, cx);
                                                    }
                                                    if let Some(on_change) = on_change_state.read(cx).clone() {
                                                        on_change(&new_value, window, cx);
                                                    }
                                                }
                                            })
                                            .detach();

                                            editor
                                        }
                                    });

                                    let focus_handle = editor.focus_handle(cx);
                                    let is_focused = focus_handle.is_focused(window);

                                    // The focus-out callback runs after this render.
                                    // Keep a pending edit intact until the callback submits it.
                                    if !is_focused && *self.pending_writes.read(cx) == 0 {
                                        let current_text = editor.read(cx).text(cx);
                                        if current_text == *self.synced_text.read(cx)
                                            && current_text != expected_text
                                        {
                                            self.synced_text.write(cx, expected_text.clone());
                                            editor.update(cx, |editor, cx| {
                                                editor.set_text(expected_text, window, cx);
                                            });
                                        }
                                    }

                                    let focus_handle = if self.tab_index.is_some() {
                                        focus_handle.tab_index(0isize).tab_stop(true)
                                    } else {
                                        focus_handle
                                    };

                                    h_flex()
                                        .id((self.id.clone(), "editor"))
                                        .role(Role::TextInput)
                                        .when_some(self.aria_label.clone(), |this, label| {
                                            this.aria_label(label)
                                        })
                                        .when_some(
                                            self.aria_description.clone(),
                                            |this, description| this.aria_description(description),
                                        )
                                        .flex_1()
                                        .h_full()
                                        .track_focus(&focus_handle)
                                        .when(is_focused, |this| {
                                            this.border_1()
                                                .border_color(cx.theme().colors().border_focused)
                                        })
                                        .child(editor)
                                        .on_action::<menu::Confirm>({
                                            move |_, window, cx| {
                                                window.blur(cx);
                                            }
                                        })
                                        .into_any_element()
                                }
                            })
                    })
                    .map(|increment| {
                        let increment_handler = {
                            let step_value = step_value.clone();

                            move |click: &ClickEvent, window: &mut Window, cx: &mut App| {
                                step_value(
                                    ValueChangeDirection::Increment,
                                    click.modifiers(),
                                    window,
                                    cx,
                                );
                            }
                        };

                        increment.child(
                            base_button(IconName::Plus)
                                .id((self.id.clone(), "increment_button"))
                                .role(Role::Button)
                                .aria_label("Increment")
                                .rounded_tr_sm()
                                .rounded_br_sm()
                                .when_some(self.tab_index, |this, _| this.tab_index(0isize))
                                .on_click(increment_handler),
                        )
                    })
            })
    }
}

impl Component for NumberField<usize> {
    fn scope() -> ComponentScope {
        ComponentScope::Input
    }

    fn name() -> &'static str {
        "Number Field"
    }

    fn description() -> &'static str {
        "A numeric input element with increment and decrement buttons."
    }

    fn preview(window: &mut Window, cx: &mut App) -> AnyElement {
        let default_ex = window.use_state(cx, |_, _| 100.0);
        let edit_ex = window.use_state(cx, |_, _| 500.0);

        v_flex()
            .gap_6()
            .children(vec![
                single_example(
                    "Button-Only Number Field",
                    NumberField::new("number-field", *default_ex.read(cx), window, cx)
                        .on_change({
                            let default_ex = default_ex.clone();
                            move |value, _, cx| default_ex.write(cx, *value)
                        })
                        .min(1.0)
                        .max(100.0)
                        .into_any_element(),
                ),
                single_example(
                    "Editable Number Field",
                    NumberField::new("editable-number-field", *edit_ex.read(cx), window, cx)
                        .on_change({
                            let edit_ex = edit_ex.clone();
                            move |value, _, cx| edit_ex.write(cx, *value)
                        })
                        .min(100.0)
                        .max(500.0)
                        .mode(NumberFieldMode::Edit, cx)
                        .into_any_element(),
                ),
            ])
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use gpui::{ReadGlobal, TestAppContext};

    use super::*;

    struct DelayedNumberField {
        confirmed: usize,
        writes: Vec<(usize, oneshot::Sender<anyhow::Result<()>>)>,
    }

    impl Render for DelayedNumberField {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let field = NumberField::new("line-length", self.confirmed, window, cx)
                .mode(NumberFieldMode::Edit, cx)
                .on_change_with_completion({
                    let field = cx.weak_entity();
                    move |value, _, cx| {
                        field.update(cx, |field, _| {
                            let (sender, receiver) = oneshot::channel();
                            field.writes.push((*value, sender));
                            receiver
                        })
                    }
                });
            h_flex().w(px(200.)).h(px(40.)).child(field)
        }
    }

    #[gpui::test]
    fn test_number_field_steps_while_writes_are_pending(cx: &mut TestAppContext) {
        let (field, cx) = cx.add_window_view(|window, cx| {
            settings::init(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            window.activate_window();
            DelayedNumberField {
                confirmed: 80,
                writes: Vec::new(),
            }
        });
        let click_minus = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let minus = cx
                .debug_bounds("number_field_decrement")
                .expect("minus button");
            cx.simulate_click(minus.center(), Modifiers::none());
        };
        click_minus(cx);
        click_minus(cx);
        field.read_with(cx, |field, _| {
            assert_eq!(field.confirmed, 80);
            assert_eq!(
                field
                    .writes
                    .iter()
                    .map(|(value, _)| *value)
                    .collect::<Vec<_>>(),
                [79, 78]
            );
        });
        field.update(cx, |field, cx| {
            let (value, sender) = field.writes.remove(0);
            field.confirmed = value;
            sender.send(Ok(())).expect("first save is still pending");
            cx.notify();
        });
        cx.run_until_parked();
        click_minus(cx);
        field.read_with(cx, |field, _| {
            assert_eq!(
                field
                    .writes
                    .iter()
                    .map(|(value, _)| *value)
                    .collect::<Vec<_>>(),
                [78, 77]
            );
        });
        field.update(cx, |field, cx| {
            for (value, sender) in field.writes.drain(..) {
                field.confirmed = value;
                sender.send(Ok(())).expect("save is still pending");
            }
            field.confirmed = 90;
            cx.notify();
        });
        cx.run_until_parked();
        click_minus(cx);
        field.read_with(cx, |field, _| {
            assert_eq!(field.writes.first().map(|(value, _)| *value), Some(89));
        });
        field.update(cx, |field, _| {
            let (_, sender) = field.writes.remove(0);
            sender.send(Ok(())).expect("save is still pending");
        });
    }

    struct OpacityField {
        value: InactiveOpacity,
        submissions: Vec<InactiveOpacity>,
        editor: Option<Entity<Option<WeakEntity<Editor>>>>,
    }

    impl Render for OpacityField {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let field = NumberField::new("opacity", self.value, window, cx)
                .mode(NumberFieldMode::Edit, cx)
                .tab_index(0)
                .on_change(window.listener_for(&cx.entity(), |this, value, _, cx| {
                    this.value = *value;
                    this.submissions.push(*value);
                    cx.notify();
                }));
            self.editor = Some(field.edit_editor.clone());
            field
        }
    }

    #[gpui::test]
    fn test_opacity_field_keeps_manual_edit_after_stepping(cx: &mut TestAppContext) {
        let (field, cx) = cx.add_window_view(|window, cx| {
            settings::init(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            window.activate_window();
            OpacityField {
                value: InactiveOpacity(0.96),
                submissions: Vec::new(),
                editor: None,
            }
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let editor = field.read_with(cx, |field, cx| {
            field
                .editor
                .as_ref()
                .and_then(|editor| editor.read(cx).as_ref()?.upgrade())
                .expect("number field editor is rendered")
        });
        let focus = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                assert!(window.is_window_active());
                editor.focus_handle(cx).focus(window, cx);
                window.draw(cx).clear(cx);
                assert!(editor.focus_handle(cx).is_focused(window));
            });
        };
        let tab = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                window.focus_next(cx);
                assert!(!editor.focus_handle(cx).is_focused(window));
                window.draw(cx).clear(cx);
            });
        };

        focus(cx);
        tab(cx);
        field.read_with(cx, |field, _| assert!(field.submissions.is_empty()));

        focus(cx);
        cx.dispatch_action(MoveDown);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        field.read_with(cx, |field, _| {
            assert_eq!(field.submissions, [InactiveOpacity(0.86)]);
        });
        editor.update_in(cx, |editor, window, cx| editor.set_text("0.96", window, cx));
        tab(cx);

        focus(cx);
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("0.996", window, cx)
        });
        tab(cx);
        field.read_with(cx, |field, cx| {
            assert_eq!(
                field.submissions,
                [
                    InactiveOpacity(0.86),
                    InactiveOpacity(0.96),
                    InactiveOpacity(0.996)
                ]
            );
            let settings = settings::SettingsStore::global(cx)
                .new_text_for_update(
                    r#"{"active_panel_modifiers":{"inactive_opacity":0.96}}"#.into(),
                    |settings| {
                        settings
                            .workspace
                            .active_panel_modifiers
                            .get_or_insert_default()
                            .inactive_opacity = Some(field.value);
                    },
                )
                .expect("save edited opacity");
            let json: serde_json::Value = serde_json::from_str(&settings).expect("settings JSON");
            assert_eq!(json["active_panel_modifiers"]["inactive_opacity"], 0.996);
        });
    }
}
