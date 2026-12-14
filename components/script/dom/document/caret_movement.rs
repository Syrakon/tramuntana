/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Moving the caret of an editing host with the keyboard: by letter, by word, by line,
//! to the start or end of a line, by page and to the start or end of the host.
//!
//! The text of the host is read again for every move, as it is shown: blanks collapsed,
//! one line break between blocks and one for every `<br>` that starts a line. Each place
//! the caret can be in that text is kept with the DOM position it stands for, so letters
//! and words are counted on a plain string. Lines are found with the layout, which is
//! asked where each place is laid out: the nearest one across on the next line wins.

use std::cell::Cell;
use std::cmp::Ordering;
use std::mem;

use embedder_traits::{EditingDirection, EditingMotion, ModifySelection};
use euclid::Rect;
use app_units::Au;
use html5ever::local_name;
use js::context::{JSContext, NoGC};
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::codegen::GenericBindings::ElementBinding::ScrollLogicalPosition;
use script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;
use script_bindings::codegen::GenericBindings::SelectionBinding::SelectionMethods;
use script_bindings::codegen::GenericBindings::WindowBinding::ScrollBehavior;
use script_bindings::inheritance::Castable;
use script_bindings::root::DomRoot;
use servo_base::text::{RangeAny, Utf16CodeUnits};
use style::computed_values::white_space_collapse::T as WhiteSpaceCollapse;
use style_traits::CSSPixel;
use unicode_segmentation::UnicodeSegmentation;

use crate::dom::bindings::codegen::Bindings::HTMLElementBinding::HTMLElementMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::html::htmlbrelement::HTMLBRElement;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::range::abstractrange::bp_position;
use crate::dom::scrolling_box::{ScrollAxisState, ScrollRequirement};
use crate::dom::selection::Selection;
use crate::dom::text::Text;

/// Stands for anything the caret goes around in one step, such as an image.
const OBJECT: char = '\u{FFFC}';

thread_local! {
    /// Where the last move up or down left the caret, and how far across it was before
    /// the first of those moves. Going on up or down from there aims for that place
    /// across, so that a short or empty line on the way does not pull the caret to the
    /// left. The node is kept by its address, only to be compared.
    static GOAL_ACROSS: Cell<Option<(usize, u32, f32)>> = const { Cell::new(None) };
}

fn node_key(node: &Node) -> usize {
    node as *const Node as usize
}

/// A place the caret can be in the text of an editing host.
struct Stop {
    /// Where it is in [`HostText::text`], in bytes.
    byte: usize,
    node: DomRoot<Node>,
    /// The offset in `node`: UTF-16 code units in a text, children in an element.
    offset: u32,
    /// Whether `node` is a text. Where a text and an element give the same place, the
    /// text is kept: that is where typed letters go and where the caret is painted.
    in_text: bool,
}

/// The text of an editing host as it is shown, with the places the caret can be in it.
#[derive(Default)]
struct HostText {
    text: String,
    /// One for every place, in the order of the text.
    stops: Vec<Stop>,
    /// Line breaks waiting for something to come after them: a break at the end of a
    /// block, or at the end of the host, starts no line. A `<br>` gives the place at the
    /// start of the line it opens, which matters when that line stays empty.
    breaks: Vec<Option<(DomRoot<Node>, u32)>>,
}

impl HostText {
    fn read(no_gc: &NoGC, host: &Node) -> Self {
        let mut text = Self::default();
        text.read_children(no_gc, host);
        if text.stops.is_empty() {
            text.stop(host, 0, false);
        }
        text
    }

    fn read_children(&mut self, no_gc: &NoGC, parent: &Node) {
        for child in parent.children() {
            self.read_node(no_gc, &child);
        }
    }

