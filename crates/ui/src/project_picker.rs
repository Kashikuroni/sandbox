//! Titlebar project picker: the current project's name opens a searchable menu
//! of the projects and the actions on the selected one.
use crate::{
    icons::Icon,
    text_input::{Edited, TextInput},
    theme::{ThemeMode, ThemePalette},
    titlebar_style as titlebar,
};
use gpui::{prelude::*, *};
use std::{cell::Cell, rc::Rc};

/// A project as the menu lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectEntry {
    pub id: String,
    pub name: String,
}

/// What the picker asks its owner to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerEvent {
    /// Another project was chosen.
    Selected(String),
    NewProject,
    Rename,
    Delete,
}

/// The height of a menu row.
const ROW_HEIGHT: f32 = 30.;
/// The width of the menu.
const MENU_WIDTH: f32 = 280.;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    New,
    Rename,
    Delete,
}
impl Action {
    const ALL: [Self; 3] = [Self::New, Self::Rename, Self::Delete];

    fn label(self) -> &'static str {
        match self {
            Self::New => "New project…",
            Self::Rename => "Rename…",
            Self::Delete => "Delete…",
        }
    }

    fn event(self) -> PickerEvent {
        match self {
            Self::New => PickerEvent::NewProject,
            Self::Rename => PickerEvent::Rename,
            Self::Delete => PickerEvent::Delete,
        }
    }
}

/// The highlighted row, by name so that it survives the rows moving.
#[derive(Clone, PartialEq, Eq)]
enum Active {
    /// A listed project.
    Project(String),
    Action(Action),
}

/// The picker in the titlebar. Its owner feeds it the projects, the selected
/// one and the reason, if any, why another cannot be chosen; it reports the
/// choice back through [`PickerEvent`].
pub struct ProjectPicker {
    projects: Vec<ProjectEntry>,
    selected: Option<String>,
    /// Why another project cannot be chosen now. The menu then says so.
    blocked: Option<String>,
    /// A project is being removed: the actions on the selected one wait.
    removing: bool,
    theme: ThemeMode,
    search: Entity<TextInput>,
    focus: FocusHandle,
    open: bool,
    /// The highlighted row among those the arrow keys step through.
    index: usize,
    scroll: ScrollHandle,
    /// The picker's box: the trigger and the menu under it.
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}
impl EventEmitter<PickerEvent> for ProjectPicker {}

