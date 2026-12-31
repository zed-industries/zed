use super::*;

impl Editor {
    pub fn style(&mut self, cx: &App) -> &EditorStyle {
        match self.style {
            Some(ref style) => style,
            None => {
                let style = self.create_style(cx);
                self.style.insert(style)
            }
        }
    }

    pub fn set_soft_wrap_mode(
        &mut self,
        mode: language_settings::SoftWrap,
        cx: &mut Context<Self>,
    ) {
        self.soft_wrap_mode_override = Some(mode);
        cx.notify();
    }

    pub fn set_hard_wrap(&mut self, hard_wrap: Option<usize>, cx: &mut Context<Self>) {
        self.hard_wrap = hard_wrap;
        cx.notify();
    }

    pub fn set_text_style_refinement(&mut self, style: TextStyleRefinement) {
        self.text_style_refinement = Some(style);
    }

    /// called by the Element so we know what style we were most recently rendered with.
    pub fn set_style(&mut self, style: EditorStyle, window: &mut Window, cx: &mut Context<Self>) {
        // We intentionally do not inform the display map about the minimap style
        // so that wrapping is not recalculated and stays consistent for the editor
        // and its linked minimap.
        if !self.mode.is_minimap() {
            let font = style.text.font();
            let font_size = style.text.font_size.to_pixels(window.rem_size());
            let display_map = self
                .placeholder_display_map
                .as_ref()
                .filter(|_| self.is_empty(cx))
                .unwrap_or(&self.display_map);

            if display_map.update(cx, |map, cx| map.set_font(font, font_size, cx)) {
                self.inlay_hint_visibility_changed(cx);
            }
        }
        self.style = Some(style);
    }

    pub fn set_soft_wrap(&mut self) {
        self.soft_wrap_mode_override = Some(language_settings::SoftWrap::EditorWidth)
    }

    pub fn set_show_wrap_guides(&mut self, show_wrap_guides: bool, cx: &mut Context<Self>) {
        self.show_wrap_guides = Some(show_wrap_guides);
        cx.notify();
    }

    pub fn set_show_indent_guides(&mut self, show_indent_guides: bool, cx: &mut Context<Self>) {
        self.show_indent_guides = Some(show_indent_guides);
        cx.notify();
    }

    pub fn toggle_line_numbers(
        &mut self,
        _: &ToggleLineNumbers,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let configured = EditorSettings::get_global(cx).gutter.line_numbers;
        let mut visibility = cx
            .try_global::<LineNumberOverride>()
            .map_or_else(|| Visibility::new(configured), |value| value.0);
        visibility.toggle(cx);
        cx.set_global(LineNumberOverride(visibility));
        cx.refresh_windows();
    }

    pub fn line_numbers_enabled(&self, cx: &App) -> bool {
        self.show_line_numbers
            .or_else(|| {
                cx.try_global::<LineNumberOverride>()
                    .map(|visibility| visibility.0.visible())
            })
            .unwrap_or_else(|| EditorSettings::get_global(cx).gutter.line_numbers)
    }

    pub fn relative_line_numbers(&self, cx: &App) -> RelativeLineNumbers {
        match (
            self.use_relative_line_numbers,
            EditorSettings::get_global(cx).relative_line_numbers,
        ) {
            (None, setting) => setting,
            (Some(false), _) => RelativeLineNumbers::Disabled,
            (Some(true), RelativeLineNumbers::Wrapped) => RelativeLineNumbers::Wrapped,
            (Some(true), _) => RelativeLineNumbers::Enabled,
        }
    }

    pub fn set_relative_line_number(&mut self, is_relative: Option<bool>, cx: &mut Context<Self>) {
        self.use_relative_line_numbers = is_relative;
        cx.notify();
    }

    pub fn set_show_gutter(&mut self, show_gutter: bool, cx: &mut Context<Self>) {
        self.show_gutter = show_gutter;
        cx.notify();
    }

    pub fn set_show_vertical_scrollbar(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_scrollbars.vertical = show;
        cx.notify();
    }

    pub fn set_minimap_visibility(
        &mut self,
        minimap_visibility: MinimapVisibility,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let visibility = match minimap_visibility {
            MinimapVisibility::Disabled => None,
            MinimapVisibility::Enabled {
                setting_configuration,
                toggle_override,
            } => {
                let mut visibility = Visibility::new(setting_configuration);
                visibility.manual = toggle_override.then_some(!setting_configuration);
                Some(visibility)
            }
        };
        self.update_minimap_visibility(visibility, window, cx);
    }

