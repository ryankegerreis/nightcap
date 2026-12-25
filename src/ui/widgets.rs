//! Progress ring, segmented control, toggles, grouped rows, steppers, and round buttons.

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Id, Layout, Margin, Pos2, Rect, Response,
    Sense, Shape, Stroke, StrokeKind, TextEdit, Ui, Vec2, pos2, vec2,
};

use super::theme::{self, ThemeTokens};

const RING_STROKE: f32 = 6.0;
const TOGGLE_W: f32 = 32.0;
const TOGGLE_H: f32 = 19.0;
const ANIM_FAST: f32 = 0.15;

pub enum RoundRole {
    Neutral,
    Accent,
}

#[derive(Clone, Copy)]
pub enum MeterKind {
    Brightness,
    Volume,
}

pub struct Choice<'a, T> {
    pub label: &'a str,
    pub value: T,
    pub enabled: bool,
}

/// Full-width inset grouped list. Rows stack with hairline separators.
pub struct InsetGroup<'a> {
    ui: &'a mut Ui,
    index: u32,
}

pub(super) enum ToggleLayout<'a> {
    Single,
    Wrapped,
    Captioned(&'a str),
}

impl InsetGroup<'_> {
    pub(super) fn toggle_row(
        &mut self,
        id: Id,
        label: &str,
        value: &mut bool,
        layout: ToggleLayout<'_>,
    ) {
        self.row(true, |ui| {
            let left = |ui: &mut Ui| match layout {
                ToggleLayout::Captioned(subtitle) => title_and_caption(ui, label, subtitle),
                _ => body(ui, label),
            };
            let right = |ui: &mut Ui| {
                if toggle(ui, id, *value, label).clicked() {
                    *value = !*value;
                }
            };
            match layout {
                ToggleLayout::Single => split(ui, left, right),
                ToggleLayout::Wrapped | ToggleLayout::Captioned(_) => {
                    split_stacked(ui, left, right)
                }
            }
        });
    }

    pub fn show(ui: &mut Ui, id_salt: &str, add: impl FnOnce(&mut InsetGroup<'_>)) {
        ui.push_id(id_salt, |ui| {
            let tokens = theme::tokens(ui.ctx());
            let width = ui.available_width();
            egui::Frame::NONE
                .fill(tokens.group)
                .stroke(Stroke::new(1.0, tokens.group_edge))
                .corner_radius(CornerRadius::same(9))
                .show(ui, |ui| {
                    ui.set_min_width(width);
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    let mut group = InsetGroup { ui, index: 0 };
                    add(&mut group);
                });
        });
    }

    /// `enabled` fades the row and blocks input, matching a dependent settings row.
    pub fn row(&mut self, enabled: bool, add: impl FnOnce(&mut Ui)) {
        let index = self.index;
        self.index += 1;
        let id = self.ui.id().with(("nightcap-row", index));
        let fade = self.ui.ctx().animate_bool_with_time(id, enabled, ANIM_FAST);
        let opacity = 0.4 + 0.6 * fade;
        self.ui.scope(|ui| {
            ui.visuals_mut().disabled_alpha = 1.0;
            ui.set_opacity(opacity);
            if !enabled {
                ui.disable();
            }
            if index > 0 {
                let tokens = theme::tokens(ui.ctx());
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                ui.painter().hline(
                    rect.x_range(),
                    rect.center().y,
                    Stroke::new(1.0, tokens.separator),
                );
            }
            ui.spacing_mut().item_spacing = vec2(8.0, 1.0);
            egui::Frame::NONE
                .inner_margin(Margin::symmetric(12, 7))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.set_min_height(26.0);
                    add(ui);
                });
        });
    }
}

/// One-line label on the left, control on the right.
pub fn split(ui: &mut Ui, left: impl FnOnce(&mut Ui), right: impl FnOnce(&mut Ui)) {
    // Content box is 26px; the row's 7px vertical padding makes a 40px row.
    split_height(ui, 26.0, left, right);
}

/// Title plus caption on the left. Taller clip so the second line is not cut off.
pub fn split_stacked(ui: &mut Ui, left: impl FnOnce(&mut Ui), right: impl FnOnce(&mut Ui)) {
    split_height(ui, 36.0, left, right);
}

fn split_height(
    ui: &mut Ui,
    content_height: f32,
    left: impl FnOnce(&mut Ui),
    right: impl FnOnce(&mut Ui),
) {
    let width = ui.available_width();
    // `horizontal` clips to `interact_size.y`. A right-to-left layout on the
    // parent would otherwise stretch to the rest of the scroll view.
    ui.spacing_mut().interact_size.y = content_height;
    ui.horizontal(|ui| {
        ui.set_min_width(width);
        ui.spacing_mut().item_spacing.x = 12.0;
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            right(ui);
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                left(ui);
            });
        });
    });
}

pub fn body(ui: &mut Ui, text: &str) {
    let color = theme::tokens(ui.ctx()).label;
    ui.label(egui::RichText::new(text).size(13.0).color(color));
}

