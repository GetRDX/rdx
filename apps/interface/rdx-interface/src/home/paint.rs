//! The home window's elements, drawn with the shared [`crate::kit`]. Nothing here decides what the list shows: that is
//! [`crate::list::list_view`] and `rdx_app_chrome::connect::row_shows`.

use super::{
    CheckForUpdates, FindComputer, FocusNext, FocusPrev, GoAccount, GoComputers, GoGuestLinks,
    GoThisComputer, Home, KEY_CONTEXT, LeaveSettings, PasteGuestLink, RefreshComputers,
    ShowWelcome,
};
use crate::a11y::{mark_ambient, mark_busy, mark_disabled, push_text_run};
use crate::app::ShowSettings;
use crate::appearance::{colour, rem};
use crate::device_sheet;
use crate::fonts::Faces;
use crate::kit::{
    ButtonLook, CONTROL_HEIGHT, Kit, Press, RADIUS_CONTROL, RADIUS_PANEL, ROW_PADDING, SECTION_GAP,
    Voice, press, pressable, size, status_of,
};
use crate::list::ListView;
use crate::pages;
use crate::{commands, pairing, sheet};
use gpui::{
    AnyElement, Context, ElementId, FocusHandle, Focusable, FontWeight, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, Orientation, ParentElement, Role, ScrollEvent,
    SharedString, StatefulInteractiveElement, Styled, Window, div, prelude::*,
};
use rdx_app::look::resolve::{Block, Resolved};
use rdx_app_chrome::connect::{self, RowShows};
use rdx_app_chrome::device_sheet::can_list_apps;
use rdx_app_chrome::home::{self as rules, HomeSection, Mark};
use rdx_app_chrome::hub::{Page, Reading, local_network_state};
use rdx_viewer_core::facade::{
    DeviceGlyph, DeviceGroup, DeviceRow, LocalNetworkAlert, TailscaleFilterMode, group_title,
};
use rdx_words::{app, app_shell, interface};
use std::ops::Deref;

/// The skeleton's placeholder rows.
const SKELETON_ROWS: usize = 4;
/// Widths in points.
const SIDEBAR_WIDTH: u16 = 184;
const STATUS_WIDTH: u16 = 148;
const ROW_END_WIDTH: u16 = 88;
/// A row's More…, in its own slot after Connect or Pair, so those line up from row to row
/// whether a row has a More… or not.
const MORE_WIDTH: u16 = 76;
/// The width a row's name (or a refusal, or a join's failure) asks for before the row wraps.
const ROW_WORDS_BASIS: u16 = 180;
/// The width the Local Network banner's words ask for before its button wraps under them.
const BANNER_WORDS_BASIS: u16 = 240;
/// The width the search field asks for before the list's buttons wrap under it.
const SEARCH_BASIS: u16 = 200;
const PROGRESS_WIDTH: u16 = 96;
const SKELETON_NAME_WIDTHS: [u16; 3] = [192, 144, 240];
const SKELETON_BAR_HEIGHT: u16 = 10;

/// What the window drew itself before the rest, from its own state: the Account and This PC
/// pages while they are the page, the sheet or the Welcome that covers the window, and the
/// words of the Computers list's live region.
pub(super) struct Drawn {
    pub(super) account: Option<AnyElement>,
    pub(super) this_pc: Option<AnyElement>,
    pub(super) cover: Option<AnyElement>,
    /// The update card, above the told line at the foot of the page's pane.
    pub(super) update_card: Option<AnyElement>,
    /// The told line at the foot of the page's pane; the Welcome draws its own in its footer.
    pub(super) told: Option<AnyElement>,
    /// The words the Computers list's live region carries ([`super::announced`]).
    pub(super) announcement: Option<SharedString>,
}

/// Whether `page` is drawn as the Computers list: every page that is not one of the pages
/// [`Paint::page`] draws by itself.
pub(super) fn shows_computers(page: Page) -> bool {
    !matches!(
        page,
        Page::Settings | Page::GuestLinks | Page::Account | Page::ThisPc
    )
}

/// The window's focus handles of one row's Tab stops (`Home::row_focus` and its siblings): the
/// lead, which holds the row's words and sits beside the buttons, and each button.
struct RowStops<'a> {
    lead: Option<&'a FocusHandle>,
    track: Option<&'a FocusHandle>,
    go: Option<&'a FocusHandle>,
    apps: Option<&'a FocusHandle>,
    more: Option<&'a FocusHandle>,
    cancel: Option<&'a FocusHandle>,
    retry: Option<&'a FocusHandle>,
    dismiss: Option<&'a FocusHandle>,
}

pub(super) struct Paint {
    kit: Kit,
    /// The narrow layout ([`crate::layout`]): the sidebar a strip across the top, and a row's
    /// status and button under its name.
    is_narrow: bool,
}

impl Deref for Paint {
    type Target = Kit;

    fn deref(&self) -> &Kit {
        &self.kit
    }
}

impl Paint {
    pub(super) fn new(
        resolved: Resolved,
        faces: Faces,
        is_narrow: bool,
        held: Option<FocusHandle>,
        is_keyboard: bool,
    ) -> Self {
        Self {
            kit: Kit::new(resolved, faces, held).with_keyboard(is_keyboard),
            is_narrow,
        }
    }

    pub(super) fn home(
        &self,
        home: &Home,
        view: ListView,
        skeleton_opacity: u8,
        drawn: Drawn,
        window: &Window,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        let Drawn {
            account,
            this_pc,
            cover,
            update_card,
            told,
            announcement,
        } = drawn;
        let sheet = home.pairings.face().map(|face| {
            let handlers = home.pairing_handlers(cx);
            pairing::paint::pairing_sheet(
                self,
                &home.modal,
                &face,
                &home.code_focus,
                handlers,
                home.told_lines.pairing(),
                window,
            )
        });
        let is_under_sheet = sheet.is_some() || cover.is_some();
        // While a sheet is open, everything under it is hidden from accessibility, so a screen
        // reader's own navigation does not leave the sheet either.
        let content = div()
            .id("content")
            .when(is_under_sheet, |content| {
                content
                    .role(Role::Group)
                    .a11y_synthetic_children(sheet::mark_hidden)
            })
            .size_full()
            .flex()
            .when(self.is_narrow, |content| content.flex_col())
            .child(self.sidebar(home, cx))
            .child(self.pane_with_told(
                self.page(
                    home,
                    view,
                    skeleton_opacity,
                    Drawn {
                        account,
                        this_pc,
                        cover: None,
                        update_card: None,
                        told: None,
                        announcement: None,
                    },
                    window,
                    cx,
                ),
                update_card,
                told,
            ));
        let root =
            div()
                .id("home")
                .key_context(KEY_CONTEXT)
                .track_focus(&home.root_focus)
                .on_action(cx.listener(|home, _: &FocusNext, window, cx| {
                    home.advance_focus(true, window, cx)
                }))
                .on_action(cx.listener(|home, _: &FocusPrev, window, cx| {
                    home.advance_focus(false, window, cx)
                }))
                .on_action(
                    cx.listener(|home, _: &ShowWelcome, window, cx| home.open_welcome(window, cx)),
                );
        self.commands(root, home, cx)
            .relative()
            .size_full()
            .font_family(self.faces.sans)
            .bg(self.colour("bg/base"))
            .text_color(self.colour("fg/primary"))
            .child(content)
            // Beside the content, outside what a sheet hides, so a sheet opening or closing never
            // removes or adds the region's node (an adapter announces a live node as it is
            // added). It is drawn on the pages whose pane is the Computers list.
            .children(
                announcement
                    .filter(|_| shows_computers(home.page))
                    .map(|words| self.announcement(words)),
            )
            .children(sheet)
            .children(cover)
            .into_any_element()
    }