    fn read_node(&mut self, no_gc: &NoGC, node: &Node) {
        if let Some(text) = node.downcast::<Text>() {
            self.read_text(no_gc, text);
            return;
        }
        let Some(element) = node.downcast::<Element>() else {
            return;
        };
        if element.is_display_none() {
            return;
        }
        let Some(parent) = node.GetParentNode() else {
            return;
        };
        let index = node.index();

        if node.is::<HTMLBRElement>() {
            self.flush_breaks();
            self.stop(&parent, index, false);
            self.breaks.push(Some((parent, index + 1)));
            return;
        }

        if is_object(element) {
            self.flush_breaks();
            self.stop(&parent, index, false);
            self.text.push(OBJECT);
            self.stop(&parent, index + 1, false);
            return;
        }

        let is_block = node.is_block_node();
        if is_block {
            self.block_boundary();
        }
        self.read_children(no_gc, node);
        if is_block {
            self.block_boundary();
        }
    }

    fn read_text(&mut self, no_gc: &NoGC, text: &Text) {
        if text.is_collapsed_whitespace_node(no_gc) {
            return;
        }
        let node = text.upcast::<Node>();
        let collapse = node
            .GetParentElement()
            .and_then(|parent| parent.style())
            .map_or(WhiteSpaceCollapse::Collapse, |style| {
                style.get_inherited_text().white_space_collapse
            });
        let collapses_spaces = matches!(
            collapse,
            WhiteSpaceCollapse::Collapse | WhiteSpaceCollapse::PreserveBreaks
        );

        let data = text.data().clone();
        let mut offset = 0;
        let mut shown_any = false;
        for character in data.chars() {
            let is_blank = matches!(character, ' ' | '\t' | '\n' | '\r' | '\u{c}');
            let kept_break = character == '\n' && collapse == WhiteSpaceCollapse::PreserveBreaks;
            let shown = if collapses_spaces && is_blank && !kept_break {
                // A run of blanks is shown as one space, and none at the start of a line.
                (!self.at_line_start() && !self.text.ends_with(' ')).then_some(' ')
            } else {
                Some(character)
            };
            if let Some(shown) = shown {
                self.flush_breaks();
                self.stop(node, offset, true);
                self.text.push(shown);
                shown_any = true;
            }
            offset += character.len_utf16() as u32;
        }
        if shown_any {
            self.stop(node, offset, true);
        }
    }

    fn at_line_start(&self) -> bool {
        self.stops.is_empty() || !self.breaks.is_empty() || self.text.ends_with('\n')
    }

    fn block_boundary(&mut self) {
        if self.breaks.is_empty() {
            self.breaks.push(None);
        }
    }

    fn flush_breaks(&mut self) {
        for line_start in mem::take(&mut self.breaks) {
            if self.stops.is_empty() {
                continue;
            }
            self.text.push('\n');
            if let Some((node, offset)) = line_start {
                self.stop(&node, offset, false);
            }
        }
    }

    fn stop(&mut self, node: &Node, offset: u32, in_text: bool) {
        let byte = self.text.len();
        let stop = Stop {
            byte,
            node: DomRoot::from_ref(node),
            offset,
            in_text,
        };
        match self.stops.last_mut() {
            Some(last) if last.byte == byte => {
                if in_text && !last.in_text {
                    *last = stop;
                }
            },
            _ => self.stops.push(stop),
        }
    }

    /// The index of the stop at the DOM position, or of the first one after it.
    fn index_of(&self, no_gc: &NoGC, node: &Node, offset: u32) -> usize {
        if let Some(index) = self
            .stops
            .iter()
            .position(|stop| *stop.node == *node && stop.offset == offset)
        {
            return index;
        }
        self.stops
            .iter()
            .position(|stop| {
                bp_position(no_gc, &stop.node, stop.offset, node, offset) != Ordering::Less
            })
            .unwrap_or(self.stops.len() - 1)
    }

    /// The index of the stop at `byte`, or of the last one before it.
    fn index_at_byte(&self, byte: usize) -> usize {
        match self.stops.binary_search_by_key(&byte, |stop| stop.byte) {
            Ok(index) => index,
            Err(index) => index.saturating_sub(1),
        }
    }

