//! Hints: every link, path and commit on screen gets a label of one or two letters, and typing
//! it opens that one, or copies it with Shift.
//!
//! The views record which rows they painted (`Screen::spans`), so what gets a label is what the
//! user sees, in regular output and in full-screen programs alike. `find` looks for what to
//! label in the text of those rows; the labels are painted with the grid they belong to.

use std::cell::RefCell;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::LazyLock;

use pathfinder_color::ColorU;
use regex::Regex;
use warp_terminal::model::grid::grid_handler::{GridHandler, SwarmTextRow};
use warp_util::path::CleanPathResult;
use warpui::PaintContext;
use warpui::elements::Fill;
use warpui::fonts::{Properties, Weight};
use warpui::geometry::rect::RectF;
use warpui::geometry::vector::{Vector2F, vec2f};

use crate::terminal::blockgrid_renderer::GridRenderParams;
use crate::terminal::grid_size_util::calculate_grid_baseline_position;

/// Letters for labels, the easiest to reach first.
const LETTERS: &str = "asdfghjklewrtyuiopqzxcvbnm";
/// More words than this on screen aren't looked up as files.
const MAX_LOOKUPS: usize = 2000;
/// How far a line that wraps is followed beyond the screen's edges.
const MAX_WRAPPED: usize = 20;

/// A grid on screen: the full-screen program's, or a command's or its output's in a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grid {
    FullScreen,
    Command(usize),
    Output(usize),
}

/// Rows of a grid that the last frame showed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub grid: Grid,
    pub rows: Range<usize>,
}

/// What a label stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Url(String),
    /// A link the program made, or a match of a `swarm.link` rule; `text` is what it shows.
    Link { uri: String, text: String },
    File { path: PathBuf, line: Option<usize>, column: Option<usize>, text: String },
    /// Something to copy: a commit, or a path on another machine.
    Text(String),
}

impl Target {
    /// What Shift copies.
    pub fn text(&self) -> &str {
        match self {
            Target::Url(url) => url,
            Target::Link { uri, text } if uri.starts_with("swarm-link:") => text,
            Target::Link { uri, .. } => uri,
            Target::File { text, .. } | Target::Text(text) => text,
        }
    }
}

/// Something to label, at bytes `range` of the text it was found in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub range: Range<usize>,
    pub target: Target,
}

/// The rows of one line, as text: `at[i]` is where the character at byte `at[i].0` is.
#[derive(Clone, Debug, Default)]
pub struct Line {
    pub text: String,
    at: Vec<(usize, usize, usize)>, // (byte, row, column)
    /// Links the program made: bytes and address.
    links: Vec<(Range<usize>, String)>,
}

impl Line {
    fn push(&mut self, row: SwarmTextRow) {
        for (col, c, uri) in row.cells {
            let start = self.text.len();
            self.at.push((start, row.row, col));
            self.text.push(c);
            let Some(uri) = uri else { continue };
            match self.links.last_mut() {
                Some((range, last)) if range.end == start && *last == uri => range.end = self.text.len(),
                _ => self.links.push((start..self.text.len(), uri)),
            }
        }
    }

    /// Per row, the columns that `bytes` take.
    fn cells(&self, bytes: &Range<usize>) -> Vec<(usize, Range<usize>)> {
        let mut out: Vec<(usize, Range<usize>)> = Vec::new();
        for (byte, row, col) in &self.at {
            if !bytes.contains(byte) {
                continue;
            }
            match out.last_mut() {
                Some((r, cols)) if r == row => cols.end = col + 1,
                _ => out.push((*row, *col..*col + 1)),
            }
        }
        out
    }
}