pub fn caption(ui: &mut Ui, text: &str) {
    let color = theme::tokens(ui.ctx()).label_secondary;
    ui.label(egui::RichText::new(text).size(11.0).color(color));
}

pub fn title_and_caption(ui: &mut Ui, title: &str, subtitle: &str) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        body(ui, title);
        caption(ui, subtitle);
    });
}

fn paint_focus(ui: &Ui, response: &Response, rect: Rect, radius: u8) {
    if response.has_focus() {
        let outline = rect.expand(2.0);
        if response.gained_focus() {
            ui.scroll_to_rect(outline.expand(2.0), None);
        }
        ui.painter().rect_stroke(
            outline,
            CornerRadius::same(radius + 2),
            Stroke::new(2.0, theme::tokens(ui.ctx()).accent),
            StrokeKind::Middle,
        );
    }
}

pub fn toggle(ui: &mut Ui, id: Id, on: bool, label: &str) -> Response {
    let tokens = theme::tokens(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(vec2(TOGGLE_W, TOGGLE_H), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), on, label)
    });
    let t = ui.ctx().animate_bool_with_time(id, on, ANIM_FAST);
    let bg = tokens.fill_strong.lerp_to_gamma(tokens.accent, t);
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(10), bg);
    let travel = TOGGLE_W - 16.0 - 3.0;
    let knob_center = pos2(rect.left() + 1.5 + 8.0 + travel * t, rect.center().y);
    painter.circle_filled(
        knob_center + vec2(0.0, 0.6),
        8.0,
        Color32::from_black_alpha(36),
    );
    painter.circle_filled(knob_center, 8.0, tokens.knob);
    painter.circle_stroke(
        knob_center,
        8.0,
        Stroke::new(0.5, Color32::from_black_alpha(20)),
    );
    paint_focus(ui, &response, rect, 10);
    response
}

/// Borderless accent-colored text button, like a macOS inline link button.
pub fn text_button(ui: &mut Ui, id: Id, label: &str, enabled: bool) -> Response {
    let tokens = theme::tokens(ui.ctx());
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::proportional(13.0),
        Color32::PLACEHOLDER,
    );
    let (rect, _) = ui.allocate_exact_size(galley.size() + vec2(4.0, 6.0), Sense::hover());
    let response = ui.interact(
        rect,
        id,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled && ui.is_enabled(), label)
    });
    let color = if !enabled {
        tokens.label_tertiary
    } else if response.is_pointer_button_down_on() {
        tokens.accent.gamma_multiply(0.7)
    } else {
        tokens.accent
    };
    ui.painter()
        .galley(rect.center() - galley.size() * 0.5, galley, color);
    paint_focus(ui, &response, rect, 5);
    response
}

pub fn paint_progress_ring(ui: &Ui, _id: Id, rect: Rect, progress: f32) {
    let tokens = theme::tokens(ui.ctx());
    // Timer progress changes every tick. Animating each change would repaint at
    // display refresh rate throughout the countdown instead of four times/sec.
    let shown = progress.clamp(0.0, 1.0);
    let center = rect.center();
    let radius = rect.width().min(rect.height()) * 0.5 - RING_STROKE * 0.5 - 1.0;
    let painter = ui.painter();
    painter.circle_stroke(center, radius, Stroke::new(RING_STROKE, tokens.fill));
    if shown >= 0.999 {
        painter.circle_stroke(center, radius, Stroke::new(RING_STROKE, tokens.accent));
        return;
    }
    if shown <= 0.001 {
        return;
    }
    let start = -std::f32::consts::FRAC_PI_2 + (1.0 - shown) * std::f32::consts::TAU;
    let sweep = shown * std::f32::consts::TAU;
    let points = arc_points(center, radius, start, sweep);
    let (first, last) = (points[0], points[points.len() - 1]);
    painter.line(points, Stroke::new(RING_STROKE, tokens.accent));
    let cap = RING_STROKE * 0.5;
    painter.circle_filled(first, cap, tokens.accent);
    painter.circle_filled(last, cap, tokens.accent);
}

/// Fixed-width digit cells so the countdown does not jitter as digits change.
pub fn paint_tabular_time(ui: &Ui, center: Pos2, text: &str, size: f32, color: Color32) -> Rect {
    let font = FontId::new(size, egui::FontFamily::Name("countdown".into()));
    let digit_width = ui.fonts_mut(|fonts| {
        ('0'..='9')
            .map(|digit| fonts.glyph_width(&font, digit))
            .fold(0.0_f32, f32::max)
    });
    let mut widths = Vec::with_capacity(text.chars().count());
    let mut total = 0.0;
    for ch in text.chars() {
        let width = if ch.is_ascii_digit() {
            digit_width
        } else {
            ui.fonts_mut(|fonts| fonts.glyph_width(&font, ch))
        };
        widths.push(width);
        total += width;
    }
    let height = size;
    let mut x = center.x - total * 0.5;
    let painter = ui.painter();
    for (ch, width) in text.chars().zip(widths) {
        painter.text(
            pos2(x + width * 0.5, center.y),
            Align2::CENTER_CENTER,
            ch.to_string(),
            font.clone(),
            color,
        );
        x += width;
    }
    let rect = Rect::from_center_size(center, vec2(total, height));
    ui.interact(rect, Id::new("nightcap-countdown"), Sense::hover())
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, ui.is_enabled(), text));
    rect
}