    /// Where a move by letters or words from `byte` ends, in bytes.
    fn step(&self, byte: usize, motion: EditingMotion, direction: EditingDirection) -> usize {
        let before = &self.text[..byte];
        let after = &self.text[byte..];
        match (motion, direction) {
            (EditingMotion::Character, EditingDirection::Forward) => {
                byte + after.chars().next().map_or(0, char::len_utf8)
            },
            (EditingMotion::Character, EditingDirection::Backward) => {
                byte - before.chars().next_back().map_or(0, char::len_utf8)
            },
            (EditingMotion::Word, EditingDirection::Forward) => after
                .unicode_word_indices()
                .next()
                .map_or(self.text.len(), |(start, word)| byte + start + word.len()),
            (EditingMotion::Word, EditingDirection::Backward) => before
                .unicode_word_indices()
                .next_back()
                .map_or(0, |(start, _)| start),
            (_, EditingDirection::Forward) => {
                byte + after.graphemes(true).next().map_or(0, str::len)
            },
            (_, EditingDirection::Backward) => before
                .grapheme_indices(true)
                .next_back()
                .map_or(byte, |(start, _)| start),
        }
    }

    /// Where a move by lines from `byte` ends, in bytes, counting only the breaks in the
    /// text. This is for when the layout cannot tell, as when the caret is out of view.
    fn step_by_text_lines(&self, byte: usize, direction: EditingDirection) -> usize {
        let line_start = self.text[..byte].rfind('\n').map_or(0, |at| at + 1);
        let column = self.text[line_start..byte].graphemes(true).count();
        let target_line_start = match direction {
            EditingDirection::Forward => match self.text[byte..].find('\n') {
                Some(at) => byte + at + 1,
                None => return self.text.len(),
            },
            EditingDirection::Backward => {
                if line_start == 0 {
                    return 0;
                }
                self.text[..line_start - 1]
                    .rfind('\n')
                    .map_or(0, |at| at + 1)
            },
        };
        let line = &self.text[target_line_start..];
        let line = &line[..line.find('\n').unwrap_or(line.len())];
        target_line_start +
            line.grapheme_indices(true)
                .nth(column)
                .map_or(line.len(), |(at, _)| at)
    }

    /// The stop a line, or a page, above or below `from`, counting only the breaks in the
    /// text.
    fn line_above_or_below_by_text(
        &self,
        from: usize,
        by_page: bool,
        direction: EditingDirection,
    ) -> usize {
        let mut byte = self.stops[from].byte;
        let lines = if by_page { 20 } else { 1 };
        for _ in 0..lines {
            byte = self.step_by_text_lines(byte, direction);
        }
        self.index_at_byte(byte)
    }

    /// The first stop, or the last one.
    fn edge(&self, direction: EditingDirection) -> usize {
        match direction {
            EditingDirection::Forward => self.stops.len() - 1,
            EditingDirection::Backward => 0,
        }
    }

    /// The start or the end of the line of `byte`, counting only the breaks in the text.
    fn text_line_start_or_end(&self, byte: usize, direction: EditingDirection) -> usize {
        match direction {
            EditingDirection::Forward => self.text[byte..]
                .find('\n')
                .map_or(self.text.len(), |at| byte + at),
            EditingDirection::Backward => self.text[..byte].rfind('\n').map_or(0, |at| at + 1),
        }
    }
}

/// What the caret goes around in one step, as one letter: it has no text of its own the
/// caret can be in.
fn is_object(element: &Element) -> bool {
    if element
        .downcast::<HTMLElement>()
        .is_some_and(|element| element.ContentEditable().str() == "false")
    {
        return true;
    }
    matches!(
        *element.local_name(),
        local_name!("img") |
            local_name!("video") |
            local_name!("audio") |
            local_name!("canvas") |
            local_name!("iframe") |
            local_name!("embed") |
            local_name!("object") |
            local_name!("input") |
            local_name!("textarea") |
            local_name!("select") |
            local_name!("button") |
            local_name!("svg") |
            local_name!("math")
    )
}

/// The box of the caret at a DOM position, in the coordinates of the viewport.
fn caret_rect(node: &Node, offset: u32) -> Option<Rect<Au, CSSPixel>> {
    if let Some(text) = node.downcast::<Text>() {
        let data = text.data().clone();
        let offset = Utf16CodeUnits(offset).to_utf32_code_units_in(&data);
        return node
            .owner_window()
            .text_range_areas_query(text, RangeAny::new(Some(offset), Some(offset)))
            .first()
            .copied();
    }
    // In an element the caret is in front of the child at the offset, or after the
    // last one.
    let child = node.children().nth(offset as usize);
    match child {
        Some(child) => child.border_box(),
        None => node.border_box(),
    }
}