impl ProjectPicker {
    pub fn new(theme: ThemeMode, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| TextInput::context_search("Search projects…", theme, cx));
        cx.subscribe(&search, |this, _, _: &Edited, cx| {
            // The first match answers what was typed.
            this.index = 0;
            this.scroll.scroll_to_item(0);
            cx.notify();
        })
        .detach();
        Self {
            projects: Vec::new(),
            selected: None,
            blocked: None,
            removing: false,
            theme,
            search,
            focus: cx.focus_handle().tab_stop(true),
            open: false,
            index: 0,
            scroll: ScrollHandle::new(),
            bounds: Default::default(),
        }
    }

    /// Shows the projects of the window, marking `selected`. `blocked` is the
    /// reason another project cannot be chosen now; `removing` makes renaming
    /// and deleting wait for the project being removed. Repeating the same
    /// state changes nothing.
    pub fn set(
        &mut self,
        projects: Vec<ProjectEntry>,
        selected: Option<String>,
        blocked: Option<String>,
        removing: bool,
        cx: &mut Context<Self>,
    ) {
        if self.projects == projects
            && self.selected == selected
            && self.blocked == blocked
            && self.removing == removing
        {
            return;
        }
        let active = self.active(cx);
        self.projects = projects;
        self.selected = selected;
        self.blocked = blocked;
        self.removing = removing;
        let (listed, offered) = self.steps(cx);
        self.index = match active {
            Some(Active::Project(id)) => self
                .entries(cx)
                .iter()
                .position(|project| project.id == id)
                .unwrap_or(0),
            Some(Active::Action(action)) => self
                .actions()
                .iter()
                .position(|candidate| *candidate == action)
                .map_or(listed, |index| listed + index),
            None => self.index.min(listed + offered),
        };
        cx.notify();
    }

    pub fn set_theme(&mut self, theme: ThemeMode, cx: &mut Context<Self>) {
        self.theme = theme;
        self.search
            .update(cx, |input, cx| input.set_theme(theme, cx));
        cx.notify();
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open {
            return;
        }
        self.open = true;
        self.clear_search(cx);
        // Another project cannot be chosen: the first action is the first row.
        self.index = if self.blocked.is_some() {
            0
        } else {
            self.entries(cx)
                .iter()
                .position(|project| Some(&project.id) == self.selected.as_ref())
                .unwrap_or(0)
        };
        self.reveal(cx);
        self.search.read(cx).focus(window);
        cx.notify();
    }

    /// Closes the menu and leaves the focus where it is.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.open = false;
            cx.notify();
        }
    }

    /// Whether the focus is on the trigger or in the menu's search.
    pub fn holds_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus.is_focused(window) || self.search.read(cx).focus_handle(cx).is_focused(window)
    }

    fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.search
            .update(cx, |input, cx| input.set_value(String::new(), cx));
        self.index = 0;
        self.scroll.scroll_to_item(0);
    }

    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open {
            self.open = false;
            self.focus.focus(window);
            cx.notify();
        } else {
            self.open(window, cx);
        }
    }

    /// The projects matching the search, in the order they were given.
    fn entries(&self, cx: &Context<Self>) -> Vec<ProjectEntry> {
        let query = self.search.read(cx).value().trim().to_lowercase();
        self.projects
            .iter()
            .filter(|project| project.name.to_lowercase().contains(&query))
            .cloned()
            .collect()
    }

    /// What the footer offers: creation, and with a selected project its
    /// renaming and deletion once no project is being removed.
    fn actions(&self) -> &'static [Action] {
        match (self.selected.is_some(), self.removing) {
            (true, false) => &Action::ALL,
            _ => &Action::ALL[..1],
        }
    }

    /// The rows the arrow keys step through: the listed projects when they can
    /// be chosen, then, while the search is empty, the offered actions. A
    /// search answers with projects only, so that a query without matches
    /// leads nowhere.
    fn steps(&self, cx: &Context<Self>) -> (usize, usize) {
        let listed = self.entries(cx).len();
        let offered = self.actions().len();
        if self.blocked.is_some() {
            (0, offered)
        } else if self.search.read(cx).value().trim().is_empty() {
            (listed, offered)
        } else {
            (listed, 0)
        }
    }

    /// The highlighted row, when it is on screen.
    fn active(&self, cx: &Context<Self>) -> Option<Active> {
        let (listed, offered) = self.steps(cx);
        if self.index < listed {
            self.entries(cx)
                .get(self.index)
                .map(|project| Active::Project(project.id.clone()))
        } else if self.index - listed < offered {
            self.actions()
                .get(self.index - listed)
                .map(|action| Active::Action(*action))
        } else {
            None
        }
    }

    fn reveal(&self, cx: &Context<Self>) {
        if self
            .active(cx)
            .is_some_and(|active| matches!(active, Active::Project(_)))
        {
            self.scroll.scroll_to_item(self.index);
        }
    }

    /// Chooses the highlighted row.
    fn choose(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (listed, offered) = self.steps(cx);
        let event = if index < listed {
            PickerEvent::Selected(self.entries(cx)[index].id.clone())
        } else if index - listed < offered {
            self.actions()[index - listed].event()
        } else {
            return;
        };
        self.settle(event, window, cx);
    }

    /// Chooses an action the pointer clicked, search or no search.
    fn pick(&mut self, position: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(action) = self.actions().get(position) {
            self.settle(action.event(), window, cx);
        }
    }

    fn settle(&mut self, event: PickerEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.open = false;
        self.focus.focus(window);
        cx.emit(event);
        cx.notify();
    }
}

