//! The New Agent sheet: what it should do and where, started with `swarmctl agent`, in a git
//! worktree of its own unless it's told otherwise.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use warp_core::ui::Icon;
use warp_core::ui::theme::Fill;
use warp_core::ui::theme::color::internal_colors;
use warpui::elements::{
    Border, ChildView, ConstrainedBox, Container, CornerRadius, CrossAxisAlignment, DispatchEventResult, DropShadow,
    Element, EventHandler, Flex, Hoverable, MainAxisAlignment, MainAxisSize, MouseStateHandle, ParentElement, Radius,
    Shrinkable, Text,
};
use warpui::fonts::{Properties, Weight};
use warpui::platform::Cursor;
use warpui::{AppContext, Entity, SingletonEntity as _, TypedActionView, View, ViewContext, ViewHandle};

use super::widgets::{ButtonStyle, button};
use crate::appearance::Appearance;
use crate::editor::{EditorOptions, EditorView, Event as EditorEvent, SingleLineEditorOptions, TextOptions};

const WIDTH: f32 = 560.;
const TASK_HEIGHT: f32 = 110.;
const AGENTS: &[(&str, &str)] = &[("claude", "Claude Code"), ("codex", "Codex"), ("opencode", "OpenCode"), ("pi", "Pi")];

/// What the sheet asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub task: String,
    pub folder: PathBuf,
    pub name: Option<String>,
    /// Several work on the same task, each in a worktree of its own.
    pub agents: Vec<&'static str>,
    pub worktree: bool,
    /// Start it when fewer agents are working, rather than now.
    pub queue: bool,
}

impl Request {
    /// The arguments of `swarmctl` that start it.
    pub fn args(&self) -> Vec<String> {
        let mut args = vec!["agent".to_string(), "--agent".into(), self.agents.join(","), if self.queue { "--queue" } else { "--focus" }.into()];
        if let Some(name) = &self.name {
            args.extend(["--name".into(), name.clone()]);
        }
        if !self.worktree {
            args.push("--here".into());
        }
        // The task can start with a dash.
        args.extend(["--".into(), self.task.clone()]);
        args
    }
}

pub enum SwarmNewAgentEvent {
    Close,
    Start(Request),
}

