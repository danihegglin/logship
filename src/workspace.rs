//! The window's root view: one tab per log file, container or remote file, the
//! settings panel, the container and SSH pickers, and the title bar on desktops
//! that leave it to the app.
//!
//! Tabs are grouped by where their logs come from: local files, local
//! containers, and one group per SSH host. Once tabs come from more than one
//! place, each group gets a header in the tab bar that collapses it.
//!
//! The open tabs, recent files and settings are saved to the session file on
//! every change, and the tabs are reopened on the next start.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use gpui::{
    AnyView, App, ClickEvent, Context, Entity, ExternalPaths, FocusHandle, KeyDownEvent,
    MouseButton, MouseDownEvent, PathPromptOptions, Render, SharedString, Subscription, Window,
    div, prelude::*, px,
};

use crate::{
    decorations,
    picker::{ContainerPicker, PickerEvent},
    remote_picker::RemotePicker,
    session::{self, RecentFiles, RecentHosts, Session},
    settings::{self, BUNDLED_FONT, MAX_FONT_SIZE, MIN_FONT_SIZE, Settings},
    stream::{self, LogStream, Source},
    theme::Theme,
    view::{
        CloseTab, LogView, LogViewEvent, NewTab, NextTab, Open, OpenContainer, OpenRemote,
        OpenSettings, PrevTab, ToggleNewestFirst, ToggleTheme, printable,
    },
};

pub const TABBAR_H: f32 = 32.;
/// Height of the log view's toolbar, which the settings panel opens below.
const TOOLBAR_H: f32 = 44.;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PickerKind {
    Containers,
    Remote,
}

/// The picker shown over the tabs.
enum Picker {
    Containers(Entity<ContainerPicker>),
    Remote(Entity<RemotePicker>),
}

impl Picker {
    fn kind(&self) -> PickerKind {
        match self {
            Picker::Containers(_) => PickerKind::Containers,
            Picker::Remote(_) => PickerKind::Remote,
        }
    }

    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self {
            Picker::Containers(p) => p.read(cx).focus_handle().clone(),
            Picker::Remote(p) => p.read(cx).focus_handle().clone(),
        }
    }

    fn set_error(&self, msg: String, cx: &mut App) {
        match self {
            Picker::Containers(p) => p.update(cx, |p, cx| p.set_error(msg, cx)),
            Picker::Remote(p) => p.update(cx, |p, cx| p.set_error(msg, cx)),
        }
    }

    fn view(&self) -> AnyView {
        match self {
            Picker::Containers(p) => p.clone().into(),
            Picker::Remote(p) => p.clone().into(),
        }
    }
}

/// Where a tab's logs come from. Tabs of one group sit next to each other in
/// the tab bar.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Group {
    Local,
    Containers,
    /// Files and containers on an SSH host.
    Host(String),
}

impl Group {
    fn name(&self) -> String {
        match self {
            Group::Local => "Local".into(),
            Group::Containers => "Containers".into(),
            Group::Host(host) => printable(host),
        }
    }
}

struct Tab {
    view: Entity<LogView>,
    /// Set when the tab shows a container's logs or a remote file; dropping it
    /// stops the stream.
    stream: Option<LogStream>,
    _events: Subscription,
}

/// Shows a tab's full file path while the pointer rests on the tab.
struct PathTooltip {
    text: SharedString,
    theme: Theme,
}

impl Render for PathTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        div()
            .max_w(px(640.))
            .px_2()
            .py_1()
            .rounded_md()
            .bg(t.surface)
            .border_1()
            .border_color(t.border)
            .shadow_md()
            .text_xs()
            .text_color(t.text)
            .child(self.text.clone())
    }
}

/// The distinct groups among `groups`, in the order they first appear.
fn group_order(groups: &[Option<Group>]) -> Vec<Group> {
    let mut order: Vec<Group> = Vec::new();
    for g in groups.iter().flatten() {
        if !order.contains(g) {
            order.push(g.clone());
        }
    }
    order
}

/// The tab order that puts each tab next to the others of its group: indices
/// into `groups`, groups in the order they first appear, ungrouped (empty) tabs
/// last, and the tabs of a group in their current order.
fn grouped_order(groups: &[Option<Group>]) -> Vec<usize> {
    let order = group_order(groups);
    let rank = |g: &Option<Group>| {
        g.as_ref()
            .and_then(|g| order.iter().position(|o| o == g))
            .unwrap_or(usize::MAX)
    };
    let mut new_order: Vec<usize> = (0..groups.len()).collect();
    new_order.sort_by_key(|&i| rank(&groups[i]));
    new_order
}