impl ProjectPicker {
    fn render_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = self.theme.palette(window.appearance());
        let entries = self.entries(cx);
        let actions = self.actions();
        let (listed, offered) = self.steps(cx);
        let paused = self.blocked.is_some();
        let viewport = window.viewport_size();
        let max_height = (viewport.height - px(48.)).max(px(0.));
        let footer = if actions.is_empty() {
            px(0.)
        } else {
            px(actions.len() as f32 * ROW_HEIGHT + 10.)
        };
        // The search and the explanation take what they need.
        let rest = px(40.) + footer + if paused { px(64.) } else { px(0.) };
        let rows = entries
            .iter()
            .enumerate()
            .map(|(index, project)| {
                let current = Some(&project.id) == self.selected.as_ref();
                // The arrow keys never reach a project while the choice is paused.
                let highlighted = !paused && !current && index == self.index;
                div()
                    .id(("project-option", index))
                    .debug_selector(move || format!("project-option-{index}"))
                    .min_h(px(ROW_HEIGHT))
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_sm()
                    .when(!paused, |row| {
                        row.cursor_pointer()
                            .hover(|row| row.bg(rgb(p.element_hover)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.choose(index, window, cx)
                            }))
                    })
                    .when(current, |row| row.bg(rgb(p.element_selected)))
                    .when(highlighted, |row| row.bg(rgb(p.element_hover)))
                    .when(paused, |row| row.opacity(0.5))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(project.name.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .when(current, |mark| {
                                mark.debug_selector(move || format!("project-mark-{index}"))
                                    .child(
                                        Icon::Check
                                            .render(p.icon_accent)
                                            .size(px(titlebar::ICON_SIZE)),
                                    )
                            }),
                    )
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let listed = entries.len().min(listed);

        div()
            .id("project-menu")
            .debug_selector(|| "project-menu".into())
            .occlude()
            .flex()
            .flex_col()
            .w(px(MENU_WIDTH))
            .max_w(viewport.width - px(16.))
            .max_h(max_height)
            .min_h_0()
            .rounded_md()
            .border_1()
            .border_color(rgb(p.border))
            .bg(rgb(p.panel_background))
            .shadow_md()
            .text_size(px(13.))
            .text_color(rgb(p.text))
            // A click inside the menu keeps the search focused.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_mouse_down_out(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                if !this
                    .bounds
                    .get()
                    .is_some_and(|bounds| bounds.contains(&event.position))
                {
                    this.close(cx);
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let (listed, offered) = this.steps(cx);
                let total = listed + offered;
                // The menu owns these keys while it is open, with or without a
                // row to choose: the window behind never sees them.
                let handled = match event.keystroke.key.as_str() {
                    "escape" if !this.search.read(cx).value().is_empty() => {
                        this.clear_search(cx);
                        true
                    }
                    "escape" | "tab" => {
                        this.open = false;
                        // A window binding may have moved the focus on with Tab:
                        // bindings run before key listeners. Then it stays moved.
                        if this.holds_focus(window, cx) {
                            this.focus.focus(window);
                        }
                        true
                    }
                    "down" => {
                        if total > 0 {
                            this.index = (this.index + 1) % total;
                        }
                        true
                    }
                    "up" => {
                        if total > 0 {
                            this.index = (this.index + total - 1) % total;
                        }
                        true
                    }
                    "enter" => {
                        if total > 0 {
                            this.choose(this.index, window, cx);
                        }
                        true
                    }
                    _ => false,
                };
                if !handled {
                    return;
                }
                this.reveal(cx);
                cx.notify();
                cx.stop_propagation();
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(rgb(p.border))
                    .child(self.search.clone()),
            )
            .when_some(self.blocked.clone(), |menu, message| {
                menu.child(
                    div()
                        .flex_shrink_0()
                        .debug_selector(|| "project-blocked".into())
                        .max_h(px(64.))
                        .overflow_hidden()
                        .px_3()
                        .py_2()
                        .text_size(px(12.))
                        .text_color(rgb(p.text_muted))
                        .child(message),
                )
            })
            .child(
                div()
                    .id("project-options")
                    .min_h_0()
                    .max_h((max_height - rest).max(px(0.)).min(px(300.)))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .p_1()
                    .children(rows)
                    .when(entries.is_empty(), |list| {
                        list.child(
                            div()
                                .debug_selector(|| "project-options-empty".into())
                                .px_2()
                                .py_2()
                                .text_color(rgb(p.text_muted))
                                .child(if self.projects.is_empty() {
                                    "No projects yet"
                                } else {
                                    "No matches"
                                }),
                        )
                    }),
            )
            .when(!actions.is_empty(), |menu| {
                menu.child(
                    div()
                        .flex_shrink_0()
                        .p_1()
                        .border_t_1()
                        .border_color(rgb(p.border))
                        .children(actions.iter().enumerate().map(|(position, action)| {
                            let highlighted = offered > position && self.index == listed + position;
                            div()
                                .id(("project-action", position))
                                .debug_selector(move || format!("project-action-{position}"))
                                .h(px(ROW_HEIGHT))
                                .px_2()
                                .flex()
                                .items_center()
                                .rounded_sm()
                                .cursor_pointer()
                                .hover(|row| row.bg(rgb(p.element_hover)))
                                .when(highlighted, |row| row.bg(rgb(p.element_hover)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.pick(position, window, cx)
                                }))
                                .child(action.label())
                        })),
                )
            })
    }
}

