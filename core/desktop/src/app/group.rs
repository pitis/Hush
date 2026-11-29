//! A group's info: its picture, name, description, timer and members, its link and the requests to
//! join it, and the changes its access control lets us make (the Mac app's `GroupInfo.swift`).

use std::collections::HashSet;

use async_compat::Compat;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::*;
use sig_core::{GroupChange, GroupInfo, GroupMember};

use super::{describe, files, server_failure, Hush};
use crate::text;

pub(super) mod view;

/// Signal's apps send a group's picture at most this many pixels on its longer side.
const PICTURE_SIDE: u32 = 1024;

/// The open Group Info panel (the Mac app's sheet).
pub(super) struct Panel {
    /// The group's chat.
    id: String,
    /// None until read, or while the group isn't known yet.
    info: Option<GroupInfo>,
    loaded: bool,
    /// A read is running; another is wanted once it's in (the chat changed meanwhile).
    reading: bool,
    read_again: bool,
    /// Changes on their way to the server: the controls wait.
    changing: usize,
    /// Why the last change or picture failed.
    failure: Option<String>,
    /// Why the last read failed; a read that works clears it.
    read_failure: Option<String>,
    /// The link shown was copied.
    copied: bool,
    /// Tab and Shift-Tab stay inside it.
    focus: FocusHandle,
    /// The same for a sheet over it.
    sheet_focus: FocusHandle,
    sheet: Option<Sheet>,
}

impl Panel {
    fn busy(&self) -> bool {
        self.changing > 0
    }
}

/// A dialog over the panel.
enum Sheet {
    /// Edit Name and Description….
    Details {
        name: Entity<InputState>,
        description: Entity<TextareaState>,
    },
    /// Add Members…: the people ticked.
    Add {
        search: Entity<InputState>,
        chosen: HashSet<String>,
    },
}

impl Hush {
    /// Chat Options › Group Info…: the panel over the window, read from the core.
    pub(super) fn open_group_info(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.is_some() {
            return;
        }
        let focus = cx.focus_handle();
        // the composer behind doesn't keep the keys
        focus.focus(window, cx);
        self.group = Some(Panel {
            id,
            info: None,
            loaded: false,
            reading: false,
            read_again: false,
            changing: 0,
            failure: None,
            read_failure: None,
            copied: false,
            focus,
            sheet_focus: cx.focus_handle(),
            sheet: None,
        });
        self.read_group(cx);
        cx.notify();
    }

    /// Done or Esc: back to the chat's composer. Changes on their way still land, and a picture
    /// being chosen.
    pub(super) fn close_group_info(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.group.take().is_some() {
            self.composer.update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
        }
    }

    /// Reads the open panel's group again; calls while a read runs are folded into one more. A
    /// failed read keeps what shows and says why.
    pub(super) fn read_group(&mut self, cx: &mut Context<Self>) {
        let (Some(client), Some(g)) = (self.client.clone(), self.group.as_mut()) else {
            return;
        };
        if g.reading {
            g.read_again = true;
            return;
        }
        g.reading = true;
        let id = g.id.clone();
        cx.spawn(async move |this, cx| loop {
            let read = Compat::new(client.group_info(id.clone())).await;
            let again = this.update(cx, |app, cx| {
                let me = app.own_aci.clone();
                let Some(g) = app.group.as_mut().filter(|g| g.id == id) else {
                    return false;
                };
                let mut people = vec![];
                match read {
                    Ok(info) => {
                        if let Some(i) = &info {
                            people.extend(i.members.iter().map(|m| m.aci.clone()));
                            people.extend(i.invited.iter().chain(&i.requesting).cloned());
                        }
                        // a new link isn't the one copied
                        let link = |i: &Option<GroupInfo>| i.as_ref().and_then(|i| i.link.clone());
                        if link(&info) != link(&g.info) {
                            g.copied = false;
                        }
                        g.info = info;
                        g.read_failure = None;
                    }
                    Err(e) => g.read_failure = Some(format!("Couldn't read the group: {}", describe(&e))),
                }
                g.loaded = true;
                g.reading = std::mem::take(&mut g.read_again);
                let again = g.reading;
                people.retain(|aci| Some(aci) != me.as_ref());
                app.load_names(people, cx);
                cx.notify();
                again
            });
            if !again.unwrap_or(false) {
                break;
            }
        })
        .detach();
    }