    /// The listeners of the window's menu commands and keys, each registered only while its rule
    /// ([`crate::commands`]) says the command is available: GPUI enables a menu item only while
    /// its action has a listener on the focused element's path, and a key whose command is not
    /// available does nothing. They sit on the window's root, which every element holds the
    /// keyboard under, so a command is available whichever control has it.
    fn commands(
        &self,
        root: gpui::Stateful<gpui::Div>,
        home: &Home,
        cx: &mut Context<Home>,
    ) -> gpui::Stateful<gpui::Div> {
        let is_covered = home.is_covered();
        let can_check = home.can_check_for_updates(cx);
        let root = root
            .when(can_check, |root| {
                root.on_action(
                    cx.listener(|home, _: &CheckForUpdates, _, cx| home.check_for_updates(cx)),
                )
            })
            .when(home.can_paste_link(), |root| {
                root.on_action(
                    cx.listener(|home, _: &PasteGuestLink, _, cx| home.paste_guest_link(cx)),
                )
            })
            .when(commands::can_find(is_covered), |root| {
                root.on_action(
                    cx.listener(|home, _: &FindComputer, window, cx| {
                        home.find_computer(window, cx)
                    }),
                )
                .on_action(cx.listener(
                    |home, _: &RefreshComputers, window, cx| {
                        if home.page == Page::Devices {
                            home.refresh_list(window, cx);
                        }
                    },
                ))
            })
            .when(commands::leaves_settings(home.page, is_covered), |root| {
                root.on_action(cx.listener(|home, _: &LeaveSettings, window, cx| {
                    home.leave_settings(window, cx)
                }))
            });
        let root = go_listener::<ShowSettings>(root, Page::Settings, is_covered, cx);
        let root = go_listener::<GoComputers>(root, Page::Devices, is_covered, cx);
        let root = go_listener::<GoThisComputer>(root, Page::ThisPc, is_covered, cx);
        let root = go_listener::<GoGuestLinks>(root, Page::GuestLinks, is_covered, cx);
        go_listener::<GoAccount>(root, Page::Account, is_covered, cx)
    }

    /// The page and, under it, the update card and the told line: one column that takes the
    /// pane's place, so the page's own `flex_1` and `min_h_0` still size it and the list's
    /// viewport does not reach past the window.
    fn pane_with_told(
        &self,
        page: AnyElement,
        update_card: Option<AnyElement>,
        told: Option<AnyElement>,
    ) -> AnyElement {
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(page)
            .children(update_card)
            .children(told)
            .into_any_element()
    }

    /// The page the sidebar has selected, in the pane beside the sidebar: the Account and This
    /// PC pages are drawn by the window while they are the page, This PC under a cover too;
    /// under a cover Account's place is an empty pane.
    fn page(
        &self,
        home: &Home,
        view: ListView,
        skeleton_opacity: u8,
        drawn: Drawn,
        window: &Window,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        let empty = || self.pane(self.is_narrow).into_any_element();
        match home.page {
            Page::Settings => home.settings.clone().into_any_element(),
            Page::GuestLinks => home.guest_links.clone().into_any_element(),
            Page::Account => drawn.account.unwrap_or_else(empty),
            Page::ThisPc => drawn.this_pc.unwrap_or_else(empty),
            _ => self.main(home, view, skeleton_opacity, window, cx),
        }
    }

    /// The sidebar: a tab for each page, every one of which can be chosen; a page the window
    /// cannot show ([`pages::is_reachable`]) would be shown disabled. In the narrow layout it is
    /// a strip of tabs across the top.
    fn sidebar(&self, home: &Home, cx: &mut Context<Home>) -> AnyElement {
        let count = pages::TABS.len();
        let entries: Vec<(Page, AnyElement)> = pages::TABS
            .into_iter()
            .enumerate()
            .map(|(index, page)| (page, self.sidebar_entry(home, index, page, cx)))
            .collect();
        let tabs = div()
            .id("sidebar")
            .role(Role::TabList)
            .aria_label(interface::SIDEBAR)
            // AccessKit puts the set size on the container and a 0-based index on each item.
            .aria_size_of_set(count)
            .aria_orientation(if self.is_narrow {
                Orientation::Horizontal
            } else {
                Orientation::Vertical
            })
            .flex()
            .when(!self.is_narrow, |tabs| tabs.flex_col().flex_1())
            .when(self.is_narrow, |tabs| tabs.flex_wrap())
            .gap(size(self.metrics.space_xs));
        let tabs = if self.is_narrow {
            tabs.children(entries.into_iter().map(|(_, entry)| entry))
        } else {
            let mut primary = Vec::new();
            let mut footer = Vec::new();
            for (page, entry) in entries {
                if page == Page::Settings {
                    footer.push(entry);
                } else {
                    primary.push(entry);
                }
            }
            tabs.children(primary).when(!footer.is_empty(), |tabs| {
                tabs.child(
                    div()
                        .mt_auto()
                        .pt(size(self.metrics.space_s))
                        .pb(size(self.metrics.space_s))
                        .border_t(size(self.metrics.rule_hairline))
                        .border_color(self.colour("border/subtle"))
                        .flex()
                        .flex_col()
                        .gap(size(self.metrics.space_xs))
                        .children(footer),
                )
            })
        };
        let strip = div()
            .flex()
            .flex_col()
            .flex_none()
            .px(size(self.metrics.space_s))
            .bg(self.colour("bg/sunken"))
            .border_color(self.colour("border/subtle"));
        let strip = if self.is_narrow {
            strip
                .w_full()
                .py(size(self.metrics.space_xs))
                .border_b(size(self.metrics.rule_hairline))
        } else {
            strip
                .w(rem(SIDEBAR_WIDTH))
                .h_full()
                .pt(size(self.metrics.space_l))
                .border_r(size(self.metrics.rule_hairline))
        };
        strip.child(tabs).into_any_element()
    }

