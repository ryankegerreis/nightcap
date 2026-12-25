//! Main timer window: countdown, duration controls, fade summaries, and timer actions.

use std::time::Duration;

use chrono::Timelike;

use eframe::egui::{self, Align2, FontId, Id, Margin, Pos2, Rect, Sense, Vec2, pos2, vec2};

use crate::controls::TimerRequest;
use crate::dimming::DimMethod;
use crate::engine::{Snapshot, TimerState};
use crate::settings::{EndAction, FadeSettings, Settings};

use super::theme;
use super::widgets::{self, Choice, MeterKind, RoundRole, ToggleLayout};

pub const PRESETS: [u32; 5] = [15, 30, 45, 60, 90];
pub use crate::settings::{MAX_DURATION_MIN as MAX_MINUTES, MIN_DURATION_MIN as MIN_MINUTES};

const RING_SIZE: f32 = 204.0;
const RING_WRAP: f32 = 236.0;
const BUTTON: f32 = 62.0;

pub struct MainView<'a> {
    /// What the window draws, labels included. Each button asks for what its label
    /// shows; whether that still applies is the engine's call.
    pub snapshot: &'a Snapshot,
    pub settings: &'a mut Settings,
    pub duration_min: &'a mut u32,
    pub custom: &'a mut bool,
    pub notice: Option<&'a str>,
}

#[derive(Default)]
pub struct MainOutcome {
    pub open_settings: bool,
    /// What a button asked the timer to do. The caller sends Start once both
    /// windows' settings have reached the engine, so a timer started in the same
    /// frame as a settings change runs under the new settings, and anything else
    /// before the Settings window runs.
    pub timer: Option<TimerRequest>,
    pub notice: Option<&'static str>,
}

pub fn show(ui: &mut egui::Ui, view: MainView<'_>) -> MainOutcome {
    let MainView {
        snapshot,
        settings,
        duration_min,
        custom,
        notice,
    } = view;
    let mut outcome = MainOutcome::default();
    let idle = snapshot.state == TimerState::Idle;
    let mut start_requested = false;

    if widgets::main_header(ui).clicked() {
        outcome.open_settings = true;
    }

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::NONE
                .inner_margin(Margin {
                    left: 16,
                    right: 16,
                    top: 4,
                    bottom: 16,
                })
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    ui.set_min_width(ui.available_width());
                    start_requested =
                        timer_block(ui, snapshot, *duration_min, notice, &mut outcome);
                    ui.add_space(16.0);
                    duration_control(ui, duration_min, custom, idle);
                    ui.add_space(16.0);
                    options_group(ui, snapshot, settings, duration_min, *custom, idle);
                    notes(ui, snapshot);
                });
        });

    if start_requested {
        if *custom {
            widgets::commit_stepper(
                ui.ctx(),
                Id::new("nightcap-custom-minutes"),
                duration_min,
                MIN_MINUTES..=MAX_MINUTES,
            );
        }
        outcome.timer = Some(TimerRequest::Start(Duration::from_secs(
            u64::from(*duration_min) * 60,
        )));
    }
    outcome
}