impl Document {
    /// Move the caret, or the focus of the selection, of the editing host that has it.
    /// This is false when the selection is not in an editing host, so that the keys do
    /// what they do elsewhere, such as scrolling.
    pub(crate) fn move_caret_in_editing_host(
        &self,
        cx: &mut JSContext,
        direction: EditingDirection,
        motion: EditingMotion,
        modify_selection: ModifySelection,
    ) -> bool {
        let Some(selection) = self.GetSelection(cx) else {
            return false;
        };
        let Some(focus_node) = selection.GetFocusNode(cx) else {
            return false;
        };
        let Some(host) = focus_node.editing_host_of() else {
            return false;
        };
        let focus_offset = selection.FocusOffset(cx);

        // Left and right with a selection and no Shift leave the caret at the side of
        // the selection they point to.
        if modify_selection == ModifySelection::No &&
            !selection.IsCollapsed(cx) &&
            matches!(motion, EditingMotion::Character | EditingMotion::Grapheme)
        {
            let (node, offset) = match direction {
                EditingDirection::Forward => selection.end_boundary(cx),
                EditingDirection::Backward => selection.start_boundary(cx),
            };
            let _ = selection.Collapse(cx, Some(&node), offset);
            bring_caret_into_view(cx, &node, offset);
            return true;
        }

        let host_text = HostText::read(cx.no_gc(), &host);
        let from = host_text.index_of(cx.no_gc(), &focus_node, focus_offset);
        let from_byte = host_text.stops[from].byte;
        let to = match motion {
            EditingMotion::Character | EditingMotion::Grapheme | EditingMotion::Word => {
                host_text.index_at_byte(host_text.step(from_byte, motion, direction))
            },
            EditingMotion::DocumentStartOrEnd => host_text.edge(direction),
            EditingMotion::Line | EditingMotion::Page => {
                // A page is most of the height of the viewport, as in other browsers.
                let page = (motion == EditingMotion::Page)
                    .then(|| self.window().InnerHeight() as f32 * 0.9);
                LaidOutStops::new(&host_text).line_above_or_below(from, page, direction)
            },
            EditingMotion::LineStartOrEnd => {
                LaidOutStops::new(&host_text).line_start_or_end(from, direction)
            },
        };

        let stop = &host_text.stops[to];
        set_focus(cx, &selection, &stop.node, stop.offset, modify_selection);
        bring_caret_into_view(cx, &stop.node, stop.offset);
        true
    }
}

/// How each stop of a [`HostText`] is laid out, asked of the layout as it is needed.
struct LaidOutStops<'a> {
    host_text: &'a HostText,
    rects: Vec<Option<Option<Rect<f32, CSSPixel>>>>,
}

impl<'a> LaidOutStops<'a> {
    fn new(host_text: &'a HostText) -> Self {
        Self {
            host_text,
            rects: vec![None; host_text.stops.len()],
        }
    }

    fn rect(&mut self, index: usize) -> Option<Rect<f32, CSSPixel>> {
        *self.rects[index].get_or_insert_with(|| {
            let stop = &self.host_text.stops[index];
            caret_rect(&stop.node, stop.offset).map(|rect| {
                Rect::new(
                    euclid::Point2D::new(rect.origin.x.to_f32_px(), rect.origin.y.to_f32_px()),
                    euclid::Size2D::new(
                        rect.size.width.to_f32_px(),
                        rect.size.height.to_f32_px(),
                    ),
                )
            })
        })
    }

    /// The indices of the stops after `from`, or before it going back.
    fn indices_from(
        &self,
        from: usize,
        direction: EditingDirection,
    ) -> Box<dyn Iterator<Item = usize>> {
        match direction {
            EditingDirection::Forward => Box::new(from + 1..self.host_text.stops.len()),
            EditingDirection::Backward => Box::new((0..from).rev()),
        }
    }

