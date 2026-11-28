//! Window ▸ Core Log (the Mac app's `CoreLogView`): what went wrong recently, the core's last
//! errors with their times (ids and reasons, never message text), to copy into a report. Settings
//! opens it too: Windows and Linux have no menu bar.

use std::collections::VecDeque;
use std::sync::Arc;

use chrono::{DateTime, Local, SecondsFormat, Utc};
use gpui_kit::base::SelectableText;
use gpui_kit::component::button::Button;
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::view::empty_state;
use super::Hush;
use crate::style::Palette;

actions!(hush, [OpenCoreLog]);

/// As many as the Mac app keeps (`AppStore.logLimit`).
const LIMIT: usize = 200;

/// The core's last errors, oldest first, each with its number (its row's id: a text selected in
/// it stays with it as more come); kept when the core starts over, as in the Mac app.
#[derive(Default)]
pub(super) struct CoreLog {
    lines: VecDeque<(u64, DateTime<Utc>, String)>,
    kept: u64,
}

impl CoreLog {
    pub(super) fn keep(&mut self, at: DateTime<Utc>, error: String) {
        if self.lines.len() == LIMIT {
            self.lines.pop_front();
        }
        self.lines.push_back((self.kept, at, error));
        self.kept += 1;
    }

    /// Copy All's text: oldest first, each after its time in ISO 8601.
    pub(super) fn text(&self) -> String {
        let lines = self
            .lines
            .iter()
            .map(|(_, at, error)| format!("{} {error}", at.to_rfc3339_opts(SecondsFormat::Secs, true)));
        lines.collect::<Vec<_>>().join("\n")
    }
}

impl Hush {
    /// The sheet's list, newest first, or "No errors"; and its Copy All.
    pub(super) fn render_core_log(&self, p: Palette, cx: &mut Context<Self>) -> (AnyElement, Button) {
        let errors = &self.core_log.lines;
        let list = if errors.is_empty() {
            empty_state("circle-check", "No errors", "", p).into_any_element()
        } else {
            // on the system's 12- or 24-hour clock, as the bubbles' times
            let seconds = if *crate::clock::TWELVE_HOUR {
                "%-I:%M:%S %p"
            } else {
                "%H:%M:%S"
            };
            let rows = errors.iter().rev().map(|(n, at, error)| {
                h_flex()
                    .items_start()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_none()
                            .text_color(p.secondary)
                            // digits of one width, so the errors line up (`monospacedDigit`)
                            .font_features(FontFeatures(Arc::new(vec![("tnum".into(), 1)])))
                            .child(at.with_timezone(&Local).format(seconds).to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(SelectableText::new(("core-error", *n as usize), error.clone())),
                    )
            });
            v_flex()
                .id("core-errors")
                .size_full()
                .overflow_y_scroll()
                .gap(px(6.))
                .text_size(px(12.))
                .children(rows)
                .into_any_element()
        };
        let copy = Button::new("copy-all")
            .label("Copy All")
            .disabled(errors.is_empty())
            .on_click(
                cx.listener(|app, _, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(app.core_log.text()))),
            );
        (div().w(px(520.)).h(px(300.)).child(list).into_any_element(), copy)
    }
}

#[cfg(feature = "snapshot")]
impl Hush {
    /// `--snapshot`'s Core Log: `errors` made-up ones, a minute apart.
    pub(super) fn demo_core_log(&mut self, errors: usize, window: &mut Window, cx: &mut Context<Self>) {
        let now = Utc::now();
        let made_up = [
            "couldn't send to 11111111-1111-4111-8111-111111111111: the server took too long",
            "the group g:02 couldn't be read again: not a member",
            "a message from 22222222-2222-4222-8222-222222222222 couldn't be decrypted",
        ];
        for (ago, error) in made_up.iter().take(errors).enumerate().rev() {
            self.core_log
                .keep(now - chrono::Duration::minutes(ago as i64), (*error).into());
        }
        self.show_sheet(super::menus::Sheet::CoreLog, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone as _, Utc};

    use super::{CoreLog, LIMIT};

    #[test]
    fn it_keeps_the_last_two_hundred_and_copies_them_oldest_first() {
        let mut log = CoreLog::default();
        assert_eq!(log.text(), "");
        let at = |s| Utc.timestamp_opt(1_764_349_200 + s, 0).unwrap();
        for i in 0..=LIMIT as i64 {
            log.keep(at(i), format!("error {i}"));
        }
        assert_eq!(log.lines.len(), LIMIT);
        // each keeps its number, its row's id
        assert_eq!(log.lines.front().map(|l| l.0), Some(1));
        let text = log.text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.first(), Some(&"2025-11-28T17:00:01Z error 1"), "the oldest went");
        assert_eq!(lines.last(), Some(&"2025-11-28T17:03:20Z error 200"));
    }
}