/// The lines in `rows` of `grid`, with the rows of one that wraps joined, also where it goes on
/// beyond them.
pub fn lines(grid: &GridHandler, rows: &Range<usize>) -> Vec<Line> {
    let mut start = rows.start;
    while start > 0 && rows.start - start < MAX_WRAPPED && grid.swarm_text_row(start - 1).is_some_and(|r| r.wraps) {
        start -= 1;
    }
    let mut lines = Vec::new();
    let mut line = Line::default();
    for row in start..rows.end + MAX_WRAPPED {
        let Some(text) = grid.swarm_text_row(row) else { break };
        let wraps = text.wraps;
        line.push(text);
        if !wraps {
            lines.push(std::mem::take(&mut line));
            if row + 1 >= rows.end {
                break;
            }
        }
    }
    if !line.text.is_empty() {
        lines.push(line);
    }
    lines
}

static URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\b(?:https?://|ftp://|ssh://|git://|file://|mailto:)[^\s<>"'`{}|\\^│]+"#).expect("valid"));
static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[^\s"'`()\[\]{}<>,;|=│┃║*“”‘’…]+"#).expect("valid"));
static COMMIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b[0-9a-f]{7,40}\b").expect("valid"));
/// A path that can't be looked up (on another machine) has to look like one.
static REMOTE_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:(?:~|\.{1,2})?/[\w.@+~-]+(?:/[\w.@+~-]*)*|[\w.@+~-]+(?:/[\w.@+~-]+)*/[\w.@+~-]*\.[A-Za-z]\w{0,7})$").expect("valid"));

/// What to label in `line`, in order. `rules`: the patterns of init.lua's `swarm.link`, the
/// first of which wins, after the links that the program made itself. `file`: the file a word
/// names, if it does.
pub fn find(line: &Line, rules: &[Regex], rule_uri: impl Fn(usize, &[Option<String>]) -> String, mut file: impl FnMut(&str) -> Option<Target>) -> Vec<Found> {
    let text = &line.text;
    let mut found: Vec<Found> = Vec::new();
    let mut add = |range: Range<usize>, target: Target| {
        if !range.is_empty() && !found.iter().any(|f| f.range.start < range.end && range.start < f.range.end) {
            found.push(Found { range, target });
        }
    };
    for (range, uri) in &line.links {
        add(range.clone(), Target::Link { uri: uri.clone(), text: text[range.clone()].trim().to_string() });
    }
    for (index, rule) in rules.iter().enumerate() {
        for caps in rule.captures_iter(text) {
            let Some(m) = caps.get(0) else { continue };
            let groups: Vec<Option<String>> = caps.iter().map(|g| g.map(|g| g.as_str().to_string())).collect();
            add(m.range(), Target::Link { uri: rule_uri(index, &groups), text: m.as_str().to_string() });
        }
    }
    for m in URL.find_iter(text) {
        let url = without_trailing_prose(m.as_str());
        add(m.start()..m.start() + url.len(), Target::Url(url.to_string()));
    }
    for m in WORD.find_iter(text) {
        let mut start = m.start();
        let mut word = m.as_str().trim_end_matches(['.', ':', '!', '?', '@']);
        if !word.chars().any(char::is_alphanumeric) || word.contains("://") {
            continue;
        }
        let mut target = file(word);
        // `a/` and `b/` in a diff aren't folders.
        if target.is_none() && (word.starts_with("a/") || word.starts_with("b/")) {
            start += 2;
            word = &word[2..];
            target = file(word);
        }
        if let Some(target) = target {
            add(start..start + word.len(), target);
        }
    }
    for m in COMMIT.find_iter(text) {
        let (before, after) = (text[..m.start()].chars().next_back(), text[m.end()..].chars().next());
        let id = m.as_str();
        // Neither a number or a word, nor a part of a UUID, a color or a name.
        let mixed = id.len() == 40 || (id.bytes().any(|b| b.is_ascii_digit()) && id.bytes().any(|b| b.is_ascii_alphabetic()));
        if mixed && !matches!(before, Some('-' | '#' | '/' | '.')) && !matches!(after, Some('-' | '/')) {
            add(m.range(), Target::Text(id.to_string()));
        }
    }
    found.sort_by_key(|f| f.range.start);
    found
}

/// `url` without what belongs to the sentence around it.
fn without_trailing_prose(url: &str) -> &str {
    let mut url = url;
    loop {
        let Some(last) = url.chars().next_back() else { return url };
        let drop = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '*' | '…' => true,
            ')' => url.matches(')').count() > url.matches('(').count(),
            ']' => url.matches(']').count() > url.matches('[').count(),
            _ => false,
        };
        if !drop {
            return url;
        }
        url = &url[..url.len() - last.len_utf8()];
    }
}