    /// Makes the changes to the open panel's group (`change_group_in`).
    pub(super) fn change_group(&mut self, changes: Vec<GroupChange>, cx: &mut Context<Self>) {
        if let Some(id) = self.group.as_ref().map(|g| g.id.clone()) {
            self.change_group_in(id, changes, cx);
        }
    }

    /// Makes the changes to group `id` one after the other (the core updates the chat as each
    /// lands), its panel's controls waiting meanwhile. The first failure shows in its panel, or
    /// above the chat list, with the group's name, once the panel is closed or shows another group.
    pub(super) fn change_group_in(&mut self, id: String, changes: Vec<GroupChange>, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        if changes.is_empty() {
            return;
        }
        if let Some(g) = self.group.as_mut().filter(|g| g.id == id) {
            g.changing += 1;
            g.failure = None;
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut failure = None;
            for change in changes {
                if let Err(e) = Compat::new(client.change_group(id.clone(), change)).await {
                    failure.get_or_insert(e);
                }
            }
            let _ = this.update(cx, |app, cx| {
                match app.group.as_mut().filter(|g| g.id == id) {
                    Some(g) => {
                        g.changing = g.changing.saturating_sub(1);
                        // another change's failure stays shown
                        let failed = failure.map(|e| server_failure("Couldn't change the group", &e));
                        g.failure = failed.or(g.failure.take());
                    }
                    None => {
                        if let Some(e) = failure {
                            let what = format!("Couldn't change {}", app.group_name(&id));
                            app.error = Some(server_failure(&what, &e));
                        }
                    }
                }
                app.read_group(cx);
                // the mention picker offers whoever is in it now
                if app.selected.as_deref() == Some(id.as_str()) {
                    app.load_members(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A group's name, for a failure said away from its panel.
    fn group_name(&self, id: &str) -> String {
        let chat = self.chats.iter().find(|c| c.id == id);
        chat.map_or("the group".into(), |c| text::title(c, self.own_aci.as_deref()))
    }

    /// Asks first, as the Mac app's confirmations, then makes the change, to the group asked
    /// about (the prompt doesn't block the window everywhere).
    fn confirm_group_change(
        &mut self,
        (title, detail, button): (&str, Option<&str>, &str),
        change: GroupChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.group.as_ref().map(|g| g.id.clone()) else {
            return;
        };
        let answer = window.prompt(PromptLevel::Warning, title, detail, &[button, "Cancel"], cx);
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this.update(cx, |app, cx| app.change_group_in(id, vec![change], cx));
            }
        })
        .detach();
    }

    pub(super) fn confirm_leave(&mut self, title: &str, window: &mut Window, cx: &mut Context<Self>) {
        let asked = format!("Leave {title}?");
        let detail = "You won't get its messages any more. The chat stays here.";
        let says = (asked.as_str(), Some(detail), "Leave Group");
        self.confirm_group_change(says, GroupChange::Leave, window, cx);
    }

    pub(super) fn confirm_remove(&mut self, aci: String, window: &mut Window, cx: &mut Context<Self>) {
        let asked = format!("Remove {}?", self.name(&aci));
        let says = (asked.as_str(), None, "Remove from Group");
        self.confirm_group_change(says, GroupChange::RemoveMember { aci }, window, cx);
    }

    pub(super) fn confirm_reset_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let says = (
            "Reset the group link?",
            Some("The link given out so far stops working."),
            "Reset Link",
        );
        self.confirm_group_change(says, GroupChange::ResetLink, window, cx);
    }

    /// Copy Link: the link holds the group's key, so it is copied, never shown or logged.
    pub(super) fn copy_group_link(&mut self, cx: &mut Context<Self>) {
        let Some(g) = &mut self.group else { return };
        if let Some(link) = g.info.as_ref().and_then(|i| i.link.clone()) {
            cx.write_to_clipboard(ClipboardItem::new_string(link));
            // shortcut: GPUI's write returns nothing, so a failed copy (a clipboard another app
            // holds on Windows) still says "Copied" where the Mac says "Couldn't copy the link";
            // read the clipboard back if that's seen (not on Wayland, whose write lands later)
            g.copied = true;
            cx.notify();
        }
    }

    /// Picture › Choose…: a picture file, sent as Signal's apps send one, to the group it was
    /// chosen for (the picker doesn't block the window everywhere).
    pub(super) fn choose_group_picture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.group.as_ref().map(|g| g.id.clone()) else {
            return;
        };
        // shortcut: every file shows, not only pictures as in the Mac app's picker (`[.image]`);
        // GPUI's has no type filter. One that isn't a picture is refused below; filter once
        // `PathPromptOptions` can
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let path = match chosen.await {
                Ok(Ok(Some(mut paths))) if !paths.is_empty() => paths.swap_remove(0),
                Ok(Err(e)) => {
                    let _ = this.update(cx, |app, cx| {
                        app.group_failed(&id, format!("Couldn't choose a picture: {e}"), cx)
                    });
                    return;
                }
                // cancelled
                _ => return,
            };
            let jpeg = cx
                .background_spawn(async move {
                    let bytes = std::fs::read(path).map_err(|e| format!("Couldn't open that file: {e}"))?;
                    group_picture(&bytes).map_err(|e| format!("That file isn't a picture Hush can read: {e}"))
                })
                .await;
            let _ = this.update(cx, |app, cx| match jpeg {
                Ok(image) => app.change_group_in(id, vec![GroupChange::Avatar { image }], cx),
                Err(why) => app.group_failed(&id, why, cx),
            });
        })
        .detach();
    }

    /// Says why in group `id`'s panel, or above the chat list once that panel is gone.
    fn group_failed(&mut self, id: &str, why: String, cx: &mut Context<Self>) {
        match self.group.as_mut().filter(|g| g.id == id) {
            Some(g) => g.failure = Some(why),
            None => self.error = Some(why),
        }
        cx.notify();
    }

    /// Edit Name and Description…, filled in with them.
    pub(super) fn edit_group_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(g) = &self.group else { return };
        let title = self.chats.iter().find(|c| c.id == g.id).map(|c| c.title.clone());
        let described = g.info.as_ref().map(|i| i.description.clone()).unwrap_or_default();
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Group name")
                .default_value(title.unwrap_or_default())
        });
        cx.subscribe_in(&name, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => this.save_sheet(window, cx),
            // Save waits for a name
            InputEvent::Change => cx.notify(),
            _ => {}
        })
        .detach();
        let description = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 6)
                .placeholder("Description")
                .default_value(described)
        });
        name.update(cx, |n, cx| n.focus(window, cx));
        self.open_sheet(Sheet::Details { name, description }, cx);
    }

    /// Add Members…: whom to add, from the people we chat with.
    pub(super) fn add_group_members(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        cx.subscribe_in(&search, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => this.save_sheet(window, cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        })
        .detach();
        search.update(cx, |s, cx| s.focus(window, cx));
        let chosen = HashSet::new();
        self.open_sheet(Sheet::Add { search, chosen }, cx);
    }

    fn open_sheet(&mut self, sheet: Sheet, cx: &mut Context<Self>) {
        if let Some(g) = self.group.as_mut().filter(|g| !g.busy()) {
            g.sheet = Some(sheet);
            cx.notify();
        }
    }

    /// Cancel or Esc: back to the panel.
    pub(super) fn close_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(g) = &mut self.group {
            g.sheet = None;
            g.focus.focus(window, cx);
            cx.notify();
        }
    }

    pub(super) fn toggle_new_member(&mut self, aci: String, cx: &mut Context<Self>) {
        if let Some(Sheet::Add { chosen, .. }) = self.group.as_mut().and_then(|g| g.sheet.as_mut()) {
            if !chosen.remove(&aci) {
                chosen.insert(aci);
            }
            cx.notify();
        }
    }

    /// Who Add Members… offers: the people we chat with who aren't members yet, by name.
    fn candidates(&self) -> Vec<(String, String)> {
        let info = self.group.as_ref().and_then(|g| g.info.as_ref());
        let members: HashSet<&str> = info.iter().flat_map(|i| &i.members).map(|m| m.aci.as_str()).collect();
        let addable = self.contacts.iter().filter(|(aci, _)| !members.contains(aci.as_str()));
        addable.cloned().collect()
    }

    /// The people ticked who are still to add (one may have joined meanwhile).
    fn adding(&self, chosen: &HashSet<String>) -> Vec<String> {
        let candidates = self.candidates().into_iter().map(|(aci, _)| aci);
        candidates.filter(|aci| chosen.contains(aci)).collect()
    }

    /// The sheet's Save or Add: its changes, made from the panel.
    pub(super) fn save_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(g) = &self.group else { return };
        let changes = match &g.sheet {
            Some(Sheet::Details { name, description }) => {
                let title = name.read(cx).value().to_string();
                if title.trim().is_empty() {
                    return;
                }
                let old_title = self.chats.iter().find(|c| c.id == g.id).map(|c| c.title.as_str());
                let old_description = g.info.as_ref().map(|i| i.description.as_str());
                detail_changes(
                    (old_title.unwrap_or_default(), old_description.unwrap_or_default()),
                    (&title, &description.read(cx).value()),
                )
            }
            Some(Sheet::Add { chosen, .. }) => {
                let acis = self.adding(chosen);
                if acis.is_empty() {
                    return;
                }
                vec![GroupChange::AddMembers { acis }]
            }
            None => return,
        };
        self.close_sheet(window, cx);
        self.change_group(changes, cx);
    }
}

