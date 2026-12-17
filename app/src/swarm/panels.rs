//! Script panels: lists with buttons that scripts draw beside the sessions
//! (`swarm.panel`). A script sends a panel whole, again now and then while it
//! runs; a click goes back to it as a `panel` event.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;
use warp_core::ui::theme::color::internal_colors;
use warp_core::ui::theme::{AnsiColorIdentifier, Fill, WarpTheme};
use warp_terminal::local_tty::daemon;
use warpui::elements::{
    Border, ClippedScrollStateHandle, ClippedScrollable, ConstrainedBox, Container, CornerRadius, CrossAxisAlignment,
    Element, Empty, Fill as ElementFill, Flex, Hoverable, MainAxisSize, MouseStateHandle, ParentElement, Radius,
    ScrollbarWidth, Shrinkable, Text,
};
use warpui::fonts::{Properties, Weight};
use warpui::platform::Cursor;
use warpui::text_layout::ClipConfig;
use warpui::{AppContext, Entity, SingletonEntity as _, TypedActionView, View, ViewContext};

use super::widgets::{ButtonStyle, button};
use crate::appearance::Appearance;

type Host = Option<String>;

pub const WIDTH: f32 = 280.;
const MAX_PANELS: usize = 8;
const MAX_ITEMS: usize = 200;
const MAX_BUTTONS: usize = 4;
/// A panel whose script hasn't sent it for this long has lost its script.
const STALE: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Panel {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Item {
    pub id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    /// Clicking the item shows this session.
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub buttons: Vec<Button>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Button {
    pub id: String,
    pub label: String,
}

struct Shown {
    panel: Panel,
    at: Instant,
}

static PANELS: Mutex<BTreeMap<(Host, String), Shown>> = Mutex::new(BTreeMap::new());

fn clean(s: &str, max: usize) -> String {
    let s: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let s = daemon::clean_text(s.trim());
    if s.chars().count() <= max {
        return s;
    }
    s.chars().take(max - 1).chain(['…']).collect()
}

/// Reads a `panel.set` request: its name, and the panel, or `None` to remove it.
pub fn parse(args: &serde_json::Value) -> Result<(String, Option<Panel>), String> {
    let name = args.get("name").and_then(|n| n.as_str()).filter(|n| !n.is_empty()).ok_or("panel.set needs a name")?;
    if args.get("title").is_none_or(|t| t.is_null()) {
        return Ok((name.to_string(), None));
    }
    let mut panel: Panel = serde_json::from_value(args.clone()).map_err(|e| format!("panel.set: {e}"))?;
    panel.title = clean(&panel.title, 60);
    panel.items.truncate(MAX_ITEMS);
    for i in &mut panel.items {
        i.text = clean(&i.text, 200);
        i.detail = i.detail.as_ref().map(|d| clean(d, 400)).filter(|d| !d.is_empty());
        i.buttons.truncate(MAX_BUTTONS);
        i.buttons.iter_mut().for_each(|b| b.label = clean(&b.label, 24));
    }
    Ok((name.to_string(), Some(panel)))
}

/// Keeps (or removes) a panel. Returns whether it wasn't there before.
pub fn set(host: Host, name: String, panel: Option<Panel>) -> bool {
    let Ok(mut all) = PANELS.lock() else { return false };
    match panel {
        Some(panel) => {
            if !all.contains_key(&(host.clone(), name.clone())) && all.len() >= MAX_PANELS {
                log::warn!("swarm: more than {MAX_PANELS} script panels; {name} isn't shown");
                return false;
            }
            all.insert((host, name), Shown { panel, at: Instant::now() }).is_none()
        }
        None => {
            all.remove(&(host, name));
            false
        }
    }
}

/// Drops panels whose script is gone. Returns whether there were any.
pub fn prune() -> bool {
    let Ok(mut all) = PANELS.lock() else { return false };
    let before = all.len();
    all.retain(|_, s| s.at.elapsed() < STALE);
    all.len() < before
}

pub fn any() -> bool {
    PANELS.lock().is_ok_and(|p| !p.is_empty())
}

/// Whether a script on this Mac shows the panel `name`.
pub fn has(name: &str) -> bool {
    PANELS.lock().is_ok_and(|p| p.keys().any(|(host, n)| host.is_none() && n == name))
}

/// Whether every panel is called `name`, on this Mac or a host.
pub fn only(name: &str) -> bool {
    has(name) && PANELS.lock().is_ok_and(|p| p.keys().all(|(_, n)| n == name))
}

/// Removes the panel `name` of this Mac and of every host.
pub fn remove_everywhere(name: &str) {
    if let Ok(mut p) = PANELS.lock() {
        p.retain(|(_, n), _| n != name);
    }
}

#[derive(Debug, Clone)]
pub enum PanelsAction {
    Click { host: Host, panel: String, item: String, button: Option<String>, session: Option<String> },
    Hide,
}

pub enum PanelsEvent {
    ShowSession { host: Host, id: String },
    Hide,
}

/// The column that shows every panel.
#[derive(Default)]
pub struct PanelsView {
    scroll: ClippedScrollStateHandle,
    mouse: RefCell<HashMap<String, MouseStateHandle>>,
}

impl PanelsView {
    pub fn new(_: &mut ViewContext<Self>) -> Self {
        Self::default()
    }

    fn mouse_for(&self, key: String) -> MouseStateHandle {
        self.mouse.borrow_mut().entry(key).or_default().clone()
    }
}

impl Entity for PanelsView {
    type Event = PanelsEvent;
}

impl TypedActionView for PanelsView {
    type Action = PanelsAction;

    fn handle_action(&mut self, action: &PanelsAction, ctx: &mut ViewContext<Self>) {
        match action {
            PanelsAction::Click { host, panel, item, button, session } => {
                let fields = serde_json::json!({ "panel": panel, "item": item, "button": button });
                daemon::send_app_event(host.clone(), "panel", session.clone(), fields);
                if let (None, Some(id)) = (button, session) {
                    ctx.emit(PanelsEvent::ShowSession { host: host.clone(), id: id.clone() });
                }
            }
            PanelsAction::Hide => ctx.emit(PanelsEvent::Hide),
        }
    }
}

fn color(name: &str, theme: &WarpTheme) -> Option<Fill> {
    let id = match name {
        "red" => AnsiColorIdentifier::Red,
        "green" => AnsiColorIdentifier::Green,
        "yellow" => AnsiColorIdentifier::Yellow,
        "blue" => AnsiColorIdentifier::Blue,
        "magenta" => AnsiColorIdentifier::Magenta,
        "cyan" => AnsiColorIdentifier::Cyan,
        _ => return None,
    };
    Some(id.to_ansi_color(&theme.terminal_colors().normal).into())
}

impl View for PanelsView {
    fn ui_name() -> &'static str {
        "SwarmPanels"
    }

    fn render(&self, app: &AppContext) -> Box<dyn Element> {
        let appearance = Appearance::as_ref(app);
        let theme = appearance.theme();
        let font = appearance.ui_font_family();
        let main = theme.main_text_color(theme.background());
        let sub = theme.sub_text_color(theme.background());
        let panels: Vec<((Host, String), Panel)> =
            PANELS.lock().map(|p| p.iter().map(|(k, s)| (k.clone(), s.panel.clone())).collect()).unwrap_or_default();

        let mut column = Flex::column().with_cross_axis_alignment(CrossAxisAlignment::Stretch);
        for (n, ((host, name), panel)) in panels.into_iter().enumerate() {
            let key = format!("{}/{name}", host.clone().unwrap_or_default());
            let title = match &host {
                Some(h) => format!("{} · {h}", panel.title),
                None => panel.title.clone(),
            };
            let mut header = Flex::row()
                .with_main_axis_size(MainAxisSize::Max)
                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                .with_child(
                    Shrinkable::new(
                        1.,
                        Text::new_inline(title, font, 13.)
                            .with_color(main.into())
                            .with_style(Properties::default().weight(Weight::Semibold))
                            .with_clip(ClipConfig::ellipsis())
                            .finish(),
                    )
                    .finish(),
                );
            if n == 0 {
                header.add_child(Shrinkable::new(1., Empty::new().finish()).finish());
                header.add_child(button(appearance, self.mouse_for("hide".into()), "Hide".into(), ButtonStyle::Link, true, PanelsAction::Hide));
            }
            column.add_child(
                Container::new(header.finish())
                    .with_padding_left(14.)
                    .with_padding_right(8.)
                    .with_padding_top(12.)
                    .with_padding_bottom(6.)
                    .finish(),
            );
            for item in panel.items {
                let click = |button: Option<String>| PanelsAction::Click {
                    host: host.clone(),
                    panel: name.clone(),
                    item: item.id.clone(),
                    button,
                    session: item.session.clone(),
                };
                let mut text = Flex::row().with_cross_axis_alignment(CrossAxisAlignment::Center).with_spacing(8.);
                if let Some(c) = item.color.as_deref().and_then(|c| color(c, theme)) {
                    let dot = Container::new(ConstrainedBox::new(Empty::new().finish()).with_width(8.).with_height(8.).finish())
                        .with_background(c)
                        .with_corner_radius(CornerRadius::with_all(Radius::Pixels(4.)))
                        .finish();
                    text.add_child(dot);
                }
                text.add_child(
                    Shrinkable::new(
                        1.,
                        Text::new_inline(item.text.clone(), font, 13.).with_color(main.into()).with_clip(ClipConfig::ellipsis()).finish(),
                    )
                    .finish(),
                );
                let mut body = Flex::column().with_cross_axis_alignment(CrossAxisAlignment::Stretch).with_spacing(4.).with_child(text.finish());
                if let Some(detail) = &item.detail {
                    body.add_child(Text::new(detail.clone(), font, 12.).with_color(sub.into()).finish());
                }
                let open = click(None);
                let item_key = format!("{key}/{}", item.id);
                let body = body.finish();
                let row = Hoverable::new(self.mouse_for(item_key.clone()), move |state| {
                    let background =
                        if state.is_hovered() { internal_colors::fg_overlay_2(theme) } else { Fill::Solid(warpui::color::ColorU::transparent_black()) };
                    Container::new(body)
                        .with_background(background)
                        .with_padding_left(14.)
                        .with_padding_right(14.)
                        .with_padding_top(7.)
                        .with_padding_bottom(7.)
                        .finish()
                })
                .with_cursor(Cursor::PointingHand)
                .on_click(move |ctx, _, _| ctx.dispatch_typed_action(open.clone()))
                .finish();
                column.add_child(row);
                if !item.buttons.is_empty() {
                    let mut buttons = Flex::row().with_spacing(6.);
                    for (i, b) in item.buttons.iter().enumerate() {
                        let style = if i == 0 && item.buttons.len() > 1 { ButtonStyle::Primary } else { ButtonStyle::Plain };
                        let mouse = self.mouse_for(format!("{item_key}/{}", b.id));
                        buttons.add_child(button(appearance, mouse, b.label.clone(), style, true, click(Some(b.id.clone()))));
                    }
                    column.add_child(Container::new(buttons.finish()).with_padding_left(14.).with_padding_right(14.).with_padding_bottom(8.).finish());
                }
            }
            column.add_child(
                Container::new(Empty::new().finish()).with_border(Border::bottom(1.).with_border_fill(internal_colors::fg_overlay_2(theme))).with_padding_top(6.).finish(),
            );
        }
        let scroll = ClippedScrollable::vertical(
            self.scroll.clone(),
            column.finish(),
            ScrollbarWidth::Custom(4.),
            theme.nonactive_ui_detail().into(),
            theme.active_ui_detail().into(),
            ElementFill::None,
        )
        .with_overlayed_scrollbar()
        .finish();
        let bordered = Container::new(scroll).with_border(Border::left(1.).with_border_fill(internal_colors::fg_overlay_2(theme))).finish();
        ConstrainedBox::new(bordered).with_width(WIDTH).finish()
    }
}

#[cfg(test)]
#[path = "panels_tests.rs"]
mod tests;