pub fn paint_moon(painter: &egui::Painter, center: Pos2, color: Color32, background: Color32) {
    let radius = 5.6;
    painter.circle_filled(center, radius, color);
    painter.circle_filled(center + vec2(3.1, -0.7), 4.7, background);
}

pub fn round_button(
    ui: &mut Ui,
    rect: Rect,
    id: Id,
    label: &str,
    role: RoundRole,
    enabled: bool,
) -> Response {
    let tokens = theme::tokens(ui.ctx());
    let response = ui.interact(
        rect,
        id,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled && ui.is_enabled(), label)
    });
    let pressed = enabled && response.is_pointer_button_down_on();
    let press = ui
        .ctx()
        .animate_bool_with_time(id.with("press"), pressed, 0.08);
    let (fill, text) = match role {
        RoundRole::Neutral => (tokens.fill_strong, tokens.label),
        RoundRole::Accent => (tokens.accent_tint, tokens.accent),
    };
    let mut fill = fill.lerp_to_gamma(fill.gamma_multiply(0.82), press);
    let mut text = text;
    if !enabled {
        fill = fill.gamma_multiply(0.4);
        text = text.gamma_multiply(0.4);
    }
    let painter = ui.painter();
    painter.circle_filled(rect.center(), rect.width() * 0.5, fill);
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(13.0),
        text,
    );
    paint_focus(ui, &response, rect, 31);
    response
}

pub fn segmented(
    ui: &mut Ui,
    id: Id,
    labels: &[&str],
    selected: usize,
    enabled: bool,
) -> Option<usize> {
    let mut clicked = None;
    ui.scope(|ui| {
        if !enabled {
            ui.visuals_mut().disabled_alpha = 1.0;
            ui.set_opacity(0.45);
            ui.disable();
        }
        let tokens = theme::tokens(ui.ctx());
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(7), tokens.fill);
        let inner = rect.shrink(2.0);
        let count = labels.len().max(1) as f32;
        let cell = inner.width() / count;
        let index = ui.ctx().animate_value_with_time(
            id.with("pill"),
            selected.min(labels.len().saturating_sub(1)) as f32,
            ANIM_FAST,
        );
        let pill = Rect::from_min_size(
            pos2(inner.left() + index * cell, inner.top()),
            vec2(cell, inner.height()),
        );
        painter.rect_filled(
            pill.translate(vec2(0.0, 1.0)),
            CornerRadius::same(5),
            Color32::from_black_alpha(28),
        );
        ui.painter().rect(
            pill,
            CornerRadius::same(5),
            tokens.segment_selected,
            Stroke::new(0.5, Color32::from_black_alpha(20)),
            StrokeKind::Inside,
        );
        for (i, label) in labels.iter().enumerate() {
            let cell_rect = Rect::from_min_size(
                pos2(inner.left() + i as f32 * cell, inner.top()),
                vec2(cell, inner.height()),
            );
            let response = ui.interact(cell_rect, id.with(i), Sense::click());
            response.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::RadioButton,
                    ui.is_enabled(),
                    i == selected,
                    *label,
                )
            });
            ui.painter().text(
                cell_rect.center(),
                Align2::CENTER_CENTER,
                *label,
                FontId::proportional(12.0),
                tokens.label,
            );
            paint_focus(ui, &response, cell_rect, 5);
            if response.clicked() {
                clicked = Some(i);
            }
        }
    });
    clicked
}

pub fn popup_select<T: Copy + PartialEq>(
    ui: &mut Ui,
    id: Id,
    current_label: &str,
    current: T,
    choices: &[Choice<'_, T>],
) -> Option<T> {
    let tokens = theme::tokens(ui.ctx());
    let font = FontId::proportional(13.0);
    let text_width = ui.fonts_mut(|fonts| {
        fonts
            .layout_no_wrap(
                current_label.to_owned(),
                font.clone(),
                tokens.label_secondary,
            )
            .size()
            .x
    });
    let width = text_width + 8.0 + 14.0 + 8.0;
    let (rect, response) = ui.allocate_exact_size(vec2(width.max(72.0), 24.0), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::ComboBox, ui.is_enabled(), current_label)
    });
    let open = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&response));
    let hover =
        ui.ctx()
            .animate_bool_with_time(id.with("hover"), response.hovered() || open, ANIM_FAST);
    let painter = ui.painter();
    if hover > 0.01 {
        painter.rect_filled(
            rect,
            CornerRadius::same(5),
            tokens.fill.gamma_multiply(hover),
        );
    }
    painter.text(
        pos2(rect.left() + 8.0, rect.center().y),
        Align2::LEFT_CENTER,
        current_label,
        font,
        tokens.label_secondary,
    );
    paint_up_down(
        painter,
        pos2(rect.right() - 10.0, rect.center().y),
        tokens.label_secondary,
    );

    paint_focus(ui, &response, rect, 5);
    let mut picked = None;
    egui::Popup::menu(&response)
        .align(egui::RectAlign::BOTTOM_END)
        .gap(4.0)
        .width(196.0)
        .frame(popup_frame(&tokens))
        .show(|ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 1.0);
            ui.set_min_width(176.0);
            for choice in choices {
                let item = menu_item(ui, choice.label, choice.value == current, choice.enabled);
                if item.clicked() {
                    picked = Some(choice.value);
                    ui.close();
                }
            }
        });
    picked
}