    /// One tab. A page the window can show is a tab stop that Enter, Space, a click and the
    /// screen reader's Click select; the others are shown, not reachable by Tab, and said
    /// unavailable. The selected tab keeps the selected row's frame, and hover only changes the
    /// colour of the others.
    fn sidebar_entry(
        &self,
        home: &Home,
        index: usize,
        page: Page,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        let is_selected = page == home.page;
        let words = pages::tab_title(page);
        let aside = match page {
            Page::Account => pages::account_aside(&home.hub.read(cx).hub_now().signed_in()),
            Page::GuestLinks => pages::guest_links_aside(&home.hub.read(cx).hub_now().live_links()),
            _ => None,
        };
        // Who is signed in is the Account tab's description, so its name stays the page's while
        // it has the keyboard (Orca reads a focused element's whole name again as it changes);
        // the Guest Links figure is said in the name, which says what it counts.
        let name = aside
            .as_ref()
            .and_then(|aside| aside.name.clone())
            .map_or(SharedString::from(words), SharedString::from);
        let description = aside
            .as_ref()
            .filter(|aside| aside.name.is_none())
            .map(|aside| SharedString::from(aside.words.clone()));
        let tab = div()
            .id(("tab", index))
            .role(Role::Tab)
            .aria_label(name)
            .when_some(description, |tab, description| {
                tab.aria_description(description)
            })
            .aria_selected(is_selected)
            // GPUI's ARIA-named builder takes AccessKit's 0-based index.
            .aria_position_in_set(index);
        let on_press = pages::is_reachable(page).then(|| {
            press(cx, move |home: &mut Home, window, cx| {
                home.show_page(page, window, cx)
            })
        });
        let focus = home.tab_focus.get(index);
        let (entry, rule_fill) = match on_press {
            Some(on_press) if is_selected => {
                let entry = if self.is_high_contrast() {
                    let frame = self.resolved.frame(Block::SelectedRow);
                    let ring = colour(self.resolved.focus_ring_in(Block::SelectedRow));
                    pressable(tab, focus, on_press)
                        .rounded(size(RADIUS_CONTROL))
                        .border(size(frame.border_width))
                        .border_color(colour(frame.border))
                        .focus_visible(move |style| style.border_color(ring))
                        .bg(colour(frame.fill))
                        .text_color(colour(frame.ink))
                } else {
                    let fill = self.colour(if self.resolved.is_dark() {
                        "border/subtle"
                    } else {
                        "bg/raised"
                    });
                    let ring = colour(self.resolved.focus_ring_on("bg/sunken"));
                    self.ringed(pressable(tab, focus, on_press), ring)
                        .rounded(size(RADIUS_CONTROL))
                        .bg(fill)
                        .text_color(self.colour("fg/primary"))
                };
                (entry, Some(self.colour("accent")))
            }
            Some(on_press) => {
                let ring = colour(self.resolved.focus_ring_on("bg/sunken"));
                let hover = self.colour("bg/hover");
                let entry = self
                    .ringed(pressable(tab, focus, on_press), ring)
                    .hover(move |style| style.bg(hover))
                    .text_color(self.colour("fg/primary"));
                (entry, None)
            }
            None => {
                let ground = self.colour("bg/sunken");
                let entry = tab
                    .a11y_synthetic_children(mark_disabled)
                    .rounded(size(RADIUS_CONTROL))
                    .border(size(self.metrics.rule_heavy))
                    .border_color(ground)
                    .text_color(colour(self.resolved.disabled().ink));
                (entry, None)
            }
        };
        let weight = if is_selected {
            self.types.section.weight
        } else {
            self.types.body.weight
        };
        let title = self
            .typed(div(), self.types.body)
            .font_weight(FontWeight(f32::from(weight)))
            .child(words);
        let words = div()
            .flex()
            .when(!self.is_narrow, |words| words.flex_col())
            .when(self.is_narrow, |words| {
                words.items_center().gap(size(self.metrics.space_s))
            })
            .min_w_0()
            .px(size(10))
            .py(size(4))
            .child(title)
            .children(aside.map(|aside| self.tab_aside(aside, is_selected)));
        let rule = div()
            .flex_none()
            .rounded_full()
            .when_some(rule_fill, |rule, fill| rule.bg(fill));
        let entry = entry.flex().min_h(rem(34));
        if self.is_narrow {
            entry
                .flex_col()
                .justify_between()
                .child(div().flex().flex_1().items_center().child(words))
                .child(rule.w_full().h(size(self.metrics.rule_tab)))
        } else {
            entry
                .items_center()
                .pl(size(3))
                .child(rule.w(size(self.metrics.rule_tab)).h(rem(16)))
                .child(words)
        }
        .into_any_element()
    }

    /// Who is signed in, beside the Account tab's name: the status's square mark and its words
    /// in the tab's own ink, drawn only (the tab's description says them).
    fn tab_aside(&self, aside: pages::Aside, is_selected: bool) -> AnyElement {
        let status = status_of(aside.mark);
        let mark = if is_selected {
            self.resolved.status_mark_in(Block::SelectedRow, status)
        } else {
            self.resolved.status(status).mark
        };
        let ink = if is_selected && self.is_high_contrast() {
            colour(self.resolved.frame(Block::SelectedRow).ink)
        } else {
            self.colour("fg/secondary")
        };
        self.typed(div(), self.types.meta)
            .flex()
            .items_center()
            .gap(size(6))
            .min_w_0()
            .text_color(ink)
            .child(
                div()
                    .size(size(6))
                    .flex_none()
                    .rounded_full()
                    .bg(colour(mark)),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .whitespace_nowrap()
                    .truncate()
                    .child(aside.words),
            )
            .into_any_element()
    }

    /// The Computers pane: page heading, compact 1-line host status bar, permanently pinned search
    /// and filter controls, and the scrolling computer list.
    fn main(
        &self,
        home: &Home,
        view: ListView,
        skeleton_opacity: u8,
        window: &Window,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        let banner = home
            .local_network
            .as_ref()
            .map(|alert| self.local_network_banner(alert, cx));
        let host_bar = self.host_bar(home, cx);
        let list = div()
            .id("list")
            .track_scroll(&home.list_scroll)
            .on_scroll(cx.listener(|home, event: &ScrollEvent, window, _| {
                home.person_scrolled(event, window)
            }))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .pb(size(self.metrics.space_l));
        let list_area = self.list_area(home, view, skeleton_opacity, cx);
        let controls = self.list_controls(home, window, cx);
        self.pane(self.is_narrow)
            .child(self.page_head(view))
            .children(host_bar)
            .child(controls)
            .child(list.children(banner).child(list_area))
            .into_any_element()
    }