    pub(super) fn update_minimap_visibility(
        &mut self,
        visibility: Option<Visibility>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.minimap_visibility != visibility {
            if visibility.is_some_and(Visibility::visible) && self.minimap.is_none() {
                let minimap_settings = EditorSettings::get_global(cx).minimap;
                self.minimap =
                    self.create_minimap(minimap_settings.with_show_override(), window, cx);
            }
            self.minimap_visibility = visibility;
            cx.notify();
        }
    }

    pub fn breadcrumbs_visible(&self) -> bool {
        self.breadcrumbs_visibility.visible()
    }

    pub fn toggle_breadcrumb(
        &mut self,
        _: &ToggleBreadcrumb,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.breadcrumbs_visibility.toggle(cx);
        cx.emit(EditorEvent::BreadcrumbsChanged);
        cx.notify();
    }

    pub fn disable_scrollbars_and_minimap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_show_scrollbars(false, cx);
        self.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
    }

    pub fn hide_minimap_by_default(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut visibility) = self.minimap_visibility {
            visibility.preview = None;
            visibility.manual = (visibility.configured
                || cx.global::<SettingsStore>().is_previewing_profile())
            .then_some(false);
            self.update_minimap_visibility(Some(visibility), window, cx);
        }
    }

    /// Normally the text in full mode and auto height editors is padded on the
    /// left side by roughly half a character width for improved hit testing.
    ///
    /// Use this method to disable this for cases where this is not wanted (e.g.
    /// if you want to align the editor text with some other text above or below)
    /// or if you want to add this padding to single-line editors.
    pub fn set_offset_content(&mut self, offset_content: bool, cx: &mut Context<Self>) {
        self.offset_content = offset_content;
        cx.notify();
    }

    pub fn set_show_line_numbers(&mut self, show_line_numbers: bool, cx: &mut Context<Self>) {
        self.show_line_numbers = Some(show_line_numbers);
        cx.notify();
    }

    pub fn disable_expand_excerpt_buttons(&mut self, cx: &mut Context<Self>) {
        self.disable_expand_excerpt_buttons = true;
        cx.notify();
    }

    pub fn set_show_git_diff_gutter(&mut self, show_git_diff_gutter: bool, cx: &mut Context<Self>) {
        self.show_git_diff_gutter = Some(show_git_diff_gutter);
        cx.notify();
    }

    pub fn set_allow_git_diff_scrollbar_markers(&mut self, allow: bool, cx: &mut Context<Self>) {
        if self.allow_git_diff_scrollbar_markers != allow {
            self.allow_git_diff_scrollbar_markers = allow;
            self.scrollbar_marker_state.dirty = true;
            self.scrollbar_marker_state.markers = Default::default();
            self.scrollbar_marker_state.pending_refresh = None;
            cx.notify();
        }
    }

    pub fn set_show_code_actions(&mut self, show_code_actions: bool, cx: &mut Context<Self>) {
        self.show_code_actions = Some(show_code_actions);
        cx.notify();
    }

    pub fn set_show_runnables(&mut self, show_runnables: bool, cx: &mut Context<Self>) {
        self.show_runnables = Some(show_runnables);
        cx.notify();
    }

    pub fn set_show_breakpoints(&mut self, show_breakpoints: bool, cx: &mut Context<Self>) {
        self.show_breakpoints = Some(show_breakpoints);
        cx.notify();
    }

    pub fn set_show_diff_review_button(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_diff_review_button = show;
        cx.notify();
    }

    fn set_show_scrollbars(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_scrollbars = ScrollbarAxes {
            horizontal: show,
            vertical: show,
        };
        cx.notify();
    }

    pub(super) fn wrap_guides(&self, cx: &App) -> SmallVec<[(usize, bool); 2]> {
        let mut wrap_guides = smallvec![];

        if self.show_wrap_guides == Some(false) {
            return wrap_guides;
        }

        let settings = self.buffer.read(cx).language_settings(cx);
        if settings.show_wrap_guides {
            match self.soft_wrap_mode(cx) {
                SoftWrap::Bounded(soft_wrap) => {
                    wrap_guides.push((soft_wrap as usize, true));
                }
                SoftWrap::GitDiff | SoftWrap::None | SoftWrap::EditorWidth => {}
            }
            wrap_guides.extend(settings.wrap_guides.iter().map(|guide| (*guide, false)))
        }

        wrap_guides
    }

    pub(super) fn soft_wrap_indent(&self, cx: &App) -> SoftWrapIndent {
        self.buffer.read(cx).language_settings(cx).soft_wrap_indent
    }

    pub fn soft_wrap_mode(&self, cx: &App) -> SoftWrap {
        let settings = self.buffer.read(cx).language_settings(cx);
        let mode = self.soft_wrap_mode_override.unwrap_or(settings.soft_wrap);
        match mode {
            language_settings::SoftWrap::PreferLine | language_settings::SoftWrap::None => {
                SoftWrap::None
            }
            language_settings::SoftWrap::EditorWidth => SoftWrap::EditorWidth,
            language_settings::SoftWrap::Bounded => {
                SoftWrap::Bounded(settings.preferred_line_length)
            }
        }
    }

    // Called by the element. This method is not designed to be called outside of the editor
    // element's layout code because it does not notify when rewrapping is computed synchronously.
    pub(super) fn set_wrap_width(&mut self, width: Option<Pixels>, cx: &mut Context<Self>) -> bool {
        let indent = self.soft_wrap_indent(cx);
        let changed = if self.is_empty(cx) {
            self.placeholder_display_map
                .as_ref()
                .map_or(false, |display_map| {
                    display_map.update(cx, |map, cx| {
                        let wrap_width_changed = map.set_wrap_width(width, cx);
                        let indent_changed = map.set_soft_wrap_indent(indent, cx);
                        wrap_width_changed || indent_changed
                    })
                })
        } else {
            self.display_map.update(cx, |map, cx| {
                let wrap_width_changed = map.set_wrap_width(width, cx);
                let indent_changed = map.set_soft_wrap_indent(indent, cx);
                wrap_width_changed || indent_changed
            })
        };
        if changed {
            self.inlay_hint_visibility_changed(cx);
        }
        changed
    }

    pub fn toggle_soft_wrap(&mut self, _: &ToggleSoftWrap, _: &mut Window, cx: &mut Context<Self>) {
        if self.soft_wrap_mode_override.is_some() {
            self.soft_wrap_mode_override.take();
        } else {
            let soft_wrap = match self.soft_wrap_mode(cx) {
                SoftWrap::GitDiff => return,
                SoftWrap::None => language_settings::SoftWrap::EditorWidth,
                SoftWrap::EditorWidth | SoftWrap::Bounded(_) => language_settings::SoftWrap::None,
            };
            self.soft_wrap_mode_override = Some(soft_wrap);
        }
        cx.notify();
    }

    pub(super) fn toggle_tab_bar(
        &mut self,
        _: &ToggleTabBar,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace() else {
            return;
        };
        let fs = workspace.read(cx).app_state().fs.clone();
        let current_show = TabBarSettings::get_global(cx).show;
        update_settings_file(fs, cx, move |setting, _| {
            setting.tab_bar.get_or_insert_default().show = Some(!current_show);
        });
    }

    pub(super) fn toggle_indent_guides(
        &mut self,
        _: &ToggleIndentGuides,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let currently_enabled = self.should_show_indent_guides().unwrap_or_else(|| {
            self.buffer
                .read(cx)
                .language_settings(cx)
                .indent_guides
                .enabled
        });
        self.show_indent_guides = Some(!currently_enabled);
        cx.notify();
    }

    pub(super) fn should_show_indent_guides(&self) -> Option<bool> {
        self.show_indent_guides
    }

    pub(super) fn toggle_relative_line_numbers(
        &mut self,
        _: &ToggleRelativeLineNumbers,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_relative = self.relative_line_numbers(cx);
        self.set_relative_line_number(Some(!is_relative.enabled()), cx)
    }

    pub(super) fn set_number_deleted_lines(&mut self, number: bool, cx: &mut Context<Self>) {
        self.number_deleted_lines = number;
        cx.notify();
    }

    pub fn set_delegate_open_excerpts(&mut self, delegate: bool) {
        self.delegate_open_excerpts = delegate;
    }

    pub(super) fn set_delegate_expand_excerpts(&mut self, delegate: bool) {
        self.delegate_expand_excerpts = delegate;
    }

    pub(super) fn set_on_local_selections_changed(
        &mut self,
        callback: Option<Box<dyn Fn(Point, &mut Window, &mut Context<Self>) + 'static>>,
    ) {
        self.on_local_selections_changed = callback;
    }

    pub(super) fn set_suppress_selection_callback(&mut self, suppress: bool) {
        self.suppress_selection_callback = suppress;
    }
}