fn menu_item(ui: &mut Ui, label: &str, selected: bool, enabled: bool) -> Response {
    let tokens = theme::tokens(ui.ctx());
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(
        vec2(width, 24.0),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::RadioButton,
            enabled && ui.is_enabled(),
            selected,
            label,
        )
    });
    let hover = ui
        .ctx()
        .animate_bool_with_time(response.id, response.hovered() && enabled, 0.08);
    let painter = ui.painter();
    if hover > 0.01 {
        painter.rect_filled(
            rect,
            CornerRadius::same(5),
            tokens.accent.gamma_multiply(hover),
        );
    } else if selected {
        painter.rect_filled(rect, CornerRadius::same(5), tokens.accent_tint);
    }
    let color = if !enabled {
        tokens.label_tertiary
    } else if hover > 0.6 {
        Color32::WHITE
    } else if selected {
        tokens.accent
    } else {
        tokens.label
    };
    painter.text(
        pos2(rect.left() + 8.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.0),
        color,
    );
    paint_focus(ui, &response, rect, 5);
    response
}

fn popup_frame(tokens: &ThemeTokens) -> egui::Frame {
    egui::Frame::NONE
        .fill(tokens.menu)
        .stroke(Stroke::new(1.0, tokens.group_edge))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::same(5))
        .shadow(egui::Shadow {
            offset: [0, 8],
            blur: 24,
            spread: 0,
            color: Color32::from_black_alpha(if tokens.dark { 100 } else { 48 }),
        })
}

/// Commit the text before an action drawn earlier in the frame consumes the value.
pub fn commit_stepper(
    ctx: &egui::Context,
    id: Id,
    value: &mut u32,
    range: std::ops::RangeInclusive<u32>,
) -> bool {
    let text_id = id.with("text");
    let text = ctx.data(|data| data.get_temp::<String>(text_id));
    let next = text
        .and_then(|text| text.trim().parse::<u32>().ok())
        .unwrap_or(*value)
        .clamp(*range.start(), *range.end());
    let changed = *value != next;
    *value = next;
    ctx.data_mut(|data| data.insert_temp(text_id, value.to_string()));
    changed
}

/// Minutes field with stepper buttons. Commits typed text when focus leaves.
pub fn stepper(ui: &mut Ui, id: Id, value: &mut u32, range: std::ops::RangeInclusive<u32>) -> bool {
    let tokens = theme::tokens(ui.ctx());
    let mut changed = false;
    // Parent rows are right-to-left; keep the field, unit, and stepper in reading order.
    ui.allocate_ui_with_layout(
        vec2(130.0, 22.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            style_stepper_field(ui, &tokens);
            let text_id = id.with("text");
            let mut text = ui
                .data(|data| data.get_temp::<String>(text_id))
                .unwrap_or_else(|| value.to_string());
            let response = TextEdit::singleline(&mut text)
                .id(text_id)
                .desired_width(52.0)
                .horizontal_align(Align::Max)
                .font(FontId::proportional(13.0))
                .margin(Margin::symmetric(6, 2))
                .char_limit(3)
                .show(ui)
                .response;
            if response.lost_focus()
                || (response.has_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)))
            {
                let parsed = text.trim().parse::<u32>().unwrap_or(*value);
                let next = parsed.clamp(*range.start(), *range.end());
                if next != *value {
                    *value = next;
                    changed = true;
                }
                text = value.to_string();
            }
            if !response.has_focus() {
                text = value.to_string();
            }
            ui.data_mut(|data| data.insert_temp(text_id, text));
            caption(ui, "min");
            let (up, down) = step_pair(ui, id.with("steps"));
            if up {
                *value = value.saturating_add(1).min(*range.end());
                ui.data_mut(|data| data.insert_temp(text_id, value.to_string()));
                changed = true;
            } else if down {
                *value = value.saturating_sub(1).max(*range.start());
                ui.data_mut(|data| data.insert_temp(text_id, value.to_string()));
                changed = true;
            }
        },
    );
    changed
}

fn style_stepper_field(ui: &mut Ui, tokens: &ThemeTokens) {
    let visuals = ui.visuals_mut();
    visuals.extreme_bg_color = tokens.field;
    visuals.text_edit_bg_color = Some(tokens.field);
    visuals.widgets.inactive.bg_stroke = Stroke::new(0.5, tokens.label_tertiary);
    visuals.widgets.hovered.bg_stroke = Stroke::new(0.5, tokens.label_tertiary);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, tokens.accent);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(5);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(5);
    visuals.widgets.active.corner_radius = CornerRadius::same(5);
}