    /// Compact single-line host status bar at the top of Computers with Show Pairing Code (when
    /// live) and a direct Manage button linking to This Mac / This PC.
    fn host_bar(&self, home: &Home, cx: &mut Context<Home>) -> Option<AnyElement> {
        let block = match home.hub.read(cx).hub_now().host_block() {
            Reading::Got(block)
            | Reading::Failed {
                stale: Some(block), ..
            } => block,
            _ => return None,
        };
        let card = self.status_card_look();
        let status = if block.is_live { "live" } else { "idle" };
        let mark_colour = self.status_mark_on_card(status);
        let show_code = home.show_code_button(cx).map(|is_enabled| {
            let on_press =
                is_enabled.then(|| press(cx, |home, window, cx| home.open_code_sheet(window, cx)));
            self.tracked_button(
                "show-code",
                app_shell::SHOW_PAIRING_CODE.into(),
                self.sheet_button_look(),
                &home.code_cover.opener,
                on_press,
            )
        });
        let manage = self.button(
            "host-manage",
            interface::MANAGE_HOSTING.into(),
            interface::OPEN_THIS_COMPUTER.into(),
            self.sheet_button_look(),
            Some(press(cx, |home, window, cx| {
                home.show_page(Page::ThisPc, window, cx)
            })),
        );
        Some(
            self.apply_card_frame(
                div()
                    .id("host-bar")
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(size(self.metrics.space_s))
                    .px(size(self.metrics.space_m))
                    .py(size(self.metrics.space_s)),
                &card,
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(size(self.metrics.space_s))
                    .flex_1()
                    .min_w_0()
                    .child(self.mark(mark_colour))
                    .child(
                        self.typed(div(), self.types.label)
                            .text_color(if block.is_live && !self.is_high_contrast() {
                                colour(self.resolved.status("live").words)
                            } else {
                                card.ink
                            })
                            .child(block.label),
                    )
                    .child(
                        self.typed(div(), self.types.meta)
                            .text_color(card.muted)
                            .child(block.lead),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(size(self.metrics.space_s))
                    .children(show_code)
                    .child(manage),
            )
            .into_any_element(),
        )
    }

    /// What macOS's Local Network answer leaves the person to do, above everything the list
    /// holds: the heavy rule, the status's mark and the alert's title as a level-2 heading, its
    /// message under it, and at the end one plain button that opens System Settings at the
    /// Local Network list, then a hairline. A group with no name of its own, so the title is
    /// said once, by the heading. Ambient, so it is not a live region, and it takes no focus
    /// by itself: its button is an ordinary Tab stop before
    /// the rows, and the window's own recovery moves the keyboard to the search field if the
    /// button holds it when the band goes. It wraps, so it never scrolls sideways.
    fn local_network_banner(
        &self,
        alert: &LocalNetworkAlert,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        let title = SharedString::from(alert.title.clone());
        let words = title.clone();
        let heading = self
            .typed(
                div()
                    .id("local-network-title")
                    .role(Role::Heading)
                    // One-based, as the kit's headings are (`vendor/PATCHES.md`).
                    .aria_level(2)
                    .aria_label(title.clone())
                    .a11y_synthetic_children(move |builder| push_text_run(builder, &words)),
                self.types.row_title,
            )
            .child(title.clone());
        let mark = local_network_state(alert.access)
            .mark
            .map(|mark| self.mark(colour(self.resolved.status(status_of(mark)).mark)));
        let words = div()
            .flex()
            .flex_col()
            .flex_grow(1.)
            .flex_shrink(1.)
            .flex_basis(rem(BANNER_WORDS_BASIS))
            .min_w_0()
            .gap(size(self.metrics.space_xs))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(size(self.metrics.space_s))
                    .children(mark)
                    .child(heading),
            )
            .child(self.sentence(
                "local-network-message",
                alert.message.clone().into(),
                self.types.body,
                self.colour("fg/secondary"),
            ));
        let label = SharedString::from(alert.action_title.clone());
        let url = alert.settings_url.clone();
        let action = self.button(
            "local-network-action",
            label.clone(),
            label,
            self.page_button_look(),
            Some(press(cx, move |_home, _window, cx| cx.open_url(&url))),
        );
        // An unnamed group: it keeps the heading, its message and the button together for a
        // reader that moves by group, and the heading alone says the title, once.
        div()
            .id("local-network-banner")
            .role(Role::Group)
            .flex()
            .flex_col()
            .mt(size(self.metrics.space_m))
            .px(size(self.metrics.space_l))
            .py(size(self.metrics.space_m))
            .rounded(size(RADIUS_PANEL))
            .border(size(self.metrics.rule_hairline))
            .border_color(self.colour("border/strong"))
            .bg(self.colour("bg/raised"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(size(self.metrics.space_m))
                    .child(words)
                    .child(action),
            )
            .into_any_element()
    }

    /// The page title, with the quiet "Updating…" beside it while a newer pass has not answered.
    fn page_head(&self, view: ListView) -> AnyElement {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(size(self.metrics.space_l))
            .child(self.heading("title", 1, app_shell::COMPUTERS.into()))
            .when(view == ListView::Sections { updating: true }, |head| {
                head.child(
                    self.typed(div(), self.types.label)
                        .text_color(self.colour("fg/muted"))
                        .child(app_shell::UPDATING),
                )
            })
            .into_any_element()
    }

    /// The search field with Show Groups…, Refresh, and Paste Guest Link.
    fn list_controls(&self, home: &Home, window: &Window, cx: &mut Context<Home>) -> AnyElement {
        let paste = commands::HAS_PASTE_BUTTON.then(|| self.paste_button(home, cx));
        let hidden_count = home
            .directory
            .as_ref()
            .map_or(0, |dir| dir.hidden_groups().len());
        let groups_label: SharedString = if hidden_count > 0 {
            interface::show_groups_hidden(hidden_count).into()
        } else {
            app_shell::SHOW_GROUPS_BUTTON.into()
        };
        let on_groups = home
            .directory
            .is_some()
            .then(|| press(cx, |home, window, cx| home.open_groups_sheet(window, cx)));
        let groups = self.button_with(
            "show-groups-open",
            groups_label,
            app_shell::SHOW_GROUPS_NAME.into(),
            self.page_button_look(),
            Some(&home.list_controls.opener),
            on_groups,
        );
        let refresh = self.button_with(
            "refresh",
            app_shell::REFRESH.into(),
            app_shell::REFRESH_COMPUTERS.into(),
            self.page_button_look(),
            Some(&home.list_controls.refresh),
            Some(press(cx, |home, window, cx| home.refresh_list(window, cx))),
        );
        let active_mode = home
            .directory
            .as_ref()
            .map_or(TailscaleFilterMode::All, |dir| dir.filter_mode());
        let tracked_count = home.directory.as_ref().map_or(0, |dir| dir.tracked_count());
        let filter_buttons: Vec<AnyElement> = TailscaleFilterMode::ALL
            .into_iter()
            .enumerate()
            .map(|(index, mode)| {
                let base_label = rules::filter_mode_label(mode);
                let label: SharedString =
                    if mode == TailscaleFilterMode::Tracked && tracked_count > 0 {
                        format!("{base_label} ({tracked_count})").into()
                    } else {
                        base_label.into()
                    };
                let look = if mode == active_mode {
                    self.primary_button_look("bg/base")
                } else {
                    self.page_button_look()
                };
                let focus = home.list_controls.filter_modes.get(index);
                let on_press = home.directory.is_some().then(|| {
                    press(cx, move |home, _, cx| {
                        home.set_tailscale_filter_mode(mode, cx)
                    })
                });
                self.button_with(
                    ("tailscale-filter", index),
                    label.clone(),
                    label,
                    look,
                    focus,
                    on_press,
                )
            })
            .collect();
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(size(self.metrics.space_s))
            .child(
                div()
                    .flex_grow(1.)
                    .flex_shrink(1.)
                    .flex_basis(rem(SEARCH_BASIS))
                    .min_w_0()
                    .child(self.search(home, window, cx)),
            )
            .children(filter_buttons)
            .child(groups)
            .child(refresh)
            .children(paste)
            .into_any_element()
    }

    /// Paste Guest Link as an ordinary page button, the search row's last Tab stop. While a
    /// paste is handing its link over, or a cover is open, it is drawn disabled and out of the
    /// Tab order (the kit's button with no action).
    fn paste_button(&self, home: &Home, cx: &mut Context<Home>) -> AnyElement {
        let on_press = home
            .can_paste_link()
            .then(|| press(cx, |home, _window, cx| home.paste_guest_link(cx)));
        let label = SharedString::from(rdx_words::guest::PASTE_GUEST_LINK);
        self.button_with(
            "paste-guest-link",
            label.clone(),
            label,
            self.page_button_look(),
            Some(&home.list_controls.paste),
            on_press,
        )
    }

    /// The search field with an inline Clear button, Escape-to-clear, and Down arrow to enter
    /// the computer list.
    fn search(&self, home: &Home, window: &Window, cx: &mut Context<Home>) -> AnyElement {
        let is_focused = home.search.focus_handle(cx).is_focused(window);
        let clear = (!home.search_text.is_empty()).then(|| {
            let hover = self.colour("bg/hover");
            let on_clear = press(cx, |home, window, cx| home.clear_search(window, cx));
            pressable(
                div()
                    .id("search-clear")
                    .role(Role::Button)
                    .aria_label(interface::CLEAR_SEARCH)
                    .px(size(6))
                    .py(size(2))
                    .rounded(size(4))
                    .hover(move |s| s.bg(hover)),
                None,
                on_clear,
            )
            .child(
                self.typed(div(), self.types.label)
                    .text_color(self.colour("fg/muted"))
                    .child(interface::CLEAR),
            )
            .into_any_element()
        });
        div()
            .w_full()
            .on_key_down(cx.listener(|home, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "escape" if !home.search_text.is_empty() => {
                        cx.stop_propagation();
                        home.clear_search(window, cx);
                    }
                    "down" => {
                        cx.stop_propagation();
                        home.focus_first_row(window, cx);
                    }
                    _ => {}
                }
            }))
            .child(self.text_input(&home.search, is_focused, "bg/base", clear))
            .into_any_element()
    }

    /// The "computers found" announcement: an ambient live region, one pixel in size, since it
    /// is spoken, not shown.
    fn announcement(&self, words: SharedString) -> AnyElement {
        self.sr_live_region("announcement", words, Voice::Ambient)
    }

    fn list_area(
        &self,
        home: &Home,
        view: ListView,
        skeleton_opacity: u8,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        let content = div().flex().flex_col();
        match view {
            ListView::Nothing => content,
            ListView::Loading => content
                .child(self.now_block(app_shell::LOADING_COMPUTERS, None))
                .child(self.skeleton(skeleton_opacity)),
            ListView::StillLoading => {
                let retry = self.list_retry(Block::Inverse, cx);
                content.child(self.now_block(app_shell::STILL_LOADING, Some(retry)))
            }
            ListView::Failed => content.child(
                self.failure_line("list-failed", app_shell::LIST_FAILED.into())
                    .child(self.list_retry_on_page(cx)),
            ),
            ListView::Unavailable => {
                content.child(self.failure_line("unavailable", app::DEVICE_LIST_UNAVAILABLE.into()))
            }
            ListView::NoComputers => content.child(self.no_computers(home, cx)),
            ListView::NoMatches => content.child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(size(self.metrics.space_s))
                    .mt(size(self.metrics.space_xl))
                    .child(self.sentence(
                        "no-matches",
                        app_shell::PALETTE_NO_MATCHES.into(),
                        self.types.body,
                        self.colour("fg/secondary"),
                    ))
                    .child(self.button(
                        "no-matches-clear",
                        interface::CLEAR_SEARCH.into(),
                        interface::CLEAR_SEARCH.into(),
                        self.page_button_look(),
                        Some(press(cx, |home, window, cx| home.clear_search(window, cx))),
                    )),
            ),
            ListView::Sections { .. } => content.children(
                home.list
                    .shown()
                    .iter()
                    .enumerate()
                    .map(|(index, section)| self.section(home, index, section, cx)),
            ),
        }
        .into_any_element()
    }

    /// Status banner for list loading states: elevated card in normal mode, inverted under high
    /// contrast.
    fn now_block(&self, words: &'static str, action: Option<AnyElement>) -> AnyElement {
        let card = self.status_card_look();
        self.typed(
            self.apply_card_frame(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(size(self.metrics.space_m))
                    .mt(size(self.metrics.space_m))
                    .px(size(self.metrics.space_l))
                    .py(size(self.metrics.space_m)),
                &card,
            ),
            self.types.body,
        )
        .child(
            div()
                .id("now")
                .role(Role::Label)
                .aria_value(words)
                .a11y_synthetic_children(mark_ambient)
                .flex()
                .items_center()
                .gap(size(self.metrics.space_s))
                .child(self.mark(self.status_mark_on_card("idle")))
                .child(words),
        )
        .children(action)
        .into_any_element()
    }

    /// A failure said with its mark, in the failure's colour, on the page.
    fn failure_line(&self, id: &'static str, words: SharedString) -> gpui::Div {
        let failure = self.resolved.status("failure");
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(size(self.metrics.space_l))
            .mt(size(self.metrics.space_xl))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(size(self.metrics.space_s))
                    .child(self.mark(colour(failure.mark)))
                    .child(self.sentence(id, words, self.types.body, colour(failure.words))),
            )
    }

    /// The list's Retry inside the loading banner.
    fn list_retry(&self, block: Block, cx: &mut Context<Home>) -> AnyElement {
        let look = if self.is_high_contrast() {
            self.framed_button_look(block)
        } else {
            self.sheet_button_look()
        };
        self.retry_button(look, cx)
    }

    fn list_retry_on_page(&self, cx: &mut Context<Home>) -> AnyElement {
        self.retry_button(self.page_button_look(), cx)
    }

    fn retry_button(&self, look: ButtonLook, cx: &mut Context<Home>) -> AnyElement {
        let retry = connect::retry_label();
        self.button(
            "list-retry",
            retry.into(),
            retry.into(),
            look,
            Some(press(cx, |home, window, cx| home.retry_list(window, cx))),
        )
    }

    fn no_computers(&self, home: &Home, cx: &mut Context<Home>) -> AnyElement {
        let has_hidden = home
            .directory
            .as_ref()
            .is_some_and(|dir| !dir.hidden_groups().is_empty());
        let show_hidden = has_hidden.then(|| {
            self.button(
                "no-computers-show-hidden",
                interface::SHOW_ALL_GROUPS.into(),
                interface::SHOW_ALL_GROUPS.into(),
                self.page_button_look(),
                Some(press(cx, |home, window, cx| {
                    home.show_all_groups(window, cx)
                })),
            )
        });
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap(size(self.metrics.space_s))
            .mt(size(self.metrics.space_xl))
            .child(self.heading("no-computers", 2, app_shell::NO_COMPUTERS_TITLE.into()))
            .child(self.sentence(
                "no-computers-line",
                app_shell::NO_COMPUTERS_LINE.into(),
                self.types.body,
                self.colour("fg/secondary"),
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(size(self.metrics.space_s))
                    .mt(size(self.metrics.space_xs))
                    .child(self.button(
                        "no-computers-refresh",
                        app_shell::REFRESH.into(),
                        app_shell::REFRESH_COMPUTERS.into(),
                        self.primary_button_look("bg/base"),
                        Some(press(cx, |home, window, cx| home.refresh_list(window, cx))),
                    ))
                    .children(show_hidden)
                    .child(self.button(
                        "no-computers-welcome",
                        app_shell::SHOW_WELCOME.into(),
                        app_shell::SHOW_WELCOME.into(),
                        self.page_button_look(),
                        Some(press(cx, |home, window, cx| home.open_welcome(window, cx))),
                    )),
            )
            .into_any_element()
    }

    /// Placeholder rows while the first pass runs, hidden from accessibility (no element of
    /// theirs has a role). They pulse only while animations are on.
    fn skeleton(&self, opacity: u8) -> AnyElement {
        let bar = |width: u16, height, shrink: f32| {
            div()
                .h(rem(height))
                .rounded(size(4))
                .flex_grow(0.)
                .flex_shrink(shrink)
                .flex_basis(rem(width))
                .min_w_0()
                .bg(self.colour("bg/skeleton"))
        };
        let row = |index: usize| {
            div()
                .flex()
                .items_center()
                .gap(size(self.metrics.space_m))
                .px(size(self.metrics.space_s))
                .py(size(ROW_PADDING))
                .min_h(rem(44))
                .border_b(size(self.metrics.rule_hairline))
                .border_color(self.colour("border/subtle"))
                .child(bar(
                    SKELETON_NAME_WIDTHS[index % SKELETON_NAME_WIDTHS.len()],
                    SKELETON_BAR_HEIGHT,
                    1.,
                ))
                .child(bar(ROW_END_WIDTH, SKELETON_BAR_HEIGHT, 1.).ml_auto())
                .child(bar(ROW_END_WIDTH, CONTROL_HEIGHT, 0.))
        };
        let token_opacity = f32::from(self.resolved.opacity_percent("bg/skeleton")) / 100.;
        div()
            .flex()
            .flex_col()
            .mt(size(self.metrics.space_l))
            .opacity(f32::from(opacity) / 255. * token_opacity)
            .children((0..SKELETON_ROWS).map(row))
            .into_any_element()
    }

    /// A section: its heading and heavy rule, its notices, then a list that holds only its rows,
    /// since VoiceOver counts "n of m" over a list's children whatever their positions say. Its
    /// element ids are its group's ([`group_key`]), so a group drawn above it changes none of them.
    fn section(
        &self,
        home: &Home,
        index: usize,
        section: &HomeSection,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        let title = SharedString::from(group_title(section.group));
        let count = section.rows.len();
        let key = group_key(section.group);
        let row_ids: Vec<String> = section.rows.iter().map(|row| row.id.clone()).collect();
        let row_bounds = home.row_bounds.clone();
        let rows = div()
            .on_children_prepainted(move |bounds, _, _| {
                let mut row_bounds = row_bounds.borrow_mut();
                for (id, bounds) in row_ids.iter().zip(bounds) {
                    row_bounds.insert(id.clone(), bounds);
                }
            })
            .id(("rows", key))
            .role(Role::List)
            .aria_label(title.clone())
            .aria_size_of_set(count)
            .flex()
            .flex_col()
            .children(
                section
                    .rows
                    .iter()
                    .enumerate()
                    .map(|(position, row)| self.row(home, row, position, cx)),
            );
        let gap = if index == 0 {
            self.metrics.space_s
        } else {
            SECTION_GAP
        };
        let show = home
            .list
            .is_hidden(section.group)
            .then(|| self.show_hidden_group(section.group, &title, cx));
        div()
            .flex()
            .flex_col()
            .pt(size(gap))
            .child(self.section_header(self.heading(("group", key), 2, title)))
            .children(section.notices.iter().enumerate().map(|(line, notice)| {
                self.sentence(
                    ElementId::NamedInteger("notice".into(), (key * 100 + line) as u64),
                    notice.clone().into(),
                    self.types.meta,
                    self.colour("fg/muted"),
                )
                .mt(size(self.metrics.space_s))
            }))
            .children(show)
            .when(count > 0, |section| section.child(rows))
            .into_any_element()
    }

    /// Show, on the line of a group the person hid: it shows that group, and its name says which.
    fn show_hidden_group(
        &self,
        group: DeviceGroup,
        title: &str,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        div()
            .flex()
            .mt(size(self.metrics.space_s))
            .child(self.button(
                ("show-group", group_key(group)),
                app_shell::SHOW_GROUPS.into(),
                app_shell::show_group_named(title).into(),
                self.page_button_look(),
                Some(press(cx, move |home, window, cx| {
                    home.show_group(group, window, cx)
                })),
            ))
            .into_any_element()
    }

    /// A row: its place in its section's list, a reserved focus ring, the row's words as its one
    /// spoken name and Tab stop (the lead), and at its end the button or refusal `row_shows`
    /// gives, always present (hover only changes the background). Under it, the join line.
    /// The lead stands beside the buttons, never around them: VoiceOver does not follow the
    /// keyboard from a button onto an element that contains it (Shift-Tab from Connect onto the
    /// row was said by nothing), so the list item holds the lead and the buttons side by side and
    /// is itself neither named nor a Tab stop. The ring is drawn round the whole row while the
    /// lead holds the keyboard.
    fn row(
        &self,
        home: &Home,
        row: &DeviceRow,
        position: usize,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        let shows = connect::row_shows(&rules::action_for(row), home.connects.state(&row.id));
        let given = home.given_name_cache.get(&row.id).map(String::as_str);
        let has_apps = device_sheet::STREAMS_ONE_APP && can_list_apps(row);
        let has_more = device_sheet::has_actions(row, home.offers_with(given.is_some()));
        let focus = home.row_focus.get(&row.id);
        let is_tailscale = rules::is_tailscale_row(row);
        let is_tracked = is_tailscale
            && home
                .directory
                .as_ref()
                .is_some_and(|dir| dir.is_tracked(row.id.clone()));
        let stops = RowStops {
            lead: focus.map(|f| &f.lead),
            track: is_tailscale.then(|| focus.map(|f| &f.track)).flatten(),
            go: focus.map(|f| &f.go),
            apps: has_apps.then(|| focus.map(|f| &f.apps)).flatten(),
            more: has_more.then(|| focus.map(|f| &f.more)).flatten(),
            cancel: focus.map(|f| &f.cancel),
            retry: focus.map(|f| &f.retry),
            dismiss: focus.map(|f| &f.dismiss),
        };
        let ring = colour(self.resolved.focus_ring_on("bg/base"));
        let hover = self.colour("bg/hover");
        let dbl_id = row.id.clone();
        self.ringed_for(
            div()
                .id(ElementId::Name(row.id.clone().into()))
                .role(Role::ListItem)
                // GPUI's ARIA-named builder takes AccessKit's 0-based index.
                .aria_position_in_set(position),
            stops.lead,
            ring,
        )
        .flex()
        .flex_col()
        .px(size(self.metrics.space_s))
        .bg(self.colour("bg/base"))
        .hover(move |line| line.bg(hover))
        .when_some(stops.lead.cloned(), |item, lead| {
            item.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |home, event: &gpui::MouseDownEvent, window, cx| {
                    if !window.default_prevented() {
                        window.focus(&lead, cx);
                        window.prevent_default();
                        if event.click_count == 2 {
                            home.activate_row(&dbl_id, window, cx);
                        }
                    }
                }),
            )
        })
        .child(self.row_line(row, given, is_tracked, &shows, &stops, cx))
        .children(
            self.join_line(row, given, &shows, &stops, home.told_lines.row(&row.id), cx)
                .map(|line| self.recorded_line(home, &row.id, line)),
        )
        .child(self.rule(self.metrics.rule_hairline, "border/subtle"))
        .into_any_element()
    }

    fn row_line(
        &self,
        row: &DeviceRow,
        given: Option<&str>,
        is_tracked: bool,
        shows: &RowShows,
        stops: &RowStops,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        let detail: Vec<&str> = [row.route.as_deref(), row.note.as_deref()]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect();
        let status = self.resolved.status(mark_name(rules::mark_for(row)));
        let is_busy = shows.connecting.is_some();
        let key_row_id = row.id.clone();
        let words = div()
            .id("row-lead")
            .role(Role::Section)
            .aria_label(SharedString::from(rules::spoken_name_given(row, given)))
            .a11y_synthetic_children(move |builder| {
                if is_busy {
                    mark_busy(builder);
                }
            })
            .when_some(stops.lead, |words, handle| words.track_focus(handle))
            .on_key_down(cx.listener(move |home, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "enter" => {
                        cx.stop_propagation();
                        home.activate_row(&key_row_id, window, cx);
                    }
                    "down" => {
                        cx.stop_propagation();
                        home.step_row_focus(&key_row_id, 1, window, cx);
                    }
                    "up" => {
                        cx.stop_propagation();
                        home.step_row_focus(&key_row_id, -1, window, cx);
                    }
                    _ => {}
                }
            }))
            .flex()
            .flex_col()
            .flex_grow(1.)
            .flex_shrink(1.)
            .flex_basis(rem(ROW_WORDS_BASIS))
            .min_w_0()
            .gap(size(self.metrics.space_xs))
            .child(self.row_title(row, given))
            .when(!detail.is_empty(), |words| {
                words.child(
                    self.typed(div(), self.types.meta)
                        .text_color(self.colour("fg/muted"))
                        .child(detail.join(" \u{b7} ")),
                )
            });
        let status = self
            .row_part(div(), STATUS_WIDTH)
            .flex()
            .items_center()
            .gap(size(6))
            .text_size(rem(self.types.meta.size))
            .font_weight(FontWeight(500.))
            .text_color(colour(status.words))
            .child(self.mark(colour(status.mark)))
            .child(row.status_label.clone());
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(size(self.metrics.space_m))
            .gap_y(size(self.metrics.space_xs))
            .py(size(ROW_PADDING))
            .child(words)
            .child(status)
            .child(self.row_end(row, given, is_tracked, shows, stops, cx))
            .into_any_element()
    }

    /// A row's name: a name given on this computer, with the machine's own beside it quietly
    /// in meta type; else the name as the directory gave it, marked where it is a hint. Each
    /// part may shrink below its longest unbroken run (`min_w_0`) and then wraps, breaking
    /// inside a name that has no space, so a long name stays in its column at any text size and
    /// never runs over the status or the buttons beside it.
    fn row_title(&self, row: &DeviceRow, given: Option<&str>) -> AnyElement {
        let name = rules::row_title(row, given, app::HINT_MARK);
        let badge = platform_label(row.glyph).map(|label| {
            self.typed(div(), self.types.label)
                .flex_none()
                .px(size(5))
                .py(size(1))
                .rounded(size(4))
                .border(size(self.metrics.rule_hairline))
                .border_color(self.colour("border/subtle"))
                .bg(self.colour("bg/sunken"))
                .text_color(self.colour("fg/muted"))
                .child(label)
        });
        self.typed(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .min_w_0()
                .gap_x(size(self.metrics.space_s)),
            self.types.row_title,
        )
        .child(div().min_w_0().child(name.title))
        .children(badge)
        .children(name.own.map(|own| {
            self.typed(div().min_w_0(), self.types.meta)
                .text_color(self.colour("fg/muted"))
                .child(own)
        }))
        .into_any_element()
    }

    /// A row's status or its end: its own width beside the name (`flex: 0 0 <width>`), or,
    /// narrow, a share of the line under the name (`flex: 1 1 auto`).
    fn row_part(&self, part: gpui::Div, width: u16) -> gpui::Div {
        if self.is_narrow {
            part.flex_auto()
        } else {
            part.flex_none().flex_basis(rem(width))
        }
    }

    /// The row's button, or the host's refusal said in full: Connect starts a join, Pair opens
    /// the pairing sheet. Each reads its row from the directory at the press. After it, in a
    /// slot of its own, the row's More… where `more` gives its focus (a row with something in
    /// its device sheet); the slot is kept empty in the wide layout, so the buttons line up.
    fn row_end(
        &self,
        row: &DeviceRow,
        given: Option<&str>,
        is_tracked: bool,
        shows: &RowShows,
        stops: &RowStops,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        let more = self.more_slot(row, given, stops.more, cx);
        let track = stops.track.map(|focus| {
            let row_id = row.id.clone();
            let row_name = row.name.clone();
            let label = if is_tracked { "Tracked" } else { "Track" };
            let spoken = format!(
                "{} {}",
                if is_tracked { "Untrack" } else { "Track" },
                given.unwrap_or(&row.name)
            );
            let look = if is_tracked {
                self.primary_button_look("bg/base")
            } else {
                self.page_button_look()
            };
            self.button_with(
                "row-track",
                label.into(),
                spoken.into(),
                look,
                Some(focus),
                Some(press(cx, move |home, _, cx| {
                    home.toggle_tracked_device(&row_id, &row_name, cx)
                })),
            )
        });
        if let Some(refusal) = &shows.refusal {
            return div()
                .flex()
                .items_center()
                .gap(size(self.metrics.space_s))
                .flex_grow(1.)
                .flex_shrink(1.)
                .flex_basis(rem(ROW_WORDS_BASIS))
                .min_w_0()
                .child(
                    self.sentence(
                        "refusal",
                        refusal.clone().into(),
                        self.types.meta,
                        self.colour("fg/secondary"),
                    )
                    .flex_1()
                    .min_w_0(),
                )
                .children(track)
                .children(more)
                .into_any_element();
        }
        let go = div().flex();
        let go = if self.is_narrow {
            go.flex_none()
        } else {
            go.flex_none().flex_basis(rem(ROW_END_WIDTH)).justify_end()
        };
        let go = match &shows.button {
            Some(button) => go.child(self.go_button(row, given, button, stops.go, cx)),
            None => go,
        };
        let apps = stops.apps.map(|focus| {
            let row_id = row.id.clone();
            let spoken = interface::open_apps_for(given.unwrap_or(&row.name));
            self.button_with(
                "row-apps",
                interface::APPS_SHORT.into(),
                spoken.into(),
                self.page_button_look(),
                Some(focus),
                Some(press(cx, move |home, window, cx| {
                    home.open_device_apps(&row_id, window, cx)
                })),
            )
        });
        let end = div().flex().items_center().gap(size(self.metrics.space_s));
        let end = if self.is_narrow {
            end.flex_auto().justify_start()
        } else {
            end.flex_none()
        };
        end.children(track)
            .children(apps)
            .child(go)
            .children(more)
            .into_any_element()
    }

    /// Connect or Pair, named by the computer it is for.
    fn go_button(
        &self,
        row: &DeviceRow,
        given: Option<&str>,
        button: &connect::RowButton,
        focus: Option<&FocusHandle>,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        let row_id = row.id.clone();
        // Its name says which computer.
        let spoken = SharedString::from(format!("{} {}", button.label, given.unwrap_or(&row.name)));
        if button.is_busy {
            // The row connects: the button stays where it is, with the keyboard, and does nothing.
            return self.busy_button(
                "action",
                button.label.into(),
                spoken,
                self.page_button_look(),
                focus,
            );
        }
        let on_click: Option<Press> = match rules::action_for(row) {
            rules::RowAction::Connect(_) => {
                Some(press(cx, move |home, _, cx| home.connect(&row_id, cx)))
            }
            rules::RowAction::Pair => Some(press(cx, move |home, window, cx| {
                home.pair(&row_id, window, cx)
            })),
            rules::RowAction::ShowRefusal(_) | rules::RowAction::None => None,
        };
        self.button_with(
            "action",
            button.label.into(),
            spoken,
            self.primary_button_look("bg/base"),
            focus,
            on_click,
        )
    }

    /// The row's More…, always drawn where the row has one (never on hover), named by the
    /// computer it is for; in the wide layout an empty slot of its width where it has none.
    fn more_slot(
        &self,
        row: &DeviceRow,
        given: Option<&str>,
        more: Option<&FocusHandle>,
        cx: &mut Context<Home>,
    ) -> Option<AnyElement> {
        let slot = div().flex().flex_none();
        let slot = if self.is_narrow {
            slot
        } else {
            slot.flex_basis(rem(MORE_WIDTH)).justify_end()
        };
        let Some(focus) = more else {
            return (!self.is_narrow).then(|| slot.into_any_element());
        };
        let row_id = row.id.clone();
        let spoken = interface::more_actions_for(given.unwrap_or(&row.name));
        Some(
            slot.child(self.button_with(
                "more",
                app_shell::MORE_ACTIONS.into(),
                spoken.into(),
                self.page_button_look(),
                Some(focus),
                Some(press(cx, move |home, window, cx| {
                    home.open_device_sheet(&row_id, window, cx)
                })),
            ))
            .into_any_element(),
        )
    }

    /// `line` in a wrapper that records where the row's join line is prepainted
    /// (`Home::line_bounds`), so a reveal can keep the line, which holds the news and Retry and
    /// Dismiss, in view.
    fn recorded_line(&self, home: &Home, row_id: &str, line: AnyElement) -> AnyElement {
        let line_bounds = home.line_bounds.clone();
        let row_id = row_id.to_owned();
        div()
            .on_children_prepainted(move |bounds, _, _| {
                if let Some(bounds) = bounds.first() {
                    line_bounds.borrow_mut().insert(row_id.clone(), *bounds);
                }
            })
            .child(line)
            .into_any_element()
    }

    /// Under a row: the join's progress while it connects, the line of a join handed to its
    /// session window, or its failure with Retry and Dismiss. Each line's words are a told live
    /// region (the outcome of the Connect press), said as it appears once the keyboard has
    /// settled, and read as `voice` says until then (`super::told_lines`).
    fn join_line(
        &self,
        row: &DeviceRow,
        given: Option<&str>,
        shows: &RowShows,
        stops: &RowStops,
        voice: Voice,
        cx: &mut Context<Home>,
    ) -> Option<AnyElement> {
        if let Some(words) = shows.connecting {
            return Some(self.connecting_line(row, given, words, stops.cancel, voice, cx));
        }
        if let Some(words) = shows.opened {
            return Some(self.opened_line(words, voice));
        }
        let failure = shows.failure.as_ref()?;
        let row_id = row.id.clone();
        // Their names say which computer, as Connect's does.
        let spoken =
            |label: &str| SharedString::from(format!("{label} {}", given.unwrap_or(&row.name)));
        let quick_actions: Vec<AnyElement> = failure
            .actions
            .iter()
            .enumerate()
            .map(|(index, action)| {
                let row_id = row_id.clone();
                let action = *action;
                let label = action.label();
                self.button(
                    ("failure-action", index),
                    label.into(),
                    spoken(label),
                    self.page_button_look(),
                    Some(press(cx, move |home, window, cx| {
                        home.run_failure_action(&row_id, action, window, cx)
                    })),
                )
            })
            .collect();
        let retry = failure.can_retry.then(|| {
            let row_id = row_id.clone();
            self.button_with(
                "retry",
                connect::retry_label().into(),
                spoken(connect::retry_label()),
                self.page_button_look(),
                stops.retry,
                Some(press(cx, move |home, window, cx| {
                    home.retry_join(&row_id, window, cx)
                })),
            )
        });
        let dismiss = self.button_with(
            "dismiss",
            connect::dismiss_label().into(),
            spoken(connect::dismiss_label()),
            self.page_button_look(),
            stops.dismiss,
            Some(press(cx, move |home, window, cx| {
                home.dismiss(&row_id, window, cx)
            })),
        );
        let failed = self.resolved.status("failure");
        let words = SharedString::from(failure.sentence.clone());
        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(size(self.metrics.space_m))
                .pb(size(self.metrics.row_padding))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .flex_grow(1.)
                        .flex_shrink(1.)
                        .flex_basis(rem(ROW_WORDS_BASIS))
                        .min_w_0()
                        .gap(size(self.metrics.space_s))
                        .child(self.mark(colour(failed.mark)))
                        .child(
                            self.voiced_sentence(
                                "failure",
                                words,
                                self.types.body,
                                colour(failed.words),
                                voice,
                            )
                            .flex_1()
                            .min_w_0(),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(size(self.metrics.space_s))
                        .children(quick_actions)
                        .children(retry)
                        .child(dismiss),
                )
                .into_any_element(),
        )
    }

    /// A join's progress: a sliding bar, live stage text, and a Cancel button.
    fn connecting_line(
        &self,
        row: &DeviceRow,
        given: Option<&str>,
        words: &'static str,
        cancel_focus: Option<&FocusHandle>,
        voice: Voice,
        cx: &mut Context<Home>,
    ) -> AnyElement {
        let row_id = row.id.clone();
        let spoken = interface::cancel_connecting_to(given.unwrap_or(&row.name));
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(size(self.metrics.space_m))
            .pb(size(ROW_PADDING))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(size(self.metrics.space_m))
                    .child(self.progress_bar("progress", "slide", words, PROGRESS_WIDTH))
                    .child(self.voiced_sentence(
                        "connecting",
                        words.into(),
                        self.types.label,
                        self.colour("fg/secondary"),
                        voice,
                    )),
            )
            .child(self.button_with(
                "cancel-connect",
                app::CANCEL.into(),
                spoken.into(),
                self.page_button_look(),
                cancel_focus,
                Some(press(cx, move |home, window, cx| {
                    home.cancel_join(&row_id, window, cx)
                })),
            ))
            .into_any_element()
    }

    /// A join handed to its session window: one line, for a few seconds.
    fn opened_line(&self, words: &'static str, voice: Voice) -> AnyElement {
        div()
            .flex()
            .items_center()
            .pb(size(self.metrics.row_padding))
            .child(self.voiced_sentence(
                "opened",
                words.into(),
                self.types.label,
                self.colour("fg/secondary"),
                voice,
            ))
            .into_any_element()
    }
}