impl Render for ProjectPicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.theme.palette(window.appearance());
        let menu = self.render_menu(window, cx);
        let bounds = self.bounds.clone();
        let name = self
            .selected
            .as_ref()
            .and_then(|id| self.projects.iter().find(|project| &project.id == id))
            .map(|project| project.name.clone())
            .unwrap_or_else(|| "No project".into());
        let offset = point(px(0.), px(titlebar::BUTTON_HEIGHT + 4.));
        div()
            .relative()
            .min_w_0()
            .font_family(titlebar::FONT_FAMILY)
            .text_size(px(titlebar::LABEL_SIZE))
            .text_color(rgb(p.text))
            .child(
                div()
                    .id("project-trigger")
                    .debug_selector(|| "project-trigger".into())
                    .tab_index(0)
                    .track_focus(&self.focus)
                    .h(px(titlebar::BUTTON_HEIGHT))
                    .px(px(titlebar::BUTTON_PADDING))
                    .flex()
                    .items_center()
                    .gap(px(titlebar::ICON_GAP))
                    .min_w_0()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|trigger| trigger.bg(rgb(p.element_hover)))
                    .when(self.open, |trigger| {
                        trigger
                            .bg(rgb(p.border_focused))
                            .text_color(rgb(p.icon_accent))
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.toggle(window, cx)))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space" | "down") {
                            this.toggle(window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .child(div().min_w_0().truncate().child(name))
                    .child(
                        Icon::ChevronDown
                            .render(if self.open {
                                p.icon_accent
                            } else {
                                p.icon_muted
                            })
                            .size(px(titlebar::ICON_SIZE)),
                    ),
            )
            .child(
                canvas(
                    move |rectangle, _, _| bounds.set(Some(rectangle)),
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .when(self.open, |picker| {
                picker.child(
                    div().absolute().top_0().left_0().child(
                        deferred(
                            anchored()
                                .offset(offset)
                                .snap_to_window_with_margin(px(8.))
                                .child(menu),
                        )
                        .with_priority(3),
                    ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    // No glob of `gpui`: it would also import the attribute macro `test`,
    // which `#[gpui::test]` relies on resolving to the built-in one.
    use super::{PickerEvent, ProjectEntry, ProjectPicker};
    use crate::theme::ThemeMode;
    use gpui::{
        Bounds, Entity, Modifiers, Pixels, Point, TestAppContext, VisualTestContext, point, px,
    };
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    const NAMES: [&str; 3] = ["alpha", "beta", "gamma"];
    const OPTIONS: [&str; 3] = ["project-option-0", "project-option-1", "project-option-2"];
    const MARKS: [&str; 3] = ["project-mark-0", "project-mark-1", "project-mark-2"];
    const ACTIONS: [&str; 3] = ["project-action-0", "project-action-1", "project-action-2"];
    const WAIT: &str = "Wait for the backup operation to finish before switching projects.";

    fn projects(ids: &[&str]) -> Vec<ProjectEntry> {
        let name = |id: &str| {
            let mut name = id[..1].to_uppercase();
            name.push_str(&id[1..]);
            name
        };
        ids.iter()
            .map(|id| ProjectEntry {
                id: (*id).into(),
                name: name(id),
            })
            .collect()
    }

    type Heard = Rc<RefCell<Vec<PickerEvent>>>;

    /// Collects what the picker reports.
    fn listening(picker: &Entity<ProjectPicker>, cx: &mut VisualTestContext) -> Heard {
        let heard = Rc::new(RefCell::new(Vec::new()));
        cx.update(|_, cx| {
            cx.subscribe(picker, {
                let heard = heard.clone();
                move |_, event: &PickerEvent, _| heard.borrow_mut().push(event.clone())
            })
            .detach();
        });
        heard
    }

    fn reported(heard: &Heard) -> Vec<PickerEvent> {
        heard.borrow().clone()
    }

    /// Paints the window, as the platform does after every change.
    fn paint(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear());
    }

    /// The box of a named element once the window shows the current state.
    /// A name that was ever drawn stays known, so only a missing name is
    /// certain: to see what a state leaves out, start a window in it.
    fn shown(cx: &mut VisualTestContext, selector: &'static str) -> Option<Bounds<Pixels>> {
        paint(cx);
        cx.debug_bounds(selector)
    }

    /// Where to click a named element.
    fn middle(cx: &mut VisualTestContext, selector: &'static str) -> Point<Pixels> {
        shown(cx, selector)
            .unwrap_or_else(|| panic!("{selector} is not on screen"))
            .center()
    }

    /// Clicks a named element once the window shows the current state.
    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let at = middle(cx, selector);
        cx.simulate_click(at, Modifiers::none());
    }

    /// A window whose picker lists three projects and starts closed.
    fn closed<'a>(
        cx: &'a mut TestAppContext,
        selected: Option<&str>,
    ) -> (Entity<ProjectPicker>, Heard, &'a mut VisualTestContext) {
        let (picker, cx) = cx.add_window_view(|_, cx| ProjectPicker::new(ThemeMode::Dark, cx));
        let heard = listening(&picker, cx);
        picker.update(cx, |picker, cx| {
            picker.set(
                projects(&NAMES),
                selected.map(str::to_owned),
                None,
                false,
                cx,
            )
        });
        paint(cx);
        (picker, heard, cx)
    }

    /// A window whose picker lists three projects with its menu already open
    /// and, when `query` is given, with that search typed before the first frame.
    fn opened<'a>(
        cx: &'a mut TestAppContext,
        selected: Option<&str>,
    ) -> (Entity<ProjectPicker>, Heard, &'a mut VisualTestContext) {
        opened_with(cx, selected, None, false, "")
    }

    fn opened_with<'a>(
        cx: &'a mut TestAppContext,
        selected: Option<&str>,
        blocked: Option<&str>,
        removing: bool,
        query: &str,
    ) -> (Entity<ProjectPicker>, Heard, &'a mut VisualTestContext) {
        let (picker, cx) = cx.add_window_view(|window, cx| {
            let mut picker = ProjectPicker::new(ThemeMode::Dark, cx);
            picker.set(
                projects(&NAMES),
                selected.map(str::to_owned),
                blocked.map(str::to_owned),
                removing,
                cx,
            );
            picker.open(window, cx);
            picker
                .search
                .update(cx, |input, cx| input.set_value(query.into(), cx));
            picker
        });
        let heard = listening(&picker, cx);
        paint(cx);
        (picker, heard, cx)
    }

    fn is_open(picker: &Entity<ProjectPicker>, cx: &mut VisualTestContext) -> bool {
        cx.read(|cx| picker.read(cx).is_open())
    }

    #[gpui::test]
    async fn the_menu_lists_the_projects_and_marks_the_selected_one(cx: &mut TestAppContext) {
        let (_picker, _heard, cx) = opened(cx, Some("beta"));
        let trigger = shown(cx, "project-trigger").expect("the trigger");
        let menu = shown(cx, "project-menu").expect("the open menu");
        assert_eq!(
            menu.left(),
            trigger.left(),
            "The menu opens under its trigger"
        );
        assert!(
            menu.top() >= trigger.bottom(),
            "The menu never covers its trigger"
        );
        let mut top = menu.top();
        for option in &OPTIONS {
            let row = shown(cx, option).unwrap_or_else(|| panic!("{option} is missing"));
            assert!(
                row.left() >= menu.left() && row.right() <= menu.right(),
                "{option} is inside the menu"
            );
            assert!(row.top() >= top, "{option} keeps the order of the projects");
            top = row.bottom();
        }
        assert!(
            NAMES
                .iter()
                .zip(&MARKS)
                .filter(|(_, mark)| shown(cx, mark).is_some())
                .map(|(id, _)| *id)
                .collect::<Vec<_>>()
                == ["beta"],
            "Only the selected project is marked"
        );
        for (label, action) in ["New project…", "Rename…", "Delete…"].iter().zip(&ACTIONS) {
            let row = shown(cx, action).unwrap_or_else(|| panic!("{label} is missing"));
            assert!(row.top() >= top, "{label} follows the projects");
            assert!(row.bottom() <= menu.bottom(), "{label} is inside the menu");
            top = row.bottom();
        }
    }

    #[gpui::test]
    async fn choosing_a_project_closes_the_menu_and_reports_it(cx: &mut TestAppContext) {
        let (picker, heard, cx) = opened(cx, Some("alpha"));
        click(cx, OPTIONS[2]);
        assert_eq!(
            reported(&heard),
            [PickerEvent::Selected("gamma".into())],
            "The clicked project is reported once"
        );
        assert!(!is_open(&picker, cx), "and the menu closes");
    }

    #[gpui::test]
    async fn the_trigger_opens_the_menu_by_click_and_by_keyboard(cx: &mut TestAppContext) {
        let (picker, heard, cx) = closed(cx, Some("alpha"));
        assert_eq!(shown(cx, "project-menu"), None, "The menu starts closed");
        click(cx, "project-trigger");
        assert!(is_open(&picker, cx), "A click opens the menu");
        assert!(shown(cx, "project-menu").is_some());
        click(cx, "project-trigger");
        assert!(!is_open(&picker, cx), "A second click closes it");
        assert!(
            reported(&heard).is_empty(),
            "Opening and closing choose nothing"
        );

        cx.update(|window, cx| picker.read(cx).focus.focus(window));
        paint(cx);
        cx.simulate_keystrokes("enter");
        assert!(
            is_open(&picker, cx),
            "Enter opens the menu from the trigger"
        );
        paint(cx);
        cx.simulate_keystrokes("down");
        cx.simulate_keystrokes("enter");
        assert_eq!(
            reported(&heard),
            [PickerEvent::Selected("beta".into())],
            "The arrow keys move from the selected project; Enter chooses"
        );
        assert!(!is_open(&picker, cx));
        assert!(
            cx.update(|window, cx| picker.read(cx).focus.is_focused(window)),
            "The trigger takes the focus back"
        );
    }

    #[gpui::test]
    async fn tab_closes_the_menu_and_leaves_the_trigger_focused(cx: &mut TestAppContext) {
        let (picker, heard, cx) = opened(cx, Some("alpha"));
        cx.simulate_keystrokes("tab");
        assert!(!is_open(&picker, cx), "Tab closes the menu");
        assert!(reported(&heard).is_empty(), "and chooses nothing");
        assert!(
            cx.update(|window, cx| picker.read(cx).focus.is_focused(window)),
            "With nothing else to move to, the trigger keeps the focus"
        );
    }

    #[gpui::test]
    async fn typing_narrows_the_list_and_enter_opens_the_match(cx: &mut TestAppContext) {
        let (_picker, heard, cx) = opened(cx, Some("alpha"));
        cx.simulate_input("gam");
        cx.simulate_keystrokes("enter");
        assert_eq!(reported(&heard), [PickerEvent::Selected("gamma".into())]);
    }

    #[gpui::test]
    async fn a_search_leaves_only_the_matching_projects(cx: &mut TestAppContext) {
        let (_picker, _heard, cx) = opened_with(cx, Some("alpha"), None, false, "bet");
        // The match takes the first row.
        assert!(shown(cx, OPTIONS[0]).is_some(), "The match is listed");
        for gone in [&OPTIONS[1], &OPTIONS[2], &MARKS[0]] {
            assert_eq!(
                shown(cx, gone),
                None,
                "{gone} is not drawn for a hidden project"
            );
        }
        assert!(
            shown(cx, ACTIONS[0]).is_some(),
            "The actions stay in reach of the pointer"
        );
    }

    #[gpui::test]
    async fn a_search_without_matches_leads_nowhere(cx: &mut TestAppContext) {
        let (_picker, _heard, cx) = opened_with(cx, Some("alpha"), None, false, "zzz");
        assert!(
            shown(cx, "project-options-empty").is_some(),
            "The menu says so"
        );
        for option in &OPTIONS {
            assert_eq!(
                shown(cx, option),
                None,
                "{option} is not drawn without a match"
            );
        }

        let (picker, heard, cx) = opened(cx, Some("alpha"));
        cx.simulate_input("zzz");
        // Enter stays with the menu even with nothing to choose.
        cx.simulate_keystrokes("enter");
        assert!(reported(&heard).is_empty(), "Enter chooses nothing");
        assert!(is_open(&picker, cx), "and the menu stays");
        // Escape clears what was typed; the second one closes.
        cx.simulate_keystrokes("escape");
        assert!(is_open(&picker, cx), "The first Escape clears the search");
        assert_eq!(
            cx.read(|cx| picker.read(cx).search.read(cx).value()),
            "",
            "The search is empty again"
        );
        cx.simulate_keystrokes("enter");
        assert_eq!(
            reported(&heard),
            [PickerEvent::Selected("alpha".into())],
            "With the search empty the selected project is the first row"
        );
        assert!(!is_open(&picker, cx), "The choice closes the menu");

        // With nothing typed, Escape closes right away.
        cx.update(|window, cx| picker.update(cx, |picker, cx| picker.open(window, cx)));
        paint(cx);
        cx.simulate_keystrokes("escape");
        assert!(!is_open(&picker, cx), "Escape closes the menu");
    }

    #[gpui::test]
    async fn the_arrow_keys_go_round_the_projects_and_the_actions(cx: &mut TestAppContext) {
        let (_picker, heard, cx) = opened(cx, Some("alpha"));
        cx.simulate_keystrokes("down down down enter");
        assert_eq!(
            reported(&heard),
            [PickerEvent::NewProject],
            "After the last project come the actions"
        );
        let (_picker, heard, cx) = opened(cx, Some("alpha"));
        cx.simulate_keystrokes("up enter");
        assert_eq!(
            reported(&heard),
            [PickerEvent::Delete],
            "Up wraps around to the last action"
        );
    }

    #[gpui::test]
    async fn the_actions_report_new_rename_and_delete(cx: &mut TestAppContext) {
        let (picker, heard, cx) = opened(cx, Some("gamma"));
        for (action, event) in [
            (ACTIONS[0], PickerEvent::NewProject),
            (ACTIONS[1], PickerEvent::Rename),
            (ACTIONS[2], PickerEvent::Delete),
        ] {
            click(cx, action);
            assert_eq!(
                reported(&heard).as_slice(),
                std::slice::from_ref(&event),
                "{action} reports {event:?}"
            );
            assert!(!is_open(&picker, cx), "A chosen action closes the menu");
            heard.borrow_mut().clear();
            cx.update(|window, cx| picker.update(cx, |picker, cx| picker.open(window, cx)));
        }
    }

    #[gpui::test]
    async fn an_action_stays_clickable_while_a_search_narrows_the_list(cx: &mut TestAppContext) {
        let (_picker, heard, cx) = opened(cx, Some("alpha"));
        cx.simulate_input("bet");
        click(cx, ACTIONS[0]);
        assert_eq!(reported(&heard), [PickerEvent::NewProject]);
    }

    #[gpui::test]
    async fn while_a_project_cannot_be_chosen_the_menu_says_why(cx: &mut TestAppContext) {
        let (picker, heard, cx) = opened_with(cx, Some("alpha"), Some(WAIT), false, "");
        assert!(
            shown(cx, "project-blocked").is_some(),
            "The reason is shown"
        );
        click(cx, OPTIONS[1]);
        assert!(reported(&heard).is_empty(), "Another project is not chosen");
        assert!(is_open(&picker, cx), "The menu stays to explain");

        // The arrow keys step through the actions only.
        cx.simulate_keystrokes("enter");
        assert_eq!(
            reported(&heard),
            [PickerEvent::NewProject],
            "They start at the first action"
        );
        let (_picker, heard, cx) = opened_with(cx, Some("alpha"), Some(WAIT), false, "");
        cx.simulate_keystrokes("up enter");
        assert_eq!(
            reported(&heard),
            [PickerEvent::Delete],
            "and wrap around within them, past no project"
        );
    }

    #[gpui::test]
    async fn while_a_project_is_being_removed_its_actions_wait(cx: &mut TestAppContext) {
        let (_picker, _heard, cx) = opened_with(cx, Some("alpha"), None, true, "");
        assert!(
            shown(cx, ACTIONS[0]).is_some(),
            "A project can still be created"
        );
        assert_eq!(
            shown(cx, ACTIONS[1]),
            None,
            "The selected one waits to be renamed"
        );
        assert_eq!(shown(cx, ACTIONS[2]), None, "and to be deleted");
    }

    #[gpui::test]
    async fn without_a_selected_project_the_menu_offers_to_create_one(cx: &mut TestAppContext) {
        let (_picker, _heard, cx) = opened_with(cx, None, None, false, "");
        assert!(
            shown(cx, OPTIONS[0]).is_some(),
            "The projects are still listed"
        );
        assert!(shown(cx, ACTIONS[0]).is_some(), "New project… is offered");
        for gone in &MARKS {
            assert_eq!(shown(cx, gone), None, "{gone} marks nothing");
        }
        assert_eq!(shown(cx, ACTIONS[1]), None, "Rename… has no project");
        assert_eq!(shown(cx, ACTIONS[2]), None, "Delete… has no project");
    }

    #[gpui::test]
    async fn without_projects_the_menu_says_so(cx: &mut TestAppContext) {
        let (_picker, cx) = cx.add_window_view(|window, cx| {
            let mut picker = ProjectPicker::new(ThemeMode::Dark, cx);
            picker.set(Vec::new(), None, None, false, cx);
            picker.open(window, cx);
            picker
        });
        assert!(
            shown(cx, "project-options-empty").is_some(),
            "The menu says there are no projects yet"
        );
        assert_eq!(shown(cx, OPTIONS[0]), None, "and lists none");
        assert!(
            shown(cx, ACTIONS[0]).is_some(),
            "Creation is still one click away"
        );
    }

    #[gpui::test]
    async fn a_click_outside_closes_the_menu_and_one_inside_keeps_it(cx: &mut TestAppContext) {
        let (picker, _heard, cx) = opened(cx, Some("alpha"));
        let menu = shown(cx, "project-menu").expect("the menu");
        // The search field at the top of the menu.
        cx.simulate_click(
            point(menu.left() + px(20.), menu.top() + px(12.)),
            Modifiers::none(),
        );
        assert!(
            is_open(&picker, cx),
            "A click inside the menu keeps it open"
        );
        let viewport = cx.update(|window, _| window.viewport_size());
        cx.simulate_click(
            point(viewport.width - px(4.), viewport.height - px(4.)),
            Modifiers::none(),
        );
        assert!(!is_open(&picker, cx), "A click outside closes it");
    }

    #[gpui::test]
    async fn the_highlight_stays_on_its_project_when_the_rows_move(cx: &mut TestAppContext) {
        let (picker, heard, cx) = opened(cx, Some("alpha"));
        cx.simulate_keystrokes("down");
        // A project created meanwhile is listed before the highlighted one.
        picker.update(cx, |picker, cx| {
            picker.set(
                projects(&["alpha", "delta", "beta", "gamma"]),
                Some("alpha".into()),
                None,
                false,
                cx,
            )
        });
        cx.simulate_keystrokes("enter");
        assert_eq!(reported(&heard), [PickerEvent::Selected("beta".into())]);
    }

    #[gpui::test]
    async fn the_same_state_again_is_not_announced(cx: &mut TestAppContext) {
        let (picker, _heard, cx) = closed(cx, None);
        let updates = Rc::new(Cell::new(0));
        let _observed = cx.update(|_, cx| {
            cx.observe(&picker, {
                let updates = updates.clone();
                move |_, _| updates.set(updates.get() + 1)
            })
        });
        picker.update(cx, |picker, cx| {
            picker.set(projects(&NAMES), Some("alpha".into()), None, false, cx)
        });
        cx.run_until_parked();
        assert_eq!(updates.get(), 1);
        // The owner repeats the state at every render.
        picker.update(cx, |picker, cx| {
            picker.set(projects(&NAMES), Some("alpha".into()), None, false, cx)
        });
        cx.run_until_parked();
        assert_eq!(updates.get(), 1, "A repeated state changes nothing");
        picker.update(cx, |picker, cx| {
            picker.set(projects(&NAMES), Some("beta".into()), None, false, cx)
        });
        cx.run_until_parked();
        assert_eq!(updates.get(), 2, "A new selection is announced");
    }
}