/// Returns whether Start was clicked; the custom length commits before it is sent.
fn timer_block(
    ui: &mut egui::Ui,
    snapshot: &Snapshot,
    duration_min: u32,
    notice: Option<&str>,
    outcome: &mut MainOutcome,
) -> bool {
    let width = ui.available_width();
    let (wrap, _) = ui.allocate_exact_size(vec2(width, RING_WRAP), Sense::hover());
    let ring = Rect::from_center_size(
        pos2(wrap.center().x, wrap.top() + RING_SIZE * 0.5),
        Vec2::splat(RING_SIZE),
    );
    let progress = ring_progress(snapshot);
    widgets::paint_progress_ring(ui, Id::new("nightcap-ring"), ring, progress);

    let paused = snapshot.state == TimerState::Paused;
    let paused_mix =
        ui.ctx()
            .animate_bool_with_time(Id::new("nightcap-paused-digits"), paused, 0.2);
    let tokens = theme::tokens(ui.ctx());
    let digit_color = tokens
        .label
        .lerp_to_gamma(tokens.label_secondary, paused_mix);
    let time = displayed_time(snapshot, duration_min);
    let digit_size = if time.len() > 5 { 40.0 } else { 50.0 };
    widgets::paint_tabular_time(
        ui,
        ring.center() + vec2(0.0, -12.0),
        &time,
        digit_size,
        digit_color,
    );
    paint_subtitle(
        ui,
        ring.center() + vec2(0.0, 30.0),
        snapshot,
        duration_min,
        notice,
    );

    let cancel_rect = Rect::from_min_size(
        pos2(wrap.left() + 2.0, wrap.bottom() - BUTTON),
        Vec2::splat(BUTTON),
    );
    let start_rect = Rect::from_min_size(
        pos2(wrap.right() - 2.0 - BUTTON, wrap.bottom() - BUTTON),
        Vec2::splat(BUTTON),
    );
    // Pause and Resume ask for what the label says, so two quick Pause clicks (or a
    // click here and one in the tray) both pause. Start commits the length first.
    let (primary_label, primary_enabled, primary_request) = match snapshot.state {
        TimerState::Idle => ("Start", true, None),
        TimerState::Running => ("Pause", true, Some(TimerRequest::Pause)),
        TimerState::Paused => ("Resume", true, Some(TimerRequest::Resume)),
        TimerState::Finishing => ("Start", false, None),
    };
    if widgets::round_button(
        ui,
        cancel_rect,
        Id::new("nightcap-cancel"),
        "Cancel",
        RoundRole::Neutral,
        snapshot.state != TimerState::Idle,
    )
    .clicked()
    {
        outcome.timer = Some(TimerRequest::Cancel);
        outcome.notice = Some("Timer canceled");
    }
    if widgets::round_button(
        ui,
        start_rect,
        Id::new("nightcap-primary"),
        primary_label,
        RoundRole::Accent,
        primary_enabled,
    )
    .clicked()
    {
        match primary_request {
            Some(request) => outcome.timer = Some(request),
            None => return true,
        }
    }
    false
}

fn duration_control(ui: &mut egui::Ui, duration_min: &mut u32, custom: &mut bool, idle: bool) {
    let labels = ["15 min", "30 min", "45 min", "60 min", "90 min", "Custom"];
    let selected = if *custom {
        5
    } else {
        PRESETS
            .iter()
            .position(|minutes| *minutes == *duration_min)
            .unwrap_or(5)
    };
    if let Some(index) =
        widgets::segmented(ui, Id::new("nightcap-presets"), &labels, selected, idle)
    {
        if index == 5 {
            *custom = true;
        } else {
            *custom = false;
            *duration_min = PRESETS[index];
        }
    }
}

fn options_group(
    ui: &mut egui::Ui,
    snapshot: &Snapshot,
    settings: &mut Settings,
    duration_min: &mut u32,
    custom: bool,
    idle: bool,
) {
    widgets::InsetGroup::show(ui, "timer-options", |group| {
        if custom {
            group.row(idle, |ui| {
                widgets::split(
                    ui,
                    |ui| widgets::body(ui, "Length"),
                    |ui| {
                        let _ = widgets::stepper(
                            ui,
                            Id::new("nightcap-custom-minutes"),
                            duration_min,
                            MIN_MINUTES..=MAX_MINUTES,
                        );
                    },
                );
            });
        }
        end_action_row(
            group,
            Id::new("nightcap-end-action"),
            "When finished",
            &mut settings.end_action,
            snapshot.hibernate_supported,
        );
        let dim = meter_caption(&settings.dim, snapshot, MeterKind::Brightness);
        group.toggle_row(
            Id::new("nightcap-dim"),
            "Dim screen",
            &mut settings.dim.enabled,
            ToggleLayout::Captioned(&dim),
        );
        let volume = meter_caption(&settings.volume, snapshot, MeterKind::Volume);
        group.toggle_row(
            Id::new("nightcap-volume"),
            "Lower volume",
            &mut settings.volume.enabled,
            ToggleLayout::Captioned(&volume),
        );
    });
}