    /// The stop on the line after the one of `from`, or `page` pixels further, that is
    /// nearest to the caret across: where a click there would put it.
    fn line_above_or_below(
        &mut self,
        from: usize,
        page: Option<f32>,
        direction: EditingDirection,
    ) -> usize {
        let Some(caret) = self.rect(from) else {
            return self.host_text.line_above_or_below_by_text(from, page.is_some(), direction);
        };
        let beyond = match direction {
            EditingDirection::Forward => Ordering::Greater,
            EditingDirection::Backward => Ordering::Less,
        };
        let shift = match direction {
            EditingDirection::Forward => page.unwrap_or(0.),
            EditingDirection::Backward => -page.unwrap_or(0.),
        };
        let reference = caret.translate(euclid::Vector2D::new(0., shift));

        let mut line = None;
        for index in self.indices_from(from, direction) {
            if let Some(rect) = self.rect(index) &&
                vertical_place(&rect, &reference) == beyond
            {
                line = Some((index, rect));
                break;
            }
        }
        let Some((first, line)) = line else {
            return self.host_text.edge(direction);
        };

        let from_stop = &self.host_text.stops[from];
        let goal = GOAL_ACROSS
            .get()
            .filter(|(node, offset, _)| {
                *node == node_key(&from_stop.node) && *offset == from_stop.offset
            })
            .map_or(caret.origin.x, |(_, _, goal)| goal);
        let mut nearest = (first, (line.origin.x - goal).abs());
        for index in self.indices_from(first, direction) {
            let Some(rect) = self.rect(index) else {
                continue;
            };
            if vertical_place(&rect, &line) != Ordering::Equal {
                break;
            }
            let distance = (rect.origin.x - goal).abs();
            if distance < nearest.1 {
                nearest = (index, distance);
            }
        }
        let to = &self.host_text.stops[nearest.0];
        GOAL_ACROSS.set(Some((node_key(&to.node), to.offset, goal)));
        nearest.0
    }

    /// The first or the last stop on the line of `from`, as it is laid out.
    fn line_start_or_end(&mut self, from: usize, direction: EditingDirection) -> usize {
        let Some(caret) = self.rect(from) else {
            let byte = self.host_text.stops[from].byte;
            return self
                .host_text
                .index_at_byte(self.host_text.text_line_start_or_end(byte, direction));
        };
        let mut last = from;
        for index in self.indices_from(from, direction) {
            let Some(rect) = self.rect(index) else {
                continue;
            };
            if vertical_place(&rect, &caret) != Ordering::Equal {
                break;
            }
            last = index;
        }
        last
    }
}

/// Whether `rect` is on a line above `line`, on it, or below it.
fn vertical_place(rect: &Rect<f32, CSSPixel>, line: &Rect<f32, CSSPixel>) -> Ordering {
    let middle = rect.origin.y + rect.size.height / 2.;
    if middle < line.origin.y {
        Ordering::Less
    } else if middle > line.max_y() {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

fn set_focus(
    cx: &mut JSContext,
    selection: &Selection,
    node: &Node,
    offset: u32,
    modify_selection: ModifySelection,
) {
    let _ = match modify_selection {
        ModifySelection::Yes => selection.Extend(cx, node, offset),
        ModifySelection::No => selection.Collapse(cx, Some(node), offset),
    };
}

/// Scroll what holds the caret, from the innermost scrolling box out to the viewport,
/// just as far as it takes for the caret to be seen, as other browsers do when it moves.
fn bring_caret_into_view(cx: &mut JSContext, node: &Node, offset: u32) {
    let element = match node.downcast::<Element>() {
        Some(element) => DomRoot::from_ref(element),
        None => match node.GetParentElement() {
            Some(element) => element,
            None => return,
        },
    };
    // The rect is taken as relative to the content box of the element.
    let rect = caret_rect(node, offset).map(|rect| {
        let origin = element
            .upcast::<Node>()
            .content_box()
            .unwrap_or_default()
            .origin;
        rect.translate(-origin.to_vector())
    });
    let nearest = ScrollAxisState {
        position: ScrollLogicalPosition::Nearest,
        requirement: ScrollRequirement::IfNotVisible,
    };
    element.scroll_into_view_with_options(
        cx,
        ScrollBehavior::Instant,
        nearest,
        nearest,
        None,
        rect,
    );
}