#[derive(Debug, Clone)]
pub enum SwarmNewAgentAction {
    Agent(&'static str),
    ToggleWorktree,
    Queue,
    Start,
    Cancel,
}

pub struct SwarmNewAgent {
    task: ViewHandle<EditorView>,
    folder: ViewHandle<EditorView>,
    name: ViewHandle<EditorView>,
    agents: Vec<&'static str>,
    worktree: bool,
    /// Whether the folder is in a git repository: only then can there be a worktree.
    in_repository: bool,
    starting: bool,
    error: Option<String>,
    mouse: RefCell<HashMap<String, MouseStateHandle>>,
}

/// The folder `text` names, with `~` for the home folder.
fn folder(text: &str) -> PathBuf {
    let text = text.trim();
    match (text.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => PathBuf::from(home).join(rest.trim_start_matches('/')),
        _ => PathBuf::from(text),
    }
}

/// Whether `dir` or a folder above it is a git repository or worktree.
fn in_repository(dir: &Path) -> bool {
    dir.is_dir() && dir.ancestors().any(|d| d.join(".git").exists())
}

/// A name as `swarm.agent.start` takes it for a worktree: spaces become dashes.
fn clean_name(text: &str) -> Option<String> {
    let name: String = text
        .trim()
        .chars()
        .map(|c| if c.is_whitespace() || c == '/' { '-' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    (!name.is_empty()).then_some(name)
}

impl SwarmNewAgent {
    pub fn new(ctx: &mut ViewContext<Self>) -> Self {
        let task = ctx.add_typed_action_view(|ctx| {
            let text = TextOptions::ui_text(Some(13.), Appearance::as_ref(ctx));
            let mut editor = EditorView::new(EditorOptions { text, soft_wrap: true, placeholder_soft_wrap: true, ..Default::default() }, ctx);
            editor.set_placeholder_text("What should it do? Say how you'd know it's done: “Fix the login test, run the tests, then commit.”", ctx);
            editor
        });
        let line = |placeholder: &'static str, ctx: &mut ViewContext<Self>| {
            ctx.add_typed_action_view(move |ctx| {
                let text = TextOptions::ui_text(Some(13.), Appearance::as_ref(ctx));
                let mut editor = EditorView::single_line(SingleLineEditorOptions { text, ..Default::default() }, ctx);
                editor.set_placeholder_text(placeholder, ctx);
                editor
            })
        };
        let folder = line("~/src/project", ctx);
        let name = line("Made from the task", ctx);
        for field in [&task, &folder, &name] {
            ctx.subscribe_to_view(field, |me, _, event, ctx| match event {
                EditorEvent::Enter | EditorEvent::CmdEnter => me.start(false, ctx),
                EditorEvent::Escape => ctx.emit(SwarmNewAgentEvent::Close),
                EditorEvent::Edited(_) => {
                    me.error = None;
                    me.look_at_folder(ctx);
                    ctx.notify();
                }
                _ => {}
            });
        }
        SwarmNewAgent {
            task,
            folder,
            name,
            agents: vec![AGENTS[0].0],
            worktree: true,
            in_repository: false,
            starting: false,
            error: None,
            mouse: Default::default(),
        }
    }

    /// Shows it afresh, for `folder`. The agent and worktree choices stay as they were.
    pub fn open(&mut self, folder: Option<String>, ctx: &mut ViewContext<Self>) {
        self.error = None;
        self.starting = false;
        self.task.update(ctx, |e, ctx| e.clear_buffer(ctx));
        self.name.update(ctx, |e, ctx| e.clear_buffer(ctx));
        if let Some(folder) = folder {
            let shown = warp_terminal::local_tty::daemon::clean_text(&folder);
            self.folder.update(ctx, |e, ctx| e.set_buffer_text(&shown, ctx));
        }
        self.look_at_folder(ctx);
        ctx.focus(&self.task);
        ctx.notify();
    }

    /// It couldn't be started, and why.
    pub fn failed(&mut self, why: String, ctx: &mut ViewContext<Self>) {
        self.starting = false;
        self.error = Some(why);
        ctx.notify();
    }

    fn look_at_folder(&mut self, ctx: &mut ViewContext<Self>) {
        self.in_repository = in_repository(&folder(&self.folder.as_ref(ctx).buffer_text(ctx)));
    }

    /// Whether it's to work in a worktree: several agents always do.
    fn in_worktree(&self) -> bool {
        self.in_repository && (self.worktree || self.agents.len() > 1)
    }

    fn start(&mut self, queue: bool, ctx: &mut ViewContext<Self>) {
        if self.starting {
            return;
        }
        let text = |field: &ViewHandle<EditorView>| field.as_ref(ctx).buffer_text(ctx).trim().to_string();
        let (task, dir, name) = (text(&self.task), folder(&text(&self.folder)), clean_name(&text(&self.name)));
        self.error = if task.is_empty() {
            Some("Say what the agent should do.".into())
        } else if !dir.is_dir() {
            Some("There's no such folder on this Mac.".into())
        } else if self.agents.len() > 1 && !self.in_repository {
            Some("Two agents on one task each need a git worktree, and that folder isn't in a repository. Choose one agent.".into())
        } else {
            None
        };
        if self.error.is_none() {
            self.starting = true;
            let worktree = self.in_worktree();
            ctx.emit(SwarmNewAgentEvent::Start(Request { task, folder: dir, name, agents: self.agents.clone(), worktree, queue }));
        }
        ctx.notify();
    }

    fn mouse_for(&self, key: &str) -> MouseStateHandle {
        self.mouse.borrow_mut().entry(key.to_string()).or_default().clone()
    }
}

impl Entity for SwarmNewAgent {
    type Event = SwarmNewAgentEvent;
}

impl TypedActionView for SwarmNewAgent {
    type Action = SwarmNewAgentAction;

    fn handle_action(&mut self, action: &Self::Action, ctx: &mut ViewContext<Self>) {
        match action {
            SwarmNewAgentAction::Agent(agent) => {
                // At least one stays chosen; in the order shown.
                let on = |id: &&str| if id == agent { !self.agents.contains(id) } else { self.agents.contains(id) };
                let chosen: Vec<_> = AGENTS.iter().map(|(id, _)| *id).filter(on).collect();
                if !chosen.is_empty() {
                    self.agents = chosen;
                }
            }
            SwarmNewAgentAction::ToggleWorktree => self.worktree = !self.worktree,
            SwarmNewAgentAction::Start => self.start(false, ctx),
            SwarmNewAgentAction::Queue => self.start(true, ctx),
            SwarmNewAgentAction::Cancel => ctx.emit(SwarmNewAgentEvent::Close),
        }
        ctx.notify();
    }
}

impl View for SwarmNewAgent {
    fn ui_name() -> &'static str {
        "SwarmNewAgentSheet"
    }

    fn render(&self, app: &AppContext) -> Box<dyn Element> {
        let appearance = Appearance::as_ref(app);
        let theme = appearance.theme();
        let font = appearance.ui_font_family();
        let main = theme.main_text_color(theme.background());
        let sub = theme.sub_text_color(theme.background());
        let accent = theme.accent();
        let wrapped = |s: String, color: Fill| Text::new(s, font, 12.).with_color(color.into()).finish();
        let bold = |s: String, size: f32, color: Fill| {
            Text::new_inline(s, font, size).with_color(color.into()).with_style(Properties::default().weight(Weight::Semibold)).finish()
        };
        let boxed = |field: &ViewHandle<EditorView>, height: Option<f32>| {
            let view = ChildView::new(field).finish();
            let view = match height {
                Some(h) => ConstrainedBox::new(view).with_height(h).finish(),
                None => view,
            };
            Container::new(view)
                .with_background(internal_colors::fg_overlay_1(theme))
                .with_border(Border::all(1.).with_border_fill(internal_colors::fg_overlay_3(theme)))
                .with_corner_radius(CornerRadius::with_all(Radius::Pixels(7.)))
                .with_padding_left(10.)
                .with_padding_right(10.)
                .with_padding_top(6.)
                .with_padding_bottom(6.)
                .finish()
        };
        let labeled = |label: &str, field: Box<dyn Element>| {
            Flex::column()
                .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
                .with_spacing(5.)
                .with_child(bold(label.to_string(), 12., sub))
                .with_child(field)
                .finish()
        };
        // An icon and words that do something when clicked; dimmed when they can't.
        let choice = |key: String, icon: Icon, on: bool, label: String, action: Option<SwarmNewAgentAction>| {
            let (icon_color, color) = if action.is_none() {
                (theme.disabled_ui_text_color(), theme.disabled_ui_text_color())
            } else {
                (if on { accent } else { sub }, main)
            };
            let row = Hoverable::new(self.mouse_for(&key), move |_| {
                Flex::row()
                    .with_cross_axis_alignment(CrossAxisAlignment::Center)
                    .with_spacing(7.)
                    .with_child(ConstrainedBox::new(icon.to_warpui_icon(icon_color).finish()).with_width(14.).with_height(14.).finish())
                    .with_child(Text::new_inline(label.clone(), font, 13.).with_color(color.into()).finish())
                    .finish()
            });
            match action {
                Some(action) => row.with_cursor(Cursor::PointingHand).on_click(move |ctx, _, _| ctx.dispatch_typed_action(action.clone())).finish(),
                None => row.finish(),
            }
        };

        let mut agents = Flex::row().with_spacing(18.);
        for (id, label) in AGENTS {
            let on = self.agents.contains(id);
            let icon = if on { Icon::Check } else { Icon::CircleRing };
            agents.add_child(choice(format!("agent:{id}"), icon, on, label.to_string(), Some(SwarmNewAgentAction::Agent(id))));
        }
        let several = self.agents.len() > 1;
        let on = self.in_worktree();
        let worktree = Flex::column()
            .with_spacing(4.)
            .with_child(choice(
                "worktree".into(),
                if on { Icon::Check } else { Icon::CircleRing },
                on,
                "Work in a git worktree of its own".into(),
                (self.in_repository && !several).then_some(SwarmNewAgentAction::ToggleWorktree),
            ))
            .with_child(wrapped(
                if !self.in_repository {
                    "That folder isn't in a git repository: the agent works in the folder itself.".into()
                } else if several {
                    "Each works on the task in its own worktree. Compare them on the agent board and keep the better one.".into()
                } else if on {
                    "Your files stay as they are. Review and merge its work from the agent board when it's done.".into()
                } else {
                    "The agent changes the files in the folder itself.".into()
                },
                sub,
            ))
            .finish();
        let where_and_name = Flex::row()
            .with_main_axis_size(MainAxisSize::Max)
            .with_spacing(12.)
            .with_child(Shrinkable::new(3., labeled("Folder", boxed(&self.folder, None))).finish())
            .with_child(Shrinkable::new(2., labeled("Name", boxed(&self.name, None))).finish())
            .finish();

        let mut body = Flex::column()
            .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
            .with_spacing(14.)
            .with_child(labeled("Task", boxed(&self.task, Some(TASK_HEIGHT))))
            .with_child(where_and_name)
            .with_child(labeled("Agent", agents.finish()))
            .with_child(worktree);
        if let Some(error) = &self.error {
            let red: Fill = theme.terminal_colors().normal.red.into();
            body.add_child(
                Container::new(wrapped(error.clone(), main))
                    .with_background(red.with_opacity(18))
                    .with_border(Border::all(1.).with_border_fill(red.with_opacity(45)))
                    .with_corner_radius(CornerRadius::with_all(Radius::Pixels(8.)))
                    .with_uniform_padding(10.)
                    .finish(),
            );
        }
        let label = if self.starting {
            "Starting…"
        } else if several {
            "Start Agents"
        } else {
            "Start Agent"
        };
        body.add_child(
            Flex::row()
                .with_main_axis_size(MainAxisSize::Max)
                .with_main_axis_alignment(MainAxisAlignment::End)
                .with_spacing(8.)
                .with_child(button(appearance, self.mouse_for("cancel"), "Cancel".into(), ButtonStyle::Plain, true, SwarmNewAgentAction::Cancel))
                .with_child(button(appearance, self.mouse_for("queue"), "Add to Queue".into(), ButtonStyle::Plain, !self.starting, SwarmNewAgentAction::Queue))
                .with_child(button(appearance, self.mouse_for("start"), label.into(), ButtonStyle::Primary, !self.starting, SwarmNewAgentAction::Start))
                .finish(),
        );
        let header = Container::new(bold("New Agent".into(), 15., main))
            .with_padding_left(16.)
            .with_padding_right(16.)
            .with_padding_top(14.)
            .with_padding_bottom(12.)
            .with_border(Border::bottom(1.).with_border_fill(internal_colors::fg_overlay_2(theme)))
            .finish();
        let sheet = Flex::column()
            .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
            .with_child(header)
            .with_child(Container::new(body.finish()).with_uniform_padding(16.).finish())
            .finish();
        EventHandler::new(
            ConstrainedBox::new(
                Container::new(sheet)
                    .with_background(internal_colors::neutral_1(theme))
                    .with_border(Border::all(1.).with_border_fill(internal_colors::fg_overlay_2(theme)))
                    .with_corner_radius(CornerRadius::with_all(Radius::Pixels(12.)))
                    .with_drop_shadow(DropShadow::default())
                    .finish(),
            )
            .with_width(WIDTH)
            .finish(),
        )
        .on_left_mouse_down(|_, _, _| DispatchEventResult::StopPropagation)
        .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_becomes_a_command() {
        let mut r = Request { task: "--fix it".into(), folder: "/src".into(), name: None, agents: vec!["claude"], worktree: true, queue: false };
        assert_eq!(r.args(), ["agent", "--agent", "claude", "--focus", "--", "--fix it"]);
        r.name = clean_name(" fix the/login! ");
        r.worktree = false;
        assert_eq!(r.args()[4..], ["--name", "fix-the-login", "--here", "--", "--fix it"]);
        assert_eq!(clean_name(" ! "), None);
        (r.agents, r.queue) = (vec!["claude", "codex"], true);
        assert_eq!(r.args()[..4], ["agent", "--agent", "claude,codex", "--queue"]);
    }

    #[test]
    fn a_worktree_needs_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("repo/src");
        std::fs::create_dir_all(&deep).unwrap();
        assert!(!in_repository(&deep));
        // A worktree has a .git file rather than a folder.
        std::fs::write(dir.path().join("repo/.git"), "gitdir: x").unwrap();
        assert!(in_repository(&deep));
        assert!(!in_repository(&deep.join("gone")));
    }
}