/// Looks words up as files, from the folder a command ran in.
pub struct Files {
    /// The folder, or `None` on another machine, where nothing can be looked up.
    pub folder: Option<PathBuf>,
    /// Where the shell is now: the command itself may have gone there.
    pub now: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub lookups: usize,
}

impl Files {
    pub fn target(&mut self, word: &str) -> Option<Target> {
        let clean = CleanPathResult::with_line_and_column_number(word);
        let (line, column) = clean.line_and_column_num.map_or((None, None), |l| (Some(l.line_num), l.column_num));
        let Some(folder) = &self.folder else {
            return REMOTE_PATH.is_match(&clean.path).then(|| Target::Text(clean.path.clone()));
        };
        if self.lookups >= MAX_LOOKUPS {
            return None;
        }
        self.lookups += 1;
        // A folder's name without a slash is most often just a word.
        let exists = |path: &PathBuf| if clean.path.contains('/') { path.exists() } else { path.is_file() };
        let path = match clean.path.strip_prefix("~/") {
            Some(rest) => Some(self.home.as_ref()?.join(rest)).filter(exists),
            None => std::iter::once(folder).chain(&self.now).map(|f| f.join(&clean.path)).find(exists),
        }?;
        Some(Target::File { path, line, column, text: clean.path.clone() })
    }
}

/// `count` labels, none the start of another: one letter each while there are enough, then
/// some letters start labels of two. The shortest come first.
pub fn labels(count: usize) -> Vec<String> {
    let letters: Vec<char> = LETTERS.chars().collect();
    let n = letters.len();
    let prefixes = (0..=n).find(|p| n - p + p * n >= count).unwrap_or(n);
    let singles = letters[..n - prefixes].iter().map(char::to_string);
    let pairs = letters[n - prefixes..].iter().flat_map(|a| letters.iter().map(move |b| format!("{a}{b}")));
    singles.chain(pairs).take(count).collect()
}

/// A label where it's shown.
struct Place {
    grid: Grid,
    cells: Vec<(usize, Range<usize>)>,
    hint: usize,
}

/// The labels shown, and the letters typed so far.
pub struct Hints {
    hints: Vec<(String, Target)>,
    places: Vec<Place>,
    typed: String,
}

/// What typing a letter led to.
#[derive(Debug, PartialEq, Eq)]
pub enum Typed {
    /// Part of a longer label.
    More,
    Chosen { target: Target, copy: bool },
    NoSuchLabel,
}

impl Hints {
    /// Labels for what was found, from top to bottom. The shortest go to the last ones, nearest
    /// the prompt, and the same thing in several places has one label.
    pub fn new(found: Vec<(Grid, Line, Vec<Found>)>) -> Option<Hints> {
        let mut targets: Vec<Target> = Vec::new();
        let mut places = Vec::new();
        for (grid, line, found) in found.into_iter().rev() {
            for f in found.into_iter().rev() {
                let cells = line.cells(&f.range);
                let hint = targets.iter().position(|t| *t == f.target).unwrap_or_else(|| {
                    targets.push(f.target);
                    targets.len() - 1
                });
                places.push(Place { grid, cells, hint });
            }
        }
        if targets.is_empty() {
            return None;
        }
        let hints = labels(targets.len()).into_iter().zip(targets).collect();
        Some(Hints { hints, places, typed: String::new() })
    }