fn step_pair(ui: &mut Ui, id: Id) -> (bool, bool) {
    let tokens = theme::tokens(ui.ctx());
    let (rect, _) = ui.allocate_exact_size(vec2(15.0, 22.0), Sense::hover());
    ui.painter().rect(
        rect,
        CornerRadius::same(5),
        tokens.field,
        Stroke::new(0.5, tokens.label_tertiary),
        StrokeKind::Inside,
    );
    let up = Rect::from_min_size(rect.min, vec2(rect.width(), rect.height() * 0.5));
    let down = Rect::from_min_max(pos2(rect.left(), up.bottom()), rect.max);
    ui.painter().hline(
        up.x_range().shrink(1.0),
        up.bottom(),
        Stroke::new(0.5, tokens.separator),
    );
    let up_response = ui.interact(up, id.with("up"), Sense::click());
    let down_response = ui.interact(down, id.with("down"), Sense::click());
    up_response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            "Increase minutes",
        )
    });
    down_response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            "Decrease minutes",
        )
    });
    let painter = ui.painter();
    if up_response.is_pointer_button_down_on() {
        painter.rect_filled(up, CornerRadius::ZERO, tokens.fill_strong);
    }
    if down_response.is_pointer_button_down_on() {
        painter.rect_filled(down, CornerRadius::ZERO, tokens.fill_strong);
    }
    paint_chevron(
        painter,
        up.center() + vec2(0.0, 1.0),
        true,
        tokens.label_secondary,
    );
    paint_chevron(
        painter,
        down.center() + vec2(0.0, -1.0),
        false,
        tokens.label_secondary,
    );
    paint_focus(ui, &up_response, up, 3);
    paint_focus(ui, &down_response, down, 3);
    (up_response.clicked(), down_response.clicked())
}

pub fn meter_slider(ui: &mut Ui, id: Id, value: &mut u8, kind: MeterKind) -> bool {
    let tokens = theme::tokens(ui.ctx());
    let mut changed = false;
    // The row places this control with a right-to-left layout. Force left-to-right
    // so the small icon, track, large icon, and percent stay in that order.
    let width = 13.0 + 8.0 + 150.0 + 8.0 + 17.0 + 8.0 + 34.0;
    ui.allocate_ui_with_layout(
        vec2(width, 22.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            paint_meter_icon(ui, kind, false);
            let label = match kind {
                MeterKind::Brightness => "Dim to",
                MeterKind::Volume => "Lower to",
            };
            changed = slider_track(ui, id, value, label, 0..=90, 5);
            paint_meter_icon(ui, kind, true);
            let percent = format!("{value}%");
            let (rect, _) = ui.allocate_exact_size(vec2(34.0, 18.0), Sense::hover());
            ui.painter().text(
                rect.right_center(),
                Align2::RIGHT_CENTER,
                percent,
                FontId::proportional(13.0),
                tokens.label_secondary,
            );
        },
    );
    changed
}