pub(super) fn end_action_row(
    group: &mut widgets::InsetGroup<'_>,
    id: Id,
    label: &str,
    action: &mut EndAction,
    hibernate_supported: bool,
) {
    group.row(true, |ui| {
        widgets::split(
            ui,
            |ui| widgets::body(ui, label),
            |ui| {
                if let Some(picked) = widgets::popup_select(
                    ui,
                    id,
                    end_action_label(*action),
                    *action,
                    &end_action_choices(hibernate_supported),
                ) {
                    *action = picked;
                }
            },
        );
    });
}

fn notes(ui: &mut egui::Ui, snapshot: &Snapshot) {
    let mut lines = Vec::new();
    if let Some(message) = super::overlay::fallback_message(snapshot.dimming.method) {
        lines.push(message.to_owned());
    }
    if !snapshot.volume_supported {
        lines.push("Volume control isn’t available on this device.".to_owned());
    }
    if let Some(error) = &snapshot.last_error {
        lines.push(error.replace('\n', " "));
    }
    if lines.is_empty() {
        return;
    }
    ui.add_space(10.0);
    for line in lines {
        widgets::caption(ui, &line);
        ui.add_space(4.0);
    }
}

fn paint_subtitle(
    ui: &egui::Ui,
    center: Pos2,
    snapshot: &Snapshot,
    duration_min: u32,
    notice: Option<&str>,
) {
    let tokens = theme::tokens(ui.ctx());
    let text = match snapshot.state {
        // Settings can change after the engine dispatches the action.
        TimerState::Finishing => Some("Finishing…"),
        TimerState::Paused => Some("Paused"),
        TimerState::Idle => notice.filter(|text| !text.is_empty()),
        TimerState::Running => None,
    };
    if let Some(text) = text {
        ui.painter().text(
            center,
            Align2::CENTER_CENTER,
            text,
            FontId::proportional(13.0),
            tokens.label_secondary,
        );
        return;
    }
    let when = snapshot.ends_at.unwrap_or_else(|| {
        // Before a timer starts nothing else redraws the window as the clock moves.
        let now = chrono::Local::now();
        ui.ctx().request_repaint_after(until_next_minute(now));
        now + chrono::Duration::minutes(i64::from(duration_min))
    });
    let clock = format_clock(when);
    let clock_width = ui.fonts_mut(|fonts| {
        fonts
            .layout_no_wrap(
                clock.clone(),
                FontId::proportional(13.0),
                tokens.label_secondary,
            )
            .size()
            .x
    });
    let moon = center - vec2((clock_width + 5.0) * 0.5, 0.0);
    widgets::paint_moon(ui.painter(), moon, tokens.label_secondary, tokens.window);
    ui.painter().text(
        center + vec2(6.0, 0.0),
        Align2::CENTER_CENTER,
        clock,
        FontId::proportional(13.0),
        tokens.label_secondary,
    );
}

/// Just past the turn of the minute, when `format_clock` shows a new time.
fn until_next_minute(now: impl Timelike) -> Duration {
    let into = Duration::from_secs(now.second().into())
        // chrono counts a leap second as extra nanoseconds.
        + Duration::from_nanos(now.nanosecond().into());
    Duration::from_secs(60).saturating_sub(into) + Duration::from_millis(20)
}

fn ring_progress(snapshot: &Snapshot) -> f32 {
    match snapshot.state {
        TimerState::Idle => 1.0,
        TimerState::Finishing => 0.0,
        TimerState::Running | TimerState::Paused => {
            let total = snapshot.total.as_secs_f32().max(1.0);
            (snapshot.remaining.as_secs_f32() / total).clamp(0.0, 1.0)
        }
    }
}

fn displayed_time(snapshot: &Snapshot, duration_min: u32) -> String {
    match snapshot.state {
        TimerState::Idle => format_timer(Duration::from_secs(u64::from(duration_min) * 60)),
        TimerState::Running | TimerState::Paused | TimerState::Finishing => {
            format_timer(snapshot.remaining)
        }
    }
}