/// What saving the name and description changes: each that differs from what it was, trimmed.
fn detail_changes(was: (&str, &str), now: (&str, &str)) -> Vec<GroupChange> {
    let (title, description) = (now.0.trim(), now.1.trim());
    let mut changes = vec![];
    if title != was.0.trim() {
        changes.push(GroupChange::Title { title: title.into() });
    }
    if description != was.1.trim() {
        changes.push(GroupChange::Description {
            description: description.into(),
        });
    }
    changes
}

/// Us first, then admins, then by name (`GroupInfoView.sorted`).
fn sorted<'a>(members: &'a [GroupMember], me: Option<&str>, name: impl Fn(&str) -> String) -> Vec<&'a GroupMember> {
    let mut sorted: Vec<&GroupMember> = members.iter().collect();
    sorted.sort_by_cached_key(|m| (Some(m.aci.as_str()) != me, !m.admin, name(&m.aci).to_lowercase()));
    sorted
}

/// A group picture as Signal's apps send one: a JPEG at most `PICTURE_SIDE` on its longer side,
/// upright, transparency on white (`GroupPicture.jpeg`); or why not.
/// shortcut: a colour profile isn't applied (the Mac app converts from it to sRGB), so the colours
/// are taken as sRGB; convert with the profile if a wide-gamut photo looks dull on the phones.
fn group_picture(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let picture = files::upright(bytes, PICTURE_SIDE)?.into_rgba8();
    let on_white = |c: u8, a: u8| ((u32::from(c) * u32::from(a) + 255 * (255 - u32::from(a))) / 255) as u8;
    let flat = image::RgbImage::from_fn(picture.width(), picture.height(), |x, y| {
        let [r, g, b, a] = picture.get_pixel(x, y).0;
        image::Rgb([on_white(r, a), on_white(g, a), on_white(b, a)])
    });
    let mut jpeg = vec![];
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
        .encode_image(&flat)
        .map_err(|e| e.to_string())?;
    Ok(jpeg)
}