fn slider_track(
    ui: &mut Ui,
    id: Id,
    value: &mut u8,
    label: &str,
    range: std::ops::RangeInclusive<u8>,
    step: u8,
) -> bool {
    let min = *range.start();
    let max = *range.end();
    let tokens = theme::tokens(ui.ctx());
    let (_, rect) = ui.allocate_space(vec2(150.0, 22.0));
    let mut response = ui.interact(rect, id, Sense::click_and_drag());
    if response.clicked() || response.dragged() {
        response.request_focus();
    }
    let mut changed = false;
    if let Some(pointer) = response.interact_pointer_pos() {
        let t = ((pointer.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
        let raw = f32::from(min) + t * f32::from(max - min);
        let stepped = ((raw / f32::from(step)).round() as u8).saturating_mul(step);
        let next = stepped.clamp(min, max);
        if next != *value {
            *value = next;
            changed = true;
        }
    }
    if response.enabled() {
        use egui::accesskit::{Action, ActionData};
        let mut next = *value;
        let focused = response.has_focus();
        if focused {
            ui.memory_mut(|memory| {
                memory.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        ..Default::default()
                    },
                )
            });
        }
        ui.input(|input| {
            let mut increments =
                input.num_accesskit_action_requests(response.id, Action::Increment);
            let mut decrements =
                input.num_accesskit_action_requests(response.id, Action::Decrement);
            if focused {
                increments += input.num_presses(egui::Key::ArrowRight);
                decrements += input.num_presses(egui::Key::ArrowLeft);
            }
            // Imported targets may exceed the slider's maximum until the user edits them.
            if (increments > decrements && next < max) || (decrements > increments && next > min) {
                next = (i64::from(next) + (increments as i64 - decrements as i64) * i64::from(step))
                    .clamp(i64::from(min), i64::from(max)) as u8;
            }
            for request in input.accesskit_action_requests(response.id, Action::SetValue) {
                if let Some(ActionData::NumericValue(requested)) = request.data
                    && requested.is_finite()
                {
                    next = ((requested / f64::from(step)).round() * f64::from(step))
                        .clamp(f64::from(min), f64::from(max)) as u8;
                }
            }
        });
        if next != *value {
            *value = next;
            changed = true;
        }
    }
    if changed {
        response.mark_changed();
    }
    response.widget_info(|| egui::WidgetInfo::slider(ui.is_enabled(), f64::from(*value), label));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        use egui::accesskit::Action;
        node.set_min_numeric_value(f64::from(min));
        node.set_max_numeric_value(f64::from(max.max(*value)));
        node.set_numeric_value_step(f64::from(step));
        if response.enabled() {
            node.add_action(Action::SetValue);
            if *value < max {
                node.add_action(Action::Increment);
            }
            if *value > min {
                node.add_action(Action::Decrement);
            }
        }
    });
    let clamped = (*value).clamp(min, max);
    let target = (f32::from(clamped) - f32::from(min)) / f32::from(max - min);
    let shown = if response.dragged() {
        ui.ctx().animate_value_with_time(id, target, 0.0);
        target
    } else {
        ui.ctx().animate_value_with_time(id, target, 0.12)
    };
    let track = Rect::from_center_size(rect.center(), vec2(rect.width(), 4.0));
    let split_x = track.left() + track.width() * shown;
    let painter = ui.painter();
    painter.rect_filled(track, CornerRadius::same(2), tokens.fill_strong);
    let filled = Rect::from_min_max(track.min, pos2(split_x.max(track.left()), track.bottom()));
    if filled.width() > 0.5 {
        painter.rect_filled(filled, CornerRadius::same(2), tokens.accent);
    }
    let knob = pos2(split_x, rect.center().y);
    painter.circle_filled(knob + vec2(0.0, 0.6), 9.0, Color32::from_black_alpha(40));
    painter.circle_filled(knob, 9.0, tokens.knob);
    painter.circle_stroke(knob, 9.0, Stroke::new(0.5, Color32::from_black_alpha(24)));
    paint_focus(
        ui,
        &response,
        Rect::from_center_size(knob, Vec2::splat(18.0)),
        9,
    );
    changed
}

fn paint_meter_icon(ui: &mut Ui, kind: MeterKind, large: bool) {
    let tokens = theme::tokens(ui.ctx());
    let size = if large { 15.0 } else { 11.0 };
    let (rect, _) = ui.allocate_exact_size(vec2(size + 2.0, 18.0), Sense::hover());
    let painter = ui.painter();
    match kind {
        MeterKind::Brightness => paint_sun(painter, rect.center(), large, tokens.label_secondary),
        MeterKind::Volume => paint_speaker(painter, rect.center(), large, tokens.label_secondary),
    }
}

/// Toolbar: centered "Nightcap" title and the sliders button that opens Settings.
pub fn main_header(ui: &mut Ui) -> Response {
    let tokens = theme::tokens(ui.ctx());
    let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::hover());
    if cfg!(target_os = "macos") {
        paint_header_title(ui, bar, "Nightcap");
    }
    let drag = Rect::from_min_max(
        pos2(bar.left() + 80.0, bar.top()),
        pos2(bar.right() - 45.0, bar.bottom()),
    );
    header_drag(ui, drag);
    let button = Rect::from_center_size(pos2(bar.right() - 25.0, bar.center().y), vec2(30.0, 24.0));
    let response = ui.interact(button, Id::new("nightcap-settings-button"), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), "Settings")
    });
    let hover = ui
        .ctx()
        .animate_bool_with_time(response.id, response.hovered(), ANIM_FAST);
    if hover > 0.01 {
        ui.painter().rect_filled(
            button,
            CornerRadius::same(6),
            tokens.fill.gamma_multiply(hover),
        );
    }
    paint_sliders_icon(ui.painter(), button.center(), tokens.label_secondary);
    paint_focus(ui, &response, button, 6);
    response.on_hover_text("Settings")
}

pub fn paint_sliders_icon(painter: &egui::Painter, center: Pos2, color: Color32) {
    let origin = center - vec2(8.0, 8.0);
    let stroke = Stroke::new(1.3, color);
    let y1 = origin.y + 4.5;
    let y2 = origin.y + 11.5;
    painter.line_segment([pos2(origin.x + 2.0, y1), pos2(origin.x + 9.0, y1)], stroke);
    painter.line_segment(
        [pos2(origin.x + 12.0, y1), pos2(origin.x + 14.0, y1)],
        stroke,
    );
    painter.line_segment([pos2(origin.x + 2.0, y2), pos2(origin.x + 4.0, y2)], stroke);
    painter.line_segment(
        [pos2(origin.x + 7.0, y2), pos2(origin.x + 14.0, y2)],
        stroke,
    );
    painter.circle_stroke(pos2(origin.x + 10.5, y1), 1.6, stroke);
    painter.circle_stroke(pos2(origin.x + 5.5, y2), 1.6, stroke);
}