/// Short platform badge label for a device row's glyph.
fn platform_label(glyph: DeviceGlyph) -> Option<&'static str> {
    match glyph {
        DeviceGlyph::Mac => Some(interface::PLATFORM_MAC),
        DeviceGlyph::Windows => Some(interface::PLATFORM_WINDOWS),
        DeviceGlyph::Linux => Some(interface::PLATFORM_LINUX),
        DeviceGlyph::Unknown => None,
    }
}

/// The Go action `A` of `page` on `root`, listened for only while the page can be gone to
/// ([`commands::can_go`]).
fn go_listener<A: gpui::Action>(
    root: gpui::Stateful<gpui::Div>,
    page: Page,
    is_covered: bool,
    cx: &mut Context<Home>,
) -> gpui::Stateful<gpui::Div> {
    root.when(commands::can_go(page, is_covered), |root| {
        root.on_action(cx.listener(move |home, _: &A, window, cx| home.show_page(page, window, cx)))
    })
}

/// The key of a group's section in its element ids: the group's own, never its place among
/// the groups drawn. A node's accessibility id is the hash of its element id path, so a section
/// keyed by its place made every list, row and line under a group that appeared above it a new
/// node: the focused Connect was focused afresh and its failure line told again (#736).
fn group_key(group: DeviceGroup) -> usize {
    match group {
        DeviceGroup::Local => 0,
        DeviceGroup::Tailscale => 1,
        DeviceGroup::NotResponding => 2,
        DeviceGroup::Offline => 3,
    }
}

/// The look's name for a mark's status binding.
fn mark_name(mark: Mark) -> &'static str {
    match mark {
        Mark::Live => "live",
        Mark::Progress => "progress",
        Mark::Warning => "warning",
        Mark::Failure => "failure",
        Mark::Idle => "idle",
    }
}