pub fn format_timer(duration: Duration) -> String {
    let seconds = duration.as_secs() + u64::from(duration.subsec_nanos() > 0);
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

pub fn format_clock(time: chrono::DateTime<chrono::Local>) -> String {
    let (pm, hour) = time.hour12();
    format!(
        "{}:{:02} {}",
        hour,
        time.minute(),
        if pm { "PM" } else { "AM" }
    )
}

fn meter_caption(fade: &FadeSettings, snapshot: &Snapshot, kind: MeterKind) -> String {
    let (supported, current) = match kind {
        MeterKind::Brightness => (
            snapshot.dimming.method != DimMethod::Unavailable,
            snapshot.dimming.percent,
        ),
        MeterKind::Volume => (snapshot.volume_supported, snapshot.volume_percent),
    };
    if fade.enabled && !supported {
        return "Unavailable".to_owned();
    }
    fade_caption(fade, snapshot, current)
}

pub fn fade_caption(fade: &FadeSettings, snapshot: &Snapshot, current: Option<f32>) -> String {
    if !fade.enabled {
        return "Off".to_owned();
    }
    if snapshot.state != TimerState::Idle
        && let Some(now) = current
    {
        let now = now.round() as u32;
        if now <= u32::from(fade.target_percent) {
            return format!("Now {now}%");
        }
        if now < 100 {
            return format!("Now {now}%, going to {}%", fade.target_percent);
        }
    }
    format!(
        "To {}%, starting {} min before",
        fade.target_percent, fade.start_before_min
    )
}

pub fn end_action_label(action: EndAction) -> &'static str {
    match action {
        EndAction::Sleep => "Sleep",
        EndAction::Hibernate => "Hibernate",
        EndAction::Shutdown => "Shut Down",
    }
}

pub fn end_action_progress(action: EndAction) -> &'static str {
    match action {
        EndAction::Sleep => "Going to sleep…",
        EndAction::Hibernate => "Hibernating…",
        EndAction::Shutdown => "Shutting down…",
    }
}