fn paint_sun(painter: &egui::Painter, center: Pos2, large: bool, color: Color32) {
    let (radius, ray, rays) = if large { (3.1, 2.3, 8) } else { (2.0, 1.5, 4) };
    let stroke = Stroke::new(if large { 1.3 } else { 1.1 }, color);
    painter.circle_stroke(center, radius, stroke);
    for i in 0..rays {
        let angle = i as f32 * std::f32::consts::TAU / rays as f32 - std::f32::consts::FRAC_PI_2;
        let dir = Vec2::angled(angle);
        painter.line_segment(
            [
                center + dir * (radius + 1.3),
                center + dir * (radius + 1.3 + ray),
            ],
            stroke,
        );
    }
}

fn paint_speaker(painter: &egui::Painter, center: Pos2, large: bool, color: Color32) {
    if large {
        // viewBox 0 0 18 16, drawn at 17×15.
        let scale = 15.0 / 16.0;
        let origin = center - vec2(9.0, 8.0) * scale;
        let p = |x: f32, y: f32| origin + vec2(x, y) * scale;
        painter.add(Shape::convex_polygon(
            vec![
                p(1.5, 5.5),
                p(4.1, 5.5),
                p(7.7, 2.5),
                p(7.7, 13.5),
                p(4.1, 10.5),
                p(1.5, 10.5),
            ],
            color,
            Stroke::NONE,
        ));
        let stroke = Stroke::new(1.3 * scale, color);
        paint_bulge_right(painter, p(10.5, 5.5), p(10.5, 10.5), 3.5 * scale, stroke);
        paint_bulge_right(painter, p(12.8, 3.3), p(12.8, 12.7), 6.6 * scale, stroke);
    } else {
        // viewBox 0 0 12 12, drawn at 11×11. Body only, no sound waves.
        let scale = 11.0 / 12.0;
        let origin = center - vec2(6.0, 6.0) * scale;
        let p = |x: f32, y: f32| origin + vec2(x, y) * scale;
        painter.add(Shape::convex_polygon(
            vec![
                p(1.5, 4.3),
                p(3.5, 4.3),
                p(6.5, 1.8),
                p(6.5, 10.2),
                p(3.5, 7.7),
                p(1.5, 7.7),
            ],
            color,
            Stroke::NONE,
        ));
    }
}

/// Short arc bulging to the right of a vertical chord, matching the volume SVG.
fn paint_bulge_right(painter: &egui::Painter, start: Pos2, end: Pos2, radius: f32, stroke: Stroke) {
    let mid = pos2((start.x + end.x) * 0.5, (start.y + end.y) * 0.5);
    let half = start.distance(end) * 0.5;
    let dist = (radius * radius - half * half).max(0.0).sqrt();
    let center = pos2(mid.x - dist, mid.y);
    let start_angle = (start - center).angle();
    let mut sweep = (end - center).angle() - start_angle;
    if sweep < 0.0 {
        sweep += std::f32::consts::TAU;
    }
    if sweep > std::f32::consts::PI {
        sweep -= std::f32::consts::TAU;
    }
    painter.line(arc_points(center, radius, start_angle, sweep), stroke);
}

fn paint_chevron(painter: &egui::Painter, center: Pos2, up: bool, color: Color32) {
    // Negative Y is up. `up` puts the point above the wings.
    let dir = if up { -1.0 } else { 1.0 };
    painter.line(
        vec![
            center + vec2(-2.7, -dir * 1.05),
            center + vec2(0.0, dir * 1.45),
            center + vec2(2.7, -dir * 1.05),
        ],
        Stroke::new(1.15, color),
    );
}

fn paint_up_down(painter: &egui::Painter, center: Pos2, color: Color32) {
    paint_chevron(painter, center + vec2(0.0, -3.6), true, color);
    paint_chevron(painter, center + vec2(0.0, 3.6), false, color);
}

fn arc_points(center: Pos2, radius: f32, start: f32, sweep: f32) -> Vec<Pos2> {
    let steps = ((sweep.abs() / std::f32::consts::TAU) * 96.0)
        .ceil()
        .max(2.0) as usize;
    (0..=steps)
        .map(|step| {
            let t = step as f32 / steps as f32;
            center + Vec2::angled(start + sweep * t) * radius
        })
        .collect()
}

/// A unified macOS header; other platforms retain their native window title.
pub fn settings_header(ui: &mut Ui) {
    if cfg!(target_os = "macos") {
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::hover());
        paint_header_title(ui, bar, "Settings");
        header_drag(
            ui,
            Rect::from_min_max(pos2(bar.left() + 80.0, bar.top()), bar.max),
        );
    }
}

fn paint_header_title(ui: &Ui, bar: Rect, title: &str) {
    ui.painter().text(
        bar.center(),
        Align2::CENTER_CENTER,
        title,
        FontId::proportional(13.0),
        theme::tokens(ui.ctx()).label,
    );
}