pub struct Workspace {
    tabs: Vec<Tab>,
    active: usize,
    settings_open: bool,
    settings_focus: FocusHandle,
    font_choices: Vec<String>,
    picker: Option<(Picker, Subscription)>,
    /// Groups whose tabs are hidden behind their header.
    collapsed: HashSet<Group>,
    window_title: String,
    /// Set while the left button is held on the client-side title bar.
    pub(crate) titlebar_drag: bool,
    _settings_changed: Subscription,
    _quit: Subscription,
}

impl Workspace {
    /// Reopens the tabs saved in `session`, then opens `paths` (from the command line).
    pub fn new(
        session: &Session,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Workspace {
            tabs: Vec::new(),
            active: 0,
            settings_open: false,
            settings_focus: cx.focus_handle(),
            font_choices: Vec::new(),
            picker: None,
            collapsed: HashSet::new(),
            window_title: String::new(),
            titlebar_drag: false,
            _settings_changed: cx.observe_global::<Settings>(|this, cx| {
                this.save(cx);
                cx.notify();
            }),
            // Stop the container log streams and delete their temporary files.
            _quit: cx.on_app_quit(|this, _| {
                for tab in &mut this.tabs {
                    tab.stream = None;
                }
                stream::remove_log_dir();
                async {}
            }),
        };
        for path in session.tabs.iter().filter(|p| p.is_file()) {
            this.add_tab(Some(path.clone()), window, cx);
        }
        this.active = session.active.min(this.tabs.len().saturating_sub(1));
        for path in paths {
            this.open_path(path, window, cx);
        }
        if this.tabs.is_empty() {
            this.add_tab(None, window, cx);
        }
        this.regroup(cx);
        this.focus_active(window, cx);
        this
    }

    fn add_tab(
        &mut self,
        path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let view = cx.new(LogView::new);
        let events = cx.subscribe_in(&view, window, Self::on_tab_event);
        if let Some(path) = path {
            view.update(cx, |view, cx| view.open(path, cx));
        }
        self.tabs.push(Tab {
            view,
            stream: None,
            _events: events,
        });
        self.tabs.len() - 1
    }