#[cfg(feature = "snapshot")]
impl Hush {
    /// `--snapshot`'s Group Info: an admin's view of the Family group, with a sheet over it:
    /// `Some(true)` Edit Name and Description…, `Some(false)` Add Members… with the first one ticked.
    pub(super) fn demo_group(&mut self, sheet: Option<bool>, window: &mut Window, cx: &mut Context<Self>) {
        self.open_group_info("g:01".into(), window, cx);
        if let Some(g) = &mut self.group {
            g.info = Some(crate::demo::group_info());
            g.loaded = true;
        }
        self.names.extend(crate::demo::group_names());
        match sheet {
            Some(true) => self.edit_group_details(window, cx),
            Some(false) => {
                self.add_group_members(window, cx);
                let first = self.candidates().first().map(|(aci, _)| aci.clone());
                first.into_iter().for_each(|aci| self.toggle_new_member(aci, cx));
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{detail_changes, group_picture, sorted, PICTURE_SIDE};
    use sig_core::{GroupChange, GroupMember};

    #[test]
    fn saving_changes_only_what_differs_trimmed() {
        assert!(detail_changes(("Hikers", "Sundays"), (" Hikers ", "Sundays\n")).is_empty());
        assert_eq!(
            detail_changes(("Hikers", ""), ("Hikers", " Sundays at 9 ")),
            [GroupChange::Description {
                description: "Sundays at 9".into()
            }]
        );
        // a cleared description is sent empty
        assert_eq!(
            detail_changes(("Hikers", "Sundays"), ("Walkers", "")),
            [
                GroupChange::Title {
                    title: "Walkers".into()
                },
                GroupChange::Description {
                    description: String::new()
                }
            ]
        );
    }

    #[test]
    fn members_show_us_first_then_admins_then_by_name() {
        let member = |aci: &str, admin| GroupMember { aci: aci.into(), admin };
        let members = [
            member("z", false),
            member("b", true),
            member("me", false),
            member("a", false),
            member("c", true),
        ];
        let name = |aci: &str| match aci {
            "z" => "ana".to_string(),
            "a" => "Bogdan".into(),
            "b" => "Zoë".into(),
            "c" => "Carmen".into(),
            _ => "You".into(),
        };
        let order: Vec<&str> = sorted(&members, Some("me"), name)
            .iter()
            .map(|m| m.aci.as_str())
            .collect();
        assert_eq!(order, ["me", "c", "b", "z", "a"]);
    }

    #[test]
    fn a_group_picture_is_a_jpeg_at_most_1024_wide_on_white() {
        // a wide PNG, transparent but for a red right half
        let mut png = image::RgbaImage::new(2048, 1024);
        for (x, _, pixel) in png.enumerate_pixels_mut() {
            *pixel = if x >= 1024 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 0, 0])
            };
        }
        let mut bytes = std::io::Cursor::new(vec![]);
        png.write_to(&mut bytes, image::ImageFormat::Png).unwrap();

        let jpeg = group_picture(bytes.get_ref()).expect("a PNG converts");
        assert_eq!(image::guess_format(&jpeg).unwrap(), image::ImageFormat::Jpeg);
        let sent = image::load_from_memory(&jpeg).unwrap().into_rgb8();
        assert_eq!((sent.width(), sent.height()), (PICTURE_SIDE, PICTURE_SIDE / 2));
        let [r, g, b] = sent.get_pixel(10, 10).0;
        assert!(r > 245 && g > 245 && b > 245, "transparency is white: {r} {g} {b}");
        let [r, g, b] = sent.get_pixel(1000, 10).0;
        assert!(r > 230 && g < 30 && b < 30, "the colours stay: {r} {g} {b}");

        assert!(group_picture(b"not a picture").is_err());
    }
}