fn header_drag(ui: &Ui, rect: Rect) {
    if ui
        .interact(rect, ui.id().with("header-drag"), Sense::DRAG)
        .drag_started()
    {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
}

#[cfg(test)]
pub(super) fn pointer(pos: Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

#[cfg(test)]
pub(super) fn key_press(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

#[cfg(test)]
pub(super) fn assert_tab_outlines(count: usize, mut show: impl FnMut(&mut Ui)) {
    let ctx = egui::Context::default();
    theme::install_fonts(&ctx);
    theme::install(&ctx);
    let mut seen = std::collections::HashSet::new();
    let stroke = Stroke::new(2.0, theme::tokens(&ctx).accent);
    for step in 0..count {
        let input = egui::RawInput {
            events: vec![key_press(egui::Key::Tab)],
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, &mut show);
        output.textures_delta.clear();
        let id = ctx
            .memory(|memory| memory.focused())
            .unwrap_or_else(|| panic!("no focus at tab {step}"));
        assert!(seen.insert(id), "repeated focus at tab {step}");
        let focused = ctx.read_response(id).unwrap().rect;
        assert!(
            output
                .shapes
                .iter()
                .any(|shape| matches!(&shape.shape, Shape::Rect(rect)
                    if rect.stroke == stroke
                    && rect.rect.intersects(focused) && shape.clip_rect.intersects(rect.rect)
                )),
            "missing outline at tab {step}, {focused:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabling_one_settings_group_does_not_dim_another_group() {
        let ctx = egui::Context::default();
        let mut enabled_opacity = 0.0;
        let mut output = ctx.run_ui(Default::default(), |ui| {
            InsetGroup::show(ui, "disabled", |group| group.row(false, |_| {}));
            InsetGroup::show(ui, "enabled", |group| {
                group.row(true, |ui| enabled_opacity = ui.opacity())
            });
        });
        output.textures_delta.clear();
        assert_eq!(
            enabled_opacity, 1.0,
            "an enabled group inherited the other group's fade"
        );
    }

    fn slider_renderer(initial: u8) -> impl FnMut(Vec<egui::Event>) -> egui::accesskit::TreeUpdate {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut value = initial;
        move |events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    meter_slider(ui, Id::new("test-volume"), &mut value, MeterKind::Volume);
                },
            );
            output.textures_delta.clear();
            output.platform_output.accesskit_update.unwrap()
        }
    }

    #[test]
    fn only_a_decrement_lowers_an_imported_level_above_the_slider_maximum() {
        for initial in [95, 100] {
            let mut render = slider_renderer(initial);
            for (key, expected) in [
                (egui::Key::Tab, initial),
                (egui::Key::ArrowRight, initial),
                (egui::Key::ArrowLeft, 90),
            ] {
                let expected = f64::from(expected);
                let update = render(vec![key_press(key)]);
                let (_, slider) = update
                    .nodes
                    .iter()
                    .find(|(_, node)| node.role() == egui::accesskit::Role::Slider)
                    .unwrap();
                assert_eq!(slider.numeric_value(), Some(expected));
                assert_eq!(slider.max_numeric_value(), Some(expected));
            }
        }
    }

    #[test]
    fn clicking_slider_focuses_it_for_keyboard_adjustment() {
        let mut render = slider_renderer(20);
        let update = render(vec![]);
        let node = update
            .nodes
            .iter()
            .find(|(_, n)| n.role() == egui::accesskit::Role::Slider)
            .unwrap();
        let bounds = node.1.bounds().unwrap();
        let pos = pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        render(vec![egui::Event::PointerMoved(pos), pointer(pos, true)]);
        render(vec![pointer(pos, false)]);
        let update = render(vec![key_press(egui::Key::ArrowRight)]);
        assert!(
            update
                .nodes
                .iter()
                .any(|(_, n)| n.numeric_value() == Some(50.0))
        );
    }

    #[test]
    fn focused_slider_supports_arrows_and_accessibility_actions() {
        let mut render = slider_renderer(20);
        let update = render(vec![]);
        let (node_id, _) = update
            .nodes
            .iter()
            .find(|(_, node)| node.role() == egui::accesskit::Role::Slider)
            .expect("volume slider must be exposed to assistive technology");
        // Focus through the same accessibility action used by macOS.
        let action = |action, data| {
            egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                action,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: *node_id,
                data,
            })
        };
        render(vec![action(egui::accesskit::Action::Focus, None)]);
        let update = render(vec![key_press(egui::Key::ArrowRight)]);
        assert!(
            update
                .nodes
                .iter()
                .any(|(_, n)| n.numeric_value() == Some(25.0))
        );
        let update = render(vec![action(
            egui::accesskit::Action::SetValue,
            Some(egui::accesskit::ActionData::NumericValue(110.0)),
        )]);
        assert!(
            update
                .nodes
                .iter()
                .any(|(_, n)| n.numeric_value() == Some(90.0))
        );
        let update = render(vec![action(egui::accesskit::Action::Decrement, None)]);
        assert!(
            update
                .nodes
                .iter()
                .any(|(_, n)| n.numeric_value() == Some(85.0))
        );
    }
}