    fn on_tab_event(
        &mut self,
        _: &Entity<LogView>,
        event: &LogViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            LogViewEvent::Opened(path) if stream::is_stream_file(path) => cx.notify(),
            LogViewEvent::Opened(path) => {
                session::push_recent(&mut cx.global_mut::<RecentFiles>().0, path);
                self.save(cx);
                cx.notify();
            }
            LogViewEvent::OpenRequested(path) => self.open_path(path.clone(), window, cx),
        }
    }

    fn tab_path<'a>(&self, tab: &Tab, cx: &'a App) -> Option<&'a Path> {
        tab.view.read(cx).path()
    }

    /// Shows `path`: switches to its tab if it is already open, otherwise opens it
    /// in the current tab if that is empty, or in a new tab.
    pub fn open_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        if let Some(i) = self
            .tabs
            .iter()
            .position(|tab| self.tab_path(tab, cx) == Some(path.as_path()))
        {
            self.activate(i, window, cx);
            return;
        }
        let current_is_empty = self
            .tabs
            .get(self.active)
            .is_some_and(|tab| self.tab_path(tab, cx).is_none());
        if current_is_empty {
            self.tabs[self.active]
                .view
                .update(cx, |view, cx| view.open(path, cx));
        } else {
            self.active = self.add_tab(Some(path), window, cx);
        }
        self.regroup(cx);
        self.focus_active(window, cx);
        self.save(cx);
        cx.notify();
    }

    fn prompt_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Open Log".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await {
                this.update_in(cx, |this, window, cx| {
                    for path in paths {
                        this.open_path(path, window, cx);
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    /// Opens the picker of `kind`, or closes the one that is open. Opening the
    /// other kind replaces it.
    fn toggle_picker(&mut self, kind: PickerKind, window: &mut Window, cx: &mut Context<Self>) {
        let was = self.picker.take().map(|(picker, _)| picker.kind());
        if was == Some(kind) {
            self.focus_active(window, cx);
        } else {
            self.settings_open = false;
            let (picker, events) = match kind {
                PickerKind::Containers => {
                    let picker = cx.new(ContainerPicker::new);
                    let events = cx.subscribe_in(&picker, window, |this, _, e, w, cx| {
                        this.on_picker_event(e, w, cx)
                    });
                    (Picker::Containers(picker), events)
                }
                PickerKind::Remote => {
                    let picker = cx.new(RemotePicker::new);
                    let events = cx.subscribe_in(&picker, window, |this, _, e, w, cx| {
                        this.on_picker_event(e, w, cx)
                    });
                    (Picker::Remote(picker), events)
                }
            };
            window.focus(&picker.focus_handle(cx));
            self.picker = Some((picker, events));
        }
        cx.notify();
    }

    fn on_picker_event(
        &mut self,
        event: &PickerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            PickerEvent::Picked(source) => self.open_source(source, window, cx),
            PickerEvent::Dismissed => self.close_picker(window, cx),
        }
    }

    fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.take().is_some() {
            self.focus_active(window, cx);
            cx.notify();
        }
    }

    /// Shows a container's logs or a remote file: switches to its tab if it is
    /// already open, otherwise starts streaming them into the current tab if
    /// that is empty, or into a new tab.
    fn open_source(&mut self, source: &Source, window: &mut Window, cx: &mut Context<Self>) {
        let open = self
            .tabs
            .iter()
            .position(|tab| tab.stream.as_ref().is_some_and(|s| s.source.same(source)));
        if let Some(i) = open {
            self.picker = None;
            self.activate(i, window, cx);
            return;
        }
        let stream = match LogStream::start(source) {
            Ok(stream) => stream,
            Err(err) => {
                if let Some((picker, _)) = &self.picker {
                    let msg = match err.kind() {
                        std::io::ErrorKind::NotFound if source.host().is_some() => {
                            "ssh is not installed".to_string()
                        }
                        _ => format!("Could not open {}: {err}", source.label()),
                    };
                    picker.set_error(msg, cx);
                }
                return;
            }
        };
        if let Some(host) = source.host() {
            session::push_recent_host(&mut cx.global_mut::<RecentHosts>().0, host);
        }
        self.picker = None;
        let path = stream.path().to_path_buf();
        let current_is_empty = self
            .tabs
            .get(self.active)
            .is_some_and(|tab| self.tab_path(tab, cx).is_none());
        if !current_is_empty {
            self.active = self.add_tab(None, window, cx);
        }
        let tab = &mut self.tabs[self.active];
        tab.stream = Some(stream);
        tab.view.update(cx, |view, cx| view.open(path, cx));
        self.regroup(cx);
        self.focus_active(window, cx);
        self.save(cx);
        cx.notify();
    }

    fn group_of(&self, tab: &Tab, cx: &App) -> Option<Group> {
        match &tab.stream {
            Some(stream) => Some(match stream.source.host() {
                Some(host) => Group::Host(host.to_string()),
                None => Group::Containers,
            }),
            None => self.tab_path(tab, cx).map(|_| Group::Local),
        }
    }

    /// Moves each tab next to the others of its group, keeping the groups in
    /// the order they first appear and empty tabs at the end, and forgets
    /// collapsed groups that have no tabs left.
    fn regroup(&mut self, cx: &App) {
        let groups: Vec<Option<Group>> =
            self.tabs.iter().map(|tab| self.group_of(tab, cx)).collect();
        self.collapsed.retain(|g| groups.contains(&Some(g.clone())));
        let new_order = grouped_order(&groups);
        if new_order.iter().enumerate().all(|(pos, &i)| pos == i) {
            return;
        }
        let mut old: Vec<Option<Tab>> = self.tabs.drain(..).map(Some).collect();
        self.tabs = new_order
            .iter()
            .map(|&i| old[i].take().expect("each tab is moved once"))
            .collect();
        self.active = new_order
            .iter()
            .position(|&i| i == self.active)
            .unwrap_or(0);
    }

    /// The groups in tab bar order, if headers are shown: only once tabs come
    /// from more than one place.
    fn shown_groups(&self, cx: &App) -> Option<Vec<Group>> {
        let groups: Vec<Option<Group>> =
            self.tabs.iter().map(|tab| self.group_of(tab, cx)).collect();
        let order = group_order(&groups);
        (order.len() > 1).then_some(order)
    }

    /// True when tab `i` is hidden in a collapsed group. The tab in front is
    /// always shown.
    fn is_hidden(&self, i: usize, cx: &App) -> bool {
        i != self.active
            && self.shown_groups(cx).is_some()
            && self
                .group_of(&self.tabs[i], cx)
                .is_some_and(|g| self.collapsed.contains(&g))
    }

    /// Collapses or expands `group`. Collapsing the group of the tab in front
    /// switches to the nearest tab outside it.
    fn toggle_group(&mut self, group: Group, window: &mut Window, cx: &mut Context<Self>) {
        if self.collapsed.remove(&group) {
            cx.notify();
            return;
        }
        self.collapsed.insert(group.clone());
        if self.group_of(&self.tabs[self.active], cx).as_ref() == Some(&group) {
            let n = self.tabs.len();
            let outside = (1..n)
                .flat_map(|d| [self.active.checked_sub(d), Some(self.active + d)])
                .flatten()
                .filter(|&i| i < n)
                .find(|&i| {
                    let g = self.group_of(&self.tabs[i], cx);
                    g.as_ref() != Some(&group)
                        && !g.is_some_and(|g| self.collapsed.contains(&g))
                });
            if let Some(i) = outside {
                self.activate(i, window, cx);
            }
        }
        cx.notify();
    }

    /// Closes every tab of `group`.
    fn close_group(&mut self, group: Group, window: &mut Window, cx: &mut Context<Self>) {
        let mut i = 0;
        while i < self.tabs.len() {
            if self.group_of(&self.tabs[i], cx).as_ref() == Some(&group) {
                self.tabs.remove(i);
                if i < self.active {
                    self.active -= 1;
                }
            } else {
                i += 1;
            }
        }
        self.collapsed.remove(&group);
        if self.tabs.is_empty() {
            self.add_tab(None, window, cx);
        }
        self.active = self.active.min(self.tabs.len() - 1);
        self.focus_active(window, cx);
        self.save(cx);
        cx.notify();
    }

    fn activate(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if i < self.tabs.len() {
            if let Some(group) = self.group_of(&self.tabs[i], cx) {
                self.collapsed.remove(&group);
            }
            self.active = i;
            self.focus_active(window, cx);
            self.save(cx);
            cx.notify();
        }
    }

    /// Switches to the next or previous tab, skipping tabs in collapsed groups.
    fn cycle(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.tabs.len() as isize;
        let next = (1..n)
            .map(|step| (self.active as isize + delta * step).rem_euclid(n) as usize)
            .find(|&i| !self.is_hidden(i, cx));
        if let Some(i) = next {
            self.activate(i, window, cx);
        }
    }

    fn close_tab(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if i >= self.tabs.len() {
            return;
        }
        self.tabs.remove(i);
        if self.tabs.is_empty() {
            self.add_tab(None, window, cx);
        }
        if i < self.active {
            self.active -= 1;
        }
        self.active = self.active.min(self.tabs.len() - 1);
        self.regroup(cx);
        self.focus_active(window, cx);
        self.save(cx);
        cx.notify();
    }

    fn focus_active(&self, window: &mut Window, cx: &App) {
        let focus = self.tabs[self.active].view.read(cx).list_focus().clone();
        window.focus(&focus);
    }

    fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = !self.settings_open;
        self.picker = None;
        if self.settings_open {
            let current = cx.global::<Settings>().font_family.clone();
            self.font_choices = settings::font_choices(&current, cx);
            window.focus(&self.settings_focus);
        } else {
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    fn save(&self, cx: &App) {
        let mut tabs = Vec::new();
        let mut active = 0;
        for (i, tab) in self.tabs.iter().enumerate() {
            // Streams live in temporary files that are gone after a restart.
            if tab.stream.is_some() {
                continue;
            }
            if let Some(path) = self.tab_path(tab, cx) {
                if i < self.active {
                    active += 1;
                }
                tabs.push(path.to_path_buf());
            }
        }
        Session {
            settings: cx.global::<Settings>().clone(),
            tabs,
            active,
            recent: cx.global::<RecentFiles>().0.clone(),
            recent_hosts: cx.global::<RecentHosts>().0.clone(),
        }
        .save();
    }

    /// The tab's title. `in_group` leaves out the host, which the group's
    /// header already shows.
    fn tab_name(&self, tab: &Tab, in_group: bool, cx: &App) -> String {
        if let Some(stream) = &tab.stream {
            if in_group && stream.source.host().is_some() {
                return printable(&stream.source.short_label());
            }
            return printable(&stream.source.label());
        }
        match self.tab_path(tab, cx) {
            Some(path) => printable(
                &path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy(),
            ),
            None => "New Tab".into(),
        }
    }

    /// A group's header: its name, and how many tabs it hides when collapsed.
    /// Clicking it collapses or expands the group; middle-clicking closes it.
    fn render_group_header(
        &self,
        group: Group,
        first: usize,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let t = *t;
        let count = self
            .tabs
            .iter()
            .filter(|tab| self.group_of(tab, cx).as_ref() == Some(&group))
            .count();
        let collapsed = self.collapsed.contains(&group);
        let tip = SharedString::from(format!(
            "{} · {count} {} · click to collapse or expand, middle-click to close",
            group.name(),
            if count == 1 { "tab" } else { "tabs" },
        ));
        let name = group.name();
        let toggle = group.clone();
        div()
            .id(("group", first))
            .flex()
            .flex_none()
            .max_w(px(160.))
            .h(px(20.))
            .mb(px(3.))
            .ml_1()
            .px_2()
            .gap_1()
            .items_center()
            .rounded_md()
            .border_1()
            .border_color(t.border)
            .bg(t.bg)
            .text_xs()
            .text_color(if collapsed { t.text_muted } else { t.text })
            .cursor_pointer()
            .hover(move |s| s.bg(t.surface_hover))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                    this.toggle_group(toggle.clone(), window, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                    this.close_group(group.clone(), window, cx)
                }),
            )
            .tooltip(move |_, cx| {
                let text = tip.clone();
                cx.new(|_| PathTooltip { text, theme: t }).into()
            })
            .child(
                div()
                    .flex_none()
                    .text_color(t.text_muted)
                    .child(if collapsed { "▸" } else { "▾" }),
            )
            .child(div().truncate().child(name))
            .when(collapsed, |d| {
                d.child(div().flex_none().text_color(t.text_muted).child(count.to_string()))
            })
            .into_any_element()
    }

    fn render_tab_bar(&self, t: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let hover = t.surface_hover;
        let grouped = self.shown_groups(cx).is_some();
        let mut items: Vec<gpui::AnyElement> = Vec::new();
        let mut current_group: Option<Group> = None;
        for (i, tab) in self.tabs.iter().enumerate() {
            let group = self.group_of(tab, cx);
            if grouped && group != current_group {
                if let Some(g) = &group {
                    items.push(self.render_group_header(g.clone(), i, t, cx));
                }
                current_group = group.clone();
            }
            if self.is_hidden(i, cx) {
                continue;
            }
            let in_group = grouped && group.is_some();
            items.push({
                let active = i == self.active;
                let full_path = match &tab.stream {
                    Some(stream) => {
                        Some(SharedString::from(printable(&stream.source.description())))
                    }
                    None => self
                        .tab_path(tab, cx)
                        .map(|path| SharedString::from(printable(&path.to_string_lossy()))),
                };
                let t = *t;
                div()
                    .id(("tab", i))
                    .flex()
                    .flex_shrink()
                    .min_w(px(90.))
                    .max_w(px(240.))
                    .h(px(TABBAR_H - 6.))
                    .items_center()
                    .gap_2()
                    .pl_3()
                    .pr_1()
                    .rounded_t_md()
                    .cursor_pointer()
                    .when(active, |d| {
                        d.bg(t.bg)
                            .text_color(t.text)
                            .border_1()
                            .border_b_0()
                            .border_color(t.border)
                    })
                    .when(!active, |d| {
                        d.text_color(t.text_muted).hover(move |s| s.bg(hover))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            this.activate(i, window, cx)
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            this.close_tab(i, window, cx)
                        }),
                    )
                    .when_some(full_path, |d, path| {
                        d.tooltip(move |_, cx| {
                            let text = path.clone();
                            cx.new(|_| PathTooltip { text, theme: t }).into()
                        })
                    })
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_xs()
                            .child(self.tab_name(tab, in_group, cx)),
                    )
                    .child(
                        div()
                            .id(("close-tab", i))
                            .flex_none()
                            .size(px(18.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_sm()
                            .text_xs()
                            .text_color(t.text_muted)
                            .hover(move |s| s.bg(hover))
                            .child("×")
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.close_tab(i, window, cx)
                            })),
                    )
                    .into_any_element()
            });
        }

        div()
            .h(px(TABBAR_H))
            .flex_none()
            .flex()
            .items_end()
            .gap_1()
            .px_2()
            .bg(t.surface)
            .border_b_1()
            .border_color(t.border)
            .overflow_hidden()
            .children(items)
            .child(
                div()
                    .id("new-tab")
                    .flex_none()
                    .mb(px(3.))
                    .size(px(22.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .text_color(t.text_muted)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child("+")
                    .tooltip({
                        let t = *t;
                        move |_, cx| {
                            let text = "Open a log file in a new tab".into();
                            cx.new(|_| PathTooltip { text, theme: t }).into()
                        }
                    })
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, window, cx| this.prompt_open(window, cx)),
                    ),
            )
    }

    fn render_settings(
        &self,
        s: &Settings,
        top: f32,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let hover = t.surface_hover;
        let label = |text: &'static str| div().text_xs().text_color(t.text_muted).child(text);
        let button = |id: &'static str, text: SharedString, active: bool| {
            div()
                .id(id)
                .px_3()
                .h(px(26.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .border_1()
                .border_color(t.border)
                .cursor_pointer()
                .when(active, |d| d.bg(t.surface_hover).text_color(t.text))
                .when(!active, |d| d.text_color(t.text_muted))
                .hover(move |st| st.bg(hover))
                .child(text)
        };

        let fonts = self.font_choices.iter().enumerate().map(|(i, name)| {
            let selected = *name == s.font_family;
            let pick = name.clone();
            div()
                .id(("font", i))
                .flex()
                .items_center()
                .justify_between()
                .px_2()
                .h(px(26.))
                .rounded_md()
                .cursor_pointer()
                .when(selected, |d| d.bg(t.surface_hover))
                .hover(move |st| st.bg(hover))
                .child(
                    div()
                        .font_family(SharedString::from(name.clone()))
                        .text_color(t.text)
                        .child(name.clone()),
                )
                .child(div().text_xs().text_color(t.text_muted).child(if selected {
                    "✓"
                } else if name == BUNDLED_FONT {
                    "built in"
                } else {
                    ""
                }))
                .on_click(move |_, _, cx| {
                    let pick = pick.clone();
                    cx.update_global::<Settings, _>(|s, _| s.font_family = pick);
                })
        });

        let step_size = |delta: f32| {
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                cx.update_global::<Settings, _>(|s, _| {
                    s.font_size = (s.font_size + delta).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
                })
            }
        };

        div()
            .id("settings-panel")
            .track_focus(&self.settings_focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    this.toggle_settings(window, cx);
                }
            }))
            .absolute()
            .top(px(top))
            .right(px(12.))
            .w(px(300.))
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .rounded_lg()
            .bg(t.surface)
            .border_1()
            .border_color(t.border)
            .shadow_lg()
            .occlude()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_color(t.text).child("Settings"))
                    .child(
                        button("close-settings", "×".into(), false)
                            .border_0()
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.toggle_settings(window, cx)
                            })),
                    ),
            )
            .child(label("Font"))
            .child(div().flex().flex_col().children(fonts))
            .child(label("Size"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(button("font-smaller", "−".into(), false).on_click(step_size(-0.5)))
                    .child(
                        div()
                            .w(px(64.))
                            .text_center()
                            .text_color(t.text)
                            .child(format!("{} px", s.font_size)),
                    )
                    .child(button("font-larger", "+".into(), false).on_click(step_size(0.5))),
            )
            .child(label("Order"))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        button("oldest-first", "Oldest first".into(), !s.newest_first).on_click(
                            |_, _, cx| {
                                cx.update_global::<Settings, _>(|s, _| s.newest_first = false)
                            },
                        ),
                    )
                    .child(
                        button("newest-first", "Newest first".into(), s.newest_first).on_click(
                            |_, _, cx| {
                                cx.update_global::<Settings, _>(|s, _| s.newest_first = true)
                            },
                        ),
                    ),
            )
            .child(label("Theme"))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        button("theme-dark", "Dark".into(), s.dark).on_click(|_, _, cx| {
                            cx.update_global::<Settings, _>(|s, _| s.dark = true)
                        }),
                    )
                    .child(
                        button("theme-light", "Light".into(), !s.dark).on_click(|_, _, cx| {
                            cx.update_global::<Settings, _>(|s, _| s.dark = false)
                        }),
                    ),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = cx.global::<Settings>().clone();
        let t = settings.theme();

        let title = match self.tab_path(&self.tabs[self.active], cx) {
            Some(_) => format!("{} — logship", self.tab_name(&self.tabs[self.active], false, cx)),
            None => "logship".into(),
        };
        if title != self.window_title {
            window.set_window_title(&title);
            self.window_title = title;
        }

        let title_bar = decorations::title_bar(&self.window_title, window, &t, cx);
        let tab_bar = self.render_tab_bar(&t, cx);
        let settings_panel = self.settings_open.then(|| {
            let top = decorations::title_bar_height(window) + TABBAR_H + TOOLBAR_H - 4.;
            // Clicking anywhere else closes the panel.
            let backdrop = div()
                .id("settings-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.toggle_settings(window, cx)
                    }),
                );
            (backdrop, self.render_settings(&settings, top, &t, cx))
        });
        let picker = self.picker.as_ref().map(|(picker, _)| {
            let picker = picker.view();
            let top = decorations::title_bar_height(window) + TABBAR_H + TOOLBAR_H + 24.;
            // Clicking outside the picker closes it.
            div()
                .id("picker-backdrop")
                .absolute()
                .inset_0()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(top))
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.close_picker(window, cx)
                    }),
                )
                .child(picker)
        });
        let active = self.tabs[self.active].view.clone();

        let root =
            div()
                .id("workspace")
                .key_context("Workspace")
                .relative()
                .size_full()
                .flex()
                .flex_col()
                .bg(t.bg)
                .text_color(t.text)
                .text_sm()
                .on_action(cx.listener(|this, _: &Open, window, cx| this.prompt_open(window, cx)))
                .on_action(cx.listener(|this, _: &OpenContainer, window, cx| {
                    this.toggle_picker(PickerKind::Containers, window, cx)
                }))
                .on_action(cx.listener(|this, _: &OpenRemote, window, cx| {
                    this.toggle_picker(PickerKind::Remote, window, cx)
                }))
                .on_action(cx.listener(|this, _: &NewTab, window, cx| this.prompt_open(window, cx)))
                .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                    this.close_tab(this.active, window, cx)
                }))
                .on_action(cx.listener(|this, _: &NextTab, window, cx| this.cycle(1, window, cx)))
                .on_action(cx.listener(|this, _: &PrevTab, window, cx| this.cycle(-1, window, cx)))
                .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                    this.toggle_settings(window, cx)
                }))
                .on_action(|_: &ToggleTheme, _, cx| {
                    cx.update_global::<Settings, _>(|s, _| s.dark = !s.dark)
                })
                .on_action(|_: &ToggleNewestFirst, _, cx| {
                    cx.update_global::<Settings, _>(|s, _| s.newest_first = !s.newest_first)
                })
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    for path in paths.paths() {
                        this.open_path(path.clone(), window, cx);
                    }
                }))
                .drag_over::<ExternalPaths>({
                    let accent = t.accent;
                    move |style, _, _, _| style.border_2().border_color(accent)
                })
                .children(title_bar)
                .child(tab_bar)
                .child(active)
                .when_some(settings_panel, |d, (backdrop, panel)| {
                    d.child(backdrop).child(panel)
                })
                .children(picker);
        decorations::frame(window, &t, root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_move_next_to_their_group() {
        let host = |h: &str| Some(Group::Host(h.into()));
        let groups = [
            Some(Group::Local),
            host("web1"),
            None,
            Some(Group::Containers),
            Some(Group::Local),
            host("web1"),
        ];
        assert_eq!(grouped_order(&groups), [0, 4, 1, 5, 3, 2]);
        assert_eq!(
            group_order(&groups),
            [Group::Local, Group::Host("web1".into()), Group::Containers]
        );
    }

    #[test]
    fn grouped_tabs_keep_their_order() {
        let groups = [Some(Group::Local), Some(Group::Local), Some(Group::Containers)];
        assert_eq!(grouped_order(&groups), [0, 1, 2]);
    }
}
