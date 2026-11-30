//! The sidebar's width and whether it shows, and the window's size and place: kept between
//! launches, as the Mac app's window and split view are (by macOS; the widths are
//! `ContentView.swift`'s), in small files of their own in the data folder (as Settings' choices).
//! And the window's title bar, where the system leaves it to Hush.

use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::base::resize_handle;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{h_flex, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::view::{icon, label};
use super::{running, Home, Hush};
use crate::style::Palette;

actions!(hush, [ToggleSidebar]);

/// The Mac app's split view: the sidebar starts at its ideal width and drags between the others
/// (`ContentView.swift`).
const IDEAL: f32 = 340.;
const NARROWEST: f32 = 300.;
pub(super) const WIDEST: f32 = 460.;
/// Its space from the window's edges: macOS 26's sidebar floats inside the window.
pub(super) const INSET: f32 = 8.;
/// macOS: where the sidebar's button starts, after the window's buttons (`main.rs` puts the first
/// 22 in), as in the Mac app's split view.
/// shortcut: 86 is reckoned, not measured (snapshots don't draw the window's buttons); measure them
/// on macOS 26 if the button crowds them.
pub(super) const WINDOW_BUTTONS: f32 = 86.;
/// The title bar's height where Hush draws one (client-side decorations, as on GNOME's Wayland
/// session).
pub(super) const TITLE_BAR: f32 = 36.;
/// A drag or a window being moved changes them many times a second: written once still this long.
/// shortcut: a change in the last moment before quitting may be lost (with no core open Hush quits
/// at once); write it in `stop` too if that's missed.
const KEEP_AFTER: Duration = Duration::from_millis(300);
const SIDEBAR_FILE: &str = "sidebar";
const WINDOW_FILE: &str = "window";

/// ⌃⌘S, as the Mac app's View ▸ Hide Sidebar; Ctrl+Shift+S elsewhere (Ctrl+B makes text bold).
pub fn keys() -> Vec<KeyBinding> {
    let key = if cfg!(target_os = "macos") {
        "ctrl-cmd-s"
    } else {
        "ctrl-shift-s"
    };
    vec![KeyBinding::new(key, ToggleSidebar, None)]
}

/// The View menu's one item, saying what it does.
pub fn sidebar_item(hidden: bool) -> MenuItem {
    MenuItem::action(if hidden { "Show Sidebar" } else { "Hide Sidebar" }, ToggleSidebar)
}

/// The sidebar as left, the window's place, and their writing on its way.
#[derive(Default)]
pub(super) struct Layout {
    pub(super) sidebar: Sidebar,
    /// The window's place, as its file says it, once it moved or changed size.
    window: Option<String>,
    keeping: Option<Task<()>>,
    /// Made-up screens and tests force the title bar GNOME gets: macOS and GPUI's test platform
    /// report server-side decorations.
    #[cfg(feature = "snapshot")]
    pub(super) title_bar: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Sidebar {
    pub(super) width: f32,
    pub(super) hidden: bool,
}

impl Default for Sidebar {
    fn default() -> Self {
        Self {
            width: IDEAL,
            hidden: false,
        }
    }
}

impl Sidebar {
    /// "380", or "380 hidden"; one not kept, or not read, is the default.
    pub(super) fn read(folder: &Path) -> Self {
        let Some(kept) = read(folder, SIDEBAR_FILE) else {
            return Self::default();
        };
        let mut words = kept.split_whitespace();
        match words.next().and_then(number) {
            Some(width) => Self {
                width: width.clamp(NARROWEST, WIDEST),
                hidden: words.next() == Some("hidden"),
            },
            None => {
                tracing::warn!(file = SIDEBAR_FILE, "the sidebar kept isn't one known");
                Self::default()
            }
        }
    }

    fn line(self) -> String {
        let hidden = if self.hidden { " hidden" } else { "" };
        format!("{}{hidden}", self.width.round())
    }
}

/// A file of the data folder's, if there is one that reads.
fn read(folder: &Path, file: &str) -> Option<String> {
    match std::fs::read_to_string(folder.join(file)) {
        Ok(kept) => Some(kept),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            tracing::warn!(error = %e, file, "the window's layout kept couldn't be read");
            None
        }
    }
}

fn number(word: &str) -> Option<f32> {
    word.parse().ok().filter(|n: &f32| n.is_finite())
}

/// The window file: the display it was on, maximized or full screen or not, and its bounds there
/// (the size it goes back to from those), in GPUI's terms: the display's own on macOS, the
/// desktop's on Windows and X11.
/// shortcut: Wayland tells no window its place, so there x and y are the ones first asked for and
/// only a window on the first display comes back at its size; keep the size alone there if that's
/// missed.
fn window_line(display: &str, bounds: WindowBounds) -> String {
    let (state, b) = match bounds {
        WindowBounds::Windowed(b) => ("windowed", b),
        WindowBounds::Maximized(b) => ("maximized", b),
        WindowBounds::Fullscreen(b) => ("fullscreen", b),
    };
    let (x, y, w, h) = (b.origin.x, b.origin.y, b.size.width, b.size.height);
    format!(
        "{display} {state} {} {} {} {}",
        x.as_f32(),
        y.as_f32(),
        w.as_f32(),
        h.as_f32()
    )
}

/// Where the window file puts the window: on its display while that's connected and has the
/// window's middle on it; else nowhere (it opens centred, as at first).
fn placed(line: &str, displays: &[Rc<dyn PlatformDisplay>]) -> Option<(DisplayId, WindowBounds)> {
    let [display, state, x, y, w, h] = line.split_whitespace().collect::<Vec<_>>()[..] else {
        return None;
    };
    let b = Bounds::new(
        point(px(number(x)?), px(number(y)?)),
        size(px(number(w)?), px(number(h)?)),
    );
    let bounds = match state {
        "windowed" => WindowBounds::Windowed(b),
        "maximized" => WindowBounds::Maximized(b),
        "fullscreen" => WindowBounds::Fullscreen(b),
        _ => return None,
    };
    let on = displays
        .iter()
        .find(|d| d.uuid().is_ok_and(|uuid| uuid.to_string() == display))?;
    on.bounds().contains(&b.center()).then(|| (on.id(), bounds))
}

/// The window opens where it was last (maximized or full screen again), when that's still on a
/// display; the real app's only.
pub fn restore(options: &mut WindowOptions, cx: &App) {
    let kept = super::folder().ok().and_then(|folder| read(&folder, WINDOW_FILE));
    if let Some((display, bounds)) = kept.and_then(|line| placed(&line, &cx.displays())) {
        options.display_id = Some(display);
        options.window_bounds = Some(bounds);
    }
}

/// What dragging the sidebar's edge carries; nothing follows the pointer.
#[derive(Clone)]
pub(super) struct SidebarEdge;

impl Render for SidebarEdge {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// The sidebar's edge, between it and the chat: dragged, it resizes the sidebar. Only the pointer
/// says it's there, as on the Mac.
pub(super) fn sidebar_edge() -> Div {
    let handle = resize_handle::<SidebarEdge, SidebarEdge>("sidebar-edge", Axis::Horizontal)
        .with_appearance(Rc::new(|_, _, _| Some(Empty.into_any_element())))
        .on_drag(SidebarEdge, |edge, _, _, cx| cx.new(|_| edge.clone()));
    div().relative().my(px(INSET)).child(handle)
}

impl Hush {
    /// Hide Sidebar or Show Sidebar: the chat takes the window, or gives the sidebar its width
    /// back.
    pub(super) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        let hidden = !self.layout.sidebar.hidden;
        self.layout.sidebar.hidden = hidden;
        cx.set_menus(crate::menus(hidden));
        self.keep_layout(cx);
        cx.notify();
    }

    /// The search is in the sidebar: what asks for it shows it.
    pub(super) fn show_sidebar(&mut self, cx: &mut Context<Self>) {
        if self.layout.sidebar.hidden {
            self.toggle_sidebar(cx);
        }
    }

    /// For the View menu, which says so.
    pub fn sidebar_hidden(&self) -> bool {
        self.layout.sidebar.hidden
    }

    /// Its edge dragged to `x` from the chats' left edge.
    pub(super) fn resize_sidebar(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let width = (x.as_f32() - INSET).clamp(NARROWEST, WIDEST);
        if width != self.layout.sidebar.width {
            self.layout.sidebar.width = width;
            self.keep_layout(cx);
            cx.notify();
        }
    }

    /// The window moved or changed size: its place is kept, on the display it's on.
    pub(super) fn window_moved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(display) = window.display(cx) else { return };
        // as `placed` asks; not where Windows parks a minimized window, closed there (`running`)
        let shown = display.bounds().contains(&window.bounds().center());
        let Some(uuid) = display.uuid().ok().filter(|_| shown) else {
            return;
        };
        self.layout.window = Some(window_line(&uuid.to_string(), window.window_bounds()));
        self.keep_layout(cx);
    }

    /// Writes the sidebar and the window's place once they stop changing; not without a data
    /// folder (made-up screens, most tests).
    fn keep_layout(&mut self, cx: &mut Context<Self>) {
        let Some(folder) = cx.try_global::<Home>().map(|home| home.folder.clone()) else {
            return;
        };
        let (sidebar, window) = (self.layout.sidebar.line(), self.layout.window.clone());
        // the one before, not written yet, is dropped
        self.layout.keeping = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(KEEP_AFTER).await;
            let written = std::fs::create_dir_all(&folder)
                .and_then(|_| std::fs::write(folder.join(SIDEBAR_FILE), sidebar))
                .and_then(|_| window.map_or(Ok(()), |line| std::fs::write(folder.join(WINDOW_FILE), line)));
            if let Err(e) = written {
                tracing::warn!(error = %e, "the window's layout couldn't be kept");
            }
        }));
    }

    /// The sidebar's button (the Mac app's split view's): on macOS in the sidebar by the window's
    /// buttons, or at the start of the chat's toolbar while the sidebar is hidden; elsewhere always
    /// at the start of the chat's toolbar.
    pub(super) fn render_sidebar_button(&self, p: Palette, cx: &mut Context<Self>) -> Button {
        let said = if self.layout.sidebar.hidden {
            "Show Sidebar"
        } else {
            "Hide Sidebar"
        };
        Button::new("toggle-sidebar")
            .debug_selector(|| "toggle-sidebar".into())
            .ghost()
            .icon(icon("panel-left", 15., p.secondary))
            .accessibility_label(said)
            .tooltip(said)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)))
    }

    /// The chat's toolbar's start, unless the sidebar's button is in the sidebar: room for the
    /// window's buttons too on macOS.
    pub(super) fn render_toolbar_start(&self, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let (mac, hidden) = (cfg!(target_os = "macos"), self.layout.sidebar.hidden);
        let start = h_flex()
            .h_full()
            .flex_none()
            .pl(px(if mac { WINDOW_BUTTONS } else { 10. }))
            .child(self.render_sidebar_button(p, cx));
        (hidden || !mac).then_some(start)
    }

    /// The window's title bar where the system leaves it to Hush (GPUI's client-side decorations,
    /// as on GNOME's Wayland session, which has no xdg-decoration). A drag moves the window, a
    /// double click maximizes or restores it, a right click opens the system's window menu where it
    /// has one; Minimize and Maximize show where the system offers them, Close always. The frame
    /// around the window (its shadow, border and resize edges) is gpui-component's. Elsewhere the
    /// system draws its own (on macOS, its buttons over the sidebar).
    pub(super) fn render_title_bar(&self, p: Palette, window: &mut Window, cx: &mut Context<Self>) -> Option<Div> {
        let decorations = window.window_decorations();
        #[cfg(feature = "snapshot")]
        let decorations = match self.layout.title_bar {
            true => Decorations::Client {
                tiling: Tiling::default(),
            },
            false => decorations,
        };
        if !matches!(decorations, Decorations::Client { .. }) {
            return None;
        }
        // a press moves the window only once the pointer moves, so a double click still maximizes
        // it (as gpui-component's and Zed's title bars do)
        let pressed = window.use_keyed_state("title-bar-pressed", cx, |_, _| false);
        let set = |to: bool| {
            let pressed = pressed.clone();
            move |cx: &mut App| pressed.update(cx, |p, _| *p = to)
        };
        let (down, up, out) = (set(true), set(false), set(false));
        let controls = window.window_controls();
        let drag = div()
            .id("title-bar-drag")
            .flex_1()
            .h_full()
            .on_click(|e, window, _| {
                if e.click_count() == 2 {
                    window.zoom_window()
                }
            })
            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                // the press is the window's: no text selection starts from it, so none follows the
                // pointer once the compositor has kept its release
                gpui_kit::base::GlobalState::suppress_text_selection(cx);
                down(cx)
            })
            .on_mouse_up(MouseButton::Left, move |_, _, cx| up(cx))
            .on_mouse_down_out(move |_, _, cx| out(cx))
            .on_mouse_move(move |e, window, cx| {
                // with the button still down: a press whose release went elsewhere moves nothing
                if pressed.update(cx, |p, _| std::mem::take(p)) && e.dragging() {
                    window.start_window_move();
                }
            })
            .when(controls.window_menu, |drag| {
                drag.on_mouse_down(MouseButton::Right, |e, window, _| window.show_window_menu(e.position))
            });
        // GNOME's own aren't in the Tab order either: the keyboard has Super+H, Super+↑ and Alt+F4
        let button = |id: &'static str, name: &str, said: &'static str| {
            Button::new(id)
                .debug_selector(move || id.into())
                .ghost()
                .small()
                .tab_stop(false)
                .icon(icon(name, 14., p.secondary))
                .accessibility_label(said)
        };
        let (zoom, zoom_said) = if window.is_maximized() {
            ("window-restore", "Restore")
        } else {
            ("window-maximize", "Maximize")
        };
        let hush = cx.entity().downgrade();
        Some(
            h_flex()
                .debug_selector(|| "title-bar".into())
                .relative()
                .h(px(TITLE_BAR))
                .flex_none()
                .pr(px(6.))
                .gap(px(2.))
                // outside the window's root, which sets the text's size for the rest
                .text_size(px(13.))
                .bg(p.window)
                .child(drag)
                .when(controls.minimize, |bar| {
                    bar.child(
                        button("title-bar-minimize", "window-minimize", "Minimize")
                            .on_click(|_, window, _| window.minimize_window()),
                    )
                })
                .when(controls.maximize, |bar| {
                    bar.child(
                        button("title-bar-maximize", zoom, zoom_said).on_click(|_, window, _| window.zoom_window()),
                    )
                })
                .child(
                    button("title-bar-close", "window-close", "Close").on_click(move |_, window, cx| {
                        // as the system's: out of sight while the core is open
                        if running::closing(&hush, window, cx) {
                            window.remove_window();
                        }
                    }),
                )
                // centred on the window, as GNOME's; it takes no clicks from the drag or the buttons
                // under it
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(p.secondary)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(label("title-bar-title", Role::Label, "Hush")),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Sidebar, SIDEBAR_FILE};

    #[test]
    fn the_sidebar_is_kept_as_left_within_the_mac_apps_widths() {
        let folder = std::env::temp_dir().join(format!("hush-desktop-sidebar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(Sidebar::read(&folder), Sidebar::default(), "none kept yet");
        std::fs::create_dir_all(&folder).unwrap();
        let kept = |line: &str| {
            std::fs::write(folder.join(SIDEBAR_FILE), line).unwrap();
            Sidebar::read(&folder)
        };
        let sidebar = |width, hidden| Sidebar { width, hidden };
        assert_eq!(kept("380 hidden"), sidebar(380., true));
        assert_eq!(kept("380"), sidebar(380., false));
        assert_eq!(kept("900"), sidebar(460., false), "no wider than the Mac app's");
        assert_eq!(kept("100"), sidebar(300., false), "nor narrower");
        assert_eq!(kept("NaN hidden"), Sidebar::default());
        assert_eq!(kept("wide"), Sidebar::default());
        assert_eq!(sidebar(340.4, true).line(), "340 hidden");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

/// The sidebar and the window in a real (headless) window: `cargo test -p hush-desktop --features
/// snapshot`.
#[cfg(all(test, feature = "snapshot"))]
mod window_tests {
    use std::time::Duration;

    use gpui_kit::base::TextSelection;
    use gpui_kit::prelude::*;
    use gpui_kit::{
        div, gpui, point, px, size, Action, Bounds, Context, Modifiers, MouseButton, OwnedMenuItem, TestAppContext,
        VisualTestContext, Window, WindowBounds, WindowOptions,
    };

    use super::super::{DialogKind, Home, Hush};
    use super::{placed, window_line, ToggleSidebar, INSET, KEEP_AFTER, SIDEBAR_FILE, TITLE_BAR, WINDOW_FILE};
    use crate::Demo;

    fn open(screen: Demo, cx: &mut TestAppContext) -> (VisualTestContext, gpui_kit::Entity<Hush>) {
        open_at(screen, None, cx)
    }

    fn open_at(
        screen: Demo,
        bounds: Option<WindowBounds>,
        cx: &mut TestAppContext,
    ) -> (VisualTestContext, gpui_kit::Entity<Hush>) {
        let (window, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.bind_keys(crate::key_bindings());
            let options = WindowOptions {
                window_bounds: bounds,
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Hush::demo(screen, window, cx)))
                .expect("the window opens")
        });
        let cx = VisualTestContext::from_window(window, cx);
        cx.run_until_parked();
        (cx, hush)
    }

    /// The View menu's item, as the menu bar shows it.
    fn view_item(cx: &mut VisualTestContext) -> String {
        let menus = cx.update(|_, cx| cx.get_menus()).expect("the menus are set");
        let view = menus
            .into_iter()
            .find(|m| m.name.as_ref() == "View")
            .expect("a View menu");
        match view.items.first() {
            Some(OwnedMenuItem::Action { name, .. }) => name.clone(),
            _ => panic!("the View menu's first item is an action"),
        }
    }

    #[gpui::test]
    fn the_sidebar_drags_between_the_mac_apps_widths(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::Chat, cx);
        let width = |cx: &mut VisualTestContext| cx.debug_bounds("sidebar").expect("drawn").size.width;
        assert_eq!(width(&mut cx), px(340.), "the Mac app's ideal at first");
        // its edge, between it and the chat
        let edge = point(px(8. + 340.), px(300.));
        cx.simulate_mouse_down(edge, MouseButton::Left, Modifiers::none());
        // the drag starts once the pointer has gone a few pixels
        cx.simulate_mouse_move(point(px(360.), px(300.)), MouseButton::Left, Modifiers::none());
        for (x, drawn) in [(600., 460.), (100., 300.), (408., 400.)] {
            cx.simulate_mouse_move(point(px(x), px(300.)), MouseButton::Left, Modifiers::none());
            assert_eq!(width(&mut cx), px(drawn), "dragged to {x}");
        }
        cx.simulate_mouse_up(point(px(408.), px(300.)), MouseButton::Left, Modifiers::none());
        assert_eq!(hush.read_with(&cx, |app, _| app.layout.sidebar.width), 400.);
    }

    /// Hush inset as by gpui-component's frame (its shadow and border) around a window with
    /// client-side decorations, which the test's window doesn't have.
    struct Framed(gpui_kit::Entity<Hush>);

    impl Render for Framed {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().p(px(21.)).child(self.0.clone())
        }
    }

    #[gpui::test]
    fn the_sidebar_edge_stays_under_the_pointer_inside_the_windows_frame(cx: &mut TestAppContext) {
        let (window, hush) = cx.update(|cx| {
            gpui_kit::init(cx);
            let mut hush = None;
            let (window, _) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                let app = cx.new(|cx| Hush::demo(Demo::Chat, window, cx));
                hush = Some(app.clone());
                cx.new(|_| Framed(app))
            })
            .expect("the window opens");
            (window, hush.expect("built"))
        });
        let mut cx = VisualTestContext::from_window(window, cx);
        cx.run_until_parked();
        with_title_bar(&hush, &mut cx);
        let sidebar = cx.debug_bounds("sidebar").expect("drawn");
        let y = sidebar.center().y;
        cx.simulate_mouse_down(point(sidebar.right(), y), MouseButton::Left, Modifiers::none());
        // the drag starts once the pointer has gone a few pixels
        cx.simulate_mouse_move(
            point(sidebar.right() + px(20.), y),
            MouseButton::Left,
            Modifiers::none(),
        );
        let to = sidebar.left() + px(400.);
        cx.simulate_mouse_move(point(to, y), MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(point(to, y), MouseButton::Left, Modifiers::none());
        assert_eq!(cx.debug_bounds("sidebar").expect("drawn").right(), to);
    }

    #[gpui::test]
    fn the_sidebar_hides_and_shows_from_the_menu_its_keys_and_its_button(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::Chat, cx);
        cx.update(|_, cx| cx.set_menus(crate::menus(false)));
        cx.update(|window, _| window.activate_window());
        let hidden = |cx: &mut VisualTestContext| hush.read_with(cx, |app, _| app.sidebar_hidden());
        // asked of the app, as macOS asks it as the menu opens (not inside the window's update)
        let offered = |cx: &mut VisualTestContext| cx.cx.update(|cx| cx.is_action_available(&ToggleSidebar));
        assert!(offered(&mut cx));
        assert_eq!(view_item(&mut cx), "Hide Sidebar");
        let keys = if cfg!(target_os = "macos") {
            "ctrl-cmd-s"
        } else {
            "ctrl-shift-s"
        };

        cx.simulate_keystrokes(keys);
        assert!(hidden(&mut cx));
        assert_eq!(cx.debug_bounds("sidebar"), None, "the chat takes the window");
        assert_eq!(view_item(&mut cx), "Show Sidebar");
        // the chat's toolbar has its button, after the window's buttons on macOS
        let button = cx.debug_bounds("toggle-sidebar").expect("the button is drawn");
        let room = if cfg!(target_os = "macos") {
            super::WINDOW_BUTTONS
        } else {
            10.
        };
        assert_eq!(button.origin.x, px(room));
        cx.simulate_click(button.center(), Modifiers::none());
        assert!(!hidden(&mut cx));
        assert_eq!(view_item(&mut cx), "Hide Sidebar");
        assert!(cx.debug_bounds("sidebar").is_some());

        // Find Chat shows it again, for its search field
        cx.dispatch_action(ToggleSidebar);
        assert!(hidden(&mut cx));
        cx.simulate_keystrokes("secondary-k");
        assert!(!hidden(&mut cx));
        let searching = cx.update(|window, cx| {
            use gpui_kit::Focusable as _;
            hush.read(cx).search.focus_handle(cx).is_focused(window)
        });
        assert!(searching);

        // with no chat open too
        cx.simulate_keystrokes("escape secondary-shift-c");
        cx.dispatch_action(ToggleSidebar);
        assert!(hidden(&mut cx));
        let button = cx.debug_bounds("toggle-sidebar").expect("the button is drawn");
        cx.simulate_click(button.center(), Modifiers::none());
        assert!(!hidden(&mut cx));

        // not under a dialog, as the Chats menu
        cx.update(|window, cx| hush.update(cx, |app, cx| app.open_dialog(DialogKind::Username, window, cx)));
        cx.run_until_parked();
        assert!(!offered(&mut cx), "{}", ToggleSidebar.name());
        cx.simulate_keystrokes(keys);
        assert!(!hidden(&mut cx));
    }

    #[gpui::test]
    fn the_title_bar_shows_only_where_the_system_leaves_it_to_hush(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::Chat, cx);
        // the system draws one (macOS, Windows, X11, KDE), as for the test's window
        assert_eq!(cx.debug_bounds("title-bar"), None);
        let alone = cx.debug_bounds("sidebar").expect("drawn");
        assert_eq!(alone.origin.y, px(INSET));

        // GNOME on Wayland: across the window's top, the chats under it
        let bar = with_title_bar(&hush, &mut cx);
        let width = cx.update(|window, _| window.viewport_size().width);
        assert_eq!(bar, Bounds::new(point(px(0.), px(0.)), size(width, px(TITLE_BAR))));
        let under = cx.debug_bounds("sidebar").expect("drawn");
        assert_eq!(under.origin.y, px(TITLE_BAR + INSET));
        assert_eq!(
            under.bottom(),
            alone.bottom(),
            "the chats still end at the window's foot"
        );
        for button in ["title-bar-minimize", "title-bar-maximize", "title-bar-close"] {
            let drawn = cx.debug_bounds(button).unwrap_or_else(|| panic!("{button} drawn"));
            assert!(bar.contains(&drawn.center()), "{button} in the bar");
        }
    }

    /// The title bar GNOME gets, drawn: its bounds.
    fn with_title_bar(hush: &gpui_kit::Entity<Hush>, cx: &mut VisualTestContext) -> Bounds<gpui_kit::Pixels> {
        hush.update(cx, |app, cx| {
            app.layout.title_bar = true;
            cx.notify();
        });
        cx.debug_bounds("title-bar").expect("drawn")
    }

    #[gpui::test]
    fn a_click_or_a_pass_over_the_title_bar_neither_moves_nor_maximizes_the_window_nor_selects(
        cx: &mut TestAppContext,
    ) {
        let (mut cx, hush) = open(Demo::Chat, cx);
        let bar = with_title_bar(&hush, &mut cx);
        // its drag, clear of the buttons; GPUI's test window panics on a move or a maximize, so
        // either fails this test
        let at = point(bar.origin.x + px(40.), bar.center().y);
        cx.simulate_mouse_move(at, None, Modifiers::none());
        cx.simulate_click(at, Modifiers::none());
        cx.simulate_mouse_move(point(at.x + px(20.), at.y), None, Modifiers::none());

        // a press whose release the compositor keeps, as it moves the window: no text selection
        // follows the pointer over the messages afterwards
        cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
        // down the timeline where the others' messages start, over their text whatever the hour
        // moves them by (a day line among the demo's)
        let x = cx.debug_bounds("sidebar").expect("drawn").right() + px(92.);
        let height = cx.update(|window, _| window.viewport_size().height);
        let (mut y, mut over_text) = (bar.bottom(), false);
        while y < height {
            let over = point(x, y);
            y += px(10.);
            cx.simulate_mouse_move(over, None, Modifiers::none());
            // a frame between, as the screen gives the selection
            cx.update(|window, cx| {
                window.refresh();
                let _ = window.draw(cx);
            });
            over_text |= cx.update(|window, cx| TextSelection::is_selectable_at(over, window, cx));
        }
        assert!(over_text, "the pointer went over the messages' text");
        assert!(!cx.update(TextSelection::has_selection));
    }

    #[gpui::test]
    fn starting_over_keeps_the_sidebar_as_left(cx: &mut TestAppContext) {
        let (mut cx, hush) = open(Demo::Chat, cx);
        cx.dispatch_action(ToggleSidebar);
        cx.update(|window, cx| hush.update(cx, |app, cx| app.restart(false, window, cx)));
        // relinking or a restore: the View menu still says Show Sidebar
        assert!(hush.read_with(&cx, |app, _| app.sidebar_hidden()));
    }

    /// A data folder of the test's own for what's kept.
    fn home(name: &str, cx: &mut VisualTestContext) -> std::path::PathBuf {
        let folder = std::env::temp_dir().join(format!("hush-desktop-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let set = folder.clone();
        cx.update(|_, cx| {
            cx.set_global(Home {
                folder: set,
                key: |_| Err("no key in tests".into()),
                forget_key: |_| Ok(()),
            })
        });
        folder
    }

    #[gpui::test]
    fn a_window_out_of_sight_keeps_its_last_place(cx: &mut TestAppContext) {
        // where Windows parks a minimized window, as closing it does there (`running::hide`)
        let parked = Bounds::new(point(px(-32000.), px(-32000.)), size(px(1000.), px(720.)));
        let (mut cx, _) = open_at(Demo::Chat, Some(WindowBounds::Windowed(parked)), cx);
        let folder = home("parked", &mut cx);
        cx.simulate_resize(size(px(1100.), px(800.)));
        cx.executor().advance_clock(KEEP_AFTER + Duration::from_millis(1));
        cx.run_until_parked();
        assert!(
            !folder.join(WINDOW_FILE).exists(),
            "the place it was maximized at stays"
        );
    }

    #[gpui::test]
    fn the_sidebar_and_the_window_are_kept_once_still(cx: &mut TestAppContext) {
        let (mut cx, _) = open(Demo::Chat, cx);
        let folder = home("layout", &mut cx);
        cx.dispatch_action(ToggleSidebar);
        cx.simulate_resize(size(px(1100.), px(800.)));
        cx.run_until_parked();
        assert!(!folder.join(WINDOW_FILE).exists(), "not while it changes");
        cx.executor().advance_clock(KEEP_AFTER + Duration::from_millis(1));
        cx.run_until_parked();
        assert_eq!(
            std::fs::read_to_string(folder.join(SIDEBAR_FILE)).unwrap(),
            "340 hidden"
        );

        // the next launch opens it there: on its display, while that's connected
        let line = std::fs::read_to_string(folder.join(WINDOW_FILE)).unwrap();
        let displays = cx.update(|_, cx| cx.displays());
        let (display, bounds) = placed(&line, &displays).expect("on the display it was on");
        assert_eq!(display, displays[0].id());
        assert_eq!(bounds.get_bounds().size, size(px(1100.), px(800.)));
        let uuid = displays[0].uuid().unwrap().to_string();
        let at = |x: f32, y: f32| Bounds::new(point(px(x), px(y)), size(px(1000.), px(720.)));
        for state in [
            WindowBounds::Fullscreen(at(40., 40.)),
            WindowBounds::Maximized(at(40., 40.)),
        ] {
            assert_eq!(placed(&window_line(&uuid, state), &displays), Some((display, state)));
        }
        let gone = window_line(
            "6c0e6a1e-0000-4000-8000-000000000000",
            WindowBounds::Windowed(at(40., 40.)),
        );
        assert_eq!(placed(&gone, &displays), None, "its display unplugged");
        let off = window_line(&uuid, WindowBounds::Windowed(at(1500., 40.)));
        assert_eq!(placed(&off, &displays), None, "mostly off its display");
        assert_eq!(placed("garbled", &displays), None);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