    pub fn press(&mut self, letter: char) -> Typed {
        self.typed.extend(letter.to_lowercase());
        if let Some((_, target)) = self.hints.iter().find(|(label, _)| *label == self.typed) {
            return Typed::Chosen { target: target.clone(), copy: letter.is_uppercase() };
        }
        if self.hints.iter().any(|(label, _)| label.starts_with(&self.typed)) { Typed::More } else { Typed::NoSuchLabel }
    }

    /// Takes the last letter back. False when there was none.
    pub fn backspace(&mut self) -> bool {
        self.typed.pop().is_some()
    }
}

/// What a terminal view's frames share with its hints.
#[derive(Default)]
pub struct Screen {
    spans: Vec<Span>,
    pub hints: Option<Hints>,
}

pub type ScreenHandle = Rc<RefCell<Screen>>;

impl Screen {
    /// As if a frame had shown `rows` of `grid`.
    #[cfg(test)]
    pub fn show(&mut self, grid: Grid, rows: Range<usize>) {
        self.spans = vec![Span { grid, rows }];
    }

    /// A new frame starts.
    pub fn clear(&mut self) {
        self.spans.clear();
    }

    /// Whether labels are shown: they aren't if the screen they were made for is gone.
    pub fn visible(&self) -> bool {
        let on_screen = |p: &Place| self.spans.iter().any(|s| s.grid == p.grid);
        self.hints.as_ref().is_some_and(|h| h.places.iter().any(on_screen))
    }

    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// Records that `rows` of `grid` were painted, and paints the labels on them.
    pub fn paint(&mut self, grid: Grid, rows: Range<usize>, origin: Vector2F, params: &GridRenderParams, ctx: &mut PaintContext) {
        if rows.is_empty() {
            return;
        }
        self.spans.push(Span { grid, rows: rows.clone() });
        let Some(hints) = &self.hints else { return };
        let cell = params.cell_size;
        let font = ctx.font_cache.select_font(params.font_family, Properties::default().weight(Weight::Bold));
        let baseline = calculate_grid_baseline_position(ctx.font_cache, params.font_family, params.font_size, params.line_height_ratio, cell.y());
        let at = |row: usize, col: usize| origin + vec2f(params.size_info.padding_x_px().as_f32() + col as f32 * cell.x(), row as f32 * cell.y());
        for place in hints.places.iter().filter(|p| p.grid == grid) {
            let (label, _) = &hints.hints[place.hint];
            if !label.starts_with(&hints.typed) {
                continue;
            }
            let mut shown = place.cells.iter().filter(|(row, _)| rows.contains(row)).peekable();
            let Some((row, cols)) = shown.peek().map(|(row, cols)| (*row, cols.clone())) else { continue };
            for (row, cols) in shown {
                ctx.scene
                    .draw_rect_without_hit_recording(RectF::new(at(*row, cols.start), vec2f(cols.len() as f32 * cell.x(), cell.y())))
                    .with_background(Fill::Solid(ColorU::new(255, 214, 10, 60)));
            }
            let col = cols.start.min(params.size_info.columns().saturating_sub(label.len()));
            ctx.scene
                .draw_rect_without_hit_recording(RectF::new(at(row, col), vec2f(label.len() as f32 * cell.x(), cell.y())))
                .with_background(Fill::Solid(ColorU::new(255, 214, 10, 255)));
            for (i, c) in label.chars().enumerate() {
                if let Some((glyph, font)) = ctx.font_cache.glyph_for_char(font, c, true) {
                    let color = if i < hints.typed.len() { ColorU::new(0, 0, 0, 110) } else { ColorU::black() };
                    ctx.scene.draw_glyph(at(row, col + i) + baseline, glyph, font, params.font_size, color);
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "hints_tests.rs"]
mod tests;