#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use std::path::PathBuf;

    use gpui_kit::{
        gpui, point, px, AnyWindowHandle, AppContext as _, Context, Entity, Focusable as _, KeyUpEvent, Keystroke,
        Modifiers, MouseButton, TestAppContext, VisualTestContext, Window, WindowOptions,
    };

    use super::super::Hush;
    use super::Sheet;
    use crate::demo::BOGDAN;
    use crate::Demo;

    fn open(screen: Demo, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Hush>) {
        let opened = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.bind_keys(crate::key_bindings());
            let (window, hush) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Hush::demo(screen, window, cx))
            })
            .expect("the window opens");
            (window, hush)
        });
        cx.run_until_parked();
        opened
    }

    fn in_window(
        window: AnyWindowHandle,
        hush: &Entity<Hush>,
        cx: &mut TestAppContext,
        f: impl FnOnce(&mut Hush, &mut Window, &mut Context<Hush>),
    ) {
        window
            .update(cx, |_, window, cx| hush.update(cx, |app, cx| f(app, window, cx)))
            .unwrap();
    }

    /// A file of its own in the temporary folder.
    fn file(name: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("hush-desktop-group-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[gpui::test]
    fn the_panel_keeps_the_keys_until_esc_closes_its_sheet_then_the_panel(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::AddMembers, cx);
        // whoever isn't a member yet: Bogdan, who asked to join, and not Ana
        let offered: Vec<String> =
            hush.read_with(cx, |app, _| app.candidates().into_iter().map(|(aci, _)| aci).collect());
        assert_eq!(offered, [BOGDAN]);

        // the chats behind wait
        cx.simulate_keystrokes(window, "alt-down secondary-2 secondary-shift-c");
        assert_eq!(
            hush.read_with(cx, |app, _| app.selected.clone()).as_deref(),
            Some("g:01")
        );

        cx.simulate_keystrokes(window, "escape");
        let (panel, sheet) = hush.read_with(cx, |app, _| {
            (
                app.group.is_some(),
                app.group.as_ref().is_some_and(|g| g.sheet.is_some()),
            )
        });
        assert!(panel && !sheet, "the sheet closes, the panel stays");

        cx.simulate_keystrokes(window, "escape");
        assert!(hush.read_with(cx, |app, _| app.group.is_none()));
        let composer = window
            .update(cx, |_, window, cx| {
                hush.read(cx).composer.focus_handle(cx).is_focused(window)
            })
            .unwrap();
        assert!(composer, "the keys go back to the chat");
        cx.simulate_keystrokes(window, "alt-down");
        assert_ne!(
            hush.read_with(cx, |app, _| app.selected.clone()).as_deref(),
            Some("g:01")
        );
    }

    #[gpui::test]
    fn a_notification_for_the_group_leaves_the_panel_and_one_for_another_chat_closes_it(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::AddMembers, cx);
        let shown = |hush: &Entity<Hush>, cx: &mut TestAppContext| {
            hush.read_with(cx, |app, _| app.group.as_ref().map(|g| g.sheet.is_some()))
        };
        // the group open: nothing changes, as in the Mac app, and Add Members keeps the keys
        in_window(window, &hush, cx, |app, window, cx| {
            app.select("g:01".into(), window, cx)
        });
        assert_eq!(shown(&hush, cx), Some(true));
        cx.simulate_keystrokes(window, "escape");
        assert_eq!(shown(&hush, cx), Some(false), "Esc closes the sheet");

        // another chat: the panel goes, with its sheet, and the keys go to that chat
        in_window(window, &hush, cx, |app, window, cx| {
            app.add_group_members(window, cx);
            app.select(format!("c:{}", crate::demo::ANA), window, cx)
        });
        assert_eq!(shown(&hush, cx), None);
        let composer = window
            .update(cx, |_, window, cx| {
                hush.read(cx).composer.focus_handle(cx).is_focused(window)
            })
            .unwrap();
        assert!(composer, "the keys go to the chat");
    }

    #[gpui::test]
    fn return_closes_the_panel_as_done_does_unless_a_control_has_the_keys(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::GroupInfo, cx);
        // Tab to Edit Name and Description…: Return presses it (on its release), as Space would
        cx.simulate_keystrokes(window, "tab enter");
        let mut vcx = VisualTestContext::from_window(window, cx);
        let keystroke = Keystroke::parse("enter").unwrap();
        vcx.simulate_event(KeyUpEvent { keystroke });
        let (panel, sheet) = hush.read_with(cx, |app, _| {
            (
                app.group.is_some(),
                app.group.as_ref().is_some_and(|g| g.sheet.is_some()),
            )
        });
        assert!(panel && sheet, "the button was pressed");

        let (window, hush) = open(Demo::GroupInfo, cx);
        cx.simulate_keystrokes(window, "shift-enter");
        assert!(hush.read_with(cx, |app, _| app.group.is_some()), "only Return itself");
        cx.simulate_keystrokes(window, "enter");
        assert!(hush.read_with(cx, |app, _| app.group.is_none()));
    }

    #[gpui::test]
    fn the_groups_name_can_be_selected_and_copied(cx: &mut TestAppContext) {
        let (window, _) = open(Demo::GroupInfo, cx);
        let mut cx = VisualTestContext::from_window(window, cx);
        let name = cx.debug_bounds("group-title").expect("the name is drawn");
        let (from, to) = (
            name.origin + point(px(1.), px(4.)),
            name.top_right() + point(px(-1.), px(4.)),
        );
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        cx.simulate_keystrokes("secondary-c");
        let copied = cx.read_from_clipboard().and_then(|c| c.text());
        assert_eq!(copied.as_deref(), Some("Family"));
    }

    #[gpui::test]
    fn the_files_picker_answered_after_the_panel_opened_leaves_it_the_keys(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::Chat, cx);
        let menu = file("Menu.txt", b"soup");
        cx.simulate_keystrokes(window, "secondary-shift-a");
        assert!(cx.did_prompt_for_paths());
        // the picker doesn't block the window everywhere (macOS)
        in_window(window, &hush, cx, |app, window, cx| {
            app.open_group_info("g:01".into(), window, cx)
        });
        let chosen = menu.clone();
        cx.simulate_path_prompt_response(move |_| Some(vec![chosen]));
        cx.run_until_parked();
        let panel = window
            .update(cx, |_, window, cx| {
                hush.read(cx).group.as_ref().is_some_and(|g| g.focus.is_focused(window))
            })
            .unwrap();
        assert!(panel, "the composer behind doesn't take the keys");
        std::fs::remove_file(menu).unwrap();
    }

    #[gpui::test]
    fn enter_saves_the_name_and_description_only_with_a_name(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::EditGroup, cx);
        let name = hush.read_with(cx, |app, _| match app.group.as_ref().and_then(|g| g.sheet.as_ref()) {
            Some(Sheet::Details { name, .. }) => name.clone(),
            _ => panic!("the sheet is open"),
        });
        let sheet = |hush: &Entity<Hush>, cx: &mut TestAppContext| {
            hush.read_with(cx, |app, _| app.group.as_ref().map(|g| g.sheet.is_some()))
        };
        let blank = name.clone();
        in_window(window, &hush, cx, move |_, window, cx| {
            blank.update(cx, |n, cx| n.set_value("  ", window, cx))
        });
        cx.simulate_keystrokes(window, "enter");
        assert_eq!(sheet(&hush, cx), Some(true), "a group needs a name");

        in_window(window, &hush, cx, move |_, window, cx| {
            name.update(cx, |n, cx| n.set_value("Walkers", window, cx))
        });
        cx.simulate_keystrokes(window, "enter");
        assert_eq!(sheet(&hush, cx), Some(false), "saved, back to the panel");
    }

    #[gpui::test]
    fn a_picture_that_cant_be_read_is_said_for_the_group_it_was_chosen_for(cx: &mut TestAppContext) {
        let (window, hush) = open(Demo::GroupInfo, cx);
        let note = file("note.txt", b"not a picture");
        let said = |hush: &Entity<Hush>, cx: &mut TestAppContext| {
            hush.read_with(cx, |app, _| {
                let panel = app.group.as_ref().map(|g| (g.id.clone(), g.failure.clone()));
                (panel, app.error.clone())
            })
        };
        let unreadable =
            |why: Option<String>| why.is_some_and(|w| w.starts_with("That file isn't a picture Hush can read"));

        in_window(window, &hush, cx, |app, window, cx| {
            app.choose_group_picture(window, cx)
        });
        assert!(cx.did_prompt_for_paths());
        let chosen = note.clone();
        cx.simulate_path_prompt_response(move |options| {
            assert!(options.files && !options.multiple && !options.directories);
            Some(vec![chosen])
        });
        cx.run_until_parked();
        let (panel, _) = said(&hush, cx);
        assert!(unreadable(panel.and_then(|(_, why)| why)), "said in its panel");

        // chosen for Family, answered once Book club's panel is open: not Book club's to say (or set)
        in_window(window, &hush, cx, |app, window, cx| {
            app.choose_group_picture(window, cx);
            app.close_group_info(window, cx);
            app.open_group_info("g:02".into(), window, cx);
        });
        let chosen = note.clone();
        cx.simulate_path_prompt_response(move |_| Some(vec![chosen]));
        cx.run_until_parked();
        let (panel, error) = said(&hush, cx);
        assert_eq!(panel, Some(("g:02".to_string(), None)));
        assert!(unreadable(error), "said above the chat list");
        std::fs::remove_file(note).unwrap();
    }
}