pub(super) fn end_action_choices(hibernate_supported: bool) -> Vec<Choice<'static, EndAction>> {
    [EndAction::Sleep, EndAction::Hibernate, EndAction::Shutdown]
        .into_iter()
        .filter(|action| *action != EndAction::Hibernate || hibernate_supported)
        .map(|action| Choice {
            label: end_action_label(action),
            value: action,
            enabled: true,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use widgets::pointer;

    fn frame(ctx: &egui::Context, events: Vec<egui::Event>, duration: &mut u32) -> MainOutcome {
        frame_with_settings(
            ctx,
            events,
            duration,
            &Snapshot::default(),
            &mut Settings::default(),
        )
        .0
    }

    fn frame_with_settings(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        duration: &mut u32,
        snapshot: &Snapshot,
        settings: &mut Settings,
    ) -> (MainOutcome, egui::FullOutput) {
        let mut fonts = egui::FontDefinitions::default();
        fonts.families.insert(
            egui::FontFamily::Name("countdown".into()),
            fonts.families[&egui::FontFamily::Proportional].clone(),
        );
        ctx.set_fonts(fonts);
        let mut outcome = None;
        let mut custom = true;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(340.0, 620.0))),
                events,
                ..Default::default()
            },
            |ui| {
                theme::install(ui.ctx());
                outcome = Some(show(
                    ui,
                    MainView {
                        snapshot,
                        settings,
                        duration_min: duration,
                        custom: &mut custom,
                        notice: None,
                    },
                ));
            },
        );
        output.textures_delta.clear();
        (outcome.unwrap(), output)
    }

    fn text_position(output: &egui::FullOutput, label: &str) -> Option<Pos2> {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.job.text == label => {
                Some(text.pos + text.galley.size() / 2.0)
            }
            _ => None,
        })
    }

    #[test]
    fn unusable_overlay_reports_that_screen_dimming_is_unavailable() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            theme::install(ui.ctx());
            notes(ui, &Snapshot::default());
        });
        output.textures_delta.clear();
        assert!(text_position(&output, "Screen dimming is unavailable on this desktop.").is_some());
    }

    #[test]
    fn main_menu_hides_unavailable_hibernate_and_selects_it_when_available() {
        for supported in [false, true] {
            let ctx = egui::Context::default();
            let snapshot = Snapshot {
                hibernate_supported: supported,
                ..Default::default()
            };
            let mut settings = Settings::default();
            let mut duration = 45;
            let mut render =
                |events| frame_with_settings(&ctx, events, &mut duration, &snapshot, &mut settings);
            render(vec![]);
            let (_, output) = render(vec![]);
            let sleep = text_position(&output, "Sleep").expect("main-window action picker");
            render(vec![egui::Event::PointerMoved(sleep), pointer(sleep, true)]);
            render(vec![pointer(sleep, false)]);
            let (_, output) = render(vec![]);
            assert!(
                text_position(&output, "Shut Down").is_some(),
                "action menu is open"
            );
            let hibernate = text_position(&output, "Hibernate");
            assert_eq!(hibernate.is_some(), supported);
            if let Some(pos) = hibernate {
                render(vec![egui::Event::PointerMoved(pos), pointer(pos, true)]);
                render(vec![pointer(pos, false)]);
                assert_eq!(settings.end_action, EndAction::Hibernate);
            } else {
                assert_eq!(settings.end_action, EndAction::Sleep);
            }
        }
    }

    #[test]
    fn clicking_start_commits_custom_text_in_the_same_frame() {
        for (text, expected) in [("15", 15), ("0", 1), ("999", 720), ("bad", 2)] {
            let ctx = egui::Context::default();
            let mut duration = 2;
            frame(&ctx, vec![], &mut duration);
            let id = Id::new("nightcap-custom-minutes").with("text");
            ctx.memory_mut(|memory| memory.request_focus(id));
            ctx.data_mut(|data| data.insert_temp(id, text.to_owned()));
            let pos = ctx
                .read_response(Id::new("nightcap-primary"))
                .unwrap()
                .rect
                .center();
            frame(
                &ctx,
                vec![egui::Event::PointerMoved(pos), pointer(pos, true)],
                &mut duration,
            );
            let outcome = frame(&ctx, vec![pointer(pos, false)], &mut duration);
            assert_eq!(
                outcome.timer,
                Some(TimerRequest::Start(Duration::from_secs(expected * 60))),
                "text={text}"
            );
        }
    }

    #[test]
    fn buttons_ask_the_timer_for_what_their_labels_say() {
        use TimerRequest::{Cancel, Pause, Resume, Start};
        use TimerState::*;
        for (state, button, expected) in [
            (
                Idle,
                "nightcap-primary",
                Some(Start(Duration::from_secs(45 * 60))),
            ),
            (Running, "nightcap-primary", Some(Pause)),
            (Paused, "nightcap-primary", Some(Resume)),
            (Finishing, "nightcap-primary", None),
            (Idle, "nightcap-cancel", None),
            (Running, "nightcap-cancel", Some(Cancel)),
            (Paused, "nightcap-cancel", Some(Cancel)),
            (Finishing, "nightcap-cancel", Some(Cancel)),
        ] {
            let ctx = egui::Context::default();
            let snapshot = Snapshot {
                state,
                ..Snapshot::default()
            };
            let mut settings = Settings::default();
            let mut duration = 45;
            let mut render = |events| {
                frame_with_settings(&ctx, events, &mut duration, &snapshot, &mut settings).0
            };
            render(vec![]);
            let pos = ctx.read_response(Id::new(button)).unwrap().rect.center();
            render(vec![egui::Event::PointerMoved(pos), pointer(pos, true)]);
            let outcome = render(vec![pointer(pos, false)]);
            let case = format!("{button} while {state:?}");
            assert_eq!(outcome.timer, expected, "{case}");
            let canceled = expected == Some(Cancel);
            assert_eq!(
                outcome.notice,
                canceled.then_some("Timer canceled"),
                "{case}"
            );
        }
    }

    #[test]
    fn finishing_does_not_infer_the_dispatched_action_from_preferences() {
        let snapshot = Snapshot {
            state: TimerState::Finishing,
            ..Default::default()
        };
        let (_, output) = frame_with_settings(
            &egui::Context::default(),
            vec![],
            &mut 45,
            &snapshot,
            &mut Settings::default(),
        );
        assert!(text_position(&output, "Sleep").is_some());
        assert!(text_position(&output, "Finishing…").is_some());
        assert!(text_position(&output, "Going to sleep…").is_none());
    }

    #[test]
    fn volume_row_never_promises_an_unsupported_fade_or_an_increase() {
        for (supported, expected) in [(false, "Unavailable"), (true, "Now 15%")] {
            let mut snapshot = Snapshot {
                state: TimerState::Running,
                volume_supported: supported,
                volume_percent: Some(15.0),
                ..Default::default()
            };
            snapshot.dimming.method = DimMethod::Native;
            let (_, output) = frame_with_settings(
                &egui::Context::default(),
                vec![],
                &mut 45,
                &snapshot,
                &mut Settings::default(),
            );
            assert!(text_position(&output, expected).is_some(), "{expected}");
        }
    }

    #[test]
    fn enter_commits_custom_text() {
        for (text, expected) in [("15", 15), ("0", 1), ("999", 720), ("bad", 2)] {
            let ctx = egui::Context::default();
            let mut duration = 2;
            frame(&ctx, vec![], &mut duration);
            let id = Id::new("nightcap-custom-minutes").with("text");
            ctx.memory_mut(|memory| memory.request_focus(id));
            ctx.data_mut(|data| data.insert_temp(id, text.to_owned()));
            frame(
                &ctx,
                vec![widgets::key_press(egui::Key::Enter)],
                &mut duration,
            );
            assert_eq!(duration, expected, "text={text}");
        }
    }

    #[test]
    fn idle_and_changing_progress_settle_without_animation_repaints() {
        let ctx = egui::Context::default();
        let mut output = None;
        for i in 0..10 {
            let mut next = ctx.run_ui(
                egui::RawInput {
                    time: Some(i as f64),
                    ..Default::default()
                },
                |ui| {
                    widgets::paint_progress_ring(
                        ui,
                        Id::new("ring"),
                        Rect::from_min_size(Pos2::ZERO, Vec2::splat(200.0)),
                        1.0 - i as f32 / 100.0,
                    );
                },
            );
            next.textures_delta.clear();
            output = Some(next);
        }
        assert_eq!(
            output.unwrap().viewport_output[&egui::ViewportId::ROOT].repaint_delay,
            Duration::MAX
        );
    }

    #[test]
    fn timer_text_uses_minutes_until_an_hour() {
        assert_eq!(format_timer(Duration::from_secs(45 * 60)), "45:00");
        assert_eq!(format_timer(Duration::from_secs(90)), "01:30");
        assert_eq!(format_timer(Duration::from_secs(3600 + 65)), "1:01:05");
        assert_eq!(
            format_timer(Duration::from_secs(10) + Duration::from_millis(1)),
            "00:11"
        );
    }

    #[test]
    fn tab_outlines_the_settings_button_start_presets_action_and_toggles() {
        widgets::assert_tab_outlines(11, |ui| {
            show(
                ui,
                MainView {
                    snapshot: &Snapshot::default(),
                    settings: &mut Settings::default(),
                    duration_min: &mut 45,
                    custom: &mut false,
                    notice: None,
                },
            );
        });
    }

    #[test]
    fn main_controls_expose_accessible_names_roles_and_state() {
        use egui::accesskit::{Role, Toggled};
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        theme::install_fonts(&ctx);
        let mut settings = Settings::default();
        let mut duration = 45;
        let mut custom = false;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(340.0, 560.0))),
                ..Default::default()
            },
            |ui| {
                show(
                    ui,
                    MainView {
                        snapshot: &Snapshot::default(),
                        settings: &mut settings,
                        duration_min: &mut duration,
                        custom: &mut custom,
                        notice: None,
                    },
                );
            },
        );
        output.textures_delta.clear();
        let nodes = output
            .platform_output
            .accesskit_update
            .take()
            .unwrap()
            .nodes;
        for (label, role) in [
            ("Start", Role::Button),
            ("Settings", Role::Button),
            ("Sleep", Role::ComboBox),
            ("45 min", Role::RadioButton),
            ("Dim screen", Role::CheckBox),
            ("Lower volume", Role::CheckBox),
        ] {
            let node = nodes
                .iter()
                .find(|(_, node)| node.label() == Some(label))
                .unwrap_or_else(|| panic!("missing accessible control: {label}"));
            assert_eq!(node.1.role(), role, "{label}");
            if matches!(role, Role::RadioButton | Role::CheckBox) {
                assert_eq!(node.1.toggled(), Some(Toggled::True));
            }
        }
        let cancel = nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Cancel"))
            .unwrap();
        assert!(cancel.1.is_disabled());
    }

    #[test]
    fn clock_uses_a_12_hour_face() {
        let evening = chrono::Local
            .with_ymd_and_hms(2026, 10, 9, 22, 20, 0)
            .single()
            .expect("local time");
        assert_eq!(format_clock(evening), "10:20 PM");
        let midnight = chrono::Local
            .with_ymd_and_hms(2026, 10, 9, 0, 5, 0)
            .single()
            .expect("local time");
        assert_eq!(format_clock(midnight), "12:05 AM");
    }

    #[test]
    fn the_idle_end_clock_is_redrawn_as_the_minute_turns() {
        let at = |second, milli| chrono::NaiveTime::from_hms_milli_opt(22, 20, second, milli);
        let after = |time: Option<chrono::NaiveTime>| until_next_minute(time.unwrap());
        assert_eq!(after(at(0, 0)), Duration::from_millis(60_020));
        assert_eq!(after(at(59, 750)), Duration::from_millis(270));
        // A leap second.
        assert_eq!(after(at(59, 1_500)), Duration::from_millis(20));
    }

    #[test]
    fn fade_caption_matches_the_mockup_states() {
        let snapshot = Snapshot::default();
        let fade = FadeSettings::default();
        assert_eq!(
            fade_caption(&fade, &snapshot, None),
            "To 10%, starting 20 min before"
        );
        let mut off = fade;
        off.enabled = false;
        assert_eq!(fade_caption(&off, &snapshot, None), "Off");
        let mut running = snapshot.clone();
        running.state = TimerState::Running;
        assert_eq!(
            fade_caption(&fade, &running, Some(42.2)),
            "Now 42%, going to 10%"
        );
    }

    #[test]
    fn dim_row_says_when_the_screen_cannot_dim() {
        let fade = FadeSettings::default();
        let mut snapshot = Snapshot {
            state: TimerState::Running,
            ..Snapshot::default()
        };
        snapshot.dimming.percent = Some(70.0);
        assert_eq!(
            meter_caption(&fade, &snapshot, MeterKind::Brightness),
            "Unavailable"
        );
        let off = FadeSettings {
            enabled: false,
            ..fade
        };
        assert_eq!(meter_caption(&off, &snapshot, MeterKind::Brightness), "Off");
        snapshot.dimming.method = DimMethod::Overlay;
        assert_eq!(
            meter_caption(&fade, &snapshot, MeterKind::Brightness),
            "Now 70%, going to 10%"
        );
    }

    #[test]
    fn active_ring_uses_the_engine_total_for_tray_timers_and_extensions() {
        let mut snapshot = Snapshot {
            state: TimerState::Running,
            total: Duration::from_secs(900),
            remaining: Duration::from_secs(900),
            ..Default::default()
        };
        assert_eq!(ring_progress(&snapshot), 1.0);
        snapshot.remaining = Duration::from_secs(450);
        assert_eq!(ring_progress(&snapshot), 0.5);
        snapshot.total += Duration::from_secs(900);
        snapshot.remaining += Duration::from_secs(900);
        assert_eq!(ring_progress(&snapshot), 0.75);
    }
}
